//! Account registry: `~/.config/llxprt-env/`, owner-only files, stable
//! nonblocking lease per name, durable active marker. `llxprt-env` is the
//! sole writer of record files.

use std::fs::OpenOptions;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use fs2::FileExt;

use crate::{EnvError, Record};

pub fn validate_name(name: &str) -> Result<(), EnvError> {
    let mut chars = name.chars();
    let ok = chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.len() <= 48
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(EnvError::InvalidName(name.to_string()))
    }
}

pub fn home_dir() -> Result<PathBuf, EnvError> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| EnvError::Io("HOME is not set".into()))
}

pub fn registry_dir() -> Result<PathBuf, EnvError> {
    llxprt_env_primitives::registry_dir().map_err(EnvError::UnsafePath)
}

pub fn ensure_registry_dir() -> Result<PathBuf, EnvError> {
    let dir = registry_dir()?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    check_owner_only_dir(&dir)?;
    Ok(dir)
}

/// The registry is owner-only, and no other account may be able to
/// replace it by renaming an ancestor.
fn check_owner_only_dir(dir: &Path) -> Result<(), EnvError> {
    let unsafe_path =
        |why: &str, p: &Path| EnvError::UnsafePath(format!("registry path {} {why}", p.display()));
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(unsafe_path("is not a real directory", dir));
    }
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if meta.uid() != uid {
        return Err(unsafe_path("is not owned by the current user", dir));
    }
    if meta.mode() & 0o777 != 0o700 {
        return Err(unsafe_path("does not have owner-only permissions", dir));
    }
    for ancestor in std::fs::canonicalize(dir)?.ancestors().skip(1) {
        let m = std::fs::metadata(ancestor)?;
        if m.uid() != uid && m.uid() != 0 {
            return Err(unsafe_path("is controlled by another user", ancestor));
        }
        if m.mode() & 0o022 != 0 && m.mode() & 0o1000 == 0 {
            return Err(unsafe_path("is writable by other users", ancestor));
        }
    }
    Ok(())
}

fn record_path(name: &str) -> Result<PathBuf, EnvError> {
    validate_name(name)?;
    Ok(registry_dir()?.join(format!("{name}.json")))
}

pub fn read_record(name: &str) -> Result<Record, EnvError> {
    let path = record_path(name)?;
    let dir = registry_dir()?;
    if !path_exists(&path)? {
        return Err(EnvError::NotFound(name.to_string()));
    }
    check_owner_only_dir(&dir)?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| EnvError::UnsafePath(format!("record {}: {e}", path.display())))?;
    let meta = file.metadata()?;
    // SAFETY: getuid has no preconditions.
    if !meta.is_file() || meta.mode() & 0o777 != 0o600 || meta.uid() != unsafe { libc::getuid() } {
        return Err(EnvError::UnsafePath(format!(
            "record {} is not an owner-only regular file",
            path.display()
        )));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let rec: Record = serde_json::from_str(&text)
        .map_err(|e| EnvError::Io(format!("record {}: {e}", path.display())))?;
    rec.validate()?;
    if rec.name != name {
        return Err(EnvError::Usage(format!(
            "record {} names a different environment",
            path.display()
        )));
    }
    reject_aliases(&dir, &path, &rec)?;
    Ok(rec)
}

/// Two names must never select one runtime container.
fn reject_aliases(dir: &Path, own: &Path, rec: &Record) -> Result<(), EnvError> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path == own || path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let other: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)
            .map_err(|e| EnvError::Io(format!("record {}: {e}", path.display())))?;
        if other["container_id"].as_str() == Some(&rec.container_id) {
            return Err(EnvError::UnsafePath(format!(
                "record {} duplicates the runtime identity of {}",
                path.display(),
                rec.name
            )));
        }
    }
    Ok(())
}

pub fn path_exists(path: &Path) -> Result<bool, EnvError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub fn record_exists(name: &str) -> Result<bool, EnvError> {
    path_exists(&record_path(name)?)
}

