//! A worker process snapshots one set before building its first turn.
use std::collections::BTreeMap;
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    sync::OnceLock,
};
type Set = BTreeMap<&'static str, String>;
static ACTIVE: OnceLock<Set> = OnceLock::new();

pub(super) fn get(key: &str) -> &'static str {
    if let Some(set) = ACTIVE.get() {
        return &set[key];
    }
    // Library-only prompt previews without a worker use the distribution set.
    SEED.iter()
        .find(|(name, _)| *name == key)
        .expect("known prompt key")
        .1
}

pub(crate) fn initialize(home: &Path, name: &str, avoid_emoji: bool) -> Result<(), String> {
    let mut set = load(home, name).map_err(|e| format!("Cannot load prompt set {name}: {e}"))?;
    configure_emoji(&mut set, avoid_emoji);
    let _ = ACTIVE.set(set);
    Ok(())
}

fn configure_emoji(set: &mut Set, avoid: bool) {
    if avoid {
        let note = set["avoid-emoji"].clone();
        let system = set.get_mut("system").expect("loaded system");
        system.push('\n');
        system.push_str(&note);
    }
}
fn load(home: &Path, name: &str) -> std::io::Result<Set> {
    if !crate::session::paths::is_safe_component(name) {
        return Err(std::io::Error::other("expected a single directory name"));
    }
    let parent = home.join("prompts");
    let dir = parent.join(name);
    if parent.is_symlink() || dir.is_symlink() {
        return Err(std::io::Error::other("symlinked prompt directory"));
    }
    let mut set = Set::new();
    for &(key, seed) in SEED {
        let path = dir.join(format!("{key}.md"));
        match path.symlink_metadata() {
            Err(e)
                if (name == "default" || key == "avoid-emoji")
                    && e.kind() == std::io::ErrorKind::NotFound =>
            {
                set.insert(key, seed.to_owned());
                continue;
            }
            Err(e) => return Err(e),
            Ok(meta) if !meta.is_file() => {
                return Err(std::io::Error::other(format!("invalid {key}.md")))
            }
            Ok(_) => {}
        }
        let mut text = String::new();
        fs::File::open(path)?
            .take(65537)
            .read_to_string(&mut text)?;
        if text.len() > 65536 {
            return Err(std::io::Error::other(format!("oversized {key}.md")));
        }
        set.insert(key, text);
    }
    Ok(set)
}

/// Publish missing defaults only after the session has been accepted.
pub(crate) fn seed_defaults(home: &Path) -> std::io::Result<()> {
    let parent = home.join("prompts");
    let dir = parent.join("default");
    if parent.is_symlink() || dir.is_symlink() {
        return Err(std::io::Error::other("symlinked prompt directory"));
    }
    fs::create_dir_all(&dir)?;
    for &(key, seed) in SEED {
        let path = dir.join(format!("{key}.md"));
        if !path.try_exists()? {
            let mut file = tempfile::NamedTempFile::new_in(&dir)?;
            file.write_all(seed.as_bytes())?;
            if let Err(e) = file.persist_noclobber(&path) {
                if e.error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(e.error);
                }
            }
        }
    }
    Ok(())
}

const SEED: &[(&str, &str)] = &[
    (
        "avoid-emoji",
        include_str!("../../prompts/default/avoid-emoji.md"),
    ),
    ("budget", include_str!("../../prompts/default/budget.md")),
    ("effort", include_str!("../../prompts/default/effort.md")),
    (
        "exhausted",
        include_str!("../../prompts/default/exhausted.md"),
    ),
    ("final", include_str!("../../prompts/default/final.md")),
    ("low", include_str!("../../prompts/default/low.md")),
    (
        "no-shell",
        include_str!("../../prompts/default/no-shell.md"),
    ),
    (
        "no-tools",
        include_str!("../../prompts/default/no-tools.md"),
    ),
    (
        "reasoning",
        include_str!("../../prompts/default/reasoning.md"),
    ),
    (
        "remaining",
        include_str!("../../prompts/default/remaining.md"),
    ),
    (
        "retry-short",
        include_str!("../../prompts/default/retry-short.md"),
    ),
    (
        "retry-tool",
        include_str!("../../prompts/default/retry-tool.md"),
    ),
    ("shell", include_str!("../../prompts/default/shell.md")),
    (
        "summary-input",
        include_str!("../../prompts/default/summary-input.md"),
    ),
    (
        "summary-intro",
        include_str!("../../prompts/default/summary-intro.md"),
    ),
    ("summary", include_str!("../../prompts/default/summary.md")),
    ("system", include_str!("../../prompts/default/system.md")),
    (
        "unlimited",
        include_str!("../../prompts/default/unlimited.md"),
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn emoji_setting_controls_prompt() {
        let home = tempfile::tempdir().unwrap();
        let mut set = load(home.path(), "default").unwrap();
        let original = set["system"].clone();
        configure_emoji(&mut set, false);
        assert_eq!(set["system"], original);
        configure_emoji(&mut set, true);
        assert_eq!(set["system"], format!("{original}\n{}", set["avoid-emoji"]));
    }
    #[test]
    fn seed_preserves_edits_and_loads_only_the_named_set() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let original = load(home, "default").unwrap();
        assert!(original["system"].contains("user can override"));
        assert!(original["shell"].contains("By default"));
        assert!(!home.join("prompts").exists());
        seed_defaults(home).unwrap();
        assert_eq!(load(home, "default").unwrap(), original);
        let dir = home.join("prompts/default");
        fs::write(dir.join("system.md"), "My instructions").unwrap();
        fs::write(dir.join("shell.md"), "custom").unwrap();
        seed_defaults(home).unwrap();
        assert_eq!(load(home, "default").unwrap()["shell"], "custom");
        fs::rename(dir, home.join("prompts/bob")).unwrap();
        assert_eq!(load(home, "default").unwrap(), original);
        assert_eq!(load(home, "bob").unwrap()["shell"], "custom");
        assert_eq!(load(home, "bob").unwrap()["system"], "My instructions");
        assert!(load(home, "../bob").is_err());
        assert!(load(home, "missing").is_err());
    }
}
