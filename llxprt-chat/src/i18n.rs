//! The UI thread owns language choice. Look up presentation text only, never user data.
use crate::host::registry::Registry;
use std::{cell::Cell, collections::BTreeMap, sync::LazyLock};
type Catalog = BTreeMap<String, String>;
static BOOKS: LazyLock<[Catalog; 3]> = LazyLock::new(|| {
    [
        include_str!("../locales/en.json"),
        include_str!("../locales/es.json"),
        include_str!("../locales/pt.json"),
    ]
    .map(|s| serde_json::from_str(s).expect("valid UI catalog"))
});
thread_local! {static CURRENT:Cell<usize>=const {Cell::new(0)};}

pub fn text(key: &str) -> &'static str {
    BOOKS[CURRENT.get()]
        .get(key)
        .or_else(|| BOOKS[0].get(key))
        .map(String::as_str)
        .unwrap_or("?")
}

pub(crate) fn current() -> &'static str {
    ["en", "es", "pt"][CURRENT.get()]
}
pub fn select(code: &str, registry: &mut Registry) {
    CURRENT.set(match code {
        "es" => 1,
        "pt" => 2,
        _ => 0,
    });
    for a in &mut registry.actions {
        if a.contributor != "chat" {
            continue;
        }
        let key = format!("action.{}", a.id);
        if BOOKS[0].contains_key(&key) {
            a.label = text(&key).into();
            a.hint = text(&format!("{key}.hint")).into();
            a.group = text(&format!("{key}.group")).into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalogs_match_and_switch_without_changing_action_identity() {
        for book in BOOKS.iter() {
            assert!(book.keys().eq(BOOKS[0].keys()));
        }
        let mut registry = crate::chat::plugins::chat_registry().unwrap();
        for (code, label) in [
            ("es", "Sesiones"),
            ("pt", "Sessões"),
            ("unknown", "Sessions"),
        ] {
            select(code, &mut registry);
            assert_eq!(
                crate::chat::reducer::palette_actions(&registry, label)[0].id,
                "sessions"
            );
            assert_eq!(text("action.sessions"), label);
        }
        assert_eq!(crate::ui::text::text_width("a\u{301}界"), 3);
    }
}
