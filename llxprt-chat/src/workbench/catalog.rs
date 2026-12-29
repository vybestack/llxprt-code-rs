//! Keep the original single-project fields readable, including membership and profile pins.
use super::*;
use crate::chat::{
    controls::{Field, Form},
    reducer::{pop_panel, push_panel},
    state::PanelKind,
};

#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Catalog {
    #[serde(flatten)]
    pub primary: Project,
    #[serde(default)]
    pub home: String,
    #[serde(default)]
    pub additional: BTreeMap<String, Project>,
}
impl Model {
    pub fn restore(&mut self, catalog: Catalog, fallback: String, session: &str) {
        self.name = if catalog.home.is_empty() {
            fallback
        } else {
            catalog.home.clone()
        };
        self.home = self.name.clone();
        self.project = catalog.primary.clone();
        self.others = catalog.additional.clone();
        self.persisted = catalog;
        let owner = self
            .others
            .iter()
            .find(|(_, p)| p.members.contains_key(session))
            .map(|(n, _)| n.clone());
        if let Some(owner) = owner {
            self.select(&owner);
        }
    }
    pub fn catalog(&self) -> Catalog {
        let mut all = self.others.clone();
        all.insert(self.name.clone(), self.project.clone());
        let home = if self.home.is_empty() {
            self.name.clone()
        } else {
            self.home.clone()
        };
        Catalog {
            primary: all.remove(&home).unwrap_or_default(),
            home,
            additional: all,
        }
    }
    pub fn changed(&self) -> bool {
        if self.persisted.home != self.home {
            return true;
        }
        let matches = |name: &str, p: &Project| {
            if name == self.home {
                p == &self.persisted.primary
            } else {
                self.persisted.additional.get(name) == Some(p)
            }
        };
        self.others.len() != self.persisted.additional.len()
            || !matches(&self.name, &self.project)
            || self.others.iter().any(|(n, p)| !matches(n, p))
    }
    pub fn belongs_elsewhere(&self, id: &str) -> bool {
        self.others.values().any(|p| p.members.contains_key(id))
    }
    fn select(&mut self, name: &str) {
        if let Some(next) = self.others.remove(name) {
            self.others.insert(
                std::mem::replace(&mut self.name, name.into()),
                std::mem::replace(&mut self.project, next),
            );
            self.collapsed = false;
            self.browsing = false;
        }
    }
}

pub(super) fn form(s: &mut AppState) -> Vec<Effect> {
    s.chat.form = Some(Form::new(vec![Field {
        id: "project-name".into(),
        label: text("bench.name").into(),
        value: String::new(),
        required: true,
        max_len: 64,
    }]));
    s.chat.form_kind = Some("project".into());
    push_panel(&mut s.chat, PanelKind::Form(text("bench.create").into()));
    vec![]
}
pub fn create(s: &mut AppState, r: &Registry) -> Vec<Effect> {
    let name = s
        .chat
        .form
        .as_ref()
        .and_then(|f| f.fields.first())
        .map(|f| f.value.trim().to_owned())
        .unwrap_or_default();
    let b = &mut s.bench;
    if name.is_empty()
        || name.chars().count() > 64
        || name.chars().any(char::is_control)
        || b.name == name
        || b.others.contains_key(&name)
        || s.chat.running.is_some()
    {
        s.chat.notice = Some(
            if s.chat.running.is_some() {
                text("bench.busy")
            } else {
                text("bench.unique")
            }
            .into(),
        );
        return vec![];
    }
    pop_panel(&mut s.chat);
    s.chat.form = None;
    s.chat.form_kind = None;
    b.others.insert(name.clone(), Project::default());
    change(s, r, &name)
}

pub(super) fn change(s: &mut AppState, r: &Registry, name: &str) -> Vec<Effect> {
    let Some(next) = s.bench.others.get(name) else {
        return vec![];
    };
    let target = next
        .coordinator
        .clone()
        .or_else(|| next.members.keys().next().cloned());
    if s.chat.running.is_some() {
        return vec![Effect::ShowError(text("bench.busy").into())];
    }
    if target
        .as_ref()
        .is_some_and(|id| s.bench.unavailable.contains(id) || !next.members.contains_key(id))
    {
        return vec![Effect::ShowError(text("bench.unavailable").into())];
    }
    s.bench.remember(&s.chat);
    s.bench.select(name);
    focus_chat(s, r);
    if let Some(id) = target {
        switch(s, r, id)
    } else {
        activate(s, r, "successor")
    }
}
