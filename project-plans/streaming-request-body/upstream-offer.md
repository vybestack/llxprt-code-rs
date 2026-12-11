# Draft: offer to serdes-ai upstream

Target: https://github.com/janfeddersen-wq/serdesAI (issue first, then a PR if the maintainer wants it). Not posted. Post after stage 3 lands locally, so the offer links working code and measurements.

---

**Title:** Stream request bodies with a known length instead of building a full JSON buffer

We vendor serdes-ai in [llxprt-code-rs](https://github.com/vybestack/llxprt-code-rs) and send long conversations. Every HTTP model path today serializes the whole request with `serde_json::to_vec` and passes the finished buffer to `reqwest::RequestBuilder::body` (for example `openai/chat.rs`, `anthropic/model.rs` and the Responses client). For a long session that buffer is the largest single allocation in the send, and it is held until the upload finishes. The public Responses `request_stream` also deep-copies the message history with `messages.to_vec()` so the spawned task can own it.

We have changed this locally and would like to offer it back. The change has three parts, each usable on its own:

1. **Known-length streaming body.** A provider describes its request as a plan that can write JSON into any `std::io::Write`. A first pass writes to a counter to get the exact length; a second pass writes the same bytes through a small bounded channel into `reqwest::Body::wrap_stream`, with an exact `Content-Length`. The bytes on the wire are identical to today's buffered request, and the upload needs at most about 128 KiB of staging regardless of request size.
2. **Owning history handle.** `Model::request` and `request_stream` take a cheap shared handle to the history instead of a borrowed slice, which removes the `messages.to_vec()` copy in the Responses streaming path.
3. **Item-wise serializers.** Request types serialize history one message at a time from borrowed data, without first building a converted vector of provider messages. The Chat and Anthropic models already do most of this; the change brings the Responses client in line.

Behavior notes: a streamed body cannot be replayed by reqwest, so redirects that resend the body become errors, and each retry rebuilds the body. Everything else, including headers, field order and escaping, stays the same; our tests compare streamed bytes to the buffered output for every provider.

Would you be interested in a PR? We can split it into the three parts above, and we will follow whatever API shape you prefer for the history handle.

Links to add when posting: the local commits, the byte-identity tests, and before and after memory measurements.
