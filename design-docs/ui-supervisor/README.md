# UI supervisor design

Start with the [V1 project runtime plan](../../project-plans/project-runtime-v1/plan.md)
and [coordination issue #567](https://github.com/vybestack/llxprt-code-rs/issues/567).
Prove R1–R6 without Chat; only R7 integrates the first human client.

Open the [V1 project architecture](project-v1.html) in a browser for the proposed
post-trial design. Walk through delegation, closing Chat, reconnecting and shutdown.
The page is self-contained; the counters illustrate the design, not live processes.

Read the [V1 technical proposal](project-v1-technical.html) for the project library,
runner lifecycle, resource admission, worker protocol and crash recovery. Open
locally in a browser; **Print all / PDF** includes all ten chapters.

For background, see [Autonomous development workbench](workbench.md). It records
Andrew's decisions on [how to judge progress](workbench.md#whats-going-on)
and [standalone chat](workbench.md#standalone-chat). The [chat brief](standalone-chat.md)
compares the proposed interaction with what `llxprt-code-rs` supports today.

Open the [illustrated UI architecture](architecture/index.html) offline for
the component map, shared dialogs, status data sources and a turn through
the CLI. It separates current behavior from proposed interfaces.

The [Green Screen mockup](mockup/index.html) simulates chat in the page.
Press [Ctrl+K](standalone-chat.md#ctrlk-actions) to filter actions. Choose
**Demos** at the bottom of the list for simulations and sample pastes.
Reloading clears changes. The [proposed Rust architecture](architecture.md)
shows how to compose `llxprt-chat` from reusable UI plugins. The current Rust
client lives in `llxprt-chat/`.

## Historical drafts

These notes preserve earlier proposals. Where they disagree, use the active
record above. In particular, the [UI-only first slice](first-vertical-slice.md)
remains gated and deferred.

| Topic | Historical material |
| --- | --- |
| Earlier direction | [Initial design](design.md), [v2 index](index.md), [v3 index](index-v3.md) |
| Interaction | [Chat and screens](chat-and-ui-shape.md), [scrollback](transcript-scrollback.md), [prototype questions](prototype-plan.md) |
| Projects | [Resources](project-resources.md), [conceptual project](conceptual-project.md) |
| Composition | [Host](ui-host-architecture.md), [early plugin design](plugin-architecture.md), [plugin-only proposal](plugin-only.md) |
| Separate, deferred work | [Deferral](container-deferral.md), [research](container-research.md), [inversion](container-inversion.md), [threat model](oneway-threat-model.md) |
