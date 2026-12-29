use crate::reader::format::{Formatter, RegisteredFormat};
use crate::ui::grid::Rect;
use crate::ui::node::Node;
use crate::ui::theme::Theme;
use crate::ui::view::{Slot, View};
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryError {
    pub kind: RegistryErrorKind,
    pub contributors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryErrorKind {
    DuplicateId,
    DuplicateChord,
    MissingSlot,
    MissingRole,
    DanglingAction,
    Cycle,
    ConflictingSourceBinding,
    DuplicateActionId,
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?}: {}",
            self.kind,
            self.contributors.join(" conflicts with ")
        )
    }
}
impl std::error::Error for RegistryError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionDef {
    pub id: String,
    pub label: String,
    pub group: String,
    pub hint: String,
    pub chord: Option<String>,
    pub available: bool,
    pub unavailable_reason: Option<String>,
    pub contributor: String,
    /// Action ids this action depends on. Used for cycle detection.
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotBinding {
    pub slot: String,
    pub view_name: String,
    pub contributor: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceBinding {
    pub source: String,
    pub consumer: String,
    pub contributor: String,
}

pub struct Registry {
    pub panels: crate::workbench::Layout,
    pub actions: Vec<ActionDef>,
    pub slots: Vec<SlotBinding>,
    pub sources: Vec<SourceBinding>,
    pub themes: Vec<Theme>,
    pub formatters: Vec<RegisteredFormat>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self {
            panels: Default::default(),
            actions: Vec::new(),
            slots: Vec::new(),
            sources: Vec::new(),
            themes: Vec::new(),
            formatters: Vec::new(),
        }
    }

    pub fn add_formatter(
        &mut self,
        id: &str,
        contributor: &str,
        formatter: std::sync::Arc<dyn Formatter>,
    ) {
        self.formatters.push(RegisteredFormat {
            id: id.into(),
            contributor: contributor.into(),
            formatter,
        });
    }

    pub fn add_action(&mut self, action: ActionDef) {
        self.actions.push(action);
    }
    pub fn bind_slot(&mut self, slot: &str, view_name: &str, contributor: &str) {
        self.slots.push(SlotBinding {
            slot: slot.to_string(),
            view_name: view_name.to_string(),
            contributor: contributor.to_string(),
        });
    }
    pub fn add_source(&mut self, source: &str, consumer: &str, contributor: &str) {
        self.sources.push(SourceBinding {
            source: source.to_string(),
            consumer: consumer.to_string(),
            contributor: contributor.to_string(),
        });
    }
    pub fn add_theme(&mut self, theme: Theme) {
        self.themes.push(theme);
    }

    pub fn action(&self, id: &str) -> Option<&ActionDef> {
        self.actions.iter().find(|a| a.id == id)
    }
    pub fn slot(&self, name: &str) -> Option<&SlotBinding> {
        self.slots.iter().find(|s| s.slot == name)
    }

    fn validate_formatters(&self) -> Result<(), RegistryError> {
        if self
            .slot("body")
            .is_some_and(|slot| slot.view_name == "reader")
            && self.formatters.is_empty()
        {
            return Err(RegistryError {
                kind: RegistryErrorKind::MissingSlot,
                contributors: vec!["formatter".into()],
            });
        }
        let mut ids = BTreeMap::new();
        for entry in &self.formatters {
            if let Some(previous) = ids.insert(&entry.id, &entry.contributor) {
                return Err(RegistryError {
                    kind: RegistryErrorKind::DuplicateId,
                    contributors: vec![previous.clone(), entry.contributor.clone()],
                });
            }
        }
        Ok(())
    }

    /// Validate the whole assembled registry before any terminal entry.
    /// Every failure names the conflicting contributors.
    pub fn validate(
        &self,
        required_slots: &[&str],
        required_roles: &[crate::ui::theme::Role],
    ) -> Result<(), RegistryError> {
        let mut seen = BTreeMap::new();
        for action in &self.actions {
            if let Some(prev) = seen.insert(action.id.clone(), action.contributor.clone()) {
                return Err(RegistryError {
                    kind: RegistryErrorKind::DuplicateId,
                    contributors: vec![prev, action.contributor.clone()],
                });
            }
        }
        // Duplicate scoped chords: same chord string on two actions.
        let mut chords = BTreeMap::new();
        for action in &self.actions {
            if let Some(chord) = &action.chord {
                if let Some(prev) = chords.insert(chord.clone(), action.contributor.clone()) {
                    return Err(RegistryError {
                        kind: RegistryErrorKind::DuplicateChord,
                        contributors: vec![prev, action.contributor.clone()],
                    });
                }
            }
        }
        for slot in required_slots {
            if !self.slots.iter().any(|s| s.slot == *slot) {
                return Err(RegistryError {
                    kind: RegistryErrorKind::MissingSlot,
                    contributors: vec![slot.to_string()],
                });
            }
        }
        // Duplicate slot bindings.
        let mut slot_seen = BTreeMap::new();
        for binding in &self.slots {
            if let Some(prev) = slot_seen.insert(binding.slot.clone(), binding.contributor.clone())
            {
                return Err(RegistryError {
                    kind: RegistryErrorKind::DuplicateId,
                    contributors: vec![prev, binding.contributor.clone()],
                });
            }
        }
        // Dangling dependencies.
        for action in &self.actions {
            for dep in &action.depends_on {
                if !self.actions.iter().any(|a| &a.id == dep) {
                    return Err(RegistryError {
                        kind: RegistryErrorKind::DanglingAction,
                        contributors: vec![action.contributor.clone(), dep.clone()],
                    });
                }
            }
        }
        // Cycles via DFS over depends_on.
        let mut state: BTreeMap<String, u8> = BTreeMap::new();
        for action in &self.actions {
            if state.get(&action.id).copied().unwrap_or(0) == 0 {
                if let Some(cycle) = dfs_cycle(&action.id, &self.actions, &mut state) {
                    return Err(RegistryError {
                        kind: RegistryErrorKind::Cycle,
                        contributors: cycle,
                    });
                }
            }
        }
        // Conflicting source bindings: same source bound by two contributors.
        let mut src = BTreeMap::new();
        for binding in &self.sources {
            if let Some(prev) = src.insert(binding.source.clone(), binding.contributor.clone()) {
                return Err(RegistryError {
                    kind: RegistryErrorKind::ConflictingSourceBinding,
                    contributors: vec![prev, binding.contributor.clone()],
                });
            }
        }
        // Required roles must exist on every registered theme.
        for theme in &self.themes {
            for role in required_roles {
                if !theme.roles.contains_key(role) {
                    return Err(RegistryError {
                        kind: RegistryErrorKind::MissingRole,
                        contributors: vec![theme.id.clone(), format!("{:?}", role)],
                    });
                }
            }
        }
        if self.themes.is_empty() {
            return Err(RegistryError {
                kind: RegistryErrorKind::MissingRole,
                contributors: vec!["no theme registered".to_string()],
            });
        }
        self.validate_formatters()
    }
}

fn dfs_cycle(
    id: &str,
    actions: &[ActionDef],
    state: &mut BTreeMap<String, u8>,
) -> Option<Vec<String>> {
    state.insert(id.to_string(), 1);
    let action = actions.iter().find(|a| a.id == id)?;
    for dep in &action.depends_on {
        match state.get(dep).copied().unwrap_or(0) {
            1 => return Some(vec![id.to_string(), dep.clone()]),
            0 => {
                if let Some(c) = dfs_cycle(dep, actions, state) {
                    return Some(c);
                }
            }
            _ => {}
        }
    }
    state.insert(id.to_string(), 2);
    None
}

pub type RenderFn = Box<dyn Fn(&dyn std::any::Any, Rect, &Theme) -> Node + Send + Sync>;

/// Type-erased view slot bound before erasure. `bind` is generic over
/// `T`; the registry stores only the erased renderer.
pub struct ErasedSlot {
    pub name: String,
    pub render_fn: RenderFn,
}

pub fn bind<T: 'static>(slot: Slot<T>, view: Box<dyn View<T> + Send + Sync>) -> ErasedSlot {
    let render_fn = Box::new(move |data: &dyn std::any::Any, area: Rect, theme: &Theme| {
        let typed = data.downcast_ref::<T>().expect("slot data type mismatch");
        view.render(typed, area, theme)
    }) as Box<dyn Fn(&dyn std::any::Any, Rect, &Theme) -> Node + Send + Sync>;
    ErasedSlot {
        name: slot.name.to_string(),
        render_fn,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(id: &str, contributor: &str) -> ActionDef {
        ActionDef {
            id: id.to_string(),
            label: id.to_string(),
            group: "Actions".to_string(),
            hint: String::new(),
            chord: None,
            available: true,
            unavailable_reason: None,
            contributor: contributor.to_string(),
            depends_on: vec![],
        }
    }

    #[test]
    fn duplicate_id_names_both_contributors() {
        let mut r = Registry::new();
        r.add_theme(crate::ui::theme::greenscreen());
        r.bind_slot("body", "reader", "chat");
        r.add_action(action("x", "one"));
        r.add_action(action("x", "two"));
        let err = r.validate(&["body"], &[]).expect_err("duplicate");
        assert_eq!(err.contributors, vec!["one", "two"]);
    }

    #[test]
    fn cycle_and_dangling_are_reported() {
        let mut r = Registry::new();
        r.add_theme(crate::ui::theme::greenscreen());
        r.bind_slot("body", "reader", "chat");
        let mut a = action("a", "chat");
        a.depends_on = vec!["b".to_string()];
        let mut b = action("b", "chat");
        b.depends_on = vec!["a".to_string()];
        r.add_action(a);
        r.add_action(b);
        assert!(matches!(r.validate(&["body"], &[]), Err(e) if e.kind == RegistryErrorKind::Cycle));
        let mut r2 = Registry::new();
        r2.add_theme(crate::ui::theme::greenscreen());
        r2.bind_slot("body", "reader", "chat");
        let mut c = action("c", "chat");
        c.depends_on = vec!["missing".to_string()];
        r2.add_action(c);
        assert!(
            matches!(r2.validate(&["body"], &[]), Err(e) if e.kind == RegistryErrorKind::DanglingAction)
        );
    }
}
