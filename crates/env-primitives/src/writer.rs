//! A single administrative writer slot with named aliases. The durable claim
//! fences every alias, even across inventory edits and owner crashes.
use crate::{
    capacity::{allocate, Allocation, Capacity},
    lease,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
};
type Result<T> = std::result::Result<T, &'static str>;
const INVALID: &str = "containment_required";
const LOST: &str = "quarantined";
#[derive(Serialize, Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
struct Policy {
    names: Vec<String>,
    workspace: PathBuf,
    generation: u64,
    grant: String,
    backend: String,
    network: bool,
    cpu_seconds: u64,
    reserved_ram_mib: u64,
    file_bytes: u64,
    capacity: Capacity,
    memory: String,
    git: Option<Git>,
}
#[derive(Serialize, Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
struct Git {
    branch: String,
    head: String,
    common: PathBuf,
}
#[derive(Serialize, Deserialize, PartialEq, Clone)]
pub struct Pin {
    charge: Capacity,
    policy: Policy,
    tree: (u64, u64),
    attachment: (u64, u64),
    output: (u64, u64),
    common: Option<(u64, u64)>,
}
fn identity(path: &Path) -> Result<(u64, u64)> {
    let m = path.symlink_metadata().map_err(|_| INVALID)?;
    if path.canonicalize().ok().as_deref() != Some(path) || !m.is_dir() {
        return Err(INVALID);
    }
    Ok((m.dev(), m.ino()))
}
fn registry(root: &Path) -> Result<()> {
    identity(root)?;
    let m = root.metadata().map_err(|_| INVALID)?;
    // SAFETY: getuid has no preconditions.
    if m.uid() != unsafe { libc::getuid() } || m.mode() & 0o777 != 0o700 {
        return Err(INVALID);
    }
    Ok(())
}
fn existing(path: &Path) -> Result<File> {
    lease::open_existing(path).map_err(|_| INVALID)
}
fn file_id(f: &File) -> Result<(u64, u64)> {
    let m = f.metadata().map_err(|_| INVALID)?;
    Ok((m.dev(), m.ino()))
}
// Explicitly release at scope exit. A concurrent fork can otherwise keep
// the open file description locked until the unrelated child reaches exec.
struct Lock(File);
impl Drop for Lock {
    fn drop(&mut self) {
        // SAFETY: this guard still owns the locked descriptor.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
fn locked(f: File) -> Result<Lock> {
    // SAFETY: borrowed open descriptor; no blocking while holding other locks.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("attachment_busy");
    }
    Ok(Lock(f))
}
// Serialize short administrative operations without waiting on a worker.
// A simultaneous reserve must not permanently strand a verified release.
fn manager(root: &Path) -> Result<Lock> {
    use std::time::{Duration, Instant};
    let until = Instant::now() + Duration::from_millis(250);
    loop {
        if let Ok(lock) = locked(File::open(root).map_err(|_| INVALID)?) {
            return Ok(lock);
        }
        if Instant::now() >= until {
            return Err("inventory_busy");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn read<T: serde::de::DeserializeOwned>(f: File) -> Result<T> {
    if f.metadata().map_err(|_| INVALID)?.len() > 16384 {
        return Err(INVALID);
    }
    serde_json::from_reader(f.take(16385)).map_err(|_| INVALID)
}
#[cfg(target_os = "macos")]
mod git;
fn git_identity(tree: &Path, expected: Option<&Git>) -> Result<Option<(u64, u64)>> {
    let common = tree.join(".git");
    let Some(g) = expected else {
        return if occupied(&common)? {
            Err("git_changed")
        } else {
            Ok(None)
        };
    };
    if common != g.common {
        return Err("git_changed");
    }
    #[cfg(target_os = "macos")]
    {
        let id = identity(&common)?;
        git::verify(g)?;
        Ok(Some(id))
    }
    #[cfg(not(target_os = "macos"))]
    Err(INVALID)
}
pub fn pin(root: &Path, tree: &Path, name: &str) -> Result<Pin> {
    registry(root)?;
    let policy: Policy = read(existing(&root.join("writer.inventory"))?)?;
    if !cfg!(target_os = "macos")
        || tree.starts_with(root)
        || root.starts_with(tree)
        || policy.workspace != tree
        || !policy.names.iter().any(|n| n == name)
        || policy.generation == 0
        || policy.network
        || policy.memory != "fixed_payload"
        || policy.grant != "write_file"
        || policy.backend != "seatbelt"
        || (
            policy.cpu_seconds,
            policy.reserved_ram_mib,
            policy.file_bytes,
        ) != (2, 64, 4096)
    {
        return Err(INVALID);
    }
    Ok(Pin {
        charge: Capacity::WRITER,
        tree: identity(tree)?,
        common: git_identity(tree, policy.git.as_ref())?,
        attachment: file_id(&existing(&root.join("attachment"))?)?,
        output: file_id(&existing(&tree.join("result.txt"))?)?,
        policy,
    })
}
#[derive(Serialize, Deserialize, PartialEq, Clone)]
pub struct Reservation {
    pub allocation: Allocation,
    pub name: String,
    pub pin: Pin,
}
/// Both locks live through worker exit. An unrelated attachment holder must
/// not prevent rollback of an unused administrative claim.
pub struct Attachment {
    _claim: Lock,
    _worker: Lock,
    output: File,
}
impl Attachment {
    pub fn check_size(&self, expected: u64) -> Result<()> {
        if self.output.metadata().map_err(|_| LOST)?.len() != expected {
            return Err(LOST);
        }
        Ok(())
    }
}
impl Reservation {
    pub fn reserve(root: &Path, name: &str, pin: Pin, run: &str, epoch: u64) -> Result<Self> {
        let allocation = allocate(run, epoch, &[], &[], None)?;
        let claim = Self {
            allocation,
            name: name.into(),
            pin,
        };
        let guard = manager(root)?;
        claim.current(root)?;
        if occupied(&root.join(QUARANTINE))? {
            return Err(LOST);
        }
        let path = root.join("writer.claim");
        if occupied(&path)? {
            let previous: Self = read(existing(&path)?).map_err(|_| LOST)?;
            return Err(if previous.allocation.epoch == epoch {
                "writer_busy"
            } else {
                LOST
            });
        }
        claim
            .pin
            .policy
            .capacity
            .remaining(claim.pin.charge)
            .ok_or("capacity_insufficient")?;
        let bytes = serde_json::to_vec(&claim).map_err(|_| LOST)?;
        // A readable inventory can expand beyond the reader cap inside a token.
        if bytes.len() > 16384 {
            return Err(INVALID);
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|_| LOST)?;
        if file
            .write_all(&bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| guard.0.sync_all())
            .is_err()
        {
            // Only roll back this exact provisional inode under the manager lock.
            let path = root.join("writer.claim");
            if lease::validate_file(&file, &path).is_ok() {
                fs::remove_file(path)
                    .and_then(|()| guard.0.sync_all())
                    .map_err(|_| LOST)?;
                return Err("reservation_failed");
            }
            return Err(LOST);
        }
        Ok(claim)
    }
    fn current(&self, root: &Path) -> Result<()> {
        if self.pin != pin(root, &self.pin.policy.workspace, &self.name)? {
            return Err("stale_inventory");
        }
        Ok(())
    }
    pub fn verify(&self, root: &Path) -> Result<()> {
        self.current(root)?;
        if occupied(&root.join(QUARANTINE))?
            || self
                .pin
                .policy
                .capacity
                .remaining(self.pin.charge)
                .is_none()
            || read::<Self>(existing(&root.join("writer.claim"))?)? != *self
        {
            return Err(LOST);
        }
        Ok(())
    }
    pub fn attach(&self, root: &Path, tree: &Path) -> Result<(Attachment, File)> {
        let lock = locked(existing(&root.join("attachment"))?)?;
        let claim = locked(existing(&root.join("writer.claim"))?)?;
        self.verify(root)?;
        lease::validate_file(&claim.0, &root.join("writer.claim")).map_err(|_| LOST)?;
        if tree != self.pin.policy.workspace || file_id(&lock.0)? != self.pin.attachment {
            return Err(INVALID);
        }
        // Never overwrite existing bytes, even if a non-cooperating editor
        // races the final empty-file check. Verify size again after the write.
        let path = tree.join("result.txt");
        let output = OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|_| INVALID)?;
        // Keep this lock on the open file description through dup/exec.
        // Unlike Lock, never explicitly unlock: an orphaned sandbox may
        // still have stdout open after both owner and worker have died.
        // SAFETY: output is an open file owned by this attachment.
        if unsafe { libc::flock(output.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("output_busy");
        }
        lease::validate_file(&output, &path).map_err(|_| INVALID)?;
        if file_id(&output)? != self.pin.output
            || output.metadata().map_err(|_| INVALID)?.len() != 0
        {
            return Err("output_not_empty");
        }
        Ok((
            Attachment {
                _claim: claim,
                _worker: lock,
                output: output.try_clone().map_err(|_| INVALID)?,
            },
            output,
        ))
    }
    pub fn release(&self, root: &Path) -> Result<()> {
        let guard = manager(root)?;
        self.current(root)?;
        if occupied(&root.join(QUARANTINE))? {
            return Err(LOST);
        }
        if !occupied(&root.join("writer.claim"))? {
            return Ok(());
        }
        let _claim = locked(existing(&root.join("writer.claim"))?)?;
        self.verify(root)?;
        fs::remove_file(root.join("writer.claim"))
            .and_then(|()| guard.0.sync_all())
            .map_err(|_| LOST)
    }
    /// Move only the matching claim. This also invalidates any late attach.
    /// Identity drift must not prevent fencing; it MUST prevent clearance.
    pub fn quarantine(&self, root: &Path) -> Result<()> {
        registry(root)?;
        let guard = manager(root)?;
        let active = root.join("writer.claim");
        let fenced = root.join(QUARANTINE);
        if occupied(&fenced)? {
            return if read::<Self>(existing(&fenced)?)? == *self {
                Ok(())
            } else {
                Err(LOST)
            };
        }
        if read::<Self>(existing(&active)?)? != *self {
            return Err(LOST);
        }
        fs::rename(active, fenced)
            .and_then(|()| guard.0.sync_all())
            .map_err(|_| LOST)
    }
}
const QUARANTINE: &str = "writer.quarantine";
fn occupied(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(LOST),
    }
}
/// Only an explicitly fenced, unchanged, empty attachment can be cleared.
/// Never signal a process or modify a user's checkout to make this pass.
pub fn clear_quarantine(root: &Path, run: &str, epoch: u64) -> Result<()> {
    registry(root)?;
    let guard = manager(root)?;
    let path = root.join(QUARANTINE);
    if occupied(&root.join("writer.claim"))? || !occupied(&path)? {
        return Err("not_quarantined");
    }
    let claim = locked(existing(&path)?)?;
    let token: Reservation = read(claim.0.try_clone().map_err(|_| LOST)?)?;
    if token.allocation.run != run || token.allocation.epoch != epoch {
        return Err("wrong_allocation");
    }
    let worker = locked(existing(&root.join("attachment"))?)?;
    token.current(root)?;
    let output = locked(existing(&token.pin.policy.workspace.join("result.txt"))?)?;
    if file_id(&worker.0)? != token.pin.attachment || file_id(&output.0)? != token.pin.output {
        return Err(LOST);
    }
    if output.0.metadata().map_err(|_| LOST)?.len() != 0 {
        return Err("output_not_empty");
    }
    lease::validate_file(&claim.0, &path).map_err(|_| LOST)?;
    fs::remove_file(path)
        .and_then(|()| guard.0.sync_all())
        .map_err(|_| LOST)
}

/// Administrative view only. Neither this snapshot nor a free writer slot
/// proves the independent worker lock can be taken.
pub fn inventory(root: &Path) -> serde_json::Value {
    use serde_json::json;
    let unavailable = json!({"writer":null,"gpu":[]});
    if registry(root).is_err() {
        return unavailable;
    }
    let Ok(_guard) = manager(root) else {
        return unavailable;
    };
    let Ok(policy) = existing(&root.join("writer.inventory")).and_then(read::<Policy>) else {
        return unavailable;
    };
    let fenced = root.join(QUARANTINE);
    let quarantined = occupied(&fenced).unwrap_or(true);
    let path = if quarantined {
        fenced
    } else {
        root.join("writer.claim")
    };
    let reserved = occupied(&path).unwrap_or(true);
    let held = existing(&path).and_then(read::<Reservation>).ok();
    let allocation = held.as_ref().map(|r| &r.allocation);
    let valid = !reserved
        || held
            .as_ref()
            .is_some_and(|r| r.pin.charge == Capacity::WRITER);
    let cleanup = quarantined.then_some("llxprt-env clear-quarantine RUN EPOCH");
    let used = if reserved {
        Capacity::WRITER
    } else {
        Capacity::default()
    };
    let remaining = policy.capacity.remaining(used).filter(|_| valid);
    json!({"writer":{"names":policy.names,"backend":policy.backend,"generation":policy.generation,
        "network":policy.network,"grant":policy.grant,"cpu_seconds":policy.cpu_seconds,
        "reserved_ram_mib":policy.reserved_ram_mib,"file_bytes":policy.file_bytes,
        "memory":policy.memory,"capacity":policy.capacity,"used":used,"remaining":remaining,"cleanup":cleanup,
        "quarantined":quarantined,"reserved":reserved,"allocation":allocation},"gpu":[]})
}
