# Build standalone llxprt-chat and the worker operations it needs

Planning record, 22 December 2026. Source baseline: `b2dbfd744b5e354c832f27934cf95be91dd3f40c`. The interaction brief, architecture page and Green Screen browser exercise describe intended behavior. Their sample data, generated history and simulated sign-in provide no runtime evidence. This plan grants no implementation, network, credential or repository permissions. Implementation remains on hold until authorized.

## What the user should be able to do

Open `llxprt-chat`, start typing, send a question to a chosen model and keep reading an earlier reply while the answer arrives. Queue another question, switch chats and come back to the same line. Reopen a named discussion tomorrow. The worker must still accept an ordinary headless request without a terminal or UI dependencies.

Give the conversation most of the screen. Start in a multiline composer, with a quiet `greenscreen` theme, folded thinking and folded groups of tool calls. Put the queue above the prompt and a configurable bar below. Ctrl+K opens **Find an action**. Include keyboard alternatives for every action that a terminal or window manager can intercept. This is the target layout, with illustrative values:

```text
llxprt  turn 8 · model A
        ▸ thinking
        Keep the first visible line in place.
        ▸ 2 calls · read_file, search_file_content · 1 refused
                                              New output [End]
▾ queue (1) · paused                         Resume   Clear
  1  How does resize work?                    ↑ ↓ Remove
> Compare [4 lines pasted #1] with this reply.▏
──────────────────────────────────────────────────────────────
work · main · disk 42 GiB free · RAM 9/16 GiB · ctx ? · 3 trees
```

