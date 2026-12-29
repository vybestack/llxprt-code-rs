//! Private UI preferences: named-chat labels, theme, and field
//! order. Mirrors the worker's `prefs.*` wire shape so the same
//! value crosses the process boundary without translation.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub hide_emoji: bool,
    #[serde(default)]
    pub field_order: Vec<String>,
}

fn default_theme() -> String {
    "greenscreen".to_string()
}

impl Prefs {
    pub fn label_for(&self, session: &str) -> Option<&str> {
        self.labels.get(session).map(String::as_str)
    }

    pub fn set_label(&mut self, session: impl Into<String>, label: impl Into<String>) {
        self.labels.insert(session.into(), label.into());
    }
}
