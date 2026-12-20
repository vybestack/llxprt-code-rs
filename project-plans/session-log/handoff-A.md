# Stage A handoff

`src/session_log` implements format 14 alongside the shipping version 13 store. No caller has switched. The sessions root is trusted. All log opens take a nonblocking exclusive lock, including read-only opens. `LogError::Busy` means a different handle owns that file.

## Part 2

Use `LogFile::open_latest` for recovery and `open_latest_read_only` for inspection. `open` and `open_read_only` address an explicit generation and do not select a successor. A read-only open reports `IncompleteTail` or `IncompleteRollover` without changing disk. `scan_back_to(RecordKind::Head)` returns the most recent Head and the physical suffix in append order. Scans stop at `MAX_SCAN_BYTES`.

Keep the old handle while calling `create_next(&old)`. Append Seed and Head to the new handle and sync it before dropping the old one. The helper prunes the older generation before publishing the locked successor. Recovery locks the predecessor before deleting a headless successor. A header with no records has no authentication tag yet.

`verify(root, name)` checks every frame, physical tag chain and logical back-link boundary within each retained generation. It reports generation and byte offset on a frame error. Normal positional reads do not authenticate skipped payloads. Replacing a whole file with an older valid copy or removing a complete suffix cannot be detected without external state.

## Remaining beyond the part 2 file API

The reducer must define the Seed payload, include the predecessor name and final tag, and validate that link across retained generations. Record bodies are still opaque here. Wire up turn recovery, named sync boundaries and caller selection in the later stages. Fault injection for interrupted or short writes and failed syncs is still outstanding. The tests cover on-disk truncation at each byte, not injected syscall errors.

The fixed vectors in `tests/layout.rs` and `tests/files.rs` pin the wire format and HKDF-SHA256 inputs. The KDF calls `crate::session::keyed_digest`; preserve that helper when retiring the old store. Keep version 13 and its format guard unchanged until cutover.
