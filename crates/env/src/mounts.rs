//! Mount parsing and safety checks. One owner for destination rules and
//! host-path safety. Validation happens before any runtime call.

use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use crate::{EnvError, MountRecord};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub source: PathBuf,
    pub dest: String,
    pub mode: String, // "ro" | "rw"
}

pub fn parse_mount(spec: &str) -> Result<Mount, EnvError> {
    let parts: Vec<&str> = spec.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return Err(EnvError::Usage(format!(
            "mount {spec:?} must be SRC:DST[:ro|rw]"
        )));
    }
    if parts.iter().any(|p| p.is_empty()) {
        return Err(EnvError::Usage(format!("mount {spec:?} has an empty part")));
    }
    let mode = match parts.get(2) {
        None => "ro",
        Some(&"ro") => "ro",
        Some(&"rw") => "rw",
        Some(other) => {
            return Err(EnvError::Usage(format!(
                "mount mode {other:?} must be ro or rw"
            )));
        }
    };
    // The source is embedded in the runtime's comma-separated
    // `--mount` syntax, where these would add or alter options.
    if parts[0].contains([',', '"', '\n']) {
        return Err(EnvError::UnsafePath(format!(
            "mount source {:?} contains a comma, quote or newline",
            parts[0]
        )));
    }
    let source = PathBuf::from(parts[0]);
    if !source.is_absolute() {
        return Err(EnvError::Usage(format!(
            "mount source {:?} must be absolute",
            parts[0]
        )));
    }
    if source
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(EnvError::UnsafePath(format!(
            "mount source {:?} contains traversal",
            parts[0]
        )));
    }
    let dest = parts[1].to_string();
    validate_dest(&dest)?;
    Ok(Mount {
        source,
        dest,
        mode: mode.to_string(),
    })
}

pub fn validate_dest(dest: &str) -> Result<(), EnvError> {
    if !dest.starts_with('/') || dest.contains("..") {
        return Err(EnvError::UnsafePath(format!(
            "destination {dest:?} must be absolute"
        )));
    }
    if dest.contains("//") || dest.ends_with('/') {
        return Err(EnvError::UnsafePath(format!(
            "destination {dest:?} is malformed"
        )));
    }
    if matches!(dest, "/workspace" | "/deps" | "/build") {
        return Ok(());
    }
    if let Some(rest) = dest.strip_prefix("/inputs/") {
        if !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
            && !rest.contains("..")
        {
            return Ok(());
        }
    }
    Err(EnvError::UnsafePath(format!(
        "destination {dest:?} must be /workspace, /deps, /build or /inputs/NAME"
    )))
}

/// Validate the full set: existing directories, no symlink components, no
/// overlaps, no protected trees, rw required for /deps and /build overrides.
pub fn validate_mounts(
    mounts: &[Mount],
    registry_dir: &Path,
    home: &Path,
) -> Result<Vec<(u64, u64)>, EnvError> {
    let mut identities = Vec::new();
    let mut seen_dest: Vec<&str> = Vec::new();
    let mut seen_source: Vec<PathBuf> = Vec::new();
    for m in mounts {
        if seen_dest.contains(&m.dest.as_str()) {
            return Err(EnvError::Usage(format!(
                "duplicate mount destination {}",
                m.dest
            )));
        }
        seen_dest.push(&m.dest);
        if matches!(m.dest.as_str(), "/deps" | "/build") && m.mode != "rw" {
            return Err(EnvError::Usage(format!(
                "{} override requires explicit :rw",
                m.dest
            )));
        }
        let meta = std::fs::symlink_metadata(&m.source).map_err(|e| {
            EnvError::UnsafePath(format!("mount source {}: {e}", m.source.display()))
        })?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(EnvError::UnsafePath(format!(
                "mount source {} must be a real directory",
                m.source.display()
            )));
        }
        // Every component of the source path must be a real
        // directory. A symlinked component anywhere would let the
        // guest reach a different host tree than the one validated,
        // so reject links at any depth (the lexical path the operator
        // typed is the one that must be real). OS prefixes such as
        // `/private` on macOS are ordinary directories, not links.
        let mut cur = PathBuf::from("/");
        for comp in m.source.components().skip(1) {
            cur.push(comp.as_os_str());
            let cm = std::fs::symlink_metadata(&cur).map_err(|e| {
                EnvError::UnsafePath(format!("mount path component {}: {e}", cur.display()))
            })?;
            if cm.file_type().is_symlink() {
                return Err(EnvError::UnsafePath(format!(
                    "mount source component {} is a symlink",
                    cur.display()
                )));
            }
            if !cm.is_dir() {
                return Err(EnvError::UnsafePath(format!(
                    "mount source component {} is not a directory",
                    cur.display()
                )));
            }
        }
        reject_protected(&m.source, registry_dir, home)?;
        if seen_source.iter().any(|s: &PathBuf| s == &m.source) {
            return Err(EnvError::Usage(format!(
                "duplicate mount source {}",
                m.source.display()
            )));
        }
        seen_source.push(m.source.clone());
        scan_tree(&m.source)?;
        identities.push((meta.dev(), meta.ino()));
    }
    // Overlap: no source may be an ancestor of another source.
    for (i, a) in seen_source.iter().enumerate() {
        for b in seen_source.iter().skip(i + 1) {
            if a.starts_with(b) || b.starts_with(a) {
                return Err(EnvError::Usage(format!(
                    "mount sources {} and {} overlap",
                    a.display(),
                    b.display()
                )));
            }
        }
    }
    Ok(identities)
}

