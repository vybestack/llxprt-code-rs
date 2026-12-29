# Vendored local patches on serdes-ai 0.2.6
## Issue #455: Chat Completions record-feed streaming

`Model::request_stream_records` is a new feed-based streaming entry; the default
refuses it, and `OpenAIChatModel` implements it through `post_records(..., true)`
with the OpenAI SSE parser. The parser now records `finish_reason` and `usage`
(including `prompt_tokens_details.cached_tokens`), closes thinking parts on
finish, defers part closes when a chunk carries both a delta and a finish
reason, surfaces `delta.refusal` as `ModelError::ContentFiltered`, and emits a
terminal `StreamComplete` only after every open part has closed. Each SSE data
field can carry text, thinking and several tool calls, with or without a space
after the colon. The parser queues all fragments before reading another line,
binds each tool index to its ID and name, and leaves raw argument assembly to
the consumer. Contradictory identities fail the stream. A separate usage chunk
can follow the finish reason. The bounded reader marks the first response bytes
for telemetry. A stream that
ends without a terminal event yields no complete response. `StreamLike` is
re-exported from the crate root so the host can consume the stream without a
new dependency. Responses, Anthropic Messages and Codex are not changed here
and stay round-only in the host.

## Codex over WebSocket with HTTP fallback

`codex()` selects the Codex wire contract on either transport; `codex_http()` remains as
another name for it. Attempts made with `codex_attempt` share one socket and its
continuation while the handshake headers are unchanged. A header or scope change drops
both, because a socket stays authenticated as whoever opened it.

A turn chains on the previous response only when the record after the sent prefix is that
reply. The response id decides when the reply carries one. Otherwise the reply must hold
the same tool call ids in the same order. A reply with neither sends the full history.

Each call is sent once. The general reconnect loop is gone: a lost socket returns
`StreamInterrupted` with the count of delivered events, and the host decides on a retry.
The client resends only after `previous_response_not_found` or
`websocket_connection_limit_reached` before any output, at most once for each. Provider
errors use the SSE classification.

Before each send the client reads what arrived while the socket was idle. A close, an
error or any event other than a control message replaces the socket, and the turn sends
the full history. The host does not poll the socket while tools run, and in live runs
Codex had dropped it after a 120-second command.

A refused handshake is `StreamError::HandshakeRefused` with the status, `Retry-After` and
a bounded body prefix, and reaches the host as `ModelError::Transport`. For Codex,
statuses 401 to 403 surface. Status 429 moves that call to HTTP, because tungstenite drops
refusal body bytes that arrive after the head and the body is what separates quota from
throttling. Any other handshake failure keeps the model and its attempts on HTTP.
This replaces the reconnect policy described in Patch 8 and Patch 14.

Loopback tests are in `tests/client_ws.rs` and its `ws_chain`, `ws_codex`, `ws_errors`,
`ws_fallback` and `ws_resend` modules; the host covers the agent loop in
`src/model_api/responses_backend/websocket_tests.rs`.

## Public Responses reasoning effort levels

