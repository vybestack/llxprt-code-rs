# Autonomous development workbench

**Active design record, 2026-12-22.** Andrew chose [standalone chat](#standalone-chat)
for the current design discussion. Every agent interaction invokes
`llxprt-code-rs`. Implementation and prototypes remain on hold, including
the [earlier UI-only slice](first-vertical-slice.md).

## What's going on?

When I come back to a project, I want to see what changed since I left,
whether it got us closer to the objective and what needs my judgment.
Show one row per objective with current activity, time since the last
verified advance and the next check or decision. A new tool call updates
activity. Update the last advance only when evidence shows progress toward
an acceptance criterion. If there's no evidence yet, say so.
Keep a regression visible even if the worker has already moved on.

Suppose the objective is to play Stranded on the Dell GPU with a new engine
build. An example at 14:30:

| Stranded | What I can see | What I can open |
| --- | --- | --- |
| Objective | Awaiting a playtest on the Dell | Acceptance criteria and target build |
| Last advance | 14:08, 22 minutes ago: integration tests passed on build B after the engine change landed | Landed revisions, test report and machine used |
| Activity | 14:29: lead preparing the playtest handoff | Current assignment and latest tool results |
| Needs me | Can I load a level and play through the affected scene on build B? | Launch instructions and a place to record the result |

The tests passed without anyone playing the scene. If the scene freezes
during the playtest, attach the observation to build B and
return to the lead with the failing case. If build C replaces B, keep B's
report visible as earlier evidence. Show which checks still apply to C and
which need repeating.

From the project list, open the objective alongside the lead conversation.
Follow an assignment to its diff, test run or worker transcript without
losing your place. Show who reported each result, when it happened, which
revision it covered and when the source last answered. Distinguish the
lead's assessment from evidence you can inspect. Flag missing or stale
reports and surface unanswered questions across projects.

Deciding whether to intervene takes more than an activity timestamp.
Show the observations behind each assessment:

| Observation | Interpretation and action |
| --- | --- |
| A build still reports new targets, or work is waiting for a named GPU slot | Show the running build or queue position and the last observation. Let it continue. |
| A provider reports exhausted quota | Show the affected assignments, source and any reported reset. Keep remaining quota unknown if the provider gives no figure. |
| Contact with the machine has lapsed | Show last contact and mark current state unknown. Check the host before dispatching a duplicate. |
| The same four tools repeat against the same files and reproduce the same failure | Flag a possible loop. Compare successive diffs and results side by side. The same sequence fixing different failures is evidence of progress. |
| Tests keep passing on a software renderer while the objective requires the Dell GPU | Flag the target mismatch even while work advances. Ask the lead to redirect the run. |

Show counts when the denominator is known, such as tests completed in a
fixed suite. Keep that fraction attached to the suite. Show an ETA only
when measured comparable runs and known remaining work support it, with
the basis visible. Otherwise show the next check and time since advance.

## How the work gets done

Andrew's account of the workflow explains what to keep. Jefe supported
human-in-the-loop chat, fast switching and sending an issue directly to a
conversation. Luther prescribed the steps. Luthor automated issue dispatch.
On Real Disunity, workers took autonomous assignments through Hubnot,
changes landed in batches and people judged the integrated result. GitHub
can serve as a publication destination. A project can use pull requests
where useful without requiring one per assignment.

A **project** groups objectives with the designs and decisions behind them.
Link to the versioned records where they live. An objective can require
changes in several repositories. Each assignment identifies the expected
result and the worktree in use. A handoff tells the next person or worker
which revision to use, what was verified and what remains uncertain. Track
landing and downstream evaluation when the objective calls for them.
Require evidence of landing before marking a change as integrated.

Talk primarily to the **project lead** about design, direction and how to
test the result. Ask the lead why an assignment is stalled or inspect it
in a split view. A **worker** is one CLI invocation. Following the work
shouldn't require a conversation with every worker. When independent
judgment matters, open a second, fresh session, often with a different
model. Give the evaluator the objective, revision and evidence to check
without feeding it the lead's conclusion. Choose it for demonstrated ability
to perform that check, regardless of its title.

Keep discussion separate from permission to act. Comparing two engine
changes authorizes neither. Approval to edit one repository and run its
tests leaves landing and publication undecided. Separately, specify when
the lead should continue: it might take the next authorized assignment on
a passing check or stop for a playtest. A reason to continue never expands
permission. Projects can choose different handoffs and stopping points.

## Returning to work

Preserve Jefe's quick switch and direct issue send. Offer a keyboard search
outside the composer, without slash commands. Include inactive matches by
project, issue or session. Let me open a long reply in a reader, go back to
the first exchange and return to live output without losing my reading
position. Reuse the [chat reader](standalone-chat.md#scrolling-in-both-directions).

Eventually a daemon should own live work across SSH disconnects. Reopening
the workbench should show running assignments and pending questions across
machines in one view, without managing CLI processes or tmux panes. Reading
saved history and sending another turn is a different operation from
reattaching to a worker that kept running.

Give interactive work priority. Limit background work by resource pool,
leaving capacity on the interactive machine. Account for free space on
**each volume**: builds and logs can fill a disk even with few worktrees.
Show what holds a queue, who owns the space and what a cleanup would free.
Archiving takes work out of the active list and preserves its history.
Deletion needs a separate preview and confirmation. Check [worktree
identity](../../docs/worktree-creation-safety.md), active use and dirty or
unmerged changes before reclamation. Leave uncertain ownership alone.

The UI composes plugin components. Themes, actions and views come from
plugins, including chat. Hubnot and GitHub plugins expose the operations
each supports. The host has no built-in screens, themes or issue sources.

## Standalone chat

**Andrew's decision.** Offer a separate terminal command for discussions.
Keep the familiar LLxprt Code interaction with a quieter, Codex-like view.
Make the theme selectable, with `greenscreen` as the default. Give the
conversation most of the screen and let me inspect tool activity on demand.
Scroll both ways through all retained history with only the visible text
and a small buffer in memory.

Let me sign in and choose a Codex model or Glimmer at startup. Ideally I
can switch models between turns. Keep the existing workflow available.
The [chat brief](standalone-chat.md) compares the proposed controls with
what the CLI can do today.

Use the same plugins for the reader, composer and tool activity here and in
the workbench. The CLI owns sessions, transcripts, tools, profiles and
authentication. Leave project management and live reconnect outside chat.
Defer subagents. Later, delegation can invoke `llxprt-code-rs` with a
different session ID or a session branch.

## Decisions still open

The workbench still needs rules for who can accept each objective and how
to present conflicting evidence. The terminal framework, plugin loading,
pool limits and retention policy remain open. The [historical proposals](README.md#historical-drafts)
record alternatives without settling them.
