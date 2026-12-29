//! Local project trial. Membership and profile references are independent of
//! the mount tree. Neither drafts nor credentials are serialized.
use crate::chat::{
    reducer::{reduce, Action},
    state::{AppState, ChatState, Effect, FrozenBinding},
};
use crate::host::{
    panels::{Edge, Mount, Panel, Panels},
    Registry,
};
use crate::ui::{
    collection::{PickerData, PickerView, Row},
    Grid, InputEvent, KeyKind, Rect, Theme, View,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type Layout = Panels<AppState, Action>;
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub revision: Option<u64>,
}
impl Profile {
    pub(crate) fn binding(&self) -> FrozenBinding {
        FrozenBinding {
            profile: self.name.clone(),
            profile_revision: self.revision,
            model: None,
            connection: None,
            overrides: serde_json::Value::Null,
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub coordinator: Option<String>,
    pub members: BTreeMap<String, Profile>,
    pub default: Option<Profile>,
    pub lead: Option<Profile>,
}
#[derive(Clone, Debug, Default)]
pub struct Model {
    pub name: String,
    pub enabled: bool,
    pub browsing: bool,
    pub project: Project,
    pub loaded: bool,
    pub revision: u64,
    pub persisted: Project,
    pub labels: BTreeMap<String, String>,
    pub available: BTreeMap<String, Option<String>>,
    pub unavailable: std::collections::BTreeSet<String>,
    lists: BTreeMap<String, PickerData>,
}
fn row(id: &str, label: impl Into<String>) -> Row {
    Row {
        id: id.into(),
        label: label.into(),
        hint: String::new(),
        enabled: true,
    }
}
impl Model {
    pub fn destination(&self, c: &ChatState) -> String {
        let id = c.session_id.as_deref().unwrap_or("");
        if self.project.coordinator.as_deref() == Some(id) {
            "Coordinator".into()
        } else {
            crate::chat::state::display_name(id, c.chat_label.as_deref()).to_owned()
        }
    }
    fn list(&mut self, id: &str) -> &mut PickerData {
        self.lists
            .entry(id.into())
            .or_insert_with(|| PickerData::new(""))
    }
    fn projects(&mut self, id: &str) {
        let p = &self.project;
        let name =
            |v: &Option<Profile>| v.as_ref().map_or("launch".to_string(), |v| v.name.clone());
        let rows = vec![
            row("lead", "Coordinator"),
            row("sessions", "Sessions"),
            row("new", format!("+ New · {}", name(&p.default))),
            row("assign", "Use as coordinator"),
            row("profile", "Choose profile"),
            row("default", "Set project default"),
            row("lead-default", "Set lead default"),
            row(
                "successor",
                format!(
                    "+ Coordinator · {}",
                    name(&p.lead.as_ref().or(p.default.as_ref()).cloned())
                ),
            ),
            row("hide", "Hide projects"),
        ];
        let title = format!("Projects · {}", self.name);
        let list = self.list(id);
        list.title = title;
        list.refresh(rows);
    }
    pub fn sessions(&mut self, id: &str) {
        let mut rows = vec![];
        let mut names = self.available.clone();
        for member in self.project.members.keys() {
            names.entry(member.clone()).or_default();
        }
        for sid in names.keys() {
            let lead = self.project.coordinator.as_ref() == Some(sid);
            let profile = self
                .project
                .members
                .get(sid)
                .filter(|p| !p.name.is_empty())
                .map_or("choose profile", |p| p.name.as_str());
            let label = self.labels.get(sid).unwrap_or(sid);
            let role = if lead { "Coordinator · " } else { "" };
            let mut r = row(sid, format!("{role}{label} · {profile}"));
            if self.unavailable.contains(sid) {
                r.enabled = false;
                r.label = format!("Unavailable · {label}");
            }
            if lead {
                rows.insert(0, r)
            } else {
                rows.push(r)
            }
        }
        let title = format!("Sessions · {}", self.name);
        let list = self.list(id);
        list.title = title;
        list.search_ids = true;
        list.refresh(rows);
    }
    pub fn remember(&mut self, c: &ChatState) {
        let Some(id) = &c.session_id else { return };
        if let Some(label) = &c.chat_label {
            self.labels.insert(id.clone(), label.clone());
        }
        if !c.binding.overrides.is_null()
            || c.binding.profile.is_empty()
            || (c.binding.model.is_some() && c.binding.profile_revision.is_none())
        {
            self.project.members.entry(id.clone()).or_default();
            return;
        }
        self.project.members.insert(
            id.clone(),
            Profile {
                name: c.binding.profile.clone(),
                revision: c.binding.profile_revision,
            },
        );
    }
}
fn paint(list: &mut PickerData, theme: &Theme, focus: bool, grid: &mut Grid) {
    list.page_size = grid.height.saturating_sub(2).max(1) as usize;
    PickerView
        .render(list, Rect::full(grid.width, grid.height), theme)
        .paint(grid, theme);
    if focus && grid.height > 1 && grid.width > 0 {
        grid.cursor_visible = true;
        grid.cursor = (
            (2 + crate::ui::grid::text_width(&list.query)).min(grid.width - 1),
            1,
        );
    }
}
fn selection(list: &mut PickerData, event: InputEvent) -> Option<String> {
    let activate = match event {
        InputEvent::Key(k) if k.is_plain(KeyKind::Enter) => list.can_activate(),
        InputEvent::Key(k) => {
            list.navigate(k);
            false
        }
        InputEvent::Pointer {
            y, pressed: true, ..
        } if y >= 2 => list.point((y - 2) as usize),
        InputEvent::Wheel { up } => {
            if up {
                list.move_up()
            } else {
                list.move_down()
            }
            false
        }
        _ => false,
    };
    if !activate {
        return None;
    }
    list.selected_id.clone()
}
pub fn install(layout: &mut Layout) -> Result<(), String> {
    layout.register(
        "chat",
        Panel {
            visible: |_, _| true,
            paint: crate::screen::paint_chat,
            input: |_, _, _| None,
        },
    )?;
    layout.register(
        "projects",
        Panel {
            visible: |_, _| true,
            paint: |s, id, t, f, g| {
                s.bench.projects(id);
                paint(s.bench.list(id), t, f, g)
            },
            input: |s, id, event| selection(s.bench.list(id), event).map(Action::ProjectCommand),
        },
    )?;
    layout.register(
        "sessions",
        Panel {
            visible: |s, _| s.bench.browsing,
            paint: |s, id, t, f, g| paint(s.bench.list(id), t, f, g),
            input: |s, id, event| {
                selection(s.bench.list(id), event)
                    .map(|id| Action::ProjectCommand(format!("member:{id}")))
            },
        },
    )?;
    layout.configure(vec![
        Mount::new("projects", Edge::Left, 29),
        Mount::new("sessions", Edge::Top, 8),
        Mount::new("chat", Edge::Fill, 0),
    ])
}
pub fn open(s: &mut AppState, r: &Registry) -> Vec<Effect> {
    let Some(id) = r.panels.instance("projects") else {
        s.bench.enabled = true;
        s.bench.browsing = r.panels.instance("sessions").is_some();
        s.surface.focus = r
            .panels
            .instance("sessions")
            .or_else(|| r.panels.fill())
            .map(String::from);
        return if s.bench.browsing {
            vec![Effect::RefreshProject]
        } else {
            vec![]
        };
    };
    s.bench.enabled = true;
    s.surface.focus = Some(id.into());
    if !s.bench.loaded {
        s.bench.remember(&s.chat);
    }
    s.bench.projects(id);
    let list = s.bench.list(id);
    list.query.clear();
    list.selected_id = Some("lead".into());
    if s.bench.loaded {
        vec![]
    } else {
        vec![Effect::RefreshProject]
    }
}
pub fn activate(s: &mut AppState, r: &Registry, key: &str) -> Vec<Effect> {
    s.surface.focus = r
        .panels
        .instance("chat")
        .filter(|id| Some(*id) != r.panels.fill())
        .map(String::from);
    let Some(current) = s.chat.session_id.clone() else {
        return vec![];
    };
    match key {
        "hide" => {
            s.bench.enabled = false;
            s.bench.browsing = false;
        }
        "sessions" => {
            if let Some(id) = r.panels.instance("sessions") {
                s.bench.browsing = true;
                s.surface.focus = Some(id.into());
                s.bench.sessions(id);
                let list = s.bench.list(id);
                list.query.clear();
                list.selected_id = Some(current);
                list.sync_selection();
                return vec![Effect::RefreshProject];
            }
        }
        "profile" => return reduce(s, r, Action::OpenProfilesPicker),
        "default" | "lead-default" => {
            let p = s
                .bench
                .project
                .members
                .get(&current)
                .cloned()
                .filter(|p| !p.name.is_empty());
            if key == "default" {
                s.bench.project.default = p
            } else {
                s.bench.project.lead = p
            }
        }
        "new" | "successor" => {
            let effects = reduce(s, r, Action::NewChat);
            if current != s.chat.session_id.clone().unwrap_or_default() && key == "successor" {
                s.bench.project.coordinator = s.chat.session_id.clone();
                if let Some(p) = &s.bench.project.lead {
                    s.chat.binding = p.binding();
                }
                s.bench.remember(&s.chat);
            }
            return effects;
        }
        "lead" | "assign" => {
            s.bench.browsing = false;
            if key == "assign" || s.bench.project.coordinator.is_none() {
                s.bench.project.coordinator = Some(current);
            } else if let Some(target) = s.bench.project.coordinator.clone() {
                return switch(s, r, target);
            }
        }
        _ => {
            if let Some(target) = key.strip_prefix("member:") {
                return switch(s, r, target.into());
            }
        }
    }
    vec![]
}
fn switch(s: &mut AppState, r: &Registry, target: String) -> Vec<Effect> {
    if s.chat.session_id.as_ref() == Some(&target) {
        return vec![];
    }
    if s.bench.unavailable.contains(&target)
        || (!s.bench.project.members.contains_key(&target)
            && !s.bench.available.contains_key(&target))
    {
        return vec![Effect::ShowError(
            "Session unavailable in this workspace".into(),
        )];
    }
    reduce(
        s,
        r,
        Action::SwitchChat {
            branch_id: s.bench.available.get(&target).cloned().flatten(),
            label: s.bench.labels.get(&target).cloned(),
            session_id: target,
        },
    )
}
pub fn route(s: &mut AppState, r: &Registry, event: InputEvent) -> Result<InputEvent, Vec<Effect>> {
    if !s.bench.enabled || !s.chat.panel_stack.is_empty() {
        return Ok(event);
    }
    let mut event = event;
    if let InputEvent::Pointer {
        x,
        y,
        pressed: true,
    } = event
    {
        let Some((id, x, y)) = s.surface.hit(x, y) else {
            return Err(vec![]);
        };
        event = InputEvent::Pointer {
            x,
            y,
            pressed: true,
        };
        s.surface.focus = Some(id.to_string());
    }
    if let InputEvent::Key(k) = &event {
        if matches!(
            s.bindings.action(*k),
            Some(Action::Projects | Action::OpenPalette)
        ) {
            return Ok(event);
        }
        if k.is_plain(KeyKind::Escape)
            && s.surface
                .focus
                .as_deref()
                .is_some_and(|id| r.panels.plugin(id) != Some("chat"))
        {
            s.surface.focus = r
                .panels
                .instance("chat")
                .filter(|id| Some(*id) != r.panels.fill())
                .map(String::from);
            s.bench.browsing = false;
            return Err(vec![]);
        }
    }
    let Some(id) = s
        .surface
        .focus
        .as_deref()
        .or_else(|| r.panels.fill())
        .map(str::to_owned)
    else {
        return Err(vec![]);
    };
    if r.panels.plugin(&id) == Some("chat") {
        return Ok(event);
    }
    let action = r.panels.route(s, &id, event);
    Err(action.map_or_else(Vec::new, |a| reduce(s, r, a)))
}
