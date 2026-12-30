# Project runtime V1 · implementation plan

[Coordination issue #567](https://github.com/vybestack/llxprt-code-rs/issues/567) · [Architecture](../../design-docs/ui-supervisor/project-v1.html) · [Technical proposal](../../design-docs/ui-supervisor/project-v1-technical.html)

**Not a batch assignment.** This is a design and a sequence of independent review decisions. Start only the specific child named by the maintainer. Do not implement this file top to bottom. An assignment to the parent is a request to coordinate, not to code.

## Design contract

Prove the runtime with scripts first. Chat is the primary human client, never the owner of work. A user can close every client while work continues, reconnect, and later have zero idle llxprt processes. No project, SQLite, Chat or ACP dependency in the ordinary worker.

```text
scripts → llxprt-project CLI ─┐
                              ├→ project library → private local catalog + queue
Chat (R7 only) ───────────────┘                         │
                                   one active runner per user / host
                                       ├→ llxprt-env: reserve and verify capacity
                                       └→ one CLI process per admitted turn
                                            └→ authoritative native journal
```

* **Input:** `--prompt` uses its argument; unframed stdin remains one UTF-8 prompt through EOF, including blank lines, CRLF and JSON-looking text. Proposed `--jsonl` alone opts into records. A flushed LF after `{"prompt":"first line\nsecond line"}` starts work without EOF. Later `{"id":"n1","nudge":"check the width too"}` steers that turn at a safe boundary. No second prompt, no extra control descriptors. Plain streaming EOF closes input; premature EOF on an explicitly managed owner stream cancels work. Final output ends the process even with the writer open.
* **Organization:** a project has stable order, a designated coordinator session and ordinary members. A session does not allocate a checkout or process. Separate membership, activity and attention. Freeze profile revision, branch lineage, workspace identity and maximum authority on submit. Never promote a project on activity. Protect sensitive catalog payloads and bounded observation windows; never duplicate the full journal or bypass its lock.
* **Lifecycle:** durable receipt before execution. One writer per session; one owner across projects while work can progress. Dispatch is a one-way boundary: if a provider or tool may have run, reconcile and pause on uncertainty, never automatically replay. A queued instruction, a nudge, cancellation and client detach are four different actions. No autonomous coordinator wakeups.
* **Resources:** the environment layer owns inventory, limits, reservations and quarantine independently of sessions. Managed tool use requires verified isolation. No silent host fallback, recursive launches, checkout creation by default or cleanup of user resources. GPU exclusivity is V1 policy, not an API assumption. Cap active work, waiting bytes, tool calls, wall time, writers and aggregate delegation.
* **Scope:** single host, local filesystem, macOS/Linux. The future binary name is tracked by #566; use the installed name until it lands. MCP and Exa (#564/#565) belong to the CLI tool registry, not the project layer. No ACP, remote fleet, editor protocol or workflow engine in this plan. #552 is the prior Chat trial, not a prerequisite for R1–R6. Do not merge that branch or duplicate its scheduler assumptions. Reconcile overlapping #557–#562 at R7 review.

## Dispatch and review rules

1. The parent tracks **one current authorization**. A native dependency being clear is necessary, never sufficient. A maintainer issues a written start for one child and names its owner and base SHA. No recursive issue processing, sibling assignments, bulk PR or automatic handoff.
2. One child targets one independently useful PR. Before code, post the proposed paths, negative test, user-visible demo and exclusions on that issue. If a prerequisite is missing or the change cannot fit, stop and ask for a scope decision. No stub-only PRs or hidden groundwork for later children.
3. Start with a failing Rust behavioral test (#517/#518), then implement and document the command a reviewer can run. Use isolated scratch data and a deterministic provider fixture; exercise real binaries and process boundaries. No paid account, personal history or UI needed for R1–R6. Run format, warning-denied Clippy and locked offline tests for affected manifests. Record before/after footprint for new runtime costs.
4. Link one child only. Supply a row per criterion: test name, command, observed result and evidence at the PR SHA. Include negative cases, process/lease cleanup, known limitations, and out-of-scope diff check. A skipped prerequisite is **blocked**, not passed. No edits to acceptance criteria to fit the implementation. No auto-merge or auto-close of the parent or siblings.
5. **Stop after submitting evidence.** A reviewer other than the implementer reruns the demo and negatives on the proposed SHA. Maintainer records accept/rework, merge SHA and explicit next authorization. A merge, issue closure, green CI, comment by the implementer or cleared dependency does not authorize more work. R6 requires a recorded headless sign-off before any Chat integration.

## Review queue

| Slice | Independently reviewable result | Requires |
| --- | --- | --- |
| [R1 · #568](https://github.com/vybestack/llxprt-code-rs/issues/568) | Steer one standalone CLI turn with optional JSON Lines input | Maintainer assignment |
| [R2 · #569](https://github.com/vybestack/llxprt-code-rs/issues/569) | Organize projects and sessions from a headless catalog CLI | R1 accepted |
| [R3 · #570](https://github.com/vybestack/llxprt-code-rs/issues/570) | Submit, detach and observe bounded tool-free work across clients | R2 accepted |
| [R4 · #571](https://github.com/vybestack/llxprt-code-rs/issues/571) | Queue, nudge, cancel and recover the right run from a fresh client | R3 accepted |
| [R5 · #572](https://github.com/vybestack/llxprt-code-rs/issues/572) | Run managed tools only on verified, independently leased resources | R4 accepted |
| [R6 · #573](https://github.com/vybestack/llxprt-code-rs/issues/573) | Delegate named work and pass the independent headless release gate | R5 accepted |
| [R7 · #574](https://github.com/vybestack/llxprt-code-rs/issues/574) | Make Chat the first client without transferring execution ownership | R6 accepted + headless sign-off |

## R1 · Steer one standalone CLI turn with optional JSON Lines input

**Outcome:** A script can send a multiline prompt, observe progress and nudge or cancel a live turn without a project runtime. Technical proposal §§5–6.

**Acceptance**

- [ ] Preserve `--prompt`, raw stdin through EOF and existing `ui --api-version 1` output. Test CRLF, blank lines, trailing content, JSON-looking files and conflicting input modes. Never infer streaming from the data.
- [ ] With explicit `--jsonl`, a real CLI starts after the first complete line while stdin stays open. Handle split UTF-8, combined records and CRLF delimiters. Reject malformed, oversized or incomplete records and second prompts without a second send. Emit typed acknowledgements and exactly one terminal result, then exit with the writer still open. Clean standalone input EOF does not cancel an accepted turn.
- [ ] Pause a fixture tool, receive a nudge, release the tool and capture it exactly once as user input after all paired tool results and before the next ordinary request. Distinguish received, incorporated, sent and too late. Prove no extra request on a final answer, no changed grants or reset budgets, and cancellation reaps the owned process group.
- [ ] Demonstrate replay, compression, recovery and deduplication by nudge ID. Version any new journal records and negotiate support; old logs remain readable, unsupported sessions refuse nudges without mutation. Measure standalone startup, binary and RSS delta.

**Demo:** Run two scripted turns, one paused at a tool and one already finishing. Show the captured provider inputs, distinct acknowledgements, terminal envelopes and both exits.

**Stop before:** Project storage, managed runner, Chat, executable rename or general RPC. This PR must work on its own.

## R2 · Organize projects and sessions from a headless catalog CLI

**Outcome:** Two processes can create, inspect and reorder projects, designate coordinators and bind sessions without model traffic or an active runner. Technical proposal §§1–3.

**Acceptance**

- [ ] Ship a separately buildable project library and CLI with versioned machine commands for project creation/list/order, member registration, designation, archive, search and bindings. Show stable IDs and order across restart and concurrent readers, with exactly one designated member per project.
- [ ] Test two racing clients: same scoped operation key and request return one receipt, changed payload conflicts, stale catalog revision cannot overwrite a newer update. Reject conflicting membership, replaced workspace identity, unknown format and corrupt or missing protected state without reset.
- [ ] Resolve explicit, new-coordinator, project and named launch defaults in order. Existing bindings never change with defaults; missing profiles remain unbound or stale. Persist references and revisions, not secrets. Verify private permissions, sealed sensitive fields and no plaintext fixture secrets in files, sidecars or diagnostics.
- [ ] Prove paged listing of 500 saved sessions without opening all histories, launching workers, creating worktrees or reserving resources. Verify offline build without Chat and no SQL dependency in the worker.

**Demo:** Register two projects in one checkout, reorder from a second process, restart and query by ID. Show stale-write rejection and zero processes at rest.

**Stop before:** Execution, resource reservation, UI migration and Chat changes. Do not invent a second transcript store.

## R3 · Submit, detach and observe bounded tool-free work across clients

**Outcome:** An independent script can start two discussions, disappear and reattach from a new process. One finite runner owns the work. Technical proposal §§2–6.

**Acceptance**

- [ ] Commit a run ID and immutable receipt before any launch. Start the trusted runner outside the client terminal using a short transition gate, exclusive owner lock and fenced epoch. Race simultaneous submitters and the last idle exit; prove one owner, no lost work and no duplicate sends. Failed startup leaves an inspectable receipt.
- [ ] Only admit tool-free requests in this slice. Enforce finite deadlines, total active cap, one writer per session, verified workspace/profile/branch and native journal lock. Record dispatch before writing the negotiated managed JSONL first record. Reject older workers instead of downgrading. Distinguish external busy from managed active.
- [ ] Close the submitting process and observe both runs via a fresh client. Return bounded protected snapshot and sequenced activity by run ID, an explicit gap for slow readers, and correct native history after completion. Confirm reply identity and exit status; never call partial text success.
- [ ] Kill the owner during a turn: managed EOF stops work, reaps children and leaves an interrupted, non-replayed record on recovery. Confirm no inherited writer in descendants. Verify no leftover runner for saved sessions or externally blocked work and no project dependency in standalone CLI.

**Demo:** Concurrently submit in two projects, terminate both submitting clients, inspect live progress from a third, then compare final journal IDs and zero idle processes. Repeat with owner loss.

**Stop before:** Managed tools, coordinator calls, automatic queue continuation, live client steering and Chat. Use the worker protocol directly, not a dependency on the Chat bridge.

## R4 · Queue, nudge, cancel and recover the right run from a fresh client

**Outcome:** A second client can steer active work and safely resume a paused queue after a crash. Technical proposal §§3–6 and 8.

**Acceptance**

- [ ] Freeze expanded bytes, target, profile revision, lineage, deadline and tool ceiling. Bound aggregate and per-session waiting count and bytes. Only successful predecessors advance the correct queue. Revalidate on dispatch; stale definitions, foreign heads and failed or uncertain results pause only the affected session. Resume is explicit.
- [ ] A fresh process can nudge a specific run and epoch. Deduplicate operation IDs, expose receipt vs actual send and reconcile lost acknowledgements. Stale or late controls do not enter the next turn. Cancel one run, leaving a simultaneous run untouched. Demonstrate a completed result winning late cancellation.
- [ ] Fault-inject before launch, before and after possible first write, on lost terminal reply and on unavailable storage. Show no automatic replay after possible dispatch, no timeout-based ownership takeover and bounded cleanup. Recover with a new owner using journal evidence, not PID alone.
- [ ] Exercise the real managed stdin/stdout path with a controlled multi-round fixture without enabling general project tools. If a safe tool round is unavailable, prove transport with a deterministic test child plus R1's real CLI test and require the integrated managed nudge in R5.

**Demo:** Submit A and B, queue A2, reconnect, nudge A and cancel B. Kill the owner at the dispatch boundary, restart and show which inputs were sent, paused or recoverable. Inspect provider request counts.

**Stop before:** Sandbox provisioning, model delegation and UI. Never relax tool policy just to exercise a test.

## R5 · Run managed tools only on verified, independently leased resources

**Outcome:** Scripts can request an isolated writer or GPU class and see a verified allocation or an actionable wait reason. Technical proposal §§4, 7–8.

**Acceptance**

- [ ] Extend environment inventory and reservations independently of sessions. Reserve a complete resource set or roll back by run and epoch. Respect CPU, RAM, disk, writer, environment, GPU runtime and VRAM constraints. Distinguish administrative reservations from the worker’s real nonblocking attachment lock.
- [ ] Test two environment names mapping to one checkout: never admit conflicting writers. Recheck canonical directory, device/inode, Git identity, branch, attachment generation, network and grant ceilings. Missing containment, stale identity or unverifiable limits block before a model send; no host fallback. No automatic checkout creation or deletion.
- [ ] Demonstrate an actual sandbox turn with a fixture tool, live managed nudge reaching the next model call exactly once and targeted cancellation with verified descendant cleanup. Release managed resources on exit, preserve attached resources and quarantine uncertain effects. Reconcile a crash between reservation and catalog update.
- [ ] Test one exclusive compatible GPU per lease in V1 using allocator fixtures; incompatible or unavailable devices block only that request. Keep allocation IDs and enforceable limits independent of policy. Real device support requires #468 and recorded device evidence; do not claim hardware success from fixtures. Unsupported backends fail closed.

**Demo:** Contend for a writable checkout, release it, retry explicitly, then simulate missing GPU and lost sandbox. Show inventory, unchanged worktree count, independent work continuing and quarantine until verified cleanup.

**Stop before:** Coordinator delegation, fractional GPU sharing, automatic fleet provisioning, unrelated environment changes and Chat.

## R6 · Delegate named work and pass the independent headless release gate

**Outcome:** A coordinator starts bounded children without shell access, blocking for their results or requiring a human relay. A reproducible headless journey proves the whole runtime. Technical proposal §§2, 4, 7–10.

**Acceptance**

- [ ] Expose a scoped structured start operation only to an authorized coordinator. Derive project, grants and operation identity from its bound run and committed tool call. Atomically register the member, queue head and receipt before launch. Repeated calls return the same IDs and consume capacity once; changed content conflicts.
- [ ] Block a child behind capacity and show the coordinator receives a receipt and finishes without waiting. Prove no shell launch, arbitrary path/flag/credential injection, recursive delegation, runaway budget or automatic coordinator wake. Enforce aggregate child count, time and call limits across projects.
- [ ] Supply one documented, repeatable Rust integration command that builds and runs the real CLI, project and environment paths with no Chat crate, executable or TTY. Use isolated temporary state and a scripted provider. Start two named jobs, detach all clients, reconnect, watch both, nudge one, cancel the other and verify journal identities and cleanup. Repeat with no GPU and with owner loss.
- [ ] Report 500 saved sessions and four admitted runs: peak and idle RSS, descriptors, process/lease/worktree counts, activity bounds and startup/binary deltas vs baseline. Verify zero idle llxprt processes, no new trees, no orphan leases or duplicate sends. Publish the exact commit, commands, observed results and any unavailable hardware evidence for independent rerun.

**Demo:** A reviewer on a clean checkout runs the documented headless journey without building Chat and verifies the process and resource inventory before and after. Record explicit headless sign-off on #567.

**Stop before:** Any Chat dependency, panel, launcher or changes to the old trial. Even a merged R6 does not authorize R7 without the maintainer’s recorded headless sign-off.

## R7 · Make Chat the first client without transferring execution ownership

**Outcome:** One Chat window can replace several working windows; independent scripts remain first-class clients. Requires the recorded headless sign-off. Technical proposal §§1, 3, 6 and 10.

**Acceptance**

- [ ] Reconcile the trial at `71d4f982` and #552 with current main before coding. Reuse reviewed composable controls rather than merging the trial wholesale. Import eligible legacy project preferences once, preserve bindings/order, leave unknown profiles unbound and report conflicts without destructive rewrites. No duplicate dispatch or dual ownership.
- [ ] Use the same project commands and snapshots as scripts. Projects stay in deliberate order. Coordinator and Sessions are distinct. New and busy members are visible immediately. Switching while running preserves independent drafts, scroll, focus, expansion and target IDs. Background completion never steals focus or routes output to another session.
- [ ] Real Rust PTY journey: start two delegated jobs, switch projects while both run, close Chat, inspect and steer from a script, reopen, observe, queue, nudge and cancel only the intended run. Validate narrow and roomy terminals, gap recovery and final history. Preserve standalone Chat and CLI behavior.
- [ ] Rerun R6 without Chat. Compare memory, descriptors, process and lease counts to the headless baseline. Record an operator trial, remaining gaps and the disposition of overlapping #557–#562 without silently closing them.

**Demo:** Maintainer uses one window across two projects while a second headless client observes the same IDs. Exit all clients and confirm no lingering work after completion.

**Stop before:** ACP, remote hosts, automatic workflow continuation, unrelated UI features or parent closure. Parent completion requires an explicit review of the headless and Chat evidence.
