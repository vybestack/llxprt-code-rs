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

pub(crate) fn initialize(home: &Path) -> Result<(), String> {
    let name = match std::env::var("LLXPRT_PROMPT_SET") {
        Ok(name) => name,
        Err(std::env::VarError::NotPresent) => "default".to_string(),
        Err(_) => return Err("Invalid prompt set name".into()),
    };
    let set = load(home, &name).map_err(|e| format!("Cannot load prompt set {name}: {e}"))?;
    let _ = ACTIVE.set(set);
    Ok(())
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
    if name == "default" {
        fs::create_dir_all(&dir)?;
    }
    for &(key, seed) in SEED {
        let path = dir.join(format!("{key}.md"));
        if name == "default" && !path.try_exists()? {
            let mut file = tempfile::NamedTempFile::new_in(&dir)?;
            file.write_all(seed.as_bytes())?;
            if let Err(e) = file.persist_noclobber(&path) {
                if e.error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(e.error);
                }
            }
        }
        if !path.symlink_metadata()?.is_file() {
            return Err(std::io::Error::other(format!("invalid {key}.md")));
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

const SEED: &[(&str, &str)] = &[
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
    fn seed_preserves_edits_and_loads_only_the_named_set() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let original = load(home, "default").unwrap();
        let dir = home.join("prompts/default");
        fs::write(dir.join("shell.md"), "custom").unwrap();
        assert_eq!(load(home, "default").unwrap()["shell"], "custom");
        fs::rename(dir, home.join("prompts/bob")).unwrap();
        assert_eq!(load(home, "default").unwrap(), original);
        assert_eq!(load(home, "bob").unwrap()["shell"], "custom");
        assert!(load(home, "../bob").is_err());
        assert!(load(home, "missing").is_err());
    }
}
