# Stage A handoff

Part 1 adds `src/session_log` alongside the shipping version 13 store. No caller has switched. `LogFile` takes a trusted root path, a session name and an explicit generation. It assumes one writer. `open` authenticates the final record of a nonempty file and restores the physical tag for the next append. `last` returns `None` for a header-only file. No record means no tag to authenticate that header yet.

## Part 2

1. Add descriptor-relative ownership and flock before inspection or repair. Recheck descriptor identity and the latest generation after locking. Test competing opens, lock release and concurrent first creation across sessions. Exclusive creation prevents `.key` replacement today, but a concurrent reader can see the file before the first write finishes.
2. Separate read-only and recovery opens. Scan backward to the last authenticated `Head` with bounded work. Under the writer lock truncate only a provably incomplete append. Preserve intact frames that fail authentication and report the error. The short-frame tests currently assert rejection without repair. Add fault injection for interrupted and short writes and failed syncs.
3. Implement generation discovery, `Seed` linkage and rollover. Keep at most two files, lock the successor before publishing, and preserve the current generation on a failed cut.
4. Add full nonmutating verification of physical continuity and logical ancestry. `read_at` authenticates one record with the preceding physical tag and checks backward progress, without reading the predecessor body. It does not verify every ancestor. An older complete file or a cleanly removed suffix cannot be detected without external state.

The fixed vectors in `tests/layout.rs` and `tests/files.rs` pin the wire format and HKDF-SHA256 inputs. The KDF calls `crate::session::keyed_digest`; preserve that helper when retiring the old store. Keep version 13 and its format guard unchanged until cutover.
