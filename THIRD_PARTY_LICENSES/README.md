# Third-party licenses

`llxprt-code-rs` depends on serdes-ai 0.2.6 and a pinned client-only serdes-ai-responses 0.3.0 Git snapshot through local copies under `vendor/`. These crates declare `license = "MIT"` in their `Cargo.toml`. The 0.2.6 crates link their upstream repository (<https://github.com/janfeddersen-wq/serdesAI>); `provenance/serdes-ai-responses-git.json` records the exact Responses source identity. The 0.2.6 crate archives carry no `LICENSE` file, so the exact license notice and copyright line are reproduced verbatim from the upstream repository:

- `SERDES-AI-MIT.txt` — the MIT license text and `Copyright (c) 2025
  serdes-ai contributors` notice exactly as it appears in the upstream
  `LICENSE` file (<https://github.com/janfeddersen-wq/serdesAI/blob/main/LICENSE>).

The vendored tree contains local transport patches. `PATCHES.md` records the immutable crates.io and Git source identities and archive checksums, while `SERDES-AI-0.2.6.patch` reproduces the complete local diff from those combined sources.
The standalone `llxprt-chat` package uses `unicode-segmentation` 1.14.0 and `unicode-width` 0.2.3, both licensed under `MIT OR Apache-2.0`. Their exact upstream license files are retained in the corresponding `registry-vendor/<crate-version>/LICENSE-MIT` and `LICENSE-APACHE` directories. The matching files in `provenance/` record each crates.io archive checksum and upstream source identity.
The vendored source is required to build from a checkout. `publish = false` keeps the
root crate off Cargo registries.
