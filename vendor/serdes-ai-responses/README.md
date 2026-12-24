# serdes-ai-responses

A serdesAI `Model` client for the **OpenAI Responses API**, following the
[Open Responses](https://openresponses.org) interoperability profile: drive
OpenAI, the codex endpoint, or any Open Responses-compatible server from any
serdesAI agent, unchanged.

## Usage

```rust,ignore
use serdes_ai_responses::client::OpenResponsesModel;

// Any Open Responses-compatible websocket endpoint.
let model = OpenResponsesModel::new("gpt-5.1-codex-mini", "wss://host/v1/responses")
    .bearer("sk-…");

// Or the codex endpoint, over a websocket with HTTP fallback.
let model = OpenResponsesModel::new(
    "gpt-5.1-codex-mini",
    "wss://chatgpt.com/backend-api/codex/responses",
)
.codex()
.bearer("oauth-token")
.header("chatgpt-account-id", "…");

// Use it like any other serdesAI model.
let agent = Agent::new(model).build()?;
```

## Transports

- **WebSocket** (`wss://`/`ws://`, the default for that scheme): sends
  flat `{"type":"response.create","model":…,"input":…}` frames and maps the event
  stream (`output_item.added`, `output_text.delta`,
  `reasoning_summary_text.delta`, `function_call_arguments.delta`, …) onto
  `ModelResponseStreamEvent`s, ending with exactly one terminal
  `StreamComplete` carrying the finish reason and token usage.
- **HTTP** (`https://`/`http://`): `POST` per turn with `store: true` and
  `previous_response_id` chaining; `"stream": true` requests are served by
  an SSE parser (`data: {...}` frames terminated by `data: [DONE]`).
- **Codex** (`.codex()`, either scheme): sends `store: false` and no
  `max_output_tokens`. Over HTTP it streams with SSE and replays the full input
  every turn. A failed websocket handshake moves the call to HTTP on the matching
  URL: 401, 402 and 403 surface instead, 429 moves only that call, and any other
  failure keeps the model on HTTP.

## Session-stateful mode

The model keeps conversation state in the session, so a turn that continues the
previous reply only sends the *new* input items:

- On websockets the socket session holds `previous_response_id`; turns are
  sent with `store: false` and delta-only input. A turn chains only when the
  previous reply is in the history it sends, matched by response id or, without
  one, by its tool call ids. Otherwise it sends the full input.
- When a continuation fails (`previous_response_not_found`) the cached id is
  dropped and the full input replayed once, mirroring codex CLI recovery.
- When the server enforces its connection lifetime
  (`websocket_connection_limit_reached`) the client reconnects and replays the
  turn once.
- Before each turn the client reads what arrived while the socket was idle. If
  the server closed it or reported an error, the turn opens a new socket and
  sends the full input.
- Both recoveries apply only before any output, so partial output is never
  duplicated. A socket that dies after the request was sent surfaces as
  `StreamInterrupted`, and the caller decides whether to retry.
- Turns are sequential: the protocol has no way to match interleaved
  responses, so concurrent `request`/`request_stream` calls on one model
  instance are serialized by the session lock.

HTTP chaining follows the same shape with `store: true`.

## Error codes surfaced

| code | meaning |
| --- | --- |
| `invalid_request_error` | malformed request or unsupported option |
| `previous_response_not_found` | chain target missing (recovered by replay) |
| `websocket_connection_limit_reached` | WS lifetime exceeded (recovered by reconnect) |
| `model_error` | backing model failed |
| `internal_error` | server-side failure |

Provider errors on a websocket are classified like SSE ones. A refused or failed
handshake surfaces as `ModelError::Transport`, a socket lost mid-turn as
`ModelError::StreamInterrupted`.

## Test rig (`test-server` feature, off by default)

The crate ships a wire-accurate Open Responses server used as a test rig for
its own integration tests. It is not a product surface:

```toml
[dev-dependencies]
serdes-ai-responses = { path = ".", features = ["test-server"] }
```

It exercises both transports, chaining, TTL enforcement between turns, and
the error codes above, so client behavior is verified against the same wire
shapes codex expects.
