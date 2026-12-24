# Transcript scrollback

Status: proposal. This document designs chat scrollback on top of
`llxprt-code-rs`'s transcript and journal paging, with memory bounded
to what is on display plus a small backward window.

## The requirement

Chat must scroll infinitely, to the beginning of the transcript or to
the bottom. Memory utilization should be only what is on the display
and maybe a small backward bit. The UI must not load the whole
transcript into memory to show a viewport.

## What the store already provides

- `SessionStore::read_transcript_at` and
  `read_journal_transcript_at` read persisted transcript state without
  creating or repairing files. The journal transcript read selects the
  active journal by default and can name an older journal explicitly.
- The CLI `transcript` command already reads by turn (1-based, with
  all branch attempts), and by journal. It builds a `HistoryCursor`
  from branch metadata (turn, attempt, branch id, prompt, round
  count, byte counts, summary) and reads rounds on demand.
- Rounds are stored in bounded, indexed pages (`session/log/
  round_archive.rs`, `session/snapshot/round_index.rs`). Tests assert
  that index page metadata scales to one hundred thousand rounds and
  that clean opens read only referenced round frames. The store is
  already designed for on-demand reads, not full loads.
- `HistoryCursor` in `session/history.rs` exposes archived round
  counts, prefixes, and single archived rounds by ordinal. A UI that
  pages by round ordinal is using the store the way it was built.

## The gap

There is no public API to read a window of rounds (a start ordinal
and a count) without materializing the whole branch. `read_transcript`
returns state; the CLI renders after a full read. The UI needs a
windowed read, and the honest place for it is the library: a public
function that takes a session, a turn or branch, a start ordinal, and
a page size, and returns only those rounds plus the branch metadata
needed to render them. The UI must not reimplement journal paging.

## Proposed window model

- **Viewport**: the UI holds only the rounds currently displayed,
  plus a small backward window (a few screens) for fast scrolling.
  Forward scroll appends pages; backward scroll fetches earlier
  pages on demand. Pages are evicted from memory when they leave the
  window.
- **Index, not content**: the UI keeps branch metadata (turns,
  attempts, round counts, summaries) for navigation, and fetches
  round content only for visible ordinals. Metadata is small and
  complete; content is fetched lazily.
- **Bottom is live**: while a worker runs, the bottom of the
  transcript is the live `--emit` stream, folded into rounds. When
  the turn completes, the UI re-reads the persisted rounds for those
  ordinals and reconciles, so the displayed history is the store's
  version, not the live stream's.
- **Top is the beginning**: scrolling past the first round of the
  first turn stops at the beginning. There is no infinite prehistory,
  only infinite reach within the session.
- **Older journals**: a session can roll over to a new journal. The
  UI follows the active journal by default and offers older journals
  as explicit selections, matching `read_journal_transcript_at`.

## Memory bound

The UI's transcript memory is a function of viewport size and the
backward window, not of session length. A session with one hundred
thousand rounds costs the same memory to display as one with ten.
The only exception is a single round whose content exceeds the
window; that round is rendered truncated with a byte count, matching
the CLI's `--max-bytes` behavior, and never expanded into memory
beyond the display budget.

## Open questions

- What is the default backward window: one screen, three screens, or
  a byte budget? (Recommendation: a byte budget, because round sizes
  vary wildly.)
- Should the windowed read live in the library, or should the UI call
  `transcript --json --turn N` and page by turn? (Recommendation:
  library, because the CLI read is turn-granular and loads whole
  branches; the UI needs round granularity.)
