# Release build and dependency provenance

Release builds run from the checked-out tree and its vendored dependencies. CI does not
publish a release or upload build artifacts. For the complete local suite, run
`cargo xtask release-gates`; see the [offline checks](../README.md#offline-checks).

## SerdesAI inputs

The build retains the eleven crates.io archives used to reconstruct the patched SerdesAI tree.
`provenance/serdes-ai-0.2.6.json` records each crates.io checksum and download URL pattern. It also
records the upstream Git commit, tree, and license blob. These identifiers can be checked without
relying on this repository:

1. Download each archive from
   `https://crates.io/api/v1/crates/<crate>/0.2.6/download` and compare its SHA-256 with the JSON
   record and the crates.io index entry.
2. Resolve commit `20fc3077e77a38ccc6d0ab5763098e44138630b5` in
   `https://github.com/janfeddersen-wq/serdesAI`. Its tree is
   `b03d19344e22181b6fc4bafe22c6cae344994519`.
3. Read `LICENSE` at that commit. Its Git blob is
   `fe61a2b80c84e4ff08965e9e952b02ee2be6a1f5` and its SHA-256 is
   `6854fea6c63a116a0cb7754cd9a6fea9c0578a64c50e850d87bef14579c6abf6`.
4. Run `python3 scripts/verify-upstream-evidence.py`, then reconstruct `vendor/` by following
   `PATCHES.md` and run `bash scripts/verify-vendor-provenance.sh`.

The offline verifier proves that the retained archives, embedded Cargo VCS metadata, and license
bytes match the recorded identities. It cannot prove that crates.io or GitHub supplied those
identities. Independent verification uses the HTTPS endpoints and Git repositories above. The
upstream commit is unsigned according to GitHub's Git commit API, so no upstream signature is
claimed.
