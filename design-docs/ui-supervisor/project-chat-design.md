# Project chat: a local workbench for llxprt-chat

Proposed for review. Scope: one local UI, compiled Rust plugins, existing worker CLI and native session store. Start with a real checkout and real conversations. No daemon, sandbox dependency, remote transport, automatic directory creation, tool framework or agent scheduler in the first release. See the [roadmap](project-chat-roadmap.md) for later horizons.

## User journey and first usable cut

Open a checkout with the usual launch arguments. Choose **Projects** from the palette. Adopt the current chat as coordinator of a named project, create a second chat for a change, and return to the coordinator without losing a draft. The first cut can do this in one directory with today's serialized turns. Reuse existing worker sessions, including a fresh ID before the first turn; don't migrate Classic transcripts implicitly.

```text
 Projects             Sessions · llxprt-code-rs     / filter    Current
 ▾ llxprt-code-rs     Coordinator    Review plan       idle        2m
   Coordinator        Implementation Panel clipping   queued      now
   Sessions           -------------------------------------------------
 ▸ Compiler           llxprt-code-rs / Review plan · branch-2 · profile · tools
                      Conversation
                      > draft
```

- Project activation opens Coordinator; expand/collapse is separate. Coordinator is one pinned member, not a second conversation or a process. With none, offer **Use current**, **New**, **Choose existing**, or **Later**. Confirm replacement. Never transfer transcript, queued work or permissions. Keep the predecessor searchable. Small projects can use direct chats only.
- Sessions opens a compact searchable top region. Arrows and typing filter without changing the send target. Enter opens the selected chat below, keeps the list available and focuses the composer. Esc from the list dismisses it and restores prior focus; activating Coordinator gives Chat the remaining height. Names are not IDs. Always label the list scope and composer destination separately. On narrow screens reuse the collection as a full-screen picker. Preserve standalone chat by hiding Projects.
- Search by name, role and attached directory; global quick switch includes archived results on request. Use the reader for transcript search separately. Current/Archived describes relevance. Idle/Queued/Running/Interrupted describes execution. Unread/Failed/Needs input describes attention. Don't infer completion from silence. Keep live or attention-bearing archived rows discoverable. Reassign or clear the coordinator before archiving it.

## Composition and ownership

Extend `llxprt-chat/src/host/registry.rs` and `ui/view.rs`, not a competing registry. Split application composition out of `chat/plugins.rs`. A compiled contribution registers stable identifiers, typed view data, commands, focus targets, size constraints and placement defaults. A mount has a separate instance ID. Validate duplicate IDs, chords, missing mounts and invalid dependencies before effects. No dynamic ABI or manifest DSL.

| Owner | Owns | Does not own |
| --- | --- | --- |
| Shell | ordered regions, clipping, focus, modal stack, rendering and command routing | session selection policy, worker or project state |
| Shared UI | viewport, list/search, editor, forms, confirmations, keyboard/mouse and accessibility hints | decisions based on titles, translated strings, provider names or paths |
| Plugins | local presentation state, projections and typed intents | sibling mutation, terminal loop or worker lifetime |
| Local application services | catalog, activation, profile resolution, queue and dispatch | grid, window geometry or persisted transcript content |
| Worker | session history, workspace validation, profile/connection authority, actual tools and turn | project navigation, parent-child dispatch or service process |

Use ordered left, top, content, right and bottom collections. First preset mounts left/top/content only. Allocate Chat a minimum, collapse optional regions before losing the editor, clip even wide glyphs and translate pointer coordinates once. Input: top modal first, then explicitly reserved shell commands, then focused control; never send a browser key to the composer. Restore focus by instance, not row number. A disappearing mount has a defined fallback. Render overlays last. Extract Chat's title, reader, queue, composer and contextual status together out of `screen/mod.rs`. Accept a transitional adapter for the existing chat reducer, not a public `&mut AppState` panel API.

One shared collection owns selection by stable key, filtering, measured paging, scrolling, empty/error/loading states and activation. In particular `chat/controls.rs::PickerData::filtered` currently branches on the title `Sessions` and an `Unavailable:` hint. Replace these tests with typed scope/availability and search fields supplied by the feature. Migrate the existing picker and navigation consumers before broad cleanup. Dialogs and panels share controls, not a separate event loop each. Localize labels at rendering, never use text as behavior. Require tests with changed labels.

## Catalog, profiles and requests

