# Lazy context memory baseline

## Method

Exact benchmark command:

```sh
LAZY_CONTEXT_BENCH_CASES=4:2,10:4,20:8,7:64 \
LAZY_CONTEXT_BENCH_PROVIDERS=openai,openai-responses,anthropic \
cargo test --offline --locked --release --test lazy_context_memory -- --ignored --nocapture
```

Machine: macOS on Apple Silicon. Measurements use the optimized release build. The loopback benchmark runs separate CLI processes for each history turn, then profiles one additional probe turn. `MiB` below means 1,048,576 bytes. Phase RSS and request-estimate values are rounded to two and three decimal places respectively. The final request estimate is `call1_request_est_B` from `results-summary.tsv`; the ratio is peak RSS divided by that estimate.

| Provider | History turns | Payload KiB | Peak RSS MiB | Reservation complete MiB | Requests materialized MiB | Call 0 before MiB | Tool exec after MiB | Call 1 before MiB | Session written MiB | Call 0 request MiB | Final request MiB | Peak/final estimate |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| openai | 4 | 2 | 13.80 | 11.56 | 12.00 | 12.03 | 13.42 | 13.50 | 13.78 | 0.038 | 0.042 | 331.5x |
| openai | 10 | 4 | 21.30 | 15.83 | 16.45 | 16.47 | 20.08 | 20.08 | 21.22 | 0.120 | 0.125 | 170.0x |
| openai | 20 | 8 | 129.34 | 40.55 | 41.70 | 41.91 | 76.00 | 91.84 | 129.31 | 0.386 | 0.396 | 326.7x |
| openai | 7 | 64 | 69.19 | 41.83 | 42.33 | 42.72 | 66.09 | 67.00 | 69.14 | 0.909 | 0.973 | 71.1x |
| openai-responses | 4 | 2 | 13.89 | 11.38 | 11.88 | 11.91 | 13.50 | 13.62 | 13.88 | 0.038 | 0.041 | 335.9x |
| openai-responses | 10 | 4 | 20.48 | 15.84 | 16.69 | 16.70 | 18.78 | 19.73 | 20.42 | 0.119 | 0.125 | 164.2x |
| openai-responses | 20 | 8 | 124.55 | 40.91 | 42.06 | 42.25 | 80.28 | 87.58 | 124.52 | 0.385 | 0.395 | 315.5x |
| openai-responses | 7 | 64 | 70.89 | 46.70 | 47.19 | 52.91 | 64.09 | 64.09 | 70.66 | 0.908 | 0.973 | 72.9x |
| anthropic | 4 | 2 | 13.80 | 11.44 | 11.91 | 11.95 | 13.50 | 13.50 | 13.77 | 0.038 | 0.041 | 333.6x |
| anthropic | 10 | 4 | 21.44 | 15.92 | 16.52 | 16.53 | 21.11 | 21.22 | 21.38 | 0.119 | 0.125 | 171.9x |
| anthropic | 20 | 8 | 132.73 | 41.17 | 42.39 | 42.55 | 83.45 | 90.81 | 132.70 | 0.385 | 0.395 | 336.2x |
| anthropic | 7 | 64 | 61.06 | 43.83 | 48.97 | 51.05 | 55.19 | 56.22 | 61.03 | 0.908 | 0.973 | 62.8x |

## Reading the measurements

- `reservation_complete` rises with history, from about 11-12 MiB at four turns to about 41 MiB at twenty turns; the 64 KiB case is about 42-47 MiB at seven turns.
- `tool_exec_after` also rises as history grows: about 13.4-13.5 MiB at four turns, 18.8-21.1 MiB at ten, and 76-83 MiB at twenty. The seven-turn, 64 KiB case is 55-66 MiB.
- `model_call_before` at `call_index=1` (the second call) follows the same history growth, reaching about 88-92 MiB at twenty turns and 56-67 MiB for seven turns of 64 KiB.
- `session_written` grows with history and is the largest measured phase for the twenty-turn cases, about 124-133 MiB; it is about 61-71 MiB for seven turns of 64 KiB.

These are process RSS measurements, not incremental allocation sizes. Peak RSS is 62.8x-336.2x the final request estimate in these cases; the ratios compare total process RSS with the benchmark's serialized-request estimate.

## Largest case and its bound

The seven-turn, 64 KiB point is the benchmark's configured largest case, not a runtime-enforced seven-turn maximum. The default case list sets `7:64` in `tests/lazy_context_memory.rs:22-24`. Its final request estimates are about 0.973 MiB. With no profile `context-limit`, the actual materialized-request guard is 32 MiB (`src/agent/request_budget.rs:34-43`), so that guard does not explain a seven-turn stop. `read_file` also has a 1 MiB per-file cap (`src/tools.rs:490-492`), but a 64 KiB fixture is below it and it does not cap history turns. The benchmark configuration is therefore the bound on this measurement set; the source does not impose a seven-turn ceiling.

## Corrections to the brief

All claims in the brief's “What the code does today” section held on source review; no corrections were needed. Relevant references include `src/session/log.rs:183-200,264-285`, `src/session/reserve.rs:197-207,278-287`, `src/session/context_recover.rs:22-53,195-233`, `src/session/request_epoch.rs:20-47,219-244`, `src/agent/over_limit.rs:92-109`, `src/agent/gateway.rs:8-40`, `src/session/request_epoch.rs:111-171`, and `src/session/context_publish.rs:14-41`.
