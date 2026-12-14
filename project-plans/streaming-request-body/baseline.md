# Baseline before streaming

Revision: `4b92e417` plus the per-call heap peak added in the same commit as this file. HTTP bodies are still buffered. Machine: Apple Silicon macOS, release build, loopback OpenAI Chat, shared with unrelated CPU-bound processes.

Command, run three times:

```
LAZY_CONTEXT_BENCH_CASES=80:8 LAZY_CONTEXT_BENCH_PROVIDERS=openai \
  cargo test --offline --locked --release --test lazy_context_memory -- --ignored --nocapture
```

The probe turn makes two provider calls after 80 history turns with 8 KiB tool output each. `request_body_bytes` is the exact body captured by the loopback peer. The per-call peak is `heap_interval_peak_live_bytes` at `model_call_after`: the highest live heap between that call's `model_call_before` and `model_call_after`, which includes building, measuring and sending the body and reading the reply.

| Run | Body bytes (call 0, call 1) | Live heap at call 1 start | Peak live heap during call 1 | Overall peak live heap | Peak RSS |
| --- | --- | ---: | ---: | ---: | ---: |
| 1 | 1,359,805, 1,368,450 | 6.34 MiB | 10.09 MiB | 10.09 MiB | 28.25 MiB |
| 2 | 1,359,805, 1,368,450 | 6.34 MiB | 10.09 MiB | 10.09 MiB | 28.14 MiB |
| 3 | 1,359,805, 1,368,450 | 6.34 MiB | 10.09 MiB | 10.09 MiB | 28.25 MiB |

Reading: 6.34 MiB is already live when the final call starts, which is mostly the in-memory request history and session state. The call adds 3.75 MiB at its peak for a 1.37 MB body, about 2.7 times the body size. Stages 1 to 4 target that 3.75 MiB; stage 5 targets the 6.34 MiB. Heap figures are identical across runs; RSS varies by about 0.1 MiB.

## After streaming (stages 2 to 4)

Revision: `c1653aea`, which includes stage 3 (`cf0e4b24`, HTTP bodies streamed as chunked uploads) and stage 4 (`c1653aea`, single WebSocket frame serialization, which this loopback Chat run does not exercise). Same machine, release build, loopback OpenAI Chat, same command run three times. The peer decodes the chunked upload, so `request_body_bytes` is the dechunked JSON. It is byte-for-byte the same size as the buffered baseline, and the unchanged wire-identity fixtures pass.

| Run | Body bytes (call 0, call 1) | Live heap at call 1 start | Peak live heap during call 1 | Overall peak live heap | Peak RSS |
| --- | --- | ---: | ---: | ---: | ---: |
| 1 | 1,359,805, 1,368,450 | 6.25 MiB | 7.38 MiB | 7.38 MiB | 24.63 MiB |
| 2 | 1,359,805, 1,368,450 | 6.25 MiB | 7.38 MiB | 7.38 MiB | 24.91 MiB |
| 3 | 1,359,805, 1,368,450 | 6.25 MiB | 7.38 MiB | 7.38 MiB | 25.81 MiB |

Reading: the peak live heap during the final call fell from 10.09 MiB to 7.38 MiB, 2.71 MiB lower, and the call now adds 1.13 MiB at its peak over the heap that was live when it started (3.75 MiB before). The 6.25 MiB already live at call start is the in-memory request history and session state, which this series leaves alone (stage 5). The upload staging bound is 128 KiB, so most of the remaining 1.13 MiB comes from elsewhere in the call. This run does not profile it. Heap figures agree across runs to within 60 bytes at call 1. Peak RSS ranged from 24.63 to 25.81 MiB, a spread of 1.18 MiB against 0.11 MiB in the buffered runs; this run does not explain the spread.