Keep a versioned local catalog beside UI preferences, not inside the checkout. Use existing locked/atomic preferences conventions, bounded reads and conflict detection; reject unknown versions without overwriting. A project has an opaque ID, name, optional description, attached workspace references, optional default and coordinator profile references, optional coordinator member and last opened member. A member has session ID, directory reference, relevance and optional named profile choice. Use existing session labels. Allow membership in one project initially; explicit reassignment only while idle. Multiple projects can attach the same directory. List only explicit members; offer candidate sessions for import based on verified workspace. Detaching never deletes files, worktrees or transcripts. Missing storage is distinct from an unsent draft. Catalog updates must not replay turns on restart.

- Generate the usual opaque worker session ID before first submission. Do not encode project names in provider-visible keys. Keep a local unsent entry until first confirmed turn. Hide/switch restores `ChatSnapshot` data and reader anchor; history pages are evictable. Don't promise restart recovery of unsubmitted text. Preserve direct `--cwd`, `--session` and `--continue` behavior outside project navigation.
- New chat profile: explicit selection, then **new coordinator only** coordinator default, then project default, then named launch profile, otherwise unbound. Show source in the creation form. Store the resolved **name**, not floating inheritance or secrets. Adopting an existing session keeps its own binding; if unknown, ask rather than infer from history. Changing defaults never rebinds existing sessions. A transient edit is session-local and not persisted as a named profile. Missing or changed saved definitions must be visible; require confirmation before accepting a changed revision, or reselect if unavailable. Keep drafting possible.
- At enqueue freeze the resolved `FrozenBinding` (including revision/overrides), request ID, session, conversation branch, verified workspace reference and tool ceiling. A later profile switch affects only future submissions. Never silently substitute a deleted profile or newer configuration for queued work. If a frozen binding cannot be honored, pause with an actionable reason. Profile choice never grants tools. Newly attached sessions default to tools off; no implicit inheritance of elevated mode. Preserve explicit direct-launch semantics. Revalidate at dispatch: permissions may shrink, never grow.
- Directory attachment is not an authority grant. Verify workspace identity on activation and dispatch; never silently retarget a pinned session. The first cut rejects other directories visibly until binding is implemented. Replace `app/turns.rs` launch cwd/session fallbacks and foreground completion lookup for project work. Route results, late history, progress, cancel and prompts by request owner and generation. A Git branch is not a worker conversation branch. One in-flight turn per session, initially one overall. Later allow two independent turns, serialize potentially conflicting writers to the same workspace and explain queue reasons. Warn at exit: closing a panel is not cancellation; this phase does not survive UI termination.

## Coordinator capability boundary

**First:** no extra tools or automatic context. A human can create, name and launch a member via the same command handlers used by Projects. **Next:** offer an explicit preview of a bounded, time-stamped project summary (member labels, state, approved directory aliases, selected excerpts). Share only on request. No hidden sibling transcripts, raw credentials or implied permission to act.

**Then:** the coordinator proposes a named assignment with a goal, approved workspace alias, profile preference and tool ceiling. Show a structured review; editing, declining or cancellation cannot dispatch. On confirmation the application service records a unique operation ID, creates a member, applies its label through existing preferences, and invokes the normal CLI turn through the bridge with the new session ID and binding. Return a receipt immediately; completion updates the child, not the coordinator transcript. Deduplicate the operation across retries, reconcile uncertain outcomes before retrying and prevent recursive delegation by default. Human and coordinator paths share the same service. A suggested command in prose is never executable authority. This is local, user-approved delegation, not unattended orchestration.

Do not give a model general shell access just to launch a chat, or spawn a nested CLI that bypasses admission, ownership and cancellation. Start with a human-reviewed proposal form; if real tool calling becomes necessary, add only a narrowly scoped adapter to these commands after reviewing the worker/tool boundary. A future daemon or sandbox can replace the execution adapter without changing panels.

## Review gates

P1 and P2 can start together. P3 needs both. P4 and P5 follow P3 independently. P6 needs P5, P7 needs P4 and P5, P8 needs P4, P9 needs P7 and P8, and P10 needs P6 and P9. Use Rust tests driving production reducers, memory grids and loopback workers; no live model required for automated tests. Scope existing open work on profiles, sessions and terminal behavior by verifying the checked-out code, not by assuming issue closure.

### P1 — Mount Chat in a clipped plugin host

Extract Chat behind a mount and move composition to startup. Extend typed slots and validation. Keep a single focus path, local coordinates, modal restoration and deterministic narrow layouts. No new worker protocol.

- Render standalone Chat, inset Chat, and a dummy-only host without feature branches in the shell.
- Exercise resize, mouse offsets, wide glyph clipping, modal dismissal and unchanged standalone composer/queue behavior.

### P2 — Share collection, input and focus behavior across plugins

Extract shared controls below chat. Replace title/hint tests with typed row availability, search keys and scope; migrate the existing session picker first. Reuse editor, viewport, form and confirmation controls. No second window framework.