/// Publish through a synced temporary file so readers see a whole
/// record or the previous one.
fn write_file_0600(path: &Path, bytes: &[u8]) -> Result<(), EnvError> {
    let staged = path.with_extension(format!("tmp-{}", new_generation()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&staged, path)?;
    sync_registry()?;
    Ok(())
}

fn publish_record(rec: &Record) -> Result<(), EnvError> {
    let text = serde_json::to_string_pretty(rec).map_err(|e| EnvError::Io(e.to_string()))?;
    write_file_0600(&record_path(&rec.name)?, text.as_bytes())
}

pub fn write_record(rec: &Record) -> Result<(), EnvError> {
    ensure_registry_dir()?;
    rec.validate()?;
    if record_exists(&rec.name)? {
        return Err(EnvError::AlreadyExists(rec.name.clone()));
    }
    publish_record(rec)
}

pub fn update_record(rec: &Record) -> Result<(), EnvError> {
    ensure_registry_dir()?;
    rec.validate()?;
    if !record_exists(&rec.name)? {
        return Err(EnvError::NotFound(rec.name.clone()));
    }
    publish_record(rec)
}

pub fn remove_record(name: &str) -> Result<(), EnvError> {
    let path = record_path(name)?;
    match std::fs::remove_file(&path) {
        Ok(()) => sync_registry(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(EnvError::NotFound(name.to_string()))
        }
        Err(e) => Err(e.into()),
    }
}

pub fn lease_path(name: &str) -> Result<PathBuf, EnvError> {
    validate_name(name)?;
    Ok(registry_dir()?.join(format!("{name}.lease")))
}

pub struct LeaseGuard {
    _file: std::fs::File,
    pub name: String,
}

impl LeaseGuard {
    pub fn name(&self) -> &str {
        &self.name
    }
}

pub fn acquire_lease(name: &str) -> Result<LeaseGuard, EnvError> {
    ensure_registry_dir()?;
    let path = lease_path(name)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    crate::lease::validate_file(&file, &path).map_err(EnvError::UnsafePath)?;
    file.try_lock_exclusive()
        .map_err(|_| EnvError::Busy(name.to_string()))?;
    Ok(LeaseGuard {
        _file: file,
        name: name.to_string(),
    })
}

fn sync_registry() -> Result<(), EnvError> {
    std::fs::File::open(registry_dir()?)?.sync_all()?;
    Ok(())
}

fn marker_path(name: &str) -> Result<PathBuf, EnvError> {
    validate_name(name)?;
    Ok(registry_dir()?.join(format!("{name}.active")))
}

pub fn write_active_marker(name: &str, rec: &Record, invocation: &str) -> Result<(), EnvError> {
    ensure_registry_dir()?;
    let payload = format!("{}\n{}\n{}", rec.generation, invocation, rec.container_id);
    write_file_0600(&marker_path(name)?, payload.as_bytes())?;
    Ok(())
}

pub fn clear_active_marker(name: &str) -> Result<(), EnvError> {
    match std::fs::remove_file(marker_path(name)?) {
        Ok(()) => sync_registry(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn active_marker(name: &str) -> Result<Option<String>, EnvError> {
    match std::fs::read_to_string(marker_path(name)?) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn stat_identity(path: &Path) -> Result<(u64, u64), EnvError> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(EnvError::UnsafePath(format!(
            "{} is a symlink",
            path.display()
        )));
    }
    Ok((meta.dev(), meta.ino()))
}

pub fn now_rfc3339() -> String {
    // No chrono dependency: derive from the system clock as epoch seconds.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Days since epoch -> civil date (Howard Hinnant's algorithm).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

pub fn new_generation() -> String {
    let mut bytes = [0u8; 16];
    let mut hasher = sha2::Sha256::new();
    use sha2::Digest;
    hasher.update(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
            .to_le_bytes(),
    );
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(b"llxprt-env-generation");
    let digest = hasher.finalize();
    bytes.copy_from_slice(&digest[..16]);
    hex(&bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
