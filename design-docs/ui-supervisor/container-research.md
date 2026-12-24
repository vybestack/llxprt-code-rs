# Container inversion: what other tools actually do

Status: research synthesis. Sources are external documentation and
code, cited inline. Nothing here is verified against this repository;
it informs [container-inversion.md](container-inversion.md), which
states the proposed split for `llxprt-code-rs`.

## The three patterns in the wild

### 1. Shell-only sandbox, brain holds the key

Codex, Claude Code, and Gemini CLI's Seatbelt mode all sandbox the
shell, not the agent. The agent process keeps credentials and talks to
the model; only spawned commands are wrapped (bubblewrap on Linux,
Seatbelt on macOS).

Claude Code's Bash sandbox hides a default list of credential paths
(`~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.azure`, `~/.gnupg`, and
others) from sandboxed commands, and offers `sandbox.credentials`
entries with `deny` or `mask` modes. Masking shows the command a
per-session sentinel and has a sandbox proxy substitute the real value
on outbound requests to allowlisted hosts, which requires TLS
termination by the proxy and a trusted settings scope. Claude Code is
explicit that the sandbox is not a security boundary, that file tools,
MCP servers, hooks, and unsandboxed retries run outside it, and that
environment variables and the macOS Keychain are not covered by the
default hide list.

Gemini CLI's `permissive-open` Seatbelt profile confines writes to the
project but allows broad reads, including `~/.ssh` and `~/.aws`. Its
`strict` profiles restrict reads as well. A merged fix also had to deny
the Docker daemon socket and container binaries inside Seatbelt,
because a sandboxed process could otherwise start a privileged
container and escape through VirtioFS.

Takeaway: shell-only sandboxing is cheap and familiar, but it does not
stop the agent's own tools or a determined command from reaching
credentials. It is a containment aid, not a secret boundary.

### 2. Whole process in a container, key passed in

Gemini CLI's Docker mode re-executes the CLI inside a container. Only
the workspace is bind-mounted (at the same absolute path), the home
directory is replaced with a temporary folder, and only a sanitized
settings file is carried over. That isolates the agent from the host
filesystem well. It does not isolate it from the key: `GEMINI_API_KEY`
is passed in as an environment variable, and the agent's shell can
read it.

Takeaway: this is the downscope the user already named. It protects
the host, not the secret. Useful as a temporary mode, never as the
default, and it should be labeled as such in the UI.

### 3. Credential proxy or broker, key never enters the sandbox

The pattern that actually keeps secrets out is a host-side proxy that
holds the real credential and injects it on the wire:

- Docker Agent Sandboxes run a host HTTP/HTTPS proxy that intercepts
  outbound requests, overwrites the auth header, and forwards. The
  sandbox sees only a sentinel such as `proxy-managed`. Credentials
  come from the OS keychain or stored secrets, and OAuth flows keep
  tokens on the host.
- Isorun and OpenSandbox's Credential Vault do the same: the guest
  gets a placeholder value and a proxy base URL; the egress proxy
  substitutes the real header on allowlisted hosts and methods.
  OpenSandbox requires a default-deny network policy and marks
  credential values write-only.
- AgentBox and the `coder` tool use a per-run token registered with a
  host credential proxy. The token expires and is revoked when the run
  ends; the real key lives only in the proxy's memory.
- GitHub's `gh-aw-firewall` adds an API-proxy sidecar with discrete
  ports per provider (OpenAI, Anthropic, Copilot, Gemini). The agent
  calls the sidecar unauthenticated; the sidecar injects the key and
  forwards through a Squid domain allowlist.
- Brig uses route policies: a route names an upstream, a secret, and
  the methods, paths, and repositories allowed. A request outside the
  route gets a 403 before the broker reads the key. The sandbox gets a
  session token and a `BASE_URL` pointing at the broker, over TLS with
  a host-created CA.
- The Kubernetes Agent Sandbox example keeps the Anthropic key outside
  the pod behind a model proxy, with a restricted caller token and a
  network policy that only allows the proxy pods.

Shared properties: default-deny egress, per-host or per-route
allowlists, TLS termination where the proxy must see request contents,
short-lived per-run or per-session tokens, and audit logging at the
proxy. Shared cost: the proxy must understand each provider's auth
shape, and OAuth flows (especially Codex's ChatGPT OAuth) are harder
than a static API key.

## Mapping to llxprt-code-rs

The user's inversion is stronger than pattern 1 and different from
pattern 3:

- **Brain and hands** (pattern 1 pushed further): the brain holds
  credentials and owns the session store; the hands execute every tool
  inside a container and never see a secret. No proxy is needed for
  the LLM, because the LLM client never enters the container. The cost
  is the executor boundary work in `llxprt-code-rs` described in
  [container-inversion.md](container-inversion.md).
- **Whole worker plus credential proxy** (pattern 3): the whole
  `llxprt-code-rs` runs in a container, but profile credentials resolve
  to a sentinel and the model base URL points at a host proxy that
  injects the real key. This needs less `llxprt-code-rs` change (a
  base-URL and sentinel mechanism, plus a proxy), but it makes the
  session store, OAuth, and prompt caching cross a network boundary,
  and it reintroduces the proxy's TLS and route-policy work for every
  provider.

Recommendation to record, pending the user's decision: brain and
hands as the target, because it keeps the session store and the
envelope contract on the host and gives the hands a clean boundary.
Treat the credential proxy as a fallback for providers or setups
where the split is not yet implemented, not as the architecture.

One more pattern worth borrowing regardless: Gemini CLI's IDE bridge
keeps the companion's port and authentication token on the host and
relays only the calls the CLI needs into the container. The UI should
apply the same rule to its own control channel: anything
authentication-bearing stays on the host.

## Open questions this research sharpens

- If the hands container needs network (for `cargo`, `git`, package
  registries), do those calls get their own credential proxy, or does
  the hands container get a default-deny allowlist without secrets?
  (Recommendation: allowlist without secrets; git credentials are a
  separate problem from LLM credentials.)
- Does the brain-and-hands socket need mutual authentication, or is
  filesystem ownership of the bind-mounted socket directory enough?
- For the proxy fallback, which providers are in scope first: static
  API keys only, or OAuth as well? (Recommendation: static keys only;
  OAuth through a proxy is a separate design.)