`serdes_ai::models::openai::ReasoningEffort` now names every value OpenAI documents for
`reasoning.effort`: `none`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`. Each
variant serializes to its lowercase spelling, and the type stays `Copy`. Previously only
`low`, `medium` and `high` existed, so public Responses profiles could not request the
other levels. Which levels a model accepts is decided by the provider; this patch does not
validate effort against a model. The variant names match upstream 0.3.0, which already has
`Minimal`, `XHigh` and `Max`; a named `None` is proposed upstream in acoliver/serdesAI#5.
The Codex path is unaffected because the Responses client already carries effort as a
string. A wire test covers the four added variants. The aggregate patch and both strict
digest pins are regenerated; no upstream identities or dependencies change.

## Model HTTP pool idle timeout

Use a shared 1-second idle timeout for default model HTTP clients. The turn
runtime cannot observe server closes between requests. Expiring idle sockets
before common server keep-alive limits prevents stale reuse while allowing
back-to-back requests to share a connection. Redirect, proxy and request timeout
settings are unchanged. No request is retried by this change.

## Codex HTTP refuses redirects

The default `OpenResponsesModel` HTTP client now uses `redirect::Policy::none()`, like the
Chat, Anthropic and OpenAI Responses clients. A 307 or 308 reaches the caller as a typed
status error, so the bearer token and request body are never replayed to a redirect target.
Streamed request bodies cannot be cloned for a redirect, so this precedes the streamed send.
The shared pool idle timeout and every other client setting are unchanged. A direct loopback
test (`tests/codex_redirect.rs`) checks that 307 and 308 are reported and not followed.

## Streamed request bodies

Chat, Anthropic Messages, OpenAI Responses, generic Responses HTTP and Codex HTTP write
each request body once, as compact JSON, into an HTTP/1.1 `Transfer-Encoding: chunked`
upload with no `Content-Length` and no counting pass. `serdes_ai_models::upload` runs the
provider's body plan on a bounded blocking worker. A writer cuts the bytes into chunks of
at most 32 KiB and hands them to a queue of two, which reqwest drains as an unknown-length
body. A full queue blocks the writer, so application staging is at most 128 KiB per
attempt. The plan validates its input and reports `ready` before the send; a rejected
request, such as an unsupported Responses part, is returned as that typed error without
opening a connection.

The writer hashes the bytes as it writes them. `telemetry::Observation::request` carries
the SHA-256 and length of the JSON bytes, not the chunk framing, and is published only
after the producer has written the whole body. A cancelled or failed producer publishes
nothing. The previous retained copy of the buffered body and the admission callback that
read it (`Collector::with_wire_gate`, `wire_projection`, `Observation::wire`) are removed;
the host checks the context limit before any body exists.

`serdes_ai_models::history::SharedHistory` moves the host's request vector into an owning
handle for the send, with no copy. Providers hand the worker a `HistoryLease`; the host
takes the vector back with `into_vec`, which waits until every lease is released, so the
history is not reused while a body is still being written. `Model::request_shared` and
`Model::request_stream_shared` take that handle; the borrowed `request` and
`request_stream` copy their input into one for callers that cannot give it up. The public
Responses stream no longer deep-copies history and builds no owned input list: it leases
the shared history and converts items while writing.

Each retry or reissue builds a new body from the history. Dropping a request or stream
cancels its upload without blocking: the queue closes, the writer wakes and the worker
exits. An early HTTP status cancels the producer and keeps the status. A producer failure
is returned as its own typed error and is never reported as a connection failure. The
retained Responses tests read `Content-Length` or chunked requests; wire identity is
checked against the buffered serializers.

## Codex WebSocket streamed request

Each attempt opens the pinned feed once. The HTTP upload worker writes the flat
`response.create` JSON into 32 KiB chunks and hashes the exact message bytes. The
socket sends the first chunk as text and the rest as continuations. Only a successful
producer sends an empty final continuation. A record failure drops the socket without
FIN and returns the producer error. Cancelling the request also drops the socket.

A chained send skips the delivered prefix and assistant echo while retaining system
instructions from the whole feed. The serializer writes instructions after input, so
it can gather them during the same pass. Tool results can be large even on a delta.
Both paths use the same bounded queue. Stale continuations and reconnects reopen the
feed for full replay. Tests compare reassembled bytes with the buffered serializer,
inspect masked frames on loopback, and measure peak live heap with a draining peer.

## Incremental OpenAI Chat messages

Serialize one wire message at a time into the final JSON buffer. The request
carrier uses the same field order, optional fields, and flattened extensions
as the buffered request.

## Incremental Anthropic messages

Write user runs and assistant blocks without collecting converted history.
Keep the same blank-line joining, system cache placement, and block order.

## Incremental OpenAI Responses inputs

Validate typed history before transport, then serialize inputs in order.
Borrow text, raw arguments, and original reasoning items from the history.

## Incremental folded Codex HTTP input

Serialize full replay into the HTTP body before spawning the SSE reader.
Keep the same request fields, continuation behavior, and SSE terminal handling.

## Issue 404: Responses SSE protocol evolution

Unknown informational event types are discarded as control frames and logged through
`tracing::warn!` with the validated type name only, never their payload. The reserved
semantic prefixes are `response.output_`, `response.function_call_`,
`response.content_part`, `response.reasoning_`, `response.created`,
`response.in_progress`, `response.queued`, `response.completed`, `response.failed`,
`response.incomplete`, `response.cancelled`, and `error`. Unknown types under any
reserved prefix remain fatal. All currently modeled `StreamEvent` types lie in
these families; malformed known types never fall through to informational handling.
The explicitly modeled `keepalive` and `response.metadata` controls retain their
fail-closed shape checks.

Every frame still passes the existing byte limit, UTF-8, unique-key JSON object,
string type and SSE-name agreement checks. Type identifiers must be 1–128 ASCII
letters, digits, underscores, dots or hyphens; unsafe names are rejected without
echoing them. Unknown informational events also require an unsigned
`sequence_number` when present; their remaining fields are opaque and discarded,
not interpreted as output, tools, error or terminal authority. They do not count
as response progress or replace a terminal event, and cannot bypass DONE ordering.
This is the current wire-protocol rule, not an old-format reader or a fallback.

The decoder now reports protocol/shape failures as the non-retryable
`ModelError::ProtocolUnsupported`, retaining a validated `event_type` in its
boundary-generated detail when available. The folded request preserves its
progress count on this typed error. The adapter and agent carry the type (without
message matching) to stdout `error.code = "model-protocol-unsupported"`, exit 5.
No partial reply or tool runs, and no retry is issued. Provider-declared errors,
tool-lifecycle contradictions and transport interruptions keep their existing behavior.
Direct decoder tests, a diagnostic capture test and production agent loopback tests
cover informational extensions, semantic drift, malformed known events, redaction,
partial-tool discard and no replay. The retained aggregate patch and both strict
digest pins are regenerated; no upstream identities or dependencies change.

## Codex `response.metadata` annotation

The Codex backend began streaming a `response.metadata` event (keys `type`, `sequence_number`,
`response_id`, `metadata`) whose payload is a moderation annotation. The closed `StreamEvent`
enum rejected it, so every Codex turn failed within the first stream events. The SSE decoder now
classifies it as an informational control frame next to `keepalive`: the payload is discarded
unread, it never reaches diagnostics, and it cannot mutate the folded response, tool lifecycle or
terminal state. The event is accepted only when `metadata` is an object, `sequence_number` is an
unsigned integer and `response_id` is a string when present, no other top-level key is present, and
any SSE event name agrees with the payload type; anything else is rejected as ambiguous. Other
unknown event types now follow the issue #404 rule below; terminal and contradiction checks are
unchanged. Decoder tests and a loopback stream test with a synthetic redacted fixture cover it. The
aggregate patch and both strict digest pins are regenerated.

## Issue 78: checkpoint-epoch cache mapping

OpenAI Chat, OpenAI Responses and Codex Responses derive routing keys from the
session key plus the durable checkpoint epoch (epoch zero retains the session
key). Disabled caching stays disabled; the internal epoch setting is never
forwarded as a provider field. Anthropic places one ephemeral cache breakpoint
on the complete checkpoint system/summary prefix when caching is enabled.
Focused conversion tests cover stable keys, cut-over keys and disabled caching.
The retained patch and its strict pinned digest below include these changes;
upstream archive identities remain unchanged.

## Issue 375: Codex overload classification

The Responses SSE provider code `server_is_overloaded` now maps to the existing
`server_error` category. The original sanitized provider code remains in the
trusted diagnostic, and the typed API code is `sse_provider_server_error`.
Like every existing SSE provider-error category, it remains a non-retryable
`ModelError::Api` and does not replay the request. No retry/backoff policy changes
are introduced. A direct decoder regression covers flat and nested error codes
and the type-only form while checking the unchanged non-retryable verdict.
The aggregate patch and both strict digest pins are regenerated from the retained
upstream inputs; upstream revisions and licenses are unchanged.

## Issue 316: all-feature model test fixtures

The OAuth SSE fixture counter validates each JSON data frame with `inspect`
before counting; it still excludes keepalives and `[DONE]` and panics on malformed
JSON. Focused regressions cover both valid counting and malformed JSON rejection.
The ChatGPT and Claude Code endpoint-redaction fixtures initialize their configured
URLs with struct update syntax instead of reassigning default fields. Their existing
redaction assertions remain unchanged. The all-feature MSRV lane also requires captured format arguments in the
retained Google, Ollama, Azure, HuggingFace, Claude Code and Antigravity model
code and Google stream fixtures. Those mechanical spelling changes preserve the
formatted bytes. No production behavior, dependency, compatibility, or
upstream-identity changes are intended.
CI retains the OpenAI-only gates and additionally runs direct all-target/all-feature
model Clippy with `-D warnings` and the all-feature model tests on MSRV and stable.

## Issue 336: preterminal SSE transport interruptions

The Responses client reports body-transfer loss and clean EOF before a terminal
event as `ModelError::StreamInterrupted { events }`. The folded request retains the
progress count but releases no partial completion; the public stream still emits
its already-delivered progress once and never replays itself. Body failures after
a terminal event, malformed frames and lifecycle contradictions remain non-retryable
invalid responses. Provider error events keep their existing fail-fast verdicts.
The host owns the three-reissue backoff and durable transcript evidence; no request
identity, profile/model selection, HTTP headers or continuation policy changes.

## Issue 326: preserve raw streamed tool arguments

`ToolCallPartDelta::apply` now distinguishes the typed initial empty-object
placeholder from raw argument bytes. A raw string spelling `{}` must be appended
verbatim, not replaced by the next delta. The previous placeholder heuristic
could lose a valid object followed by whitespace and could erase a malformed
concatenated-object prefix before strict host validation. The Codex HTTP compiled
regressions cover these cases, interleaved calls/reasoning, fragmented UTF-8 and
JSON, malformed external inputs, typed initialization and request boundaries.
No JSON repair, request retry or provider shim is added. (Patch 17 later adds the
bounded done-arguments adoption the live backend requires; it is not part of this
delta.) This controlled current-source defect does not establish the cause of the
historical empty `read_file` argument failure.

## Issue 79: stateless prompt-cache routing

The retained Responses client adds an optional `prompt_cache_key` request field and
construction-time setter. The host supplies the session label when caching is enabled,
including Codex HTTP. It also preserves optional `input_tokens_details.cached_tokens`
through both SSE completion assembly and JSON response conversion, which previously
discarded this counter. Anthropic usage counters now remain optional even when the
usage object or individual input/output fields are absent; no zero denominator is
fabricated. The stream parser's input carrier follows the type change without
changing its transport. No transport behavior changes. The upstream revision and licenses
remain unchanged; the aggregate `SERDES-AI-0.2.6.patch` contains this delta and fixture
updates. Cache usage interpretation and reporting live in the host provider layer.

## Streaming request body, stage 5b: history read from a record source

The models crate adds `RecordSource` (one forward pass over requests, lending one at a
time) and `RecordFeed` (opens a fresh pass over the same pinned history), a
`Model::request_records` method that refuses by default, and `ModelError::History` for a
record that cannot be read while the body is written. The OpenAI Chat model writes its
chunked body from a feed one request at a time through the stage 3 one-pass serializer,
so the neutral history is not held during the send. The Codex HTTP client in the
Responses crate does the same: `emit_request` converts one request into input items and
the existing slice conversion now calls it, so both paths produce the same items. A
verifying pass before any connection collects the instructions and runs the input checks
that `WireInputs::new` makes for a slice. A record that fails to read ends the body
without its terminating chunk and releases nothing derived from it or later records;
each attempt opens a new pass, so a reissue regenerates the body from the same pinned
view.

## Journal projection, stage 2

Anthropic Messages and OpenAI Responses now accept `RecordFeed` too. A resident caller
lends the same history via `HistoryLease`. Responses validates the input and selects the
last instruction before connecting. Anthropic counts system prompts and checks cache
placement before connecting, then uses independent cursors for lookahead and output.
Even a run of adjacent user prompts or system instructions streams into the JSON writer.
Both routes check cancellation between records and return `ModelError::History` on
source failure without trying the resident path. The transport and inbound limits are
unchanged. A change to the host's
continuation scope drops the old socket, response ID and sent count before connecting.

The upstream revision and licenses are unchanged; the aggregate
`SERDES-AI-0.2.6.patch` contains this delta.

`llxprt-code-rs` depends on serdes-ai `=0.2.6` through the path dependency
`vendor/serdes-ai` (`default-features = false, features = ["openai", "anthropic", "chatgpt-oauth"]`).
The retained crates are based on the 0.2.6 release. The Responses client is based on the tested `serdes-ai-responses` subtree at Git commit `bd6aefc96f699276afb6384257b101039a663b5f`. The local transport patches below adapt those sources into one offline build.
`publish = false` in `Cargo.toml`: `cargo package` would normalize the path
dependency back to the unpatched crates.io `=0.2.6`, silently dropping these
behavior fixes, so the crate is never published and the local vendor tree is the
authoritative build input.

The vendored crate is split across `vendor/serdes-ai*`; all of them are
required by the path dependency's normal (non-optional) `serdes-ai` dependencies:

- serdes-ai-core    - `serdes_ai::core` (messages, requests, FinishReason)
- serdes-ai-agent   - agent, builder
- serdes-ai-models  - Model trait, `openai::OpenAIChatModel` (patched)
- serdes-ai-responses - Open Responses client and Codex WebSocket transport (patched Git snapshot)
- serdes-ai-output  - output validation
- serdes-ai-providers, serdes-ai-retries, serdes-ai-streaming,
  serdes-ai-tools, serdes-ai-toolsets, serdes-ai-macros

No other serdes-ai workspace crates (embeddings/evals/graph/mcp) are vendored. Features and
dependencies for those absent crates are removed from the retained manifests.

The root path dependency enables the retained `openai`, `anthropic`, and `chatgpt-oauth` model features. Every
retained feature combination must compile from the shipped offline inputs. Unavailable Bedrock, OpenTelemetry, JSON-schema validation, and third-party common-tool dependencies are removed rather than advertised as non-building options. The retained WebSocket feature uses `tokio-tungstenite` with an explicit Rustls client configuration and the shipped WebPKI root set. The release gate discovers every feature
in each retained manifest, checks each one independently, and checks each crate with all of its
retained features enabled.

The vendored crate archives shipped by the 0.2.6 source distribution carry no
`LICENSE` file; the exact MIT notice from the upstream repository is reproduced in
`THIRD_PARTY_LICENSES/SERDES-AI-MIT.txt` (see
`THIRD_PARTY_LICENSES/README.md`).

## Upstream identity and reproduction

Each vendored crate archive is SerdesAI 0.2.6 from crates.io. Every shipped
`.cargo_vcs_info.json` identifies upstream Git revision
`20fc3077e77a38ccc6d0ab5763098e44138630b5`. The archive SHA-256 values are:

| Crate | crates.io archive SHA-256 |
| --- | --- |
| `serdes-ai` | `62dcf7d035a43aab94b8fed2925faa6f845d49de27066b2c9b07e339b3048a85` |
| `serdes-ai-agent` | `95fd65311bcd469934e9cf5b4d10b6296fd9bde944aa2e232b0fedd37cca4aee` |
| `serdes-ai-core` | `8c75900724c512454172492ffdd9ae24f8ccc5569e812c258a79d4151cd8934c` |
| `serdes-ai-macros` | `8bd2f1e7f4f1f9a0a9f8b31ea0bb24b13271dd46817c8b656821701d1e1d4a40` |
| `serdes-ai-models` | `cbca6da3265b8d1fce6255c4aee81b02ac9d2dba6e93829e09eaf1bc29d2886e` |
| `serdes-ai-output` | `7c73a180c99d702c59282057d6f993332c8150834017110051f56e272133c54f` |
| `serdes-ai-providers` | `8d857c9fc39b9c370eb7321fecb253c07a7892a3646c7455968a123da6df5a1d` |
| `serdes-ai-retries` | `ebf2449d534d7ce2df7d743e61de516df945384aa50024965246ef5dfc638b93` |
| `serdes-ai-streaming` | `159b5dfda85e1a886793e0962c6d40581044bb3ca008665b53f75ecb62eb3f74` |
| `serdes-ai-tools` | `ae4c635d97827560acaa8d3af32a78fc50fece538d1e4638c889c7588f490777` |
| `serdes-ai-toolsets` | `85e7ab76a1546ce6aa858c7a0fd438dd4235b3927fcf5a907bec26bacb6f2588` |

`SERDES-AI-0.2.6.patch` is the complete diff from those extracted archives and the retained Responses Git snapshot to `vendor/`, including path-dependency rewrites, the bounded client-only Responses selection, and source compatibility changes. Its SHA-256 is `f8fb2bb136f087c549d5a2465f743b459cf12afacfe8412ad529bdd1fceef657`.
`bash scripts/regenerate-serdes-patch.sh` recreates the patch from all 11 crates.io archives and the pinned Git snapshot in a temporary Git repository. It uses a committed archive baseline plus `git add -N` before the binary diff so
new files, modifications, and deletions are all represented.
The 11 exact crates.io archives and the Git archive of the Responses subtree are retained under `vendor-upstream/`. The snapshot identity and SHA-256 are recorded in `provenance/serdes-ai-responses-git.json`. To reproduce the vendored tree:

1. Verify the retained archives and snapshot with `scripts/verify-upstream-evidence.py` and `scripts/verify-serdes-responses-evidence.py`.
2. Extract each crates.io archive as `vendor/<crate-name>` and the Responses snapshot under `vendor/serdes-ai-responses` in a fresh directory.
3. From that directory, run
   `patch --batch --forward --remove-empty-files -p1 < SERDES-AI-0.2.6.patch`, then
   `find vendor -depth -type d -empty -delete`. Removing patched-away empty files and directories
   is required for the reconstructed tree to match on both BSD/macOS and GNU patch.
4. Compare the result with `vendor/`, then run the direct model suite:
   `CARGO_TARGET_DIR=/tmp/serdes-ai-models-target cargo test --offline --locked --manifest-path vendor/serdes-ai-models/Cargo.toml --features openai`.

`bash scripts/verify-vendor-provenance.sh` performs those steps offline and fails unless the
reproduced tree exactly matches `vendor/`. Its regression suite also rejects a modified archive
or vendored file. `provenance/serdes-ai-0.2.6.json` records independently checkable crates.io
URLs and checksums plus the upstream Git commit, tree, and license blob. Run
`python3 scripts/verify-upstream-evidence.py` to bind the retained inputs to that record. The trust
roots, online checking procedure, and unsigned upstream-commit status are documented in
`docs/release-provenance.md`.

## Patch 1 - fail-closed provider finish reasons

`FinishReason` gained a new variant `Other(String)`. Every retained provider parser maps only its
explicitly recognized terminal values to successful reasons. An unrecognized provider
`finish_reason`, `stop_reason`, or `done_reason` is preserved as `Other` instead of being silently
coerced to a successful `Stop` or `EndTurn`:

```rust
pub enum FinishReason {
    Stop, Length, ContentFilter, ToolCall, Error, EndTurn, StopSequence,
    Other(String),   // llxprt-code-rs local patch
}
```

The llxprt-code-rs host (`src/adapter.rs`) treats every `Other` reason as an error rather than a
clean stop and applies the public diagnostic scrubbing boundary before display.

## Patch 2 - raw malformed tool-call arguments

OpenAI Chat, OpenAI Responses, Mistral, and OpenRouter pass provider argument strings through
`ToolCallArgs::from`. Well-formed JSON becomes a semantic `ToolCallArgs::Json` value and may be
normalized when serialized. Malformed JSON remains the exact raw `String` long enough for the host
to reject it instead of receiving a silently substituted `{}`. OpenAI Chat also requires the
response message role to be `assistant` and every tool-call type to be `function` before it maps any
call into the executable host representation:

```rust
let args = ToolCallArgs::from(tc.function.arguments.clone());
```

## Patch 3 - endpoint routing (`vendor/serdes-ai-models/src/openai/chat.rs`, `endpoint_url` + `chat_url`)

The chat-completions route is derived from the base URL with no arbitrary-path
behavior:

```rust
pub fn endpoint_url(base: &str) -> String {
    // trim trailing '/', append `/v1/chat/completions` (or keep an existing
    // `/chat/completions`). A base ending in `/v1` gets `/v1/chat/completions`.
}
```

A bare origin (with or without a trailing slash) and `/v1` (with or without a
trailing slash) all map to `/v1/chat/completions`; a base that already ends in
exactly `/chat/completions` is preserved verbatim. The host rejects any arbitrary
path prefix in `ModelConfig::from_profile` before a request is made, so the
vendored helper never receives one. The route never carries userinfo/query/fragment.

## Patch 4 - bounded HTTP response body
(`vendor/serdes-ai-models/src/response.rs`, `read_bounded`)

Provider response helpers consume Reqwest chunks through the shared `read_bounded` reader before
parsing or decoding. Successful JSON is limited by `MAX_SUCCESS_BODY_BYTES = 64 * 1024 * 1024`.
Error bodies are validated as UTF-8 within `MAX_ERROR_BODY_BYTES = 64 * 1024`, then discarded in
favor of the fixed, value-free diagnostic `provider returned an error response`. A body that
crosses either limit returns typed `ResponseTooLarge` without retaining the excess chunk. The
OpenAI chat path calls `response::json` for success and `response::error_text` plus
`response::status_error` for failure. The llxprt-code-rs host re-scrubs credentials and re-bounds
all model diagnostics to its own 8192-byte budget before CLI output or session persistence.

## Patch 5 - redirects and ambient proxies disabled

Every retained Reqwest client disables redirects and ignores inherited proxy configuration.
OpenAI model types no longer expose a client replacement method, and the generic extended
builder rejects a caller-supplied client for OpenAI and OpenAI-compatible Groq models. These
constraints prevent configured endpoints, redirect targets, and ambient `HTTP_PROXY`,
`HTTPS_PROXY`, or `ALL_PROXY` values from receiving credentials or request content. Loopback
regressions cover redirect statuses 301, 302, 303, 307, and 308 and all uppercase and lowercase
proxy variables over IPv4, IPv6, and `localhost`.

## Patch 6 - credential-safe public formatting

Public model, provider, endpoint, agent-builder, and tool configuration types that retain API keys,
OAuth tokens, authorization headers, configured endpoints, or HTTP clients implement explicit
`Debug` formatting. Credentials render as `[redacted]`; endpoints, clients, provider metadata, and
arbitrary header maps render as `[hidden]`. Wrapper formatters delegate only to these scrubbed
implementations. `ModelApiError` retains status and retry metadata while hiding provider-controlled
body, header, message, and error-code text in `Debug`; its `Display` reports only the status.
Generic `ModelError::Http` formatting is similarly fixed and value-free. Upstream-derived tests that
previously expected provider response text were corrected to assert these public redaction contracts.
Retained-feature marker tests require credential and endpoint sentinels to be absent from all of
these representations.

## Patch 7 - total retry-delay calculations

Public retry-delay calculations in both retry APIs handle attempt zero, checked-integer overflow,
and invalid or non-finite floating-point configuration without panicking. Linear and exponential
overflow saturates at the configured maximum delay. Invalid multipliers or jitter produce a
deterministic zero delay rather than reaching panicking `Duration` conversion APIs.

## Patch 8 - Open Responses WebSocket client

The client-side `serdes-ai-responses` source is retained from the live-tested Git snapshot. Server, engine, store, and standalone serving surfaces are removed. The client sends flat `response.create` WebSocket frames, maintains socket-local `previous_response_id`, retries stale continuations with full input, and reconnects only before a partial response can be exposed. Codex WSS uses a Rustls connector with the shipped WebPKI roots. Compatibility changes add an explicit terminal stream event to Serdes 0.2.6 and map provider failures into its existing redacted error types. Scripted local WebSocket tests cover flat frames, continuation recovery, and reconnect behavior without credentials or provider access.

## Patch 9 - dsflash chat-template wire channel
(`vendor/serdes-ai-models/src/openai/types.rs`, `chat_template_kwargs` + `ChatTemplateKwargs`;
`vendor/serdes-ai-models/src/openai/chat.rs`, `OpenAIChatModelRequestSettings`)

`ChatCompletionRequest` gains an optional `chat_template_kwargs` object. It serializes only when
construction supplied it, so every non-dsflash Chat target omits the key entirely. The object is the
bounded pair `enable_thinking: bool` and `reasoning_effort` restricted to
`minimal | low | medium | high | xhigh | max`; an omitted effort omits the wire key. The model
carries the pair through a separate `OpenAIChatModelRequestSettings` value set with
`with_request_settings`, so ambient `ModelSettings` are never reinterpreted and no other request
field changes. The host constructs the value only for structurally detected dsflash profiles
(`modelParams.chat_template_kwargs` present), applies it after endpoint, credential-policy, and
class-4 ordering checks, and rejects the dsflash variant for Vercel Chat targets before
credential resolution. Direct model tests pin the exact serialized shape, the omitted-effort
shape, and the key's absence for a default-constructed model.

## Patch 10 - codex HTTP streaming wire mode
(`vendor/serdes-ai-responses/src/client/mod.rs`, `Inner.codex_http` + `codex_http()` builder +
`build_request` store/cap/chaining override + `run_codex_http_turn`)

The ChatGPT codex responses backend accepts neither `store: true` nor a non-streaming request and
rejects `max_output_tokens` outright, so the default HTTP turn shape cannot reach it. `codex_http()`
selects a turn mode that sends `store: false`, `stream: true`, omits `max_output_tokens` even when
the model settings carry one (the output bound stays host-side), and never uses the
string-input shorthand or `previous_response_id` chaining; because nothing is stored, every turn
replays the full input list. The turn drains the SSE event stream and folds it through the
existing assembler, propagating stream errors instead of folding them into an empty response, and
a stream that closes cleanly after the terminal response event terminates normally because the
codex backend sends no `[DONE]` marker. The SSE parser classifies the Codex `keepalive` type as
transport liveness before the closed `StreamEvent` semantic enum, so keepalives with or without a
payload are ignored before, between, or after Responses events and cannot mutate the folded model
response or terminal state. Unknown non-keepalive response types remain rejected by the closed
semantic enum. A completed response whose folded output contains tool calls reports `ToolCall` as
the finish reason because the responses wire has no tool-call finish reason of its own (mirroring
the sibling openai client). The vendored `ModelError` keeps external
text out of its public formatting; the host (`src/model_api/responses_backend.rs`) renders the
`InvalidResponse` and `Network` details on its own trusted diagnostic path so wire failures still
name the actual cause. The host (`src/model_api/registry.rs`) enables the mode for the codex
provider and stops forwarding `max_tokens` for it. The wire contract is pinned offline by
`codex_http_wire_contract_streams_without_store_or_cap_and_replays_input` (asserting per-turn body
shape and full replay) and `codex_http_rejects_non_sse_success_body` (a JSON 200 without SSE is an
error, not an empty turn).

## Patch 11 - reqwest timeout diagnostics carry no fabricated duration
(`vendor/serdes-ai-models/src/error.rs`, `ModelError::Timeout` + `From<reqwest::Error>`)

`From<reqwest::Error>` previously mapped every reqwest timeout to
`ModelError::Timeout(Duration::from_secs(30))` under a "Default timeout" comment. That default was
never the configured one: a host request timeout such as the 900-second `stream-first-response-timeout-ms`
value still fired, but the diagnostic read "Model request timed out after 30s", misdirecting
operators. reqwest exposes `is_timeout()` only and carries no elapsed duration, so the variant
drops the payload and the fixed `Display` reports `Model request timed out` with no number; the
configured request timeout stays the single source of truth in the host configuration.
`is_retryable` and `retry_after` keep their existing timeout behavior, and the retry-policy
`RetryOn` matching only drops the now-absent payload. The mapping is pinned by the vendored
`reqwest_timeouts_do_not_report_a_fabricated_duration` regression (a silent loopback server and
two distinct configured timeouts must both yield the same value-free sentence) and the host
`tests/provider.rs` `timed_out_transport_reports_no_duration` regression (the real adapter with a
150 ms request timeout against a silent loopback provider).

## Patch 12 - structured transport classification and bounded body prefix
(`vendor/serdes-ai-models/src/error.rs`, `TransportDetail` + `TransportClass` + `TransportOrigin` + `UrlClass` + `classify_status`;
`vendor/serdes-ai-models/src/response.rs`, `transport_detail` + `bounded_body_prefix` + `parse_retry_after` (OpenAI feature only);
`vendor/serdes-ai-models/src/openai/chat.rs`, `handle_error_response`)

`ModelError` gains a `Transport(TransportDetail)` variant carrying structured, value-free facts: the failure
origin (`connect`, `timeout`, `request`, `body`, `decode`, `redirect`, `status <n>`, `unknown`), the URL
scheme class only (`https`, `http`, `other`), the HTTP status when one exists, a bounded response-body
prefix (`MAX_TRANSPORT_BODY_PREFIX_BYTES = 512`) together with its total byte length, and the provider's
`Retry-After` hint. `classify_status(status, body)` maps those facts onto `TransportClass`
(`rate-limit`, `quota-exhausted`, `transient-server`, `connectivity`, `permanent`), and quota or billing
wording in the bounded body wins over the status, so a weekly usage limit riding on a 429 or a 403 is a
non-retryable exhaustion rather than a throttle. `From<reqwest::Error>` maps any remaining transport
failure onto the structured detail instead of a bare string, and the public `Display` stays value-free
(`Model transport failed (<site>, class <token>, retryable|not retryable)`), never rendering the body
prefix. `ModelError::transport_class()` exposes the classification for retry policy while `is_retryable`
keeps its historical coarser outcome. The OpenAI chat path reads a failed response through
`response::transport_detail` instead of `error_text`, so the bounded body is carried as a typed prefix
the host scrubs and renders on its own bounded path. Those response-side helpers are compiled only
when the `openai` feature is enabled, because the OpenAI chat path is their single retained caller;
every other retained feature combination leaves them out rather than carrying dead code. The
rate-limited `Display` also no longer invents a retry strategy the provider never supplied: a
`Retry-After` delay renders verbatim, while a `None` delay reads `Model request rate limited
(no retry delay supplied)` instead of the old `retry after None` phrasing (issue #159).

## Patch 13 - verbatim forwarding of untyped modelParams keys
(`vendor/serdes-ai-models/src/anthropic/model.rs`, `AnthropicModel.extra` + `with_extra`;
`vendor/serdes-ai-models/src/anthropic/types.rs`, `MessagesRequest.extra`;
`vendor/serdes-ai-models/src/openai/chat.rs`, `OpenAIChatModelRequestSettings.extra`;
`vendor/serdes-ai-models/src/openai/types.rs`, `ChatCompletionRequest.extra`)

`MessagesRequest` and `ChatCompletionRequest` each gain a flattened `extra` map of
`BTreeMap<String, serde_json::Value>` that serializes only when non-empty, so a default-constructed
request body is byte-for-byte unchanged. The model builders carry the map as a single value set by the host:
`AnthropicModel::with_extra` and `OpenAIChatModelRequestSettings.extra` (already carried through
`with_request_settings`). The host fills those maps from the neutral parser's `forwarded` set, so every
unrecognized `modelParams` key reaches the provider wire verbatim at its original top-level JSON value. The map
is never reinterpreted into `ModelSettings`; the typed `chat_template_kwargs` channel from Patch 9 stays a
separate field, and a forwarded key colliding with a typed wire key cannot reach the wire because the parser routes
recognized names into typed fields, not the map. Direct model tests pin the flattened serialized shape (including
nested objects), the absence of an `extra` shell key when the map is empty, and the absence of the map for a
default-constructed model.

## Patch 14 - vendored lockfiles advance rustls to 0.23.45 for RUSTSEC-2026-0285
(`vendor/serdes-ai/Cargo.lock`, `vendor/serdes-ai-agent/Cargo.lock`, `vendor/serdes-ai-models/Cargo.lock`,
`vendor/serdes-ai-providers/Cargo.lock`, `vendor/serdes-ai-responses/Cargo.lock`,
`vendor/serdes-ai-retries/Cargo.lock`, `vendor/serdes-ai-streaming/Cargo.lock`)

The seven vendored lockfiles that pin `rustls` move from 0.23.43 to 0.23.45 in lockstep with the root
`Cargo.lock`, closing RUSTSEC-2026-0285 in every audited lockfile (the CI audit leg runs
`cargo audit` against the root, `xtask/Cargo.lock`, and each `vendor/*/Cargo.lock`). No vendored
source is touched: the patch is lockfile-only, so the vendored crates compile exactly as before against
the re-vendored `registry-vendor/rustls-0.23.45`.

## Issue 368: audited lockfiles advance quinn-proto and chacha20

The root lockfile and the six vendored lockfiles that contain these packages
(`serdes-ai`, `serdes-ai-agent`, `serdes-ai-models`, `serdes-ai-providers`,
`serdes-ai-responses`, and `serdes-ai-retries`) move `quinn-proto` from 0.11.17
to 0.11.18, fixing RUSTSEC-2026-0338 and RUSTSEC-2026-0340, and `chacha20`
from the yanked 0.10.1 to the compatible, non-yanked 0.10.2. No other package
versions or dependency edges change. The checksum-locked registry closure
ships the new releases in place of the old ones; the aggregate patch and its
verification pins are regenerated to retain exact vendor reconstruction.
No audit ignores, compatibility shims, or gate changes are introduced.

## Issue 392: rustls advances to 0.23.46 for RUSTSEC-2026-0346

The root lockfile and the seven vendored lockfiles that contain `rustls` move it from 0.23.45 to
0.23.46, which fixes RUSTSEC-2026-0346 (`Debug` implementations exposing TLS secrets). The exact
`rustls` requirement in `vendor/serdes-ai-models/Cargo.toml` and `Cargo.toml.orig` moves from
`=0.23.45` to `=0.23.46` so the vendored crate resolves against the new release. Cargo also
reorders one dependency entry in `vendor/serdes-ai-models/Cargo.lock`. The checksum-locked registry
closure ships `registry-vendor/rustls-0.23.46` in place of 0.23.45, and the aggregate patch and its
verification pins are regenerated to retain exact vendor reconstruction. No other package versions
change. No audit ignores, compatibility shims, or gate changes are introduced.

## Audited lockfile updates for the RUSTSEC-2026 advisories

Advance `quinn-proto` to 0.11.19, `quinn-udp` to 0.5.16, `rustls-webpki` to
0.103.16, `url` to 2.5.9, and `webpki-roots` to 1.0.10 in every retained lockfile
that uses them. `url` 2.5.9 also requires `form_urlencoded` 1.2.3. The aggregate
patch records only lockfile changes to `vendor/`; the corresponding registry
releases replace the obsolete versions in `registry-vendor/`.

## Audited lockfile update for the serde_json advisories

Advance `serde_json` from 1.0.151 to 1.0.157 in every retained lockfile that uses
it (RUSTSEC-2026-0649, RUSTSEC-2026-0650). No other package versions change. The
aggregate patch records only lockfile changes to `vendor/`; the registry release
replaces the obsolete version in `registry-vendor/`.

## Tests

Both the patched behavior and the rest of the transport are exercised by the host tests
`tests/provider.rs` (raw finish reason, malformed tool-call arguments, strict parity
envelope, endpoint-route matrix plus loopback request-path coverage), direct all-feature model tests
(provider-specific malformed-argument handling, missing and unknown terminal reasons, public redaction, and the
Patch 13 flattened-extra wire shapes), `src/model_api/registry/tests.rs` (the `loose`,
`known-model`, and `strict` acceptance policies plus the checked-in model registry), and
`src/adapter.rs` round-replay tests, and `tests/cli_contract.rs` / `tests/phase2.rs`
(offline, no configured endpoint request). The end-to-end release
gate is `cargo xtask release-gates` (release build of the source tree with the vendor
path deps plus the vendor/license file checks); `cargo package` is not a release gate.


## Patch 14 - issue #256 strict Responses SSE error/control boundary

The client-only path-patched `serdes-ai-responses` HTTP SSE reader now assembles
UTF-8 byte lines and complete frames (LF/CRLF/CR, multiple data lines), with a
1 MiB frame ceiling. It explicitly accepts comments, SSE id/retry fields,
unnamed `[DONE]` only after a terminal response, named empty `keepalive`, and
JSON `keepalive` (optional sequence number and opaque payload, matching retained
Codex fixtures). Keepalive top-level semantic/error fields are rejected.

Flat Responses `error` and nested error envelopes (optional 400–599 status) are
typed, validated and terminal. `response.failed` follows the same scrubbed SSE
failure path. Free-form provider message, param and unknown code are never
printed: known categories produce bounded `sse_provider_*` API errors, which
are non-retryable under the existing ModelError policy. No request replay is
introduced. Unknown names, duplicate JSON keys, mismatched event/type names,
malformed frames, premature DONE and semantic events after completion fail
truthfully. Existing WebSocket reconnect policy and non-streaming HTTP policy
are unchanged.

Created responses must be queued or in-progress, and in-progress responses must
be in-progress; neither may carry an error. These checks precede the assembler's
lifecycle-dropping arms. Unrelated metadata and opaque keepalive payloads remain
allowed; this is not a new general protocol state machine.

Streaming completion is held until the remaining body, DONE ordering and clean
EOF validate. Trailing provider/protocol errors, duplicate terminals/DONE, body
failures and invalid EOF discard that pending completion. Streaming callers
retain already emitted output followed by exactly one terminal error, even under
channel backpressure. Folded Codex requests fail rather than
return partial success and retain accumulated event count in the diagnosis.
Dropping a stream/request aborts its owning task; it does not leave an ambiguous
request running or launch a replacement. Runtime adapter diagnosis is scrubbed
and bounded using the existing host diagnostic boundary. Owning parser and
loopback transport/runtime regression fixtures pin these semantics.


## CI fixture repair #325 - full semantic witness before early rejection

Only `vendor/serdes-ai-responses/tests/client_sse.rs` changes: the fixed-body
producer retains 7-byte fragmentation up to the first SSE dispatch delimiter,
then queues that delimiter and the complete remaining body in one checked socket
write. The real client correctly aborts on a contradictory lifecycle object;
writing a later-success suffix in separate 7-byte calls races that abort and can
panic with `BrokenPipe`. A short write or socket error still fails the fixture.
No error is ignored, no runtime reader changes, and all twelve test functions,
lifecycle matrix cases, bodies, completion/error, no-replay, cancellation and
backpressure assertions are unchanged. The distinct stalled/cancelled and
intentionally truncated-body producers remain unchanged. This is source-bound
CI fixture remediation, not a new transport feature or broad-review restart.

## Patch 16 - Responses tool lifecycle integrity (#331)
(`vendor/serdes-ai-responses/src/client/lifecycle.rs`, `Lifecycle::validate`;
`vendor/serdes-ai-responses/src/client/mod.rs`, `read_ws_events` and `run_http_stream`)

Each transport attempt owns one validator before translation discards wire identity
and completion fields. Output starts bind a unique item ID to a contiguous output
index. Function argument deltas and done events must target that active function
item, not just its index. Argument-done, output-item-done and any terminal output
item must corroborate the exact accumulated delta bytes, item ID, call ID, tool name
and completed status (Patch 17 refines which evidence is mandatory). Duplicate,
out-of-order or contradictory tool completion evidence is a nonretryable
`ModelError::InvalidResponse`; no accepted request is replayed and no done field
replaces, reparses or repairs delta bytes that arrived. WebSocket
failures discard the poisoned connection and continuation state. SSE completion
remains withheld until the existing DONE/trailing-frame/EOF checks pass.

Public loopback tests exercise folded requests and streaming calls over SSE and
WebSocket, with checked full-witness writes and empty replay windows. Root adapter
regressions cover both issue witnesses, completion identity/status/argument
contradictions and lifecycle ordering. Existing interleaved tools, reasoning,
fragmented UTF-8, malformed-object admission, raw empty-object whitespace,
cancellation and SSE terminal gates remain intact. The forced-context producer
now emits a genuine empty in-progress start followed by delta and done boundaries;
its context recovery and tool-count assertions are unchanged.

## Patch 17 - Live Codex wire shapes for tool lifecycle validation (#331, #326)
(`vendor/serdes-ai-responses/src/client/lifecycle.rs`, `Lifecycle::validate` and
`Lifecycle::complete`; `vendor/serdes-ai-responses/src/client/mod.rs`,
`read_ws_events` and `run_http_stream`)

Patch 16 was written against loopback fixtures and rejected every tool turn from the
live Codex Responses backend (`terminal response missing tool item`). Raw SSE captured
from `https://chatgpt.com/backend-api/codex` (profile gpt-6.1-sol, filesystem OAuth) shows
two independent shapes, both well-formed:

- Arguments arrive as `function_call_arguments.delta` events, `done` repeats the same
  bytes, and the terminal `response.completed` carries `"output": []` even though
  `function_call` items streamed.
- No argument deltas arrive at all. `function_call_arguments.done` and
  `output_item.done` carry the complete arguments and the terminal output lists the
  calls. The assembler discards `done`, so the pre-Patch-16 client produced a call with
  `""` arguments (#326: `invalid argument JSON: EOF ... column 0`).

Validation now accepts exactly these shapes. A terminal output that omits a streamed
tool item is not a contradiction; one that lists the item must still match its id, call
id, name, arguments and completed status. When no delta arrived for a call, the
arguments in `function_call_arguments.done` are adopted and the validator returns the
equivalent argument delta so translation emits it immediately before the done event.
When deltas did arrive, `done` and `output_item.done` must equal their exact bytes and
never replace them. Mismatched item id or index, duplicate, out-of-order or missing
`done` events, and unstarted terminal tool items remain nonretryable
`ModelError::InvalidResponse`. No JSON is parsed, repaired or normalized, and no request
is replayed.

Regression fixtures `tests/tool_lifecycle/live_deltas_empty_terminal.sse` and
`live_done_only_arguments.sse` are the captured event sequences with ids, prompt text
and tool schemas redacted; SSE (folded and streaming, Codex and plain) and WebSocket
tests plus the root adapter tests consume them. The former contradiction case that
cleared the terminal output now mutates a terminal item's arguments instead, because
clearing the output is valid live wire.

## Patch 18 - request retry facts (#49)

OpenAI chat, Anthropic Messages and Responses HTTP (streaming and nonstreaming)
share bounded structured error-body extraction.
Anthropic now retains status, bounded body prefix and Retry-After so quota refusals
remain nonretryable instead of being flattened to generic throttles. A received
HTTP error status survives a diagnostic-body transport failure (notably a 401
whose body times out); oversized diagnostic bodies still fail their existing
protocol cap. Retry-After accepts delta seconds and HTTP dates via the already
shipped chrono dependency, preserving subsecond minimum waits. The host adapter
carries these facts as `BackendError::Transport` into the single bounded turn-owned
retry loop; provider diagnostic prose never authorizes a retry. Public vendored
error formatting remains value-free. No new dependency or second retry policy is
introduced.
Responses HTTP uses the additive typed `TransportDetail::from_response` reader
instead of flattening status/error bodies, retaining Retry-After and preserving
its existing previous-response recovery. The host still recognizes typed 400
context-window refusals before retry classification.
Responses HTTP applies ModelSettings::timeout through the body; the host timer
remains only for WebSocket. This removes the competing deadline that could erase
an already-received permanent status when diagnostic-body reading times out.

## Issue 17: request-local telemetry

The model crate now exposes a scoped monotonic transport collector: send, headers,
first nonempty body/frame and streamed terminal time. The Responses reader task
explicitly propagates that scope, including on cancellation. Chat reasoning-token
usage and Responses terminal total/reasoning usage are retained. Unknown counters
remain absent; numeric totals use checked arithmetic. No endpoint/authentication,
request-content, transport retry or stream-validation policy is changed.

## Issue #28: reasoning continuation and readable projection

Compatible Chat maps `reasoning_content` onto returned assistant messages only when
reasoning was actually supplied. Public Responses requests encrypted reasoning and
retains the original ordered reasoning items, including empty summaries, metadata and
assistant phase. Codex HTTP requests encrypted content and supplements streamed parts
with completed-item metadata without replacing verbatim deltas or raw tool arguments.
Reasoning IDs, encrypted data, original summary arrays and assistant phase survive full
stateless input replay. No previous-response chain or legacy session compatibility path
is added. Direct model/Responses suites and stock CLI continuity fixtures cover these
changes; no live endpoint capability claim is inferred from loopback contracts.

## Issue 373: Responses SSE provider codes survive classification
(`vendor/serdes-ai-responses/src/client/sse.rs`, `provider_failure`, `sanitize_provider_code`, `known_category`)

A Responses SSE `error` event or `response.failed` with an unknown code used to become
`unclassified` and the code was dropped, so operators and retry policy could not tell a usage
limit from a malformed request. The provider `code` (or `type` when no code is present) is now
kept when it matches `[A-Za-z0-9_.:-]` and is at most 64 bytes; anything else becomes
`invalid_code`. A valid `status_code` (400-599) is kept for flat and enveloped `error` events and
for `response.failed`. The message reads, for example,
`responses SSE: provider error (unclassified; provider_code=usage_limit_reached; status=429); request not replayed`
with the error code `sse_provider_unclassified`. `rate_limit_exceeded`, `rate_limit_error`,
`usage_limit_reached`, `insufficient_quota`, `too_many_requests` and status 429 map to the existing
`rate_limit_exceeded` category. The category is a label only: every result stays a
`ModelError::Api`, which is neither retried nor replayed, so retry semantics are unchanged. The
provider `message` and `param` are still never retained. The host forwards this text to the
headless `error.message`.

## Issue 191 - bounded terminal transport cause (measurement, not provider repair)

`vendor/serdes-ai-models/src/error/cause.rs` walks at most 32 typed source nodes without
calling Display/Debug or matching arbitrary strings. Only allowlisted Hyper, I/O and rustls
categories survive in `TransportDetail.terminal_cause`; TLS alert contents, URLs, credentials,
headers and bodies do not. An exhausted/cyclic chain is `chain-limit`, and unrecognized
chains remain `unknown`. Hyper and rustls are direct, default-feature-free dependencies at
the exact already-locked versions, so downcasts share reqwest's concrete types. The source
closure is unchanged; all affected vendored lockfiles carry only the added direct edges.

The existing Anthropic host owner measures elapsed milliseconds across its provider call
and records `cause` and `provider-call-ms` on the typed `BackendError::Transport`
failure, which renders them into the bounded diagnostic. This boundary includes local conversion, send, body read and
parse, not tool execution, time-to-first-byte, connection establishment time or provider
processing alone. Millisecond rounding may produce zero; zero does not prove an unsent
request. Timeout/connect variants retain their existing classification and formatting.
No retry, fallback, streaming switch, timeout change or pool/runtime change is introduced.

Regressions use the real CLI and Anthropic adapter against controlled loopback peers: a
partial response head after an accepted implementation request preserves `incomplete-message`
and measured latency without replay; a local timeout stays distinct; a truncated body
preserves `unexpected-eof`; a controlled three-tool implementation executes edits and its
Python tests, independently inspected/rerun. These do not establish the cause of historical
Z.ai failures or prove a live-provider implementation mission completes.

## Issue 171: exact request-bound wire handoff (superseded)

The host-owned admission callback on the serialized send bytes is removed. The context
limit is checked from provider-reported tokens and neutral estimates before any body is
written; see "Streamed request bodies".

## OpenRouter Chat reasoning text

OpenRouter and Ollama return Chat thinking in `reasoning` instead of `reasoning_content`.
The Chat message and stream delta types also accept `reasoning`, and both readers use
`reasoning_content` when it has text, otherwise a string `reasoning`. When both have text only
`reasoning_content` is used. A `reasoning` value of another type is ignored. Requests still
carry prior thinking in `reasoning_content`. The aggregate patch and its digest pins are
regenerated; no upstream identities or dependencies change.

## chrono without the local time zone

The vendored crates use chrono only for UTC timestamps. Its default `clock` feature adds
the local time zone through `iana-time-zone`, which links CoreFoundation into every macOS
process. The six manifests that name chrono now set `default-features = false` with `now`
and `serde`. The lockfiles drop the packages that only `clock` needed and add none. The
aggregate patch and its digest pins are regenerated; no upstream identities change.

## Reusing history scans and decoding Responses

`RecordFeed::open_from` lets a provider resume a scan after the last request it
checked. The feed keeps the scan results between sends. A change to the contract,
epoch or replay plan starts a new scan. Anthropic records where each message run
ends and which system prompts carry cache markers, so it can write the messages
with one reader. OpenAI Responses keeps instructions and tool-call IDs for
validation. Codex HTTP reuses its input and instruction checks.

OpenAI Chat allocates the content string once and appends the text parts directly.
The bounded HTTP reader uses Content-Length to reserve space up to the limit and
still checks the number of bytes received.

OpenAI Responses skips fields of output items it rejects. An unknown item type
now gets the same unsupported-item error as a hosted tool call, rather than a JSON
error. Neither error triggers a retry. The Codex client shares a decoder across
stream events, output items and content parts. It rejects duplicate keys even in
free-form JSON inside HTTP replies, as the SSE parser already did.
