# Codex OAuth storage

This CLI signs in to Codex itself and keeps its own credentials. It has two stores:

| Store | Selected by | Buckets |
| --- | --- | --- |
| macOS Keychain | default on macOS | any number, one item each |
| Token file | `--localoauth` | `default` only |

Neither store reads the Keychain items that llxprt-code (the TypeScript CLI) creates. There is no import, migration or automatic fallback between stores, so the first run after upgrading from a version that shared llxprt-code's items needs a new sign-in. On other platforms only the token file is available.

## Keychain storage

```sh
llxprt-code-rs --oauth-login
llxprt-code-rs --oauth-login --oauth-bucket work
```

Each bucket is a generic password with service `llxprt-code-rs-oauth` and account `codex:<bucket>`. `--oauth-bucket` defaults to `default`. A profile selects buckets with `auth.buckets`, or every bucket this CLI has signed in to with `"bucketSelector": "all"`.

A token that is still valid is read without a lock. An expired or rejected token is refreshed under a per-bucket lock file in `<configuration root>/oauth/`, named `keychain-<SHA-256 of the bucket name>.lock`. The lock is held from the read through the token exchange and the Keychain write, so other workers use the new token instead of sending the old refresh token again. These lock files contain no credentials. Workers that use different configuration roots do not share locks.

If a refresh fails and the profile names more than one bucket, the worker tries the next bucket. With one bucket it reports the refresh error.

Each Keychain call is bounded to 10 seconds. macOS ties an item to the binary that created it, so an unsigned binary can lose access when it is rebuilt. macOS then asks for permission, and a headless run fails with an error. Choose Always Allow from an interactive Terminal, or remove the item and sign in again:

```sh
security delete-generic-password -s llxprt-code-rs-oauth -a codex:default
llxprt-code-rs --oauth-login
```

Login reads the existing item before it opens device authorization, so a refused item is reported before the browser step.

## File storage

`--localoauth` selects the token file. It does not read or modify Keychain items.

A Codex profile used with `--localoauth` may omit `auth`, select `{"type":"oauth","buckets":["default"]}`, or use `{"type":"oauth","bucketSelector":"all"}`. The `all` selector resolves through the worker's local credential source to its only bucket, `default`. It does not inspect the token file while listing accounts or call Keychain. Local storage holds one credential, and local mode rejects explicitly named buckets other than `default`, including mixed bucket lists. The `--oauth-bucket` option is only for login and accepts only `default` in local mode.

Sign in with a fresh device authorization:

```sh
llxprt-code-rs --localoauth --oauth-login
```

The command prints the authorization URL and device code to stderr. Complete authorization in the browser; the command stores the resulting token and emits one JSON result on stdout. Login does not consume a prompt or resolve a model profile. Device authorization has a 15-minute bound; individual HTTP requests have a 30-second bound. HTTP error responses expose the operation and status, never response bodies or tokens. The protocol uses the same client ID and endpoints as the TypeScript Codex device flow in `packages/auth/src/flows/codex-device-flow.ts` and Codex's Rust device flow. Token expiry uses a validated `expires_in` when supplied; when it is absent, the access-token JWT must contain an integral `exp` beyond the existing 30-second expiry skew. No guessed token lifetime is used. JWT metadata is read only from the authenticated token endpoint response; this extraction is not independent signature verification.

Use the selected storage on every worker invocation:

```sh
llxprt-code-rs --localoauth --profile-load /absolute/path/gpt-sol-high-rs.json \
  --session work-1 --allow-shell --prompt 'Your work request'
```

The token lives at `<configuration root>/oauth/codex.json`. Configuration-root resolution is shared with profiles, including `LLXPRT_CONFIG_HOME`. The `oauth` directory is owned by the current user with mode `0700`; token and lock files are single-link regular files owned by that user with mode `0600`. Symlinks in the configuration path or store, FIFOs, directories used as files, hard-linked files and unsafe permissions are rejected. Use a real absolute configuration path, not a symlink. Existing unsafe files are never chmod-repaired or overwritten automatically. Token reads and OAuth response bodies are bounded to 65,536 bytes.

## Authentication from a chat client

The worker accepts `auth.status`, `auth.login` and `auth.logout` through
`ui --api-version 1`. Send the saved connection's `id` and `revision` in
`data`. If the revision has changed, reload the connection before proceeding.

For a `local-oauth` connection, `auth.status` checks file presence without
creating a token store. `present: true` does not establish that the token is
valid or that the account can use a particular model. `auth.login` returns
`auth_login_required` with the device-login command above. It does not start
a browser or issue a device code.

When `llxprt-chat` starts with `--localoauth`, **Ctrl+K → Authentication**
also offers **Sign in to Codex**. Only **Continue** starts the worker CLI
device flow. The worker handles authorization and stores the credential.
The chat displays the verification URL and code temporarily, outside the
conversation. Esc stops the waiting worker. It does not undo a completed
login. The chat requires a matching local login result and a successful
worker exit before reporting success. It never submits a prompt on login.

All local Codex connections in one configuration root share a token file.
Explain that scope before asking for confirmation. With `confirm: true`,
`auth.logout` takes the store lock and removes the local file if present.
It reports `local_state_removed` and `external_revoked: false`. It does not
revoke access remotely, remove a Keychain entry or stop an active request.

## Concurrent instances with file storage

All cooperating processes use the stable `oauth/codex.lock` file. The lock is independent of the token inode, so atomic replacement does not split synchronization. Lock acquisition has a 120-second bound and the OS releases it when the descriptor closes or the process exits. Do not remove or replace the lock file while workers are running.

A worker acquires the lock and re-reads the stored credential before use. If it expires within the existing 30-second skew, refresh holds that same lock through the token exchange, validation and publication. Waiters then re-read the published token rather than sending another refresh with the old refresh token. A failed refresh preserves the old bytes and returns an error; it does not start an interactive login or switch storage.

Device login releases the lock while waiting for browser authorization. On completion it re-acquires the lock and compares the exact pre-login bytes. If another instance refreshed or signed in meanwhile, the newer state is retained and the login returns a conflict instead of overwriting it.

Publication writes a create-only private staging file in the same directory, syncs the file, atomically renames it over the validated destination and syncs the directory. Readers cannot observe a partially written token. A crash can leave an unreferenced private staging file; it is not a credential source. A post-rename directory-sync failure is reported even though the new file may already be installed.

Without an `auth` block, the backend loads the local credential at construction. With an explicit `default` OAuth bucket, each request loads it after session reservation. If HTTP 401 or 403 rejects that request before output, the worker tries one refresh under the same lock and resends with the updated credential. A second rejection exhausts the single local bucket. The worker never falls back to Keychain or opens a browser. Filesystem permissions protect against other users, not programs running as the same user. The advisory lock coordinates participating LLxprt instances; unrelated programs must not modify the store during use.

## Login failure diagnostics

Failures identify one of four stages: `device-code request`, `device authorization polling`,
`authorization-code exchange`, or `token refresh`, together with the HTTP status or a bounded
read/JSON/size diagnostic. Response bodies, tokens and reqwest details are never printed.
HTTP 503 is terminal; it does not trigger exchange replay, credential import, Keychain access,
or an automatic provider/storage switch. A failed explicit login emits a typed `local-oauth`
error (`oauth-login` for the Keychain store) with exit 3 and does not publish a credential. After resolving provider availability,
start a fresh explicit login rather than treating failed polling as authorization success.
