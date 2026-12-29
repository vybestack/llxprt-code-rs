# UI supervisor design

Start with [Project chat: local workbench design](project-chat-design.md) for the
first usable view and implementation gates. See the [roadmap](project-chat-roadmap.md)
for the service boundary and later coordination model.

[Autonomous development workbench](workbench.md) records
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
shows how to compose `llxprt-chat` from reusable UI plugins. The current Rust client lives in `llxprt-chat/`.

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
