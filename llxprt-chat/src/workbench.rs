//! Local project trial. Membership and profile references are independent of
//! the mount tree. Neither drafts nor credentials are serialized.
mod catalog;
use crate::chat::{
    reducer::{reduce, Action},
    state::{AppState, ChatState, Effect, FrozenBinding},
};
use crate::host::{
    panels::{Edge, Mount, Panel, Panels},
    Registry,
};
use crate::i18n::text;
use crate::ui::{
    collection::{PickerData, PickerView, Row},
    Grid, InputEvent, KeyKind, Rect, Theme, View,
};
pub use catalog::{create, Catalog};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type Layout = Panels<AppState, Action>;
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub revision: Option<u64>,
}
impl Profile {
    pub fn binding(&self) -> FrozenBinding {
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
    launch_profile: String,
    pub revision: u64,
    pub persisted: Catalog,
    home: String,
    others: BTreeMap<String, Project>,
    collapsed: bool,
    // Worker summaries are a preflight check; the worker still enforces the revision.
    pub profiles_loaded: bool,
    pub models: BTreeMap<String, (u64, String)>,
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
    pub fn update_profiles(&mut self, rows: &[crate::chat::providers::ProfileRow]) {
        self.models = rows
            .iter()
            .filter(|row| row.invalid.is_none())
            .map(|row| (row.name.clone(), (row.revision, row.model.clone())))
            .collect();
        self.profiles_loaded = true;
    }
    pub fn stale(&self, binding: &FrozenBinding) -> bool {
        self.loaded
            && self.profiles_loaded
            && binding.profile_revision.is_some_and(|expected| {
                self.models
                    .get(&binding.profile)
                    .is_none_or(|(revision, _)| *revision != expected)
            })
    }
    pub fn destination(&self, c: &ChatState) -> String {
        let id = c.session_id.as_deref().unwrap_or("");
        if self.project.coordinator.as_deref() == Some(id) {
            text("bench.coordinator").into()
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
        let mut rows = vec![row(
            "current",
            format!("{} {}", if self.collapsed { "▸" } else { "▾" }, self.name),
        )];
        if !self.collapsed {
            rows.push(row("lead", format!("  {}", text("bench.coordinator"))));
            rows.push(row("sessions", format!("  {}", text("action.sessions"))));
        }
        for name in self.others.keys() {
            rows.push(row(&format!("project:{name}"), format!("▸ {name}")));
        }
        rows.push(row("create", format!("+ {}", text("bench.newproject"))));
        let title = text("action.projects").to_string();
        let list = self.list(id);
        list.title = title;
        list.refresh(rows);
    }
    pub fn sessions(&mut self, id: &str) {
        let mut rows = vec![];
        let mut names = self.available.clone();
        names.retain(|id, _| !self.belongs_elsewhere(id));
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
                .map_or(text("bench.unbound"), |p| p.name.as_str());
            let label = self.labels.get(sid).unwrap_or(sid);
            let role = if lead {
                format!("{} · ", text("bench.coordinator"))
            } else if !self.project.members.contains_key(sid) {
                format!("{} · ", text("bench.attach"))
            } else {
                String::new()
            };
            let mut r = row(sid, format!("{role}{label} · {profile}"));
            if self.unavailable.contains(sid) {
                r.enabled = false;
                r.label = format!("{} · {label}", text("bench.missing"));
            }
            if lead {
                rows.insert(0, r)
            } else {
                rows.push(r)
            }
        }
        let preset = self
            .project
            .default
            .as_ref()
            .map(|p| p.name.as_str())
            .unwrap_or(&self.launch_profile);
        let preset = if preset.is_empty() {
            text("bench.unbound")
        } else {
            preset
        };
        rows.insert(
            0,
            row(":new", format!("+ {} · {preset}", text("bench.newsession"))),
        );
        let title = format!("{} · {}", text("action.sessions"), self.name);
        let list = self.list(id);
        list.title = title;
        list.search_ids = true;
        list.refresh(rows);
    }
    pub fn remember(&mut self, c: &ChatState) {
        let Some(id) = &c.session_id else { return };
        if self.belongs_elsewhere(id) {
            return;
        }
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
fn paint(list: &mut PickerData, theme: &Theme, focus: bool, grid: &mut Grid, hint: &str) {
    let h = grid.height;
    let w = grid.width;
    let footer = u16::from(h >= 5);
    list.page_size = h.saturating_sub(2 + footer).max(1) as usize;
    PickerView
        .render(list, Rect::full(w, h - footer), theme)
        .paint(grid, theme);
    if w == 0 || h == 0 {
        return;
    }
    if focus {
        grid.fill(Rect::new(0, 0, w, 1), theme.selection_text());
        grid.draw_text(0, 0, &list.title, theme.selection_text(), w);
    }
    if h > 1 {
        let prefix = format!("{}: ", text("bench.filter"));
        grid.fill(Rect::new(0, 1, w, 1), theme.background());
        let x = grid.draw_text(0, 1, &prefix, theme.dim(), w);
        let end = grid.draw_text(x, 1, &list.query, theme.text(), w);
        if focus {
            grid.cursor_visible = true;
            grid.cursor = (end.min(w - 1), 1);
        }
    }
    if !focus && list.selected_id.is_some() {
        if let Some(i) = list.selected_index() {
            let y = 2 + (i - list.first_row()) as u16;
            grid.set(0, y, ' ', theme.text());
        }
    }
    if list.selected_id.is_none() {
        grid.draw_text(0, 2, text("bench.empty"), theme.dim(), w);
    }
    if footer > 0 {
        grid.draw_text(0, h - 1, hint, theme.dim(), w);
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
        } if y >= 2 && usize::from(y - 2) < list.page_size => list.point((y - 2) as usize),
        InputEvent::Paste(query) => {
            for c in query.chars().take(256) {
                list.navigate(crate::ui::Key::char(c));
            }
            false
        }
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
                paint(
                    s.bench.list(id),
                    t,
                    f,
                    g,
                    if f { text("bench.treehint") } else { "" },
                )
            },
            input: |s, id, event| selection(s.bench.list(id), event).map(Action::ProjectCommand),
        },
    )?;
    layout.register(
        "sessions",
        Panel {
            visible: |s, _| s.bench.browsing,
            paint: |s, id, t, f, g| paint(s.bench.list(id), t, f, g, text("bench.listhint")),
            input: |s, id, event| {
                selection(s.bench.list(id), event).map(|id| {
                    Action::ProjectCommand(if id == ":new" {
                        "new".into()
                    } else {
                        format!("member:{id}")
                    })
                })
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
    s.bench.launch_profile.clone_from(&s.profile);
    s.bench.collapsed = false;
    s.draft_escape = None;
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
pub(crate) fn focus_chat(s: &mut AppState, r: &Registry) {
    s.surface.focus = r
        .panels
        .instance("chat")
        .filter(|id| Some(*id) != r.panels.fill())
        .map(String::from);
    s.draft_escape = None;
}
pub fn activate(s: &mut AppState, r: &Registry, key: &str) -> Vec<Effect> {
    for id in r.panels.instances("projects") {
        let list = s.bench.list(id);
        list.query.clear();
        list.sync_selection();
    }
    if key == "create" {
        return catalog::form(s);
    }
    if let Some(name) = key.strip_prefix("project:") {
        return catalog::change(s, r, name);
    }
    focus_chat(s, r);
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
            let Some(ref profile) = p else {
                return reduce(s, r, Action::OpenProfilesPicker);
            };
            s.chat.notice = Some(crate::i18n::render("bench.saved", &[&profile.name]));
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
            if current != s.chat.session_id.clone().unwrap_or_default() {
                s.bench.browsing = key == "new";
                for id in r.panels.instances("sessions") {
                    s.bench.sessions(id);
                    let list = s.bench.list(id);
                    list.query.clear();
                    list.selected_id = s.chat.session_id.clone();
                    list.sync_selection();
                }
            }
            return effects;
        }
        "current" | "lead" | "assign" => {
            s.bench.collapsed = false;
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
        let active = s.surface.focus.as_deref().or_else(|| r.panels.fill());
        let plugin = active.and_then(|id| r.panels.plugin(id));
        if k.is_plain(KeyKind::Tab) && (plugin != Some("chat") || !s.chat.reader.view.focused) {
            if plugin == Some("chat") {
                return Err(open(s, r));
            }
            focus_chat(s, r);
            return Err(vec![]);
        }
        if k.is_plain(KeyKind::Escape) && plugin != Some("chat") {
            s.bench.browsing = false;
            if plugin == Some("sessions") && r.panels.instance("projects").is_some() {
                return Err(open(s, r));
            }
            focus_chat(s, r);
            return Err(vec![]);
        }
        if let Some(id) = active.filter(|_| plugin == Some("projects")) {
            if k.is_plain(KeyKind::Left) || k.is_plain(KeyKind::Right) {
                let selected = s.bench.list(id).selected_id.clone();
                if matches!(selected.as_deref(), Some("current" | "lead" | "sessions")) {
                    s.bench.collapsed = k.is_plain(KeyKind::Left);
                    s.bench.projects(id);
                    s.bench.list(id).selected_id =
                        Some(if s.bench.collapsed { "current" } else { "lead" }.into());
                }
                return Err(vec![]);
            }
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