/// Reject sockets, devices, FIFOs and submounts anywhere under a bind
/// source. Symlinks are not followed: they resolve inside the guest.
pub fn scan_tree(root: &Path) -> Result<(), EnvError> {
    let device = std::fs::symlink_metadata(root)?.dev();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let unreadable = |e: std::io::Error| {
            EnvError::UnsafePath(format!("cannot scan mount source {}: {e}", dir.display()))
        };
        for entry in std::fs::read_dir(&dir).map_err(unreadable)? {
            let path = entry.map_err(unreadable)?.path();
            let meta = std::fs::symlink_metadata(&path).map_err(unreadable)?;
            let kind = meta.file_type();
            if kind.is_socket() || kind.is_block_device() || kind.is_char_device() || kind.is_fifo()
            {
                return Err(EnvError::UnsafePath(format!(
                    "mount source holds a socket, device or FIFO: {}",
                    path.display()
                )));
            }
            if kind.is_dir() {
                if meta.dev() != device {
                    return Err(EnvError::UnsafePath(format!(
                        "mount source holds a submount: {}",
                        path.display()
                    )));
                }
                pending.push(path);
            }
        }
    }
    Ok(())
}

/// Agent configuration (which holds session storage), the registry and
/// runtime client state.
fn protected_trees(registry_dir: &Path, home: &Path) -> Vec<PathBuf> {
    let mut trees = vec![registry_dir.to_path_buf()];
    trees.extend(
        [
            ".config/llxprt",
            ".config/llxprt-env",
            ".config/llxprt-code",
            "Library/Preferences/llxprt-code",
            ".config/llxprt-code-rs",
            "Library/Application Support/llxprt-code-rs",
            ".docker",
            ".config/containers",
            ".local/share/containers",
        ]
        .map(|p| home.join(p)),
    );
    for name in ["LLXPRT_CONFIG_HOME", "LLXPRT_CONFIG_DIR"] {
        trees.extend(std::env::var_os(name).map(PathBuf::from));
    }
    trees.extend(std::env::var_os("XDG_CONFIG_HOME").map(|p| PathBuf::from(p).join("llxprt-code")));
    for key in ["XDG_CONFIG_HOME", "APPDATA"] {
        trees.extend(std::env::var_os(key).map(|p| PathBuf::from(p).join("llxprt-code-rs")));
    }
    trees
}

fn reject_protected(source: &Path, registry_dir: &Path, home: &Path) -> Result<(), EnvError> {
    // Canonicalize both sides: /var -> /private/var on macOS means
    // the registry dir (under the temp root used in tests) and the
    // source may share a lexical prefix only after resolution.
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let protected: Vec<PathBuf> = protected_trees(registry_dir, home)
        .iter()
        .map(|p| canon(p))
        .collect();
    let source = canon(source);
    for p in &protected {
        if source == *p || source.starts_with(p) || p.starts_with(&source) {
            return Err(EnvError::UnsafePath(format!(
                "mount source {} overlaps protected path {}",
                source.display(),
                p.display()
            )));
        }
    }
    // Reject host control sockets / runtime sockets by path shape,
    // and never expose the home directory tree itself: a bind of
    // `$HOME` (or any ancestor of the protected trees, which the
    // prefix check above already covers for the config dirs) would
    // leak registry, settings and session data.
    let s = source.to_string_lossy();
    if s.contains("/docker.sock")
        || s.contains("/podman.sock")
        || s.contains("/var/run")
        || s.contains("/run/user")
    {
        return Err(EnvError::UnsafePath(format!(
            "mount source {} exposes host control paths",
            source.display()
        )));
    }
    if source == home || home.starts_with(&source) {
        return Err(EnvError::UnsafePath(format!(
            "mount source {} exposes the home directory tree",
            source.display()
        )));
    }
    Ok(())
}

pub fn verify_protected(source: &Path, registry_dir: &Path, home: &Path) -> Result<(), EnvError> {
    reject_protected(source, registry_dir, home)
}

pub fn to_record(
    m: &Mount,
    identity: Option<(u64, u64)>,
    volume_id: Option<String>,
) -> MountRecord {
    MountRecord {
        source: m.source.to_string_lossy().into_owned(),
        dest: m.dest.clone(),
        mode: m.mode.clone(),
        kind: if volume_id.is_some() {
            "volume".into()
        } else {
            "bind".into()
        },
        volume_id,
        source_dev: identity.map(|i| i.0),
        source_ino: identity.map(|i| i.1),
    }
}