Keep `llxprt-code-rs` as the sole owner of sessions, history, tools, settings, providers, authentication and network calls. Start one process per turn and separate short processes for queries or edits. Pay the process startup cost to preserve the [existing worker workflow](../../README.md#architecture) and keep Unix dependencies out of portable controls. Chat owns presentation, drafts, queues and private UI preferences. It never links the worker library, tails a journal, reads profile files, opens a credential store or makes a model request itself. Keep project management, live reattachment, containers, subagents and a general plugin marketplace outside this delivery.

### Acceptance journey

Use a disposable workspace and the same two stock binaries throughout. Begin with two saved providers speaking the same API at different endpoints. Select their auth sources and verify the worker lists models for the chosen connection under its own policy. Never derive providers from a built-in alias catalog. Edit a model for one chat, save a second profile, decline an overwrite and confirm that another chat still has its original settings.

Send a multiline prompt, inspect the first text before generation ends on a supported route and expand a refused call. Recall the prompt, insert a four-line paste, inspect its inline marker and queue a follow-up. Pause, reorder, change profiles and switch chats. No queued prompt may silently change its destination. Interrupt a turn and inspect the saved evidence before retry. Reopen by name after restart. Scroll both ways inside a reply larger than the cache, resize away from the tail and return with End. Inspect the Markdown and plain versions and activate a validated link by keyboard and mouse.

Reorder directory, Git branch, disk, memory, context and worktree count. Reopen and check the saved layout against independent measurements. Inspect a pushed but unmerged worktree and cancel removal. Repeat copy and paste on actual macOS iTerm2 and Kubuntu Konsole, locally, over SSH and with tmux on both sides. Require a usable route when a shortcut or clipboard transfer fails. Use only synthetic material for captures. Run the first authorized live workload with Glimmer and the last with a user signing in to Codex privately.

### Work packages and handoffs

Each row delivers observable behavior through the production path. The dependencies describe integration order. Agree on the types and failing examples first so independent work can proceed without competing edits to the same dispatcher.

| ID | Depends on | Result and ownership |
| --- | --- | --- |
| host | none | Portable UI package, terminal, components, palette and visual driver |
| bridge | host | Worker UI protocol, discussion policy, CLI adapter and first round-based conversation |
| history | bridge | Named sessions, worker storage publication, field paging, UI preferences and reopening |
| providers | bridge | Saved connections, auth and model listing in worker and pickers |
| profiles | providers | Editable profiles, validated overrides and revision-bound dispatch |
| compose | history, profiles | Classic paste, recall, per-session queue and safe continuation |
| stream | history, profiles | Incremental worker output, retry boundaries and live rendering |
| reader | stream, compose | Bounded scrollback, disclosures, interchangeable formatting and links |
| status | history, profiles, compose | Worker context projection, local samples and editable bar |
| worktrees | status | Git inspection and removal safety review |
| terminals | reader, worktrees | Terminal copy/paste experiments, fixes, operator docs and integrated acceptance |

Start terminal experiments with the first real frame. Repeat them when the composer, links and mouse handling change. The final package owns resolving discrepancies, not the first terminal run. The bridge owner coordinates changes to the entry point and wire contract. Each feature owns its typed operation, both producer and consumer, and an example crossing the process boundary. Record the exact dependency revision and symbols before integration. Recheck current owners, leases and overlapping changes before touching shared paths.

### Interfaces to settle before parallel work

These are proposals. Keep a versioned wire specification with executable examples in tracked worker documentation. Use absolute executable and workspace paths resolved at launch. These abbreviated Rust signatures identify the types each package consumes.

```rust
trait View<T> { fn render(&self, data: &T, area: Rect) -> Node; }
fn bind<T>(slot: Slot<T>, view: impl View<T>) -> Result<(), BindError>;
fn reduce(state: &mut ChatState, action: Action) -> Vec<Effect>;
struct Ticket { chat: ChatId, frame: FrameId, request: RequestId, revision: Revision }
struct SessionRef { scope: StoreScope, id: SessionId, instance: StoreInstance }
struct TargetRef { provider: ConnectionId, api: ModelApi, route: RouteRevision, auth: AuthRevision }
struct Submission { prompt: Prompt, workspace: WorkspaceRef, target: TargetRef,
                    profile: ProfileRevision, settings: ValidatedPatch, tools: ToolPolicy }
enum Lineage { New(Option<SessionId>), Continue(SessionRef, BranchId, Revision), After(QueueId) }
struct TurnRequest { id: RequestId, lineage: Lineage, submission: Submission }
struct Anchor { source: SourceId, byte: u64, row: u16 }
enum Sample<T> { Fresh(T, Stamp), Stale(T, Stamp, Reason), Unknown(Reason), Denied, Failed(Code) }
```

Only the composition root chooses concrete implementations. Typed plugins supply **all** views, controls, commands, shortcuts, panels, themes, message formats, fields, sources and effects, including built-ins. Validate before raw mode. Keep host geometry and input independent of chat. Reduce intents into state and effects. Inject the CLI, OS, Git, clock and preference ports. Route child events by request, session and attempt. A closed frame invalidates a read ticket, never an already dispatched write or turn.

Propose `llxprt-code-rs ui --api-version 1`: one capped JSON object on stdin, EOF, bounded stderr event frames, one compact matching stdout result and exit. Negotiate operations and caps first. Distinguish session identity from titles and Git branches. Freeze destination, auth revision, prompt bytes and overrides at submission. Use matching source and byte coordinates for live previews and persisted slices. Worker storage wins after exit. Keep a single worker compactor. Treat a changed route as a new disclosure decision before sending history.

Resolve `After` against the last confirmed predecessor in drawer order at dispatch. Never change the submission when reordering. Bind a new chat to a worker instance only after confirmation. Sort out conflicting readers and writers at the worker revision check. Have the controller map `Busy`, `StaleRevision`, `Denied`, `Unsupported` and `UnknownOutcome` to distinct actions and user choices.

For coordination, keep versioned input and output examples under `docs/` and behavior cases under `tests/` and `llxprt-chat/tests/`. Start with a real binary capability rejection and one measured terminal journey. Let each owner extend that pair with its operation, failure cases and independent rerun instructions. Keep scenario controls outside the release binary.

### Lessons to retain

Jefe's [viewport](https://github.com/vybestack/llxprt-jefe/blob/95b7aef31f04492469bb67c963934ac8f7f01a63/src/list_viewport.rs) measures a page independently of the renderer. Its [control factories](https://github.com/vybestack/llxprt-jefe/blob/95b7aef31f04492469bb67c963934ac8f7f01a63/src/host_controls.rs#L293-L296) pair projection and intent. Keep that pairing, startup validation, quick switching and theme roles. Avoid a central screen that knows every workflow and an inventory of manifests that restates Rust types.

Classic shares a [theme selector](https://github.com/vybestack/llxprt-code/blob/2eeb4e3c7e0470f36d576810bb57302062f0f675/packages/cli/src/ui/components/ThemeDialog.tsx) but its [provider](https://github.com/vybestack/llxprt-code/blob/2eeb4e3c7e0470f36d576810bb57302062f0f675/packages/cli/src/ui/components/ProviderDialog.tsx#L280) and [model](https://github.com/vybestack/llxprt-code/blob/2eeb4e3c7e0470f36d576810bb57302062f0f675/packages/cli/src/ui/components/ModelDialog.tsx#L238) dialogs each handle search. Share the behavior too. Keep [inline paste blocks](https://github.com/vybestack/llxprt-code/blob/2eeb4e3c7e0470f36d576810bb57302062f0f675/packages/cli/src/ui/components/inputPromptText.ts#L218-L244) and [provider-owned listing](https://github.com/vybestack/llxprt-code/blob/2eeb4e3c7e0470f36d576810bb57302062f0f675/packages/providers/src/openai/OpenAIProvider.ts#L355-L381). Drop literal marker substitution and preset server lists. These comparisons explain the choices. No external checkout is required to implement them.

### Engineering and evidence standards

Inspect the **rendered terminal first**. Review actual frames before reading a test report. For every visible change, retain sanitized before, during, after and error frames at 120×40, 80×24 and 40×12, including resize in both directions. Include the exact input sequence, dimensions, focus and cursor, legible text grid and color image or capture from the terminal. Say what the reviewer saw, including clipping, contrast, wrapping, jumping, stale pixels and corrections. A human and an AI should be able to inspect the same run. A state dump, browser simulation or passing assertion alone cannot establish usability.

Before implementation, write a short user scenario and a deterministic failing example at its public boundary. Record the producer exit and failing check separately. Make it pass with the smallest production change, then refactor and rerun. Exercise success, rejection and recovery. Use compiled binaries, real temporary stores, disposable Git repositories, delayed loopback HTTP/SSE, actual PTYs and isolated tmux sessions. Synthetic inputs may control timing and failure. No structural tests, property tests, source scans, widget-tree assertions, mock call counts, placeholder screens or snapshots accepted without inspection. Check what a user sees, what crossed the wire, what survived restart and which side effects did or did not occur.

Use idiomatic Rust. Give each decision one owner (DRY). Separate state transitions, formatting and I/O (SoC). Inject dependencies at startup (IoC). Prefer newtypes for IDs and units, enums for exclusive states, borrowing for slices, RAII for lifetimes, bounded channels and typed `Result` errors. Fail at the violated contract. Avoid global services, string dispatch in views, duplicate validation policies, needless traits, unbounded copies, speculative crates and catch-all retries. Keep functions small and named for the work. Document why a boundary exists. Enforce [repository limits](../../README.md#rust-size-and-complexity-limits) in both production trees: 800 effective lines/file, 80/function, cyclomatic 25, cognitive 30. No suppressions, added coupling debt or test-only production branches.

Follow the [evidence contract](../../design-docs/architecture-delivery/architecture-evidence-contract.md) and [handoff](../../design-docs/architecture-delivery/architecture-evidence-handoff-template.md). Record owner and lease, full base and candidate SHAs, shared APIs and exclusions, invariant, production caller and line, recovered state, observed effect including terminal outcome where supplied, failing and passing checks, commands and exit statuses, binary hashes, tree changes and instrumentation removal, limits, dependency revisions, PR base/head and review status. Use a separate artifact per claim and level: primitive, integrated caller, independently reproduced stock workload. Keep failed attempts. Rebuild both binaries from the clean candidate, hash independently and repeat from equivalent initial state. A fresh session alone does not reset the workspace. Mark missing evidence unavailable with a reason. Record `skipped per Andrew directive 2026-10-09 (no OCR)`. No external review. Keep proof synthetic and sanitized. Never publish paths from a real machine, account details, login instructions containing codes, credentials, private prompts, endpoints or raw live logs.

Use the [offline checks](../../README.md#offline-checks) and [CI matrix](../../.github/workflows/ci.yml) for stable and Rust 1.88. Include formatting, strict Clippy, locked all-target/all-feature tests, rustdoc with warnings denied, xtask tests, quality and coupling checks, direct vendor suites, inventory, provenance, licenses, applicable audit and release gates. Run the separate chat manifest explicitly. Preserve the headless build. Move formats forward in one change, deleting replaced shapes. No migration, compatibility shim, parallel reader or model fallback without an approved exception. Surface internal failures with typed errors and distinct exit statuses. A skipped gate remains open.

### Review rubric and closure

Block acceptance on any failed row. For an unavailable platform or user step, report the exact unverified behavior and leave the corresponding claim open.

| Review question | Required demonstration |
| --- | --- |
| Can I read and operate it? | Inspect Green Screen in the actual terminal at all sizes, including long replies, focus return, copy/paste and restoration after failure. Show keyboard-only completion. |
| Does reuse work? | Swap a tool row and Markdown renderer, add a field and reuse one picker in three flows. Observe changed rows, correct paging and unchanged unrelated actions. Review dependency direction in the diff. |
| Does each request go where intended? | Queue a pasted question, edit the profile, change chats, refuse a destination change and interrupt a tool. Reopen by name. Check bytes, recipient, saved evidence and absence of duplicate sends. |
| Is progress real? | Hold a stream open after the first fragment. Inspect that fragment before release, a discarded retry and one committed answer. Distinguish round-only routes. |
| Can history grow? | Page inside an oversized result in both directions through rollover, resize and replay. Show anchors, explicit gaps and measured memory in both processes. |
| Can I trust the bar and Git review? | Compare scoped readings to independent observations, including unknowns. Distinguish pushed from merged. Change a clean preview and see refusal with files intact. |
| Are authority and data contained? | Show unsupported discovery, auth denial, policy refusal, inert control text, safe link activation and rejection of stale writes. Inspect sanitized artifacts. |
| Can someone repeat it? | Supply negative and positive checks, clean builds, independent stock runs, gates, terminal matrix and limitations. Run the first live session with the operator's Glimmer profile. End with user-assisted Codex. |

### Decisions still open

Assume trusted compiled plugins and a separate terminal package. Decide terminal dependencies from offline build and restoration experiments. Decide whether discussion allows workspace reads or no tools before enabling either. Default to no tools pending that decision. Confirm provider storage and endpoint disclosure rules, supported listing routes, system instruction precedence and format impact before writes. Establish memory budgets with reproducible fixtures before implementation. Keep destructive worktree removal disabled without separate authorization and a way to exclude races. Terminal interception, installed profile validity, discovery permissions and live service availability require measurement. None was checked by this source review.

## host: Open a keyboard-first conversation with typed plugins and shared controls

Depends on: none

A person editing a draft should be able to inspect a setting and return to the exact caret. Put focus, input routing and layout in the portable UI library. A dialog supplies its content and outcome. It should never need a keyboard loop of its own.

**Write the failing journeys first.** Drive the production event loop into a memory cell grid. Type a two-line draft, open Ctrl+K, filter, open a picker, move a page, nest a confirmation, resize and escape twice. Compare the visible selection, prompt caret and first visible line. Deliver an obsolete result to a reopened picker. Start an invalid composition under a PTY and compare terminal settings before and after. Repeat with normal exit, a draw error and an unwind.

### Package and contracts

Follow the separate [xtask manifest](../../xtask/Cargo.toml). The [root package](../../Cargo.toml) has no Cargo workspace. Add `llxprt-chat/` with its own lockfile, library and small binary. Keep worker crates out of it. Put `ui` types below host, controls and chat. Only `main` assembles plugins and injects effect handlers. The portable reducer accepts `Action` and returns effects. Views receive read-only data. Use typed `Slot<T>` and `View<T>::render(&T, Rect) -> Node`. Bind data and view before type erasure. Let the registered view supply the rows the reader measures.

Validate the assembled registry before terminal entry. Duplicate IDs or scoped chords, missing slots or roles, dangling actions, cycles and conflicting source bindings must name the conflicting contributors and stop startup. Keep trusted plugins compiled in. They require a rebuild but avoid a dynamic ABI and the manifest inventory that made Jefe hard to compose. Reuse Jefe's [projection and intent](https://github.com/vybestack/llxprt-jefe/blob/95b7aef31f04492469bb67c963934ac8f7f01a63/src/host_controls.rs#L293-L296) pattern and one measured viewport. Avoid separate search behaviors like classic's Provider and Model dialogs.

Evaluate Ratatui and Crossterm behind a terminal port against Rust 1.88, input fidelity, terminal restoration and offline dependency cost. Neither is currently vendored. Check Unicode and parser dependencies too. Extend the [lock inventory](../../scripts/verify-registry-vendor.py#L14-L17), license records, quality scope and test gates to include chat. Verify `cargo test --manifest-path "$ROOT/llxprt-chat/Cargo.toml" --offline --locked --all-targets --all-features` separately with `ROOT` set to the absolute repository path. Keep the Unix child adapter separate from portable rendering. Run the portable journeys on Windows without claiming Windows worker support.

### What must be visible

Use the same plugin registration for defaults and replacements. Bind actions as their implementations arrive. Keep unavailable capabilities explicit and omit simulated results in the production path. The host knows geometry, focus tokens and events. It knows no screen names, provider names, colors or Git rules.

1. Bind `body` to the reader, `body.inline` to tool activity, `queue` above `input`, `status` below, and `panel` to the dialog stack. Start in the composer. Default `greenscreen` uses black, muted green and bright green roles with a visible selection, failure text and monochrome equivalents. Allow theme selection when a second theme registers. Save the selection once the private preference store is available. Show a second registered theme in the demo.
2. One frame supplies a title, scrollable body, error region and binding-derived hints. Supply reusable picker, text editor, typed fields, form, disclosure, confirmation and buttons. Picker owns query, filter, stable row ID, disabled states and measured page movement. Keep selection on refresh, clamp if removed, retain the query on failure and disable activation while loading, empty or failed. Show Retry when safe.
3. **Find an action** filters commands only. Register Sessions, Providers, Authentication, Switch profile, List models by provider, Configure model, Inspect last prompt, Configure status bar, Worktrees, Cancel turn and Keyboard shortcuts. Register Inspect pastes only with blocks. Group navigation under History, folds and thinking under View, pending actions under Queue. Show a reason for unavailable actions. Keep simulations and sample pastes in an explicitly selected demo driver, never in a live account.
4. Up/Down and page movement use the displayed rows. Enter activates once. Tab and Shift+Tab stay inside the top panel. Route pointer hits to the same intents. Escape restores the previous field, selection, scroll position and draft. Ask before discarding edits. Wide panels float over the conversation. Narrow ones take its body. Preserve the prompt and active action even when height runs out.

**Inspection.** Supply a reproducible driver for normalized input, resize, clock and completion events, with frame numbers, sanitized cell text, styles, cursor coordinates and images. Drive the same scenarios via real keystrokes through a PTY and isolated tmux, capture the displayed pane and compare it visually to the grid. Swap the inline view for one twice as tall. Verify paging follows the new rows and Escape still restores focus. Show the invalid launch leaving an ordinary usable shell.

## bridge: Run a discussion turn through a bounded worker protocol

Depends on: host

The first useful conversation must expose tool policy, survive mixed process output and tell the user when completion is uncertain. Keep the current headless command available unchanged. Add the proposed UI entry point before ordinary prompt parsing in [main](../../src/main.rs). Use one process per operation so the existing worker retains policy and session ownership.

**Start at the process boundary.** Run a compiled worker with a disposable profile against a loopback server. Save a failing check for the new capability request. Hold the second model round while the first tool appears on screen. Use a refused call when discussion disallows tools. Exercise the current `--emit all` command with a warning, replay and an interrupted tool. Test extra stdout, broken frames, split UTF-8, pipe pressure and disagreement between exit and result using controlled subprocess input. Reproduce [transcript](../../tests/transcript_cli.rs), [replay](../../tests/session_reservation.rs) and [signal](../../tests/tool_interruption.rs) behavior through real binaries.

### Protocol and trust boundary

Propose `llxprt-code-rs ui --api-version 1`. Document bounded UTF-8 JSON, exactly one stdin request through EOF, typed stderr JSONL and exactly one stdout reply followed by exit. For example:

```json
{"v":1,"id":"r1","op":"capabilities"}
{"v":1,"id":"r1","ok":true,"data":{"ops":["capabilities","turn.run"],"limits":{"frame_bytes":16384}}}
{"v":1,"id":"r2","op":"turn.run","profile":"demo","revision":"p1","cwd":"/work/demo","prompt":"Explain the tests","tools":"none"}
{"v":1,"id":"r2","ok":false,"error":{"code":"stale_profile","retryable":false}}
```

Negotiate schemas, operations, input, frame, page and final response limits. Propose a 16 KiB live frame, 64 KiB query page and compact final reply, and a separately bounded request large enough for a fully JSON-escaped [512 KiB prompt](../../src/session.rs#L23). Include protocol overhead. Reject invalid versions, mismatched IDs, oversized strings and unknown shapes before side effects. Return typed failures with nonzero statuses. The existing [`--session-state-versions` probe](../../tests/session_state_versions.rs) only describes storage. Disable unsupported operations with reasons. Never silently drop overrides or discussion policy by switching command modes.

Accept `llxprt-chat --profile NAME --cwd PATH [--session ID] [--localoauth]`. Without a selection, offer known names or the picker. Resolve a safe model projection without claiming connectivity. [run_profiled](../../src/cli/run.rs) resolves settings, constructs a backend and reserves a workspace. Extract a shared production path for typed requests. Do not route JSON through a shell or put prompts in argv. Apply a worker discussion policy at declaration **and** execution. [Disabling shell](../../src/tools.rs#L515-L532) leaves writes available. Start with no tools pending a decision on workspace reads. If reads are approved, permit only the chosen bounded read operations. Show policy accurately. Prove an unsolicited write, replacement or shell call cannot modify a sentinel file. A process boundary provides no sandbox guarantee.

### Acceptance through the UI

Drive the CLI effect handler by request ID. It must keep the keyboard responsive throughout the following sequence.

1. Launch a resolved binary directly, write one request and close stdin. Drain both pipes concurrently with independent byte limits before allocation. Isolate warnings from events. Keep draining on overflow, mark a gap and preserve room for terminal state. Wait for both EOFs and reap. Never infer ordering between pipes.
2. Show available readable thinking, assistant text and validated tool events by request, turn, round and call ID. The [current emitter](../../src/transcript.rs#L41-L114) flushes round events, including retry notices with `--emit all`. Show waiting during silence. Add a bounded final reply with session identity, branch, attempt, replay, terminal outcome, budgets and saved range reference. Do not append [summary](../../src/envelope.rs#L67-L103) as a second answer. Keep config, login, history and turn result decoders distinct.
3. Confirm completion only when the reply, expected identity, terminal outcome, budgets and exit agree. Reuse the confirmed session and `branch_id`, omit `--turn`. Label replay and consult saved output. Pause on busy, refusal, exhaustion, cancellation, malformed output or missing identity. Keep the prompt available. Never invent a session from an error hint or resend automatically.
4. Ctrl+C on an active turn requests cancellation of its owned child. Drain, reap and check persisted tool evidence before offering retry. Distinguish a cancellation marker from a pending attempt after forced termination. Warn about possible side effects. If saved evidence cannot be reached, show unknown. Closing a panel cancels only its read.

**Demo.** Inspect the first tool while the server waits, then the final answer and the same replay without a second provider request. Show the refusal, signal and invalid-output frames beside the sanitized events, final object, process status and unchanged sentinel. Compare a normal headless run before and after the change.

## history: Reopen named chats and page inside a saved reply

Depends on: bridge

Readers need to resume a discussion and move through retained history without loading it all. [SessionId](../../src/session.rs#L428-L445) already supports names. [Lookback](../../src/transcript/lookback.rs#L63-L129) selects attempts and builds one output string. `--max-bytes` only clips selected human output. The [read-only path](../../src/session/snapshot/read_only.rs#L62) materializes state, and [round archive reads](../../src/session/log/round_archive.rs#L327-L380) reassemble a payload even when stored in chunks. Clipping after decode cannot bound memory.

**Fail first.** Create two isolated roots with the same ID, duplicate display names, a replaced workspace and a missing store. Reopen each through the binary. Try an interrupted preferences write and a concurrent rename. Publish a multiline prompt, a single long argument, one retained result larger than the page budget and a digest. Force a rollover that copies completed rounds. Read backwards, forwards and from the middle of UTF-8 text. Start from [fresh and explicit sessions](../../tests/compiled_loopback.rs#L561-L616), [reservation](../../tests/session_reservation.rs), [retained sets](../../tests/transcript_retained.rs) and [journal rollover](../../tests/journal_rollover.rs).

### Identity and lifetime

Implement bounded worker `sessions.list(cursor,limit)` and `sessions.get(id,scope)` on the proposed v1 UI protocol. Return verified scope, exact ID, durable instance ID, pinned workspace, journal, generation, paged branch heads, last observed activity and revision. Probe without creating, repairing or reading prompt bodies. Surface incompatible, busy, missing and unreadable stores individually. Preserve the worker lock and recovery rules.

Use `SessionRef(scope, id, instance)` where scope distinguishes execution environment and resolved store root. Resolve filesystem aliases, including case differences. Detach uncertain labels after deletion and ID reuse. Keep a temporary `ChatId` until the worker confirms a store. Permit explicit IDs matching `^[A-Za-z0-9_-]{1,64}$` or omit the ID for a fresh session. A generated error hint cannot establish persistence. Check the [pinned path and device/inode](../../src/session/reserve.rs#L131-L165) on resume. Show the selected session branch separately from Git. Ask before changing lineage with queued work.

Register Sessions, New chat, reopen, switch, select branch and rename through the shared picker and form. Duplicate titles show IDs and distinguishing scope. Rename changes the display label only. New chat copies current settings without draft, history or queue. Returning in process restores the draft, caret, blocks, recall, queue, profile, overrides, thinking preference, folds and reading anchor. Restart restores saved discussions and labels. Keep unsent content in memory and warn on exit. Use a versioned private preference file outside workspace and worker stores for labels, theme and field order. Bound it, reject symlinks, require owner-only directories/files, lock, compare revisions, sync a new sibling, rename and sync the directory. Preserve unreadable data and report conflicts or uncertain publication.

### Bounded pages

Add `history.page(session, branch, revision, tail|before|after|last_prompt, cursor?, byte_limit)`. Return both opaque cursors, journal and generation, and ordered `Slice { source, branch, turn, attempt, round, call?, field, start_byte, end_byte, kind, text }`. Use half-open UTF-8 offsets and stable logical source IDs across copied rounds. Bind cursors to instance, journal, lineage and snapshot revision. Distinguish known ends from stale, missing, digested, truncated, corrupt or unavailable data. A stale cursor leaves displayed text in place and offers reload at its anchor.

Index independently verifiable field chunks and logical offsets at worker publication. Include prompts, public text, readable thinking, calls, results, retries and interruption evidence. Bound metadata traversal, seeking, decoding, escaped JSON and serialization. Never reconstruct a whole field to serve its tail. Preserve store confidentiality, integrity and crash consistency with manifest publication. Follow forward-only rules. Explicitly refuse unsupported ranges or formats without repair or a parallel old reader. No second history store in chat.

**Session format 14.** The [shared journal reader](../../src/session/snapshot/read_only.rs#L13) changes files the [format guard](../../tests/session_format_guard.rs#L33-L86) hashes by path and contents. [Repository policy](../../README.md#L216-L221) requires a new version and fingerprint even when the record layout stays the same. The worker [refuses to resume or display a format 13 session](../../tests/journal_store.rs#L145-L167) and leaves its files unchanged. Use a format 13 worker to reopen it or start a new session with format 14.

**Accept after inspection.** Show a rename surviving restart, the original ID resuming the right workspace, rejection of a replacement directory and last-prompt recall on the selected branch. Walk past rollover both ways, see each logical round once and keep a fork distinct. Compare returned bytes to known input, inspect boundary frames and record page sizes, bytes read and peak CLI and UI memory as the journal grows. Measure a long single line separately. The page path must stay within the declared working budget independent of total history. Compare one page with 100 and 1,000 retained turns at the same geometry and request size. Include allocator overhead and fixed startup memory separately.

## providers: Save provider connections, manage sign-in and discover models through the worker

Depends on: bridge

Two servers can speak the same API and expose different models to different accounts. Let the user name each connection, choose its API, enter its authorized endpoint and select an authentication source before creating a model profile. A connection must be usable for discovery without an existing model name.

**Start with two servers.** Give two disposable compatible endpoints the same model ID and a different second ID. Require a synthetic auth method on one and allow keyless loopback on the other. Save both through the TUI, restart and list each. Write failing checks for the exact prefix, method, account isolation, missing auth, invalid endpoint, unsupported API combination, stale revision, empty success and late replies after sign-out. Exercise a fixed-route provider separately. Use only synthetic data and isolated configuration roots.

### Worker contract

The worker already separates [ProviderId and ModelApi](../../src/target.rs), interprets their [supported pairs](../../src/model_api/interpret.rs#L86-L138) and [constructs backends](../../src/model_api/registry.rs). Those provider spellings describe implementations. Introduce a distinct `ConnectionId` for a user-saved provider. Store `Connection { id, name, implementation, api, endpoint, auth_source, revision }` in the worker config root. Profiles reference its ID. An endpoint is an API root with its path prefix, or a fixed route enforced by the implementation. An auth source is a permitted method and opaque reference, never credential material. Do not ship a table of service aliases, example hosts or preset model lists. A worker registration describes protocol capabilities only.

Add bounded `providers.list/get/validate/save` with safe, typed fields. Permit create-only or replace-if-revision-matches after a visible comparison. Reject unsupported combinations, invalid URLs, userinfo, fragments, queries with sensitive content and mismatched fixed routes. Reuse [URL and HTTP policy](../../src/model.rs#L300-L393), redirect and proxy controls for discovery and generation. Never open tunnels or probe for servers. Use explicit network permission. The UI may display the nonsecret destination in its editor and confirmation. Keep it out of diagnostics and evidence. Save under a lock with owner-only access, no symlinks, atomic replacement and sync. Reject lossy writes. Reopen and resolve through the ordinary worker too.

Give each supported registration a typed optional list operation like classic's [getModels](https://github.com/vybestack/llxprt-code/blob/2eeb4e3c7e0470f36d576810bb57302062f0f675/packages/providers/src/openai/OpenAIProvider.ts#L355-L381). `models.list(connection, revision, cursor, limit)` resolves the same destination and permitted auth source as a turn. For an explicitly supported compatible API root ending in `/v1`, request `GET /v1/models` under its prefix and project `data[].id`. Use each other API's documented list method, auth scope and pagination only after verifying support. A completion route or Codex login alone gives no listing guarantee. [model_registry](../../src/model_api/model_registry.rs) validates parameter names. It cannot say what the account can run.

Cap bytes, pages, row lengths and elapsed time. Return `{target, auth_revision, origin, items:[{id,name,capabilities}], next}` with unknown capabilities absent. Distinguish unsupported, auth required, forbidden, offline, rate limited, malformed, oversized and empty. For unsupported listing, allow manual entry and separately label configured IDs “from profiles”. Never present them as discovered. Cancel obsolete fetches and scope any short-lived memory cache to the resolved target and auth revision. Show age on timeout. Clear account rows on denial, sign-out or route change.

### What a user can verify

Register Providers, Authentication and List models by provider through the shared frame, form and picker. The user can complete the following without a profile JSON editor.

1. Create, edit, save and reopen a named connection. A conflicting edit preserves the draft. Choose its auth source from allowed choices: none where permitted, an existing worker-managed reference, or a supported device or platform method. Never ask for a secret in chat. Mark unsupported operations and distinguish configured from verified.
2. Use `auth.status/login/logout` scoped to that connection. Require explicit action and confirmation for logout. Report whether it clears local state or revokes remotely. Do not remove external credentials. Handle cancellation, expiration and refresh failure without trying another source. [Codex selection](../../src/model_api/dependencies.rs#L88-L110) defaults to macOS Keychain where available. The [explicit local flow](../../docs/local-oauth.md) uses `--localoauth --oauth-login` and `--localoauth` again for dependent turns. Only the worker refreshes. Display device instructions in a temporary, nonrecorded panel until completion. Require the matching result and exit. Repeat [no-fallback checks](../../tests/local_oauth_cli.rs).
3. Choose a saved provider, filter the returned page, refresh, choose a model and hand the resolved selection to Configure model. A selection includes destination and model ID. A stale ticket for a different chat, panel, revision or account cannot repopulate the picker. Until editing is available, the selection opens a read-only model review. No fetch on repaint. Changing the destination requires consent before sending any prior discussion.

**Demo.** Inspect the provider editor, restart, two distinct result lists, denied state and unsupported route. Supply sanitized loopback method/path and auth-presence observations, never headers. Show a delayed result arriving after logout with no rows restored. Verify that synthetic private strings do not appear in captured cells, errors, preferences or logs.

## profiles: Edit a profile and freeze the settings each submission will use

Depends on: providers

A user trying a smaller model should be able to test settings in one chat without rewriting a profile used by other chats. The current [CLI settings path](../../src/cli.rs#L218-L302) reopens a profile and applies layered values. [Environment settings](../../src/settings/mod.rs#L168) can change the destination. A picker preview cannot guarantee where the next child will send a queued prompt.

**Fail first.** Through the compiled worker and two loopback endpoints, load a saved profile, edit it in one chat and inspect the next outbound request from each chat. Capture a submission, replace the profile or change the resolved endpoint before dispatch and verify neither server receives a redirected request. Race two saves to the same name. Try invalid numbers, incompatible reasoning, conflicting timeouts and an unsupported field. Exercise [reasoning continuity](../../tests/reasoning_continuity.rs), [Codex history](../../tests/reasoning_codex.rs) and [usage calibration](../../tests/request_calibration.rs) with fixtures in both switch directions.

### Safe edits from the conversation

Use worker `profiles.list/get` to page safe summaries and return `{name,revision,target,model,editable_fields,constraints}`. Report invalid entries independently. A profile selects a saved provider connection plus model and settings. Preserve the existing named and file-based headless workflows. Do not expose arbitrary forwarded values, profile paths, secret fields or raw config. `--print-config` resolves settings without verifying account access. Do not use it as a list command. Use one worker resolver for edits, preview and execution.

Register Switch profile and Configure model. Accept a model from discovery or manual entry. Display provider, model, temperature, top-p, max output, context limit, thinking effort, response streaming and multiline system instructions. Use typed constraints from the worker. Expose off/low/medium/high only where supported. Show fixed or unsupported settings with reasons. Implement a validated worker-owned instruction field for allowed routes. Decide precedence relative to [the worker system prompt](../../src/agent.rs#L338) before enabling it. Preserve mandatory instructions, tool limits and context accounting. Prove changes at the outgoing request. Do not silently forward UI flags as model parameters. Follow [host timeout rules](../../docs/host-profile-settings.md) and the [conflict check](../../src/profile/host.rs#L12-L44). Require a [positive Codex context limit](../../src/profile/codex.rs#L84-L90) and respect its fixed route.

### Acceptance

The form edits a copy. Its two submit actions share `profiles.validate(base_revision, typed_patch)`. Keep the draft and focus the first invalid field on refusal. Escape returns to the previous field or asks about discarding edits.

1. **Use in this chat** (Ctrl+Enter or button) installs validated overrides for future submissions here only. A new process reading the profile still sees the old settings. Ctrl+T changes only thinking display.
2. **Save as profile** (Ctrl+S or button) takes a name. `profiles.save` creates exclusively or replaces against a confirmed revision. Show a safe diff with Cancel focused. Revalidate and preserve untouched settings and auth references under the worker lock. Refuse ambiguous or lossy edits. Sync, atomically publish and read back. A changed revision requires a fresh comparison. Suppress repeat submission and resolve writes even if the panel closes. Apply only on success. A restart sees the saved settings.
3. Include profile revision, provider ID, resolved route and auth revisions, model, typed overrides, policy and prompt in `turn.run`. Recheck and use the same resolved snapshot inside that invocation before sending. If unavailable, pause with the original prompt. Show running settings separately from the next submission. Offer a fresh session or require confirmation before disclosing history to a different or unknown destination. Warn of possible compaction or refusal at lower limits. Keep private reasoning out of cross-provider history.

**Inspect.** Show invalid input, chat-only use, a rejected concurrent overwrite, successful save and reopen. Pair visible selections with redacted request differences and a denied destination switch that produced no outbound traffic. Ensure the previous chat and a captured queue item retain their own settings.

## compose: Edit multiline prompts, inspect classic paste blocks and queue turns safely

Depends on: history, profiles

A pasted log may contain dozens of newlines. The user must be able to edit the sentence around it, check what will be sent and queue it without touching a running request. Use the [classic thresholds and labels](https://github.com/vybestack/llxprt-code/blob/2eeb4e3c7e0470f36d576810bb57302062f0f675/packages/cli/src/ui/components/inputPromptText.ts#L218-L244) with typed blocks so literal marker text stays literal.

**First failing journey.** Hold a loopback turn open. Recall the last prompt, paste over a selection, add another block and type the first marker as literal text. Queue it, switch profile and chat, pause, reorder and resize. Release the first turn. Compare submitted UTF-8 bytes and the recipient after resume. Repeat with a busy session, interrupted tool, stale profile, rejected destination and unknown first exit. Verify no automatic resend.

### Composer behavior

Register the composer, paste inspector, recall inspector, queue drawer, actions and bindings as typed plugins. Supply a scrollable editor with selection, grapheme movement, visible caret, wrapping and an explicit newline action. Shift+Enter inserts a newline where distinguishable. Provide a binding and palette alternative if the terminal folds it into Enter. Handle bracketed paste as one edit at the caret or selection. Normalize CRLF and CR to LF. Preserve whitespace. Pasted keys never trigger actions. Provide explicit safe paste mode when bracketing is unavailable. Bound pending bytes and cancel incomplete or malformed pastes visibly without interpreting a suffix as commands.

Use `Draft = [Text | Paste(BlockId)]` with per-draft bodies. Count Unicode scalar values and LF-separated lines including a trailing empty line. At four lines or 1,000 characters, collapse inline as `[4 lines pasted #1]` or `[1000 characters pasted #2]`. Keep smaller input literal. Ctrl+P and contextual Inspect pastes open a list to inspect, edit or remove. Deleting a marker deletes its body. Expand each block once in position before submit or queue. At [512 KiB expanded UTF-8](../../src/session.rs#L23) accept the prompt, one byte over leaves it editable. Check 3/4 lines, 999/1,000 characters, emoji, tabs, marker collisions and multiple edits.

Up on empty recalls the last sent prompt. Ctrl+Up inspects without replacing a draft. Offer explicit edit and use. Read the last submitted prompt on the selected branch after reopening through bounded `history.page`. Report unavailable or digested text rather than submitting a placeholder. Restore each chat's draft, cursor, blocks, recall, folds and position when switching.

### Queue acceptance

Model waiting, running, checking and paused explicitly. Route submissions by verified session identity across aliases and tabs. Keep separate sessions independent under a concurrency cap. The following transitions must be visible:

1. Enter sends only an idle head. While running or paused, append a separate item. Freeze expanded text, workspace, intended lineage, provider, auth revision, model, profile revision, policy and overrides. Never append to open stdin. Limit queue count and bytes per session and globally. Keep the draft if full.
2. Show the drawer immediately above the prompt. Hide it when empty, retain a visible pause indication and fold to a count with Ctrl+Q. Ctrl+Alt+Q or its action pauses or resumes waiting work only. Support move up/down, remove and confirmed clear. Preserve active work. Warn before exiting with unsent drafts or queued items.
3. Start the next item only after matching successful exit and reconciliation. Continue on the returned branch. Require review before redirecting lineage or sharing history. Surface [replay, fork and busy](../../tests/session_reservation.rs). Keep failed or uncertain items and pause on cancellation, refusal, settings drift or budget exhaustion. Check [persisted tool activity](../../tests/tool_interruption.rs) before explicit retry. A different foreground chat never receives these events.

**Demo.** Inspect the actual draft, edited markers, folded queue and reordered pause state. Show two tabs for one session with a single active child, another session completing independently and the correct restored caret. Pair captures with ordered synthetic prompt bytes and final saved turns. Include a terminal paste containing a newline and Ctrl+C with no submission or cancellation.

## stream: Show incremental responses before completion and retract failed previews

Depends on: history, profiles

The user wants to read an answer while the model is still generating it. The current worker can show progress between rounds. Its stderr cannot deliver the first words of an unfinished round.

**Prove timing first.** Have a controlled SSE server send a unique public text fragment, flush, and wait on a separate test barrier before sending the rest and the terminal event. Require a matching worker frame and a visible prefix in the stock TUI while the barrier is closed. Record the failing baseline with a bounded timeout and always release the fixture on teardown. Repeat for each advertised route, a nonstreaming JSON response and a stalled stream. Chunked HTTP alone proves nothing about what appeared on screen.

### What the source currently does

Trace these paths before changing transport. The distinction determines where a preview can be emitted.

| Boundary | Evidence and consequence |
| --- | --- |
| CLI | [Emitter](../../src/transcript.rs#L41-L155) flushes readable `thinking` when available. `--emit all` includes `assistant_text`, `tool_call`, `tool_result` and `model_retry`. [Initial](../../src/agent.rs#L539-L554), [subsequent](../../src/agent.rs#L701-L714) and [forced](../../src/agent/summary.rs#L87) replies reach emission after a model result. Tools can appear before turn exit. There is no token or heartbeat channel. Normal stdout is one final [envelope](../../src/envelope.rs). |
| Backend | [ModelFuture](../../src/adapter.rs#L125-L166) yields one `LlmResult`. [streams_history](../../src/adapter.rs#L201-L214) enables request uploads from `RecordFeed`. [streams_response](../../src/model_api/responses_backend.rs#L137-L142) identifies Codex internally. Neither publishes text to the terminal. [Timeout settings](../../docs/host-profile-settings.md) do not enable streaming. |
| Chat and Anthropic | [ModelAdapter](../../src/adapter.rs#L445-L471) and [AnthropicBackend](../../src/model_api/anthropic_backend.rs#L50-L65) await a complete response. Vendored [Chat](../../vendor/serdes-ai-models/src/openai/chat.rs#L640-L683) and [Messages](../../vendor/serdes-ai-models/src/anthropic/model.rs#L899-L945) use nonstreaming JSON on `request_records`. Their separate `request_stream_shared` methods select real parsers but take resident shared history. |
| OpenAI Responses | [request_records](../../vendor/serdes-ai-models/src/openai/responses.rs#L1373-L1419) builds a nonstreaming request. Even [request_stream_shared](../../vendor/serdes-ai-models/src/openai/responses.rs#L1432-L1458) waits for `request_shared` and then iterates completed parts. It needs an actual incremental decoder. |
| Codex Responses | [Registration](../../src/model_api/registry.rs#L385-L403) selects `codex_http()`. The [client](../../vendor/serdes-ai-responses/src/client/mod.rs#L1107-L1159) sets `stream: true`, collects SSE events, checks the terminal result and folds them. [ResponsesBackend](../../src/model_api/responses_backend.rs#L78-L98) receives the folded response. Production does not use the generic WebSocket path here. |

### Proposed worker change

Add an opt-in typed preview sink to the existing request path, through the gateway, backend decorators and transport, while retaining the authoritative final result. First extend Chat's record-feed path for compatible Glimmer fixtures. Observe validated Codex events during the existing HTTP fold. Use the Messages parser with a record feed and implement genuine OpenAI Responses SSE parsing before advertising those routes. Keep an explicit per-route capability `rounds | incremental` and a user-visible reason where unsupported. Never fake streaming by splitting finished text. Preserve headless output, pinned uploads, response caps, deadlines, cancellation, retry classification, usage accounting and tool lifecycle. If vendor changes are needed, update [patch provenance](../../PATCHES.md) and direct vendor tests.

Emit bounded versioned stderr JSONL `Preview | Reset | Gap | Committed` alongside validated round events. Include request ID, sequence, session/branch when assigned, turn, attempt, round, transport try, source, field, optional call ID and half-open UTF-8 byte range. A preview is provisional until persisted. Reset the failed try on [transport reissue](../../src/agent/stream_retry.rs#L51-L110), truncated first completion, refusal or cancellation. Match `history.page` coordinates on commit and replace provisional ranges even if the stored body is a digest. Never execute partial calls. Never display private reasoning, raw provider frames or partial tool arguments. Only emit public text and permitted readable thinking after cross-chunk redaction. Withhold a field if safe incremental release cannot be proved.

Bound decoder and event queues by count and bytes. Coalesce dirty ranges, signal gaps and reserve capacity for exit and failures. Do not let slow rendering extend a lease or stall cancellation. Honor the [separate 1 MiB text plus thinking and 1 MiB argument limits](../../src/limits.rs#L7-L11) and [configured result cap](../../src/agent/emission.rs). Keep stdout compact. Reconcile on exit rather than appending summary text again.

**Acceptance and evidence.** Inspect timestamped synthetic wire events, stderr and rendered frames on both sides of the barrier, then reopen and see exactly one saved answer. Drop a connection after partial text and a partial tool call. Show retraction, retry notice, no tool effect and one accepted result. Check split sensitive strings and UTF-8, invalid lifecycle, slow consumer, interrupted and exhausted retries, and replay without fabricated progress. Extend [retry cases](../../src/model_api/responses_backend/stream_retry_tests.rs), [reasoning redaction](../../tests/transcript_reasoning.rs) and [live versus durable results](../../tests/transcript_cli.rs#L249). Publish the measured support table, marking unverified routes explicitly.

## reader: Read bounded history with replaceable Markdown, tool details and safe links

Depends on: stream, compose

A reader comparing code across turns should stay on the same source line while the next turn arrives. A limit on the number of turns fails when one result spans thousands of screens. Bound bytes and rendered rows together.

**First failing demonstration.** Use a real worker store with a long single line, an oversized retained tool result, a digest, failed and refused calls and a fork. Scroll both ways while a new response arrives. Resize through wide and narrow widths, open a disclosure above the anchor, switch chats, return and cross rollover. Split a grapheme, fence and terminal control sequence at page edges. Record the first visible source byte, displayed row and peak memory in both processes before implementing the cache.

### Window and folding

Drive a reader plugin from `history.page` slices with stable source ID, branch, attempt, round, field and byte range. [Full transcript JSON](../../src/transcript/lookback.rs#L204) cannot substitute for paging. Keep visible rows with bounded lookahead on each side. Start tests with 64 KiB pages and a 1 MiB text and layout budget plus the fixed terminal grid. Set separate explicit limits for unfinished parser state, queued events and inactive chats. Charge spans, links, wrap maps, folds and layout metadata. Evict the opposite edge on prefetch. Keep anchors instead of pages for inactive chats. Prove the bounds on longer histories and one result exceeding the budget.

Page Up/Down move by measured rows. Home and End in the reader, global Ctrl+Home/Ctrl+End and History actions reach the oldest available text or live tail. Anchor `(source, byte, screen_row)` through reflow, append and preview replacement. Show New output away from the tail. End resumes following. Preserve the current page on a stale cursor and offer reload. Label unavailable, truncated or digested results. Reconcile provisional ranges, copied rounds and replay without duplicates.

Use Ctrl+T for folded by default, hidden or expanded readable thinking per chat. Enter opens one folded turn without changing generation. Group adjacent calls with names, count, failures and refusals visible. Open a group and then a call to see available arguments and results. Support expand and collapse all via a default plus bounded exceptions. Move a hidden anchor to its header and restore it when reopened. A replacement inline view controls both measurement and paint.

### Display and link contract

Keep one safe path from untrusted text to cells for the reader, bar and panels. Register role templates and a replaceable `Formatter::format(slice, checkpoint, budget) -> Spans` with source offsets. Interpolate typed spans once. Swap assistant Markdown for plain text without changing navigation, storage or the terminal. Render paragraphs, headings, lists, emphasis, inline and fenced code, links and quotes. Preserve indentation, define tab stops and support code wrapping or horizontal movement. Bound nesting and unfinished tokens. Carry parser checkpoints across adjacent pages. Start in plain text at an unknown mid-block position until a trusted boundary. Treat HTML, tool text and arguments as inert. Fetch no resources.

Neutralize control strings, OSC clipboard and hyperlink sequences, escapes, directional overrides and carriage returns before painting. Preserve source positions and keep outgoing prompt bytes separate. Use one grapheme and width policy for wrapping, cursor placement, selection and hit testing. Test combining marks, CJK, joined emoji, oversized clusters and long URLs. Show a marked replacement when a cluster exceeds the budget. Never split a wide cell at the margin.

Represent validated absolute HTTP(S) destinations as typed links. Reject controls, credentials, misleading encodings and other schemes. Expose the full destination before explicit activation. Keyboard and mouse share a confirmation with Cancel focused. Use a platform opener with argument values only, never a shell. On remote or unsupported terminals offer visible URL text and explicit copy. Only the terminal adapter may emit balanced OSC 8 for approved links when supported and consistent with confirmation policy. No automatic opens, clipboard writes or trusting incoming OSC 8.

**Accept by watching.** Inspect formatted and plain versions of the same pages, narrow tool details and a moving live tail while detached. Show a permitted link wrapping across lines, keyboard activation and a rejected link that stays text. Verify no clipboard, network or opener effect on paint. Compare the memory trace, source anchors and reopened text after retry, resize and rollover with [saved results](../../tests/transcript_cli.rs#L249) and [rollover examples](../../tests/journal_rollover.rs).

## status: Configure the status bar and show scoped context, Git and system readings

Depends on: history, profiles, compose

The user needs to know how much room the next prompt has and which workspace it will affect. Summing billing counters gives a misleading answer. A terminal repaint must never start Git, call a model or read the disk synchronously.

**Fail first.** Reproduce the [two-call telemetry example](../../tests/telemetry.rs#L143-L151) through a compiled loopback worker. Each call has 100 normalized input tokens. The turn total is 200. Require `last input 100 · limit ?` when only the final successful call is known, or `ctx ?` when it is unknown. Reject a display that implies 200 tokens of retained context. Exercise missing counters, replay, compaction, a smaller model, a stale branch and a late reply after switching workspaces. Inspect the actual bar after each step.

### What context means

[ModelCall](../../src/telemetry.rs#L67-L94) describes individual attempts. [Agent telemetry](../../src/agent/telemetry.rs#L123-L160) can normalize reported input with cache data. `request_token_estimate` describes a past send. [Estimator version 2](../../src/telemetry/bounds.rs#L5-L10) persists no request bound, and [resolved settings](../../src/settings/mod.rs#L35-L66) omit the context limit. [Chat](../../src/profile/chat.rs#L278) accepts an optional configured limit. [Codex](../../src/profile/codex.rs#L84-L90) requires a positive one. Do not substitute output caps, advertised model capacity, history bytes or summed usage.

Implement read-only worker `context.get(session, branch, revision, target, overrides, draft?) -> {basis, estimated_input, configured_limit, output_reserve, terminal_reserve, margin, includes_draft, as_of}`. Reuse [admission](../../src/agent/request_budget/baseline.rs#L110-L166), the same projected messages, tool declarations and calibrated basis. Report unknown terms independently. If computing a faithful projection would require a model call, compaction, credential access or a store mutation, report unavailable instead. Show an explicitly labeled estimate in tokens, with reserves and draft inclusion in details. Refresh after turn, model, branch or policy change. Debounce draft updates if supported. Reject stale revisions and invalidate observations on [route change](../../tests/request_calibration.rs). Verify the estimate against the next unchanged send, including a cold start, without claiming it is provider usage.

### Sources and presentation

Register the bar, field formatters, data sources, settings dialog and actions as plugins. Bind `Field<T>(id, label, SourceId<T>, format)` before erasure. Inject scoped `Source<T>` with permission and refresh policy. Share one read per scope between the preview, active bar and other fields. Subscribe only while visible. Cancel superseded reads and discard late results. Render fresh, stale with age, unknown with reason, denied with old values removed and failed with details.

The default order below the prompt is the first six entries. Each measurement needs a specific owner:

| Field | Source and invalidation |
| --- | --- |
| Directory | Verified `--cwd` or resumed pinned workspace. Shorten the label and offer full details. Block dispatch on unresolved identity. |
| Git branch | Bounded Git read on open, focus, HEAD change or turn end. Distinguish detached, unborn and outside a repository. |
| Disk free | Execution workspace volume. On Unix use checked `statvfs` available blocks times fragment size. Display GiB. Resample off-thread on volume change and periodically. |
| Memory | Execution system used/total. Propose Linux `MemTotal` minus `MemAvailable`, macOS `hw.memsize` and approximate active, wired and compressed pages times page size. Explain accounting and keep container limits separate. [Process RSS](../../src/memory_profile/sample.rs#L6-L14) cannot supply this. |
| Context | Worker projection above, scoped to session, branch, route, settings and draft revision. |
| Worktrees | Count complete records including main from `git worktree list --porcelain -z`. Refresh on repository change, invalidation or request. Reject partial results. |
| Optional fields | Session label or ID, resolved next model, runner mode, confirmed turn and attempt, following state, waiting count and current palette chord. Use reducer, worker and binding events. Separate permissions from idle mode and pending work from active work. |

**Acceptance.** Ctrl+K → Configure status bar enumerates registered fields. Space toggles, Ctrl+Up/Down or Shift+Up/Down reorders, D restores defaults and R resets the draft. Preview wraps between fields in saved order using the same measured spans. Enter saves across chats and restarts with a revision check. Escape discards. Removed fields remain identifiable as unavailable. Never let wrapping hide the composer.

**Demo.** Add a volume label using the disk sample. Show both changing together with one observed acquisition and no extra probe on redraw. Switch directories mid-read and deny access. Inspect both fields after the late result. Compare system and Git values to independent measurements on each OS. Supply a narrow resize sequence, preference conflict and the telemetry comparison with the next worker request.

## worktrees: Inspect Git worktrees and explain when removal would lose work

Depends on: status

A branch can be pushed and still be unmerged. A clean tracked diff can coexist with ignored files that matter to the user. Offer an inspection and removal **dry run** from chat. Ship inspection and dry run only. Defer deletion until a separately approved operation can exclude concurrent changes.

**Write the refusal examples first.** In disposable Git repositories create main, current, locked, detached, dirty, untracked and ignored-only worktrees. Include spaces and unusual path characters, a local upstream containing an unmerged tip and a named target containing a different tip. Add an active session, a paused queue and a worktree whose owner is unknown. Change the branch tip, target, path identity, files or queue between preview and confirmation. Compare contents, refs and worktree inventory before and after every action.

### Inspection contract

Register a Worktrees command, searchable shared picker, detail panel and Cancel-first confirmation. Inject the same read-only Git source used by the bar. Run fixed arguments without a shell in explicitly authorized repositories. Disable prompts, optional writes, external helpers and network access. Bound time, bytes and concurrency. Use [Git worktree porcelain](https://git-scm.com/docs/git-worktree) with NUL termination. Never parse display columns. A partial listing is unavailable. Keep expensive file and ancestry checks off the bar refresh path.

Return `WorktreeFacts { repo_id, tree_id, path, branch, head, upstream, target, files, ownership, activity, observed_at }`. Preserve unknowns. Filter by path, branch and status. Show repository, current/main, lock, tracked changes, untracked and ignored contents at risk, session and queue use, ahead state and observation age. Label upstream evidence as local and potentially stale. Show “merged into” only after [ancestry verification](https://git-scm.com/docs/git-merge-base) of the exact tip against a named target revision. Never infer merge from push or treat local knowledge as a remote check.

Display creation, last write and last used separately, with source and coverage. Use recorded events only. A workspace read counts as observed session use without changing the last write. A directory timestamp cannot prove creation or inactivity. Show unknown if coverage is absent. Keep an observed session association distinct from exclusive ownership.

### Acceptance and evidence

Selecting an entry opens a dry run with path, branch, HEAD, target, blocking reasons and Cancel focused. Escape returns unchanged. Recheck facts on confirmation. Show what would happen and leave the real list intact. Refuse changed, incomplete, stale, ambiguous, outside-scope, main, current, locked, active, queued, detached, dirty, unmerged or locally valuable trees. Treat untracked and ignored files as at risk. Never force removal, delete a branch, prune, fetch, clean or reset.

If actual removal is later authorized, require a separate permission and explicit action. Bind the preview to repository and filesystem identity, path, branch, tip, named target and ownership revision. Refresh all facts immediately before acting. A check followed by an unguarded command leaves a race. Keep removal unavailable unless concurrent writes and ownership changes can be excluded through the operation. Surface Git errors rather than claiming success.

Inspect a pushed-only row beside a verified merge, a read-only use updating last used, a blocked ignored-file preview and a switch from eligible to blocked after a queue change. Show a successful **dry run** on an isolated known-clean fixture and unchanged files and refs after returning. Include the narrow screen and the non-repository state.

## terminals: Verify raw-mode copy and paste across iTerm2, Konsole, SSH and nested tmux

Depends on: reader, worktrees

A captured pane cannot tell us whether a mouse selection reached the local desktop clipboard. Exercise actual macOS iTerm2 and Kubuntu Konsole. Separate desktop shortcuts, terminal input bytes, SSH forwarding, tmux copy buffers and edits in the application. Start the first experiment as soon as the terminal host can draw. Repeat after integration. No platform result has been measured yet.

**Fail first.** Use synthetic text only. In a disposable terminal compare an ordinary shell, a raw input probe and the stock chat process with the same selection and paste. Record the first boundary where bytes or selection differ. Convert a reproduced failure to a deterministic PTY example before changing the input decoder. Keep the program in raw mode while testing. A cooked-mode success does not resolve a raw-mode problem.

### Experiment matrix

Run every row from each desktop. Use authorized test systems only. Publish roles and versions, never machine identities or connection strings. Start with default profiles, then vary one setting at a time.

| Path | macOS iTerm2 | Kubuntu Konsole | Observation to isolate |
| --- | --- | --- | --- |
| Direct local | Cmd+C and Cmd+V | Ctrl+Shift+C and Ctrl+Shift+V, then primary selection and middle click | Native selection, menu paste and bracket markers with mouse reporting off and on |
| Local tmux | Native selection and tmux copy mode | Repeat both, including primary selection | Compare local clipboard to tmux buffer and paste-buffer with bracketed paste |
| SSH with PTY, no tmux | Local desktop to remote chat | Local desktop to remote chat | Compare local and remote synthetic byte counts, newlines and resize propagation |
| SSH then remote tmux | Remote copy mode and local paste | Same, including Shift selection override | Determine whether copy stays in the remote buffer and whether paste remains one edit |
| Local tmux then SSH | Outer prefix and desktop shortcuts | Outer prefix and desktop shortcuts | Locate intercepted chords and distinguish local from remote selection |
| Local tmux → SSH → remote tmux | Exercise outer and inner copy modes separately | Exercise both buffers and desktop clipboard | Test prefix forwarding, separate mouse settings, paste wrapping, passthrough denied and explicitly enabled in isolation |

Use isolated [tmux servers](https://man.openbsd.org/tmux). For iTerm2 test the configured Option or modifier override for mouse reporting. On Konsole test Shift-drag, desktop clipboard versus primary selection and both Wayland and X11 where available. Treat these as experiments because bindings and desktop policy vary. Record terminal and tmux versions, terminal type, locale, geometry, bracketed paste, extended keyboard mode, application and tmux mouse settings, clipboard policy, passthrough and prefix at each layer. Try native drag, the emulator's selection override, keyboard copy, tmux copy-mode selection and explicit application copy. Compare wrapped prose and code pasted into a clean local editor with expected text, including line breaks. Then paste back into the composer over a selection. Never read an existing clipboard or modify global terminal, SSH or tmux settings.

### Fixes and acceptance

Keep terminal escapes in one adapter with an RAII guard. Compare [termios](https://man7.org/linux/man-pages/man3/termios.3.html) flags such as ICANON, ECHO, ISIG and IXON before, during and after raw mode. Enter raw mode after binding validation. Save and restore termios, cursor, alternate screen, bracketed paste, mouse and keyboard modes on normal exit, errors, unwind and handled signals. Test suspend/resume and partial initialization. Provide recovery instructions after uncatchable termination. Raw input can deliver Ctrl+C as a byte rather than a signal. Separate desktop Copy, explicit selection copy, Cancel turn and exit. Compare Ctrl+S/Q flow control, Ctrl+Alt+Q, Ctrl+Up, Shift+Enter, Ctrl+Enter and Escape at each layer. Provide palette actions and remappable alternatives for collisions.

Default to native selection where possible. Offer a switch to release mouse capture, copy visible text or selected source without gutters and a plain selectable view. Require explicit user action for any clipboard write. Keep OSC 52 off unless the user enables a bounded, supported copy path. Never read the clipboard through terminal queries or relay control sequences from messages. Test allowed and denied clipboard forwarding and OSC 8 links separately. If a remote clipboard path is unavailable, show how to use local selection or the correct tmux buffer. Do not silently write to a different desktop.

Feed split bracket boundaries, CRLF, trailing newline, tabs, combining characters, wide emoji, long logs, literal marker text, pasted control chords and slow chunks. Confirm exactly one edit, correct inline block, no premature send and the intended bytes on explicit submission. If the terminal strips framing, a raw Enter can be indistinguishable from a pasted newline. Demonstrate a safe explicit paste mode with a separate finish action. Do not rely on inter-key timing. Handle missing end markers, disconnect and oversized input without dispatching a suffix.

### Inspection and final workload

Provide repeatable scripts using absolute binary paths and isolated fixtures. A headless run must drive production layout and input and export sanitized numbered cell grids, styles, cursor and images. A PTY run must feed real bytes, resize, decode the terminal output and verify restoration. In tmux drive the binary using `send-keys`, bracketed `paste-buffer`, `resize-window` and `capture-pane -p -e` on an isolated socket. Keep actual terminal screenshots for desktop selection and links. Make the text, images, inputs, observations and expected differences available for AI inspection. Inspect 120×40, 80×24 and 40×12, including the smallest usable layout. Record pass, failure, usable alternative or unavailable per matrix cell. Never credit synthetic injection as evidence of a desktop gesture.

After the offline suite and both-direction loopback switching tests, complete the following in order with explicit permission. Keep live account panels and raw traffic out of all capture. Use a clean synthetic discussion for each destination.

1. **Glimmer first.** Have the operator select the existing Glimmer profile. Verify resolution and timeout compatibility without printing private settings. Use the authorized connection as provided. Do not create a tunnel or alter the profile to bypass [conflicting timeouts](../../src/profile/host.rs#L12-L44). Send, inspect actual response timing, queue a paste, switch chats, reopen by name, reflow a long reply and compare status and Git facts. Record the observed listing and stream capabilities. If unavailable, leave the live gate open.
2. **User-assisted Codex last.** Ask the operator to complete the [supported sign-in](../../docs/local-oauth.md) privately. Never collect credentials or device codes. Verify supported model selection or the explicit unsupported state, one turn, continuation, cancellation and history consent. Record only sanitized observations. Stop on account, permission or quota failure without switching services. A missing user step remains unverified.

Deliver operator documentation covering launch, bindings, permissions, limitations, copy routes, recovery and evidence for the full workflow. The same candidate must still run the ordinary headless worker. Report all remaining platform or provider gaps before claiming completion.
