# From Classic to a project workbench

Direction from the design discussion; proposed implementation and acceptance tests, not shipped features. Baseline: `4504d9a51031b68b3d976d0df8f1d69dc8e3a105`.

**Near-term test:** leave an investigation running, discuss a design in another project, notice a request for attention and return to the right exchange without opening another terminal. **Long-term test:** do the same through one responsive personal coordinator without having to operate either worker.

## Workflow and evidence

- Multiple Classic processes, a message board and manual wakeups currently help coordinate work. On large projects a single point of contact relays assignments and monitors progress. On small projects direct chat is enough. Preserve both. A role called Observer may perform coordination today; independent evaluation is a separate responsibility.
- The [earlier workflow account](workbench.md#how-the-work-gets-done) describes issue-based assignments, batch landing and human evaluation of the integrated result. Display assignment completion, integration and evaluation separately. Do not assume one PR per assignment.
- Retain quick switching, direct issue handoff, top and side surfaces and startup validation. Avoid a central application shell that knows every feature and avoid declaration-heavy plugin inventories. See [earlier Jefe review](plugin-architecture.md#what-jefe-learned) and [control references](architecture/index.html#e-reference).
- Open fieldwork: these are reported workflows, not a live session audit. Trace a delegation, an intervention and a return after absence. Identify what had to be found, copied, repeated or verified manually, including independent review outside the original session. Keep private histories out of the repository.

## Near term — replace the multi-window Classic routine

The [local design](project-chat-design.md) specifies the interaction, persistence, profile and dispatch contracts. Ship real same-directory sessions in the first usable view; cross-directory and concurrent execution follow. Do not conflate the order of interface work with the order of runtime expansion.

A project is intent, not a folder. Start with a name, a coordinator shortcut, explicitly attached sessions and directories. Eventually expose objectives, documents and workstreams through the same navigation extension points. Track the purpose, creator, users and cleanup eligibility of managed allocations separately from attached resources. Do not allocate a checkout just to start a conversation or delete files to archive one.

## Medium term — return to work, not a terminal

1. Put the same session commands and queries behind a local supervised service. It owns dispatch, cancellation, bounded event delivery and durable checkpoints. Persist intent before dispatch. On reconnect fetch a snapshot and updates since a cursor. Reconcile outstanding IDs after restart; unknown is not failed. Never blindly retry a potentially applied edit. Test disconnect, service restart, stale results and two clients.
2. Add a project overview, document reader, attention strip and independent analysis view as plugins. Open a versioned source beside a conversation. Opening is not sending: let the user select excerpts, provenance and destination for a review packet, preview it and explicitly share it. Bring conclusions back with links and unresolved questions. Support human or external review without requiring a provider integration.
3. Associate designs, objectives, decisions and evidence with projects. Link GitHub or Hubnot records to their source of truth. Introduce machines, repositories, worktrees, credential references and model capacity only as needed. Separate access policy from temporary allocation. Track writer ownership and release; no secrets in project records. Distinguish last activity, last verified advance, stale evidence and pending decisions.
4. **Gate:** disconnect during work, reconnect from a fresh terminal and see what advanced, what is uncertain and what needs judgment. Inspect the relevant revision without locating a process. The client can be discarded; inactive chats and projects cost no resident workers.

## Longer term — delegate without losing visibility

The default interlocutor is C, a personal coordinator across projects. It answers from current records or acknowledges a durable assignment to a project coordinator, returns a tracking link and remains available for the next question. Don't put the conversation behind the assignment in the same execution queue. Make delegation, pause, redirection and cancellation visible, including whether a stop was actually acknowledged.

A project coordinator advances workstreams. An independent Observer evaluates the objective, revision, evidence and assumptions, preferably without being primed by the lead's conclusion. Surface disagreements and stale results. Drill down from a claim to its evidence, assignment and transcript. Keep direct project and single-session chat available as escape hatches.

A workstream records outcome, acceptance criteria, authority, owner, checkpoint, next trigger, constraints, evidence and escalation rules. A scheduler allocates time-limited capacity across machines, local inference, hosted models, verification jobs and human review. A model invocation, deterministic tool, formal checker or human decision can advance the same workstream. Waiting consumes no worker. A continuation condition never grants permission to merge, publish or broaden access.

**Gate:** give C a multi-day objective and immediately discuss another project. Suspend inference, change models, lose a machine and reconnect. See the latest verified outcome and the next decision without reading every transcript. A worker reporting success cannot by itself establish integration or acceptance.