- Test reordered results, stale refresh, localized labels, empty/error states, keyboard paging, pointer activation and Esc restoring the exact draft caret.
- Demonstrate the same collection in a dialog and an embedded rectangle without duplicate input loops.

### P3 — Ship the first Projects / Coordinator / Sessions view

Use the real existing worker session list for the launch directory. Register Projects left, Sessions top and Chat below. Offer a named local project, designate the current or another existing chat, and create/select a second member. Persist the minimal versioned membership and coordinator pointer. Reuse current serialized dispatch and launch profile; show these limits. Until profile isolation lands, require the same visible binding across members; refuse incompatible bindings rather than silently switching models. No other-directory sends yet.

- With two real same-directory sessions, filter without retargeting, activate with Enter, switch back to Coordinator, restore draft/anchor and reopen after restart with the right coordinator ID.
- Verify no extra turn on selection, no cross-directory activation, narrow picker fallback and no forcing Projects on standalone users.

### P4 — Assign and freeze per-session and coordinator profiles

Add project and coordinator creation defaults with explicit selection and visible provenance. Preserve existing bindings on adoption. Extend snapshots and catalog references; reuse profile resolution and the frozen queue. Keep tool authority separate.

- Prove default changes affect new sessions only, different coordinator/member profiles survive switches and clean restart, and a transient override stays local.
- Exercise deleted/changed profile, queued revision mismatch, unbound drafting and non-escalation of tools.

### P5 — Bind projects to verified local directories and request owners

Expand the catalog to multiple named projects and explicitly attached local directories. Import existing sessions by verified identity, not path prefix. Bind all probes, history, dispatch, queues, completion and cancellation to the originating session and request. Keep serialized execution for this slice.

- Test two fresh sessions, two directories, replaced directory, stale history, failure and switching during a live turn. No fallback to the initial cwd, launch session or foreground profile.
- Restart restores membership, never reruns a prompt. Detach cannot delete attached data. Reject corrupt or newer catalog writes safely.

### P6 — Search and organize current, archived and attention-bearing sessions

Implement global quick switch and local filters over bounded metadata. Separate relevance from execution and attention. Share one summary query and collection behavior across palette and panels. Preserve explicit activation.

- Find duplicate labels in separate projects and archived matches by role/directory. Preserve selection through refresh, expose unread/error items and keep urgent archived work reachable.
- Reassignment is explicit before coordinator archival. No transcript scan, worker launch, cancellation or directory deletion during browsing.

### P7 — Run independent chats concurrently with bounded memory

Allow two independent active turns under a configurable local cap. Serialize per session and conflicting workspace writers. Route completion, queues and cancellation by request identity; retain bounded updates and evict inactive pages.

- Start A, queue A2, switch to B, run B concurrently, interleave events, cancel B and verify only A2 drains in A. Repeat with late results after unmount and uncertain completion.
- Show queue reasons, no background focus theft, explicit quit warning and zero idle workers per inactive session.

### P8 — Share a bounded project brief with the coordinator

Add an explicit preview/share action for selected project metadata and user-selected material. Use the existing composer path. No new tools, silent prompt injection, workspace grants or automatic sibling transcript access.

- Show source, freshness, omissions and target; cancel leaves the draft untouched. Bound size, exclude secrets and unselected data and invalidate preview if the target changes.
- Test that sharing is distinct from sending and from permission to launch work.

### P9 — Launch a named child session from a reviewed coordinator assignment

Use one application-level command for manual and coordinator-proposed assignments. Review goal, destination, profile and permissions. On confirmation create a named member, dispatch via the existing CLI bridge and return a tracking receipt without blocking the coordinator. No arbitrary shell execution or new general-purpose worker subsystem.

- Test rejection, editing, duplicate confirmation, uncertain completion, child failure, cancellation and recursive delegation denial. Never duplicate work or promote permissions.
- Continue chatting with the coordinator while the child runs. Verify ownership, naming, status and recovery of the operation record without automatic replay.

### P10 — Prove extensibility and run the local adoption trial

Register a sample read-only panel in tests alongside left, top and secondary side mounts without changing Chat or the shell renderer. Exercise two projects, a coordinator, direct chat, a queued turn, delegation and a failed turn on the intended workflow. Document the local-only limitations and rollback to standalone chat.

- Record hardware, workload, idle/peak UI RSS, child RSS separately, switch latency and retained memory after cycling 100 sessions. Compare standalone Rust and Classic where available. Report missing baselines, not invented numbers.
- Verify no worker per idle session, no eager transcript loading, no repeated control logic and no live transcript loss on ordinary switching. Document remaining adoption blockers before recommending replacement.
