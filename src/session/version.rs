//! Read-only identification. Never use a directory as the target of a log open.
use super::*;
use crate::safe_file::read_artifact;
use serde::Deserialize;
use std::io::Read;

#[derive(Deserialize)]
struct Manifest {
    format_version: u32,
    current: Option<Current>,
}
#[derive(Deserialize)]
struct Current {
    snapshot: String,
}
#[derive(Deserialize)]
struct Snapshot {
    state: State,
}
#[derive(Deserialize)]
struct State {
    version: u32,
}

fn older_format_version(dir: &openat::Dir) -> Option<u32> {
    let bytes = read_artifact(dir, "session.manifest.json", 256 * 1024).ok()?;
    let manifest: Manifest = serde_json::from_slice(&bytes).ok()?;
    // The version-10 manifest used a separate container version (1).
    if manifest.format_version != 1 {
        return Some(manifest.format_version);
    }
    let name = manifest.current?.snapshot;
    if name.contains(['/', '\\', '\0']) || matches!(name.as_str(), "." | ".." | "") {
        return None;
    }
    let bytes = read_artifact(
        dir,
        &name,
        36 * 1024 * 1024
            + 4096
            + MAX_TOOL_ENTRIES * (6 * crate::limits::MAX_TOOL_CALL_ID_BYTES + 3),
    )
    .ok()?;
    Some(
        serde_json::from_slice::<Snapshot>(&bytes)
            .ok()?
            .state
            .version,
    )
}

pub(super) fn refuse_directory(root: &Path, name: &str) -> Result<(), StoreError> {
    if !is_safe_component(name) {
        return Err(StoreError::Invalid("invalid session name".into()));
    }
    match std::fs::symlink_metadata(root.join(name)) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(StoreError::Io(e.to_string())),
        Ok(m) if !m.is_dir() => return Err(StoreError::Invalid("unexpected session path".into())),
        _ => (),
    }
    let dir = crate::tools::open_root(&root.join(name)).map_err(StoreError::Io)?;
    Err(match older_format_version(&dir){
        Some(found) if found!=STORE_VERSION=>StoreError::UnsupportedFormat{found},
        _=>StoreError::Corrupt(format!("Existing session directory cannot be opened by this format-{STORE_VERSION} build. Start a new session. No files were changed.")),
    })
}

/// Error envelopes may query a busy store. Probe the header without taking a lock.
pub(crate) fn persisted_version(name: &str) -> Option<u32> {
    let root = paths::sessions_root().ok()?;
    match refuse_directory(&root, name) {
        Err(StoreError::UnsupportedFormat { found }) => return Some(found),
        Err(_) => return None,
        Ok(()) => (),
    }
    let generation = log_file::discover(&root, name).ok()?.pop()?;
    let dir = crate::tools::open_root(&root).ok()?;
    let mut file = open_regular_at(
        &dir,
        &format!("{name}.{generation:04}.log"),
        libc::O_RDONLY,
        0,
    )
    .ok()?;
    let mut header = [0; log_file::format::FILE_HEADER_SIZE];
    file.read_exact(&mut header).ok()?;
    match log_file::format::FileHeader::decode(header) {
        Ok(h) if h.generation == generation => Some(h.version.into()),
        Err(LogError::Version(v)) => Some(v.into()),
        _ => None,
    }
}
