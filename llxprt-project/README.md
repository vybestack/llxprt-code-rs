# llxprt-project · R2 catalog (#569)

Independent Unix Rust workspace and lockfile. One request, one JSON reply, exit.
No daemon, provider, worker, checkout allocation or journal access. Registration records a
session ID, **not** ownership of any native history or an execution grant.

## Reproduce from checkout root

```sh
# Rust 1.89+ and a C compiler, no registry access or system SQLite needed.
export LIBSQLITE3_SYS_USE_PKG_CONFIG=0 CARGO_NET_OFFLINE=true
export CARGO_TARGET_DIR="$PWD/llxprt-project/target"
export CARGO_HOME="$CARGO_TARGET_DIR/cargo-home" TMPDIR="$CARGO_TARGET_DIR/tmp"
mkdir -p "$CARGO_HOME" "$TMPDIR"
python3 scripts/verify-registry-vendor.py
bash scripts/verify-vendor-licenses.sh
cd llxprt-project
cargo build --offline --locked
cargo test --offline --locked --test catalog demo_restart_order_and_stale_write -- --exact --nocapture
cargo test --offline --locked --all-features -- --nocapture
cargo clippy --offline --locked --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
```

The demo uses one temporary catalog, two projects in the same existing directory,
six independent processes, a move, restart lookup, stale write and final list.
It probes only its own child groups. Tests create scratch directories here and
remove them on return. `LLXPRT_PROJECT_TEST_ROOT` selects an isolated account
home in debug or `--features fixtures` builds only. The tests clear the child
environment; absent any profile directory selector or home variable the fixture
also supplies the config directory. Use the feature
for optimized tests. A production release rejects the fixture variable.

## Machine contract

`llxprt-project request --json` takes a single UTF-8 object (≤64 KiB) on stdin
through EOF. The library accepts `Request::parse` or typed `Request`/`Command`
through `Catalog::execute`. Example shape (replace the canonical workspace):

```json
{"v":1,"op":"project.create","key":"create-1","name":"Editor","workspace":"/absolute/checkout","defaults":{"coordinator":"lead","project":"dev"}}
```

Every request needs `v:1` and `op`. Persist a unique `key` per mutation before
sending. Keys are scoped to this account's local host client. Same key and
normalized request (including `expected_rev`) replay the original receipt;
changed input conflicts. `expected_rev` is mandatory for updates, optional for
creation, registration and snapshot reads. Start at revision 0. Success returns
`ok:true`, `catalog_rev`, and on mutation `op` (the key) and affected IDs. Failure
returns `ok:false,error`; exit 2 for invalid or denied requests including conflicts,
3 for stale revisions, 4 for unavailable, identity, format or integrity failures.
No error includes user data.

| op | Fields besides envelope; `?` optional |
|---|---|
| `project.create` | `name,workspace,session?,defaults?,profile?,launch?` creates the project and coordinator together; returns `project,session,rank` |
| `project.list` | `search?,offset?,limit?` ordered by manual rank |
| `project.get` | `project` returns name, rank, coordinator ID, workspace and defaults |
| `project.move` | `project,rank` zero-based target position |
| `project.defaults` | `project,defaults` replace defaults for future members |
| `profiles.set` | `profiles` replace host-supplied map of profile alias to opaque revision string, **not credentials** |
| `session.register` | `project,name,session?,profile?,launch?` omit ID to generate; supplied worker IDs match `[A-Za-z0-9_-]{1,64}` |
| `session.get` | `project,session` returns role, archive flag and binding |
| `session.list` | `project,archived?,search?,offset?,limit?` ordered by stable session ID |
| `session.designate` | `project,session` choose an unarchived member without changing bindings |
| `session.archive` | `project,session,archived` boolean; designate another coordinator before archiving the current one |
| `session.bind` | `project,session,profile` explicitly select current revision; null clears |

List replies contain `projects` or `sessions` and `next_offset` (null at end).
Use the first page's revision on later pages. Limit defaults to 50, maximum 100.
Search matches ID or name by lowercase substring, scanning sealed catalog rows
in memory. An unfiltered page fetches only the requested IDs plus one lookahead.

Profile aliases follow the worker’s named `--profile` alphabet `[A-Za-z0-9_-]`,
limited here to 128 characters. Keys and revision references also allow `.` and
`:`. None may be empty. Unknown fields and duplicate aliases are rejected.
Resolve explicit profile → new coordinator default → project default → named
launch alias. Stop at the first selection even if missing. Missing revisions stay
unbound; changed or removed revisions are stale. Restoring the same revision
after a change does not reactivate a binding: use `session.bind` explicitly.
Supplying a new snapshot never rewrites a session. Hosts must refresh this reference inventory; R2 does not
load credential files, import trial UI preferences, or inspect external locks.

## Storage

`Catalog::local()` uses the effective account's home from the OS, not `HOME` or
cwd. First create or profile snapshot initializes `.llxprt-project` there. The
existing canonical config directory (`LLXPRT_CONFIG_HOME`, `LLXPRT_CONFIG_DIR`,
otherwise the worker’s platform config directory) is pinned by path and
device/inode. Use local storage only. SQLite is built from the vendored
amalgamation. WAL, FULL sync, foreign keys, five-second busy timeout and
immediate write transactions protect the catalog. A deferred composite foreign
key makes the coordinator a required member of its own project.

The separate 0600 random key inside the 0700 root has independent 32-byte halves
for XChaCha20-Poly1305 and HMAC-SHA256. Record identity/version and relevant
clear metadata authenticate each sealed field. IDs, rank, membership and archive
flags are visible; labels, paths, profile references and receipts are not.
The header verifies file identities and row counts; bodies authenticate when
read. Each mutation additionally verifies and refreshes a sealed digest of the
ordered catalog rows, including receipt lookup tokens. This adds linear work
per write but keeps paged reads independent of the total ciphertext size.
Missing files in an existing root, wrong format and integrity failures do
not trigger repair or migration. This is not rollback protection or a boundary
against code running as the same OS user. Keep the key and consistent SQLite
state together; do not delete a failed initialization to retry automatically.
