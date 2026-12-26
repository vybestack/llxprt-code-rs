//! A guest session claims the same generation-one pathname as a local writer.
//! It is a directory, so even a client unaware of containers cannot append to it.
//! Both modes use the same journal codec and session lock.
use super::{AppError, Code, SessionId, SessionStore};
use crate::agent::container::{self, ContainerError, RegistryRecord};
use crate::session::log_file::{LogFile, TranscriptLifecycle, TranscriptSelection};
use crate::session_location::{location, private, root};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    session: String,
    pub name: String,
    pub generation: String,
}

pub(super) fn error(e: ContainerError) -> AppError {
    AppError::new(e.envelope_code(), e.code(), e.to_string())
}

fn mismatch() -> AppError {
    error(ContainerError::Mismatch(
        "session execution target changed; use a new session".into(),
    ))
}

fn invalid(e: impl std::fmt::Display) -> AppError {
    AppError::new(
        Code::Session,
        "session-store",
        format!("container session: {e}"),
    )
}

fn read_binding(path: &Path, id: &SessionId) -> Result<Binding, AppError> {
    let file =
        crate::safe_file::open_regular_nofollow(&path.join("binding.json")).map_err(invalid)?;
    let meta = file.metadata().map_err(invalid)?;
    private(&meta).map_err(invalid)?;
    if meta.nlink() != 1 || meta.len() > 4096 || meta.mode() & 0o222 != 0 {
        return Err(invalid("unsafe binding file"));
    }
    let binding: Binding = serde_json::from_reader(file.take(4097)).map_err(invalid)?;
    if binding.session != id.id
        || !container::is_valid_name(&binding.name)
        || binding.generation.is_empty()
    {
        return Err(invalid("invalid binding"));
    }
    Ok(binding)
}

pub(super) fn existing(
    config: &Path,
    id: &SessionId,
    cwd: &Path,
    selector: Option<&str>,
) -> Result<(Option<SessionStore>, Option<Binding>), AppError> {
    let path = root(config, id).map_err(invalid)?;
    let store = SessionStore::open_existing(id, &path, cwd).map_err(super::run::session_error)?;
    if path == config {
        if store.is_some() && selector.is_some() {
            return Err(mismatch());
        }
        return Ok((store, None));
    }
    let binding = read_binding(&path, id)?;
    if selector != Some(&binding.name) {
        return Err(mismatch());
    }
    if store.is_none() {
        return Err(invalid("missing journal"));
    }
    Ok((store, Some(binding)))
}

// The existing log writer will not mint a key if any generation path exists.
// Before the first guest claim, let that writer initialize an empty public root.
fn initialize(root: &Path) -> Result<(), AppError> {
    if !root.join(".key").try_exists().map_err(invalid)? {
        let temp = SessionId::fresh();
        let _locked = LogFile::create(root, &temp.id, 1).map_err(invalid)?;
        fs::remove_file(root.join(format!("{}.0001.log", temp.id))).map_err(invalid)?;
    }
    Ok(())
}

pub(super) fn claim(
    config: &Path,
    id: &SessionId,
    cwd: &Path,
    record: &RegistryRecord,
) -> Result<SessionStore, AppError> {
    let root = config.join("code-rs-sessions");
    initialize(&root)?;
    let path = location(config, id);
    if root.join(&id.id).symlink_metadata().is_ok()
        || !crate::session::log_file::discover(&root, &id.id)
            .map_err(invalid)?
            .is_empty()
    {
        return Err(mismatch());
    }
    let binding = Binding {
        session: id.id.clone(),
        name: record.name.clone(),
        generation: record.generation.clone(),
    };
    let bytes = serde_json::to_vec(&binding).map_err(invalid)?;
    if bytes.len() > 4096 {
        return Err(invalid("binding too large"));
    }
    // mkdir competes directly with publish-without-replacement in local clients.
    // An interrupted creation remains reserved and fails closed on the next open.
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(invalid)?;
    let store =
        SessionStore::open_in(id, &path, Some(cwd), false).map_err(super::run::session_error)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(path.join("binding.json"))
        .map_err(invalid)?;
    file.write_all(&bytes).map_err(invalid)?;
    file.sync_all().map_err(invalid)?;
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(invalid)?;
    File::open(root)
        .and_then(|dir| dir.sync_all())
        .map_err(invalid)?;
    Ok(store)
}

pub(super) fn live(
    name: &str,
    binding: Option<&Binding>,
) -> Result<(RegistryRecord, std::sync::Arc<container::Lease>), AppError> {
    let lease = container::Lease::acquire(name).map_err(error)?;
    container::check_marker(name).map_err(error)?;
    let record = container::read_record(name).map_err(error)?;
    if binding.is_some_and(|b| b.name != name || b.generation != record.generation) {
        return Err(mismatch());
    }
    Ok((record, std::sync::Arc::new(lease)))
}

/// This is only a preflight for numbered requests. The journal makes the final
/// replay decision while the same session lock is still held.
pub(super) fn replay_candidate(
    store: &SessionStore,
    turn: Option<u32>,
    branch: Option<&str>,
    prompt: &str,
) -> Result<bool, AppError> {
    let Some(turn) = turn else { return Ok(false) };
    let log = store.log().map_err(super::run::session_error)?;
    if let Some(label) = branch {
        let mut next = label.to_owned();
        loop {
            let view = log
                .transcript(TranscriptSelection::Branch(&next))
                .map_err(invalid)?;
            let item = view
                .branches
                .first()
                .ok_or_else(|| invalid("missing branch"))?;
            if item.lifecycle != TranscriptLifecycle::Completed {
                return Err(invalid("branch did not complete"));
            }
            if item.turn == turn {
                return Ok(item.prompt == prompt);
            }
            if item.parent_turn < turn || item.parent_turn >= item.turn {
                return Ok(false);
            }
            next = item
                .parent_branch
                .clone()
                .ok_or_else(|| invalid("missing parent"))?;
        }
    }
    let head = log.head();
    if head.latest_completed.is_none() {
        return Ok(false);
    }
    if head.latest_completed == head.active_tip {
        if let Some(last) = &head.last_attempt {
            if turn >= last.turn {
                return Ok(turn == last.turn
                    && last.prompt_hash == <[u8; 32]>::from(Sha256::digest(prompt)));
            }
        }
    }
    // Selected follows the latest attempt, including an interrupted or failed
    // fork. Reservation instead follows the last completed branch and its parents.
    let selection = if head.active_tip == head.latest_completed
        && log.current_request().map_err(invalid)?.is_none()
    {
        TranscriptSelection::Selected
    } else {
        TranscriptSelection::All
    };
    let view = log.transcript(selection).map_err(invalid)?;
    let mut parent = None;
    for item in view.branches.iter().rev() {
        if item.lifecycle != TranscriptLifecycle::Completed
            || parent.is_some_and(|id| id != &item.branch_id)
        {
            continue;
        }
        if item.turn <= turn {
            return Ok(item.turn == turn && item.prompt == prompt);
        }
        let Some(id) = &item.parent_branch else {
            return Ok(false);
        };
        parent = Some(id);
    }
    Ok(false)
}
