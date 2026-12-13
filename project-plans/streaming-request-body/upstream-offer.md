# Draft: offer to serdes-ai upstream

Target: https://github.com/janfeddersen-wq/serdesAI (issue first, then a PR if the maintainer wants it). Not posted. Post after stage 3 lands locally, so the offer links working code and measurements.

---

**Title:** Stream request bodies in one pass instead of building a full JSON buffer

We vendor serdes-ai in [llxprt-code-rs](https://github.com/vybestack/llxprt-code-rs) and send long conversations. The HTTP paths in scope today serialize the whole request with `serde_json::to_vec` and pass the finished buffer to `reqwest::RequestBuilder::body` (see `openai/chat.rs`, `anthropic/model.rs` and the Responses client). That buffer grows with the conversation and stays live through upload. The public Responses `request_stream` also deep-copies the message history with `messages.to_vec()` so the spawned task can own it.

We have changed this locally and would like to offer it back. The change has three parts, each usable on its own:

1. **One-pass streaming body.** A provider writes compact JSON once to a `std::io::Write` adapter feeding a bounded channel into `reqwest::Body::wrap_stream`. HTTP/1.1 uses `Transfer-Encoding: chunked` and no `Content-Length`. The adapter can compute SHA-256 as it writes. The JSON payload matches today's buffered output, with a target of at most 128 KiB of application upload staging.
2. **Owning history handle.** `Model::request` and `request_stream` take a cheap shared handle to the history instead of a borrowed slice, which removes the `messages.to_vec()` copy in the Responses streaming path.
3. **Item-wise serializers.** Request types serialize history one message at a time from borrowed data, without first building a converted vector of provider messages. The Chat and Anthropic models already do most of this; the change brings the Responses client in line.

Behavior notes: a streamed body cannot be replayed by reqwest. The affected clients refuse redirects, and each permitted retry rebuilds the body. Request framing changes, while field order and escaping stay the same. Our tests compare the dechunked payload to the buffered output for each affected provider.

Would you be interested in a PR? We can split it into the three parts above, and we will follow whatever API shape you prefer for the history handle.

Links to add when posting: the local commits, the byte-identity tests, and before and after memory measurements.
