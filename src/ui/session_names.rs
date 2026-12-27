//! Resolve display names only at launch. Turn requests continue to carry IDs.
use crate::session::SessionId;
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(serde::Deserialize)]
struct Preferences {
    version: u32,
    data: Labels,
}
#[derive(serde::Deserialize)]
struct Labels {
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

fn labels() -> Result<BTreeMap<String, String>, String> {
    let Some(home) = std::env::var_os("LLXPRT_CHAT_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".llxprt-chat")))
    else {
        return Ok(BTreeMap::new());
    };
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(home.join("prefs.json")) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(_) => return Err("Cannot read chat names".into()),
    };
    let mut bytes = Vec::new();
    file.take(65537)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read chat names")?;
    let prefs: Preferences =
        serde_json::from_slice(&bytes).map_err(|_| "Invalid chat preferences")?;
    if bytes.len() > 65536 || prefs.version != 1 {
        return Err("Unsupported chat preferences".into());
    }
    Ok(prefs.data.labels)
}

fn choose(
    input: &str,
    labels: &BTreeMap<String, String>,
    page: &serde_json::Value,
) -> Result<String, String> {
    let mut matches = Vec::new();
    for kind in ["items", "states"] {
        for row in page[kind].as_array().ok_or("Invalid session page")? {
            let id = row["id"].as_str().ok_or("Missing session ID")?;
            if input == id {
                return Ok(id.into());
            }
            if row["matches_workspace"] == true && labels.get(id).is_some_and(|name| name == input)
            {
                matches.push(id);
            }
        }
    }
    match matches.as_slice() {
        [] => SessionId::parse(input)
            .map(|s| s.id)
            .map_err(|why| format!("Unknown session name in this workspace; {why}")),
        [id] => Ok((*id).into()),
        _ => Err(format!(
            "Ambiguous session name. Use --session with one of: {}",
            matches.join(", ")
        )),
    }
}

pub fn resolve(input: &str, cwd: Option<&Path>) -> Result<String, String> {
    let names = labels()?;
    if input.is_empty() || !names.values().any(|label| label == input) {
        return SessionId::parse(input)
            .map(|s| s.id)
            .map_err(|why| format!("Unknown session name in this workspace; {why}"));
    }
    let root = crate::session::paths::config_root()?;
    let page = super::workspace::page(&root, Some(cwd.unwrap_or(Path::new("."))), 0, usize::MAX)?;
    choose(input, &names, &page)
}

#[test]
fn session_names_prioritize_ids_and_only_match_current_pins() {
    let mut names = BTreeMap::from([
        ("a".into(), "My chat".into()),
        ("b".into(), "My chat".into()),
        ("x".into(), "a".into()),
    ]);
    let mut page = serde_json::json!({"items":[{"id":"a","matches_workspace":true},{"id":"b","matches_workspace":false},{"id":"x","matches_workspace":true}],"states":[]});
    assert_eq!(choose("a", &names, &page).unwrap(), "a");
    assert_eq!(choose("My chat", &names, &page).unwrap(), "a");
    page["items"][1]["matches_workspace"] = true.into();
    assert!(choose("My chat", &names, &page)
        .unwrap_err()
        .contains("a, b"));
    names.insert("a".into(), "New name".into());
    assert_eq!(choose("My chat", &names, &page).unwrap(), "b");
    assert!(choose("Unknown name", &names, &page).is_err());
    assert_eq!(choose("new-id", &names, &page).unwrap(), "new-id");
}
