# Third-party licenses

`llxprt-code-rs` depends on serdes-ai 0.2.6 and a pinned client-only serdes-ai-responses 0.3.0 Git snapshot through local copies under `vendor/`. These crates declare `license = "MIT"` in their `Cargo.toml`. The 0.2.6 crates link their upstream repository (<https://github.com/janfeddersen-wq/serdesAI>); `provenance/serdes-ai-responses-git.json` records the exact Responses source identity. The 0.2.6 crate archives carry no `LICENSE` file, so the exact license notice and copyright line are reproduced verbatim from the upstream repository:

- `SERDES-AI-MIT.txt` — the MIT license text and `Copyright (c) 2025
  serdes-ai contributors` notice exactly as it appears in the upstream
  `LICENSE` file (<https://github.com/janfeddersen-wq/serdesAI/blob/main/LICENSE>).

The vendored tree contains local transport patches. `PATCHES.md` records the immutable crates.io and Git source identities and archive checksums, while `SERDES-AI-0.2.6.patch` reproduces the complete local diff from those combined sources.
The standalone `llxprt-chat` package uses `unicode-segmentation` 1.14.0 and `unicode-width` 0.2.3, both licensed under `MIT OR Apache-2.0`. Their exact upstream license files are retained in the corresponding `registry-vendor/<crate-version>/LICENSE-MIT` and `LICENSE-APACHE` directories. The matching files in `provenance/` record each crates.io archive checksum and upstream source identity.
The vendored source is required to build from a checkout. `publish = false` keeps the
root crate off Cargo registries.

### Standalone llxprt-project (R2)

The project workspace's locked SQLite additions are `rusqlite` 0.44.0 and
`libsqlite3-sys` 0.41.0 (MIT, including the public-domain SQLite 3.55.0
amalgamation), `fallible-iterator` 0.3.0, `fallible-streaming-iterator` 0.1.9,
`pkg-config` 0.3.32 and `vcpkg` 0.2.15 (MIT or Apache-2.0). See the matching
`provenance/<name>-<version>.json` for crates.io archive hashes, repository,
commit where supplied and upstream license paths under `registry-vendor/`.
Archive SHA-256s checked against the crates.io sparse index before extraction;
upstream `.gitignore` files omitted to retain packaged lockfiles. No source
patches. Only libsqlite3-sys has a build script in this addition: use bundled C
and pregenerated bindings, not system discovery, SQLCipher or bindgen. The two
probe helpers are build dependencies even though bundled mode bypasses probes.
