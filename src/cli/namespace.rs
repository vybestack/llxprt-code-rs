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

fn validate_claim_identity(path: &Path, claimed: &fs::Metadata) -> Result<(), AppError> {
    let current = fs::symlink_metadata(path).map_err(invalid)?;
    if claimed.dev() != current.dev() || claimed.ino() != current.ino() {
        return Err(mismatch());
    }
    Ok(())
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
    let Some(store) = store else {
        return Err(invalid("missing journal"));
    };
    let binding_path = path.join("binding.json");
    if fs::symlink_metadata(&binding_path)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        let pending = {
            let log = store.log().map_err(super::run::session_error)?;
            log.head().active_tip.is_none()
                && log.head().latest_completed.is_none()
                && log.current_request().map_err(invalid)?.is_none()
        };
        if pending {
            if selector.is_none() {
                return Err(mismatch());
            }
            return Ok((Some(store), None));
        }
        return Err(mismatch());
    }
    let binding = read_binding(&path, id)?;
    if selector != Some(&binding.name) {
        return Err(mismatch());
    }
    Ok((Some(store), Some(binding)))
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

pub(super) fn prepare_claim(
    config: &Path,
    id: &SessionId,
    cwd: &Path,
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
    // Reserve and lock the session before the caller takes an environment lease.
    // A failed attachment leaves no binding and therefore cannot become local.
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(invalid)?;
    let claimed = fs::symlink_metadata(&path).map_err(invalid)?;
    let store =
        SessionStore::open_version(id, &path, Some(cwd), false, super::jsonl::new_version())
            .map_err(super::run::session_error)?;
    validate_claim_identity(&path, &claimed)?;
    Ok(store)
}

pub(super) fn release_unbound_claim(
    config: &Path,
    id: &SessionId,
    store: SessionStore,
) -> Result<(), AppError> {
    let path = location(config, id);
    if path.join("binding.json").exists() {
        return Err(invalid("cannot release a bound guest claim"));
    }
    if store.session_dir() != path.join("code-rs-sessions").join(&id.id) {
        return Err(invalid("reserved session path changed"));
    }
    let log = store.log().map_err(super::run::session_error)?;
    let retired_claim = path.with_file_name(format!(".retired-claim-{}", SessionId::fresh().id));
    fs::rename(&path, &retired_claim).map_err(invalid)?;
    File::open(
        path.parent()
            .ok_or_else(|| invalid("missing session parent"))?,
    )
    .and_then(|dir| dir.sync_all())
    .map_err(invalid)?;
    drop(log);
    drop(store);
    fs::remove_dir_all(retired_claim).map_err(invalid)
}

pub(super) fn bind(
    config: &Path,
    id: &SessionId,
    store: &SessionStore,
    record: &RegistryRecord,
) -> Result<(), AppError> {
    let path = location(config, id);
    let journal_root = path.join("code-rs-sessions").join(&id.id);
    if store.session_dir() != journal_root {
        return Err(invalid("reserved session path changed"));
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
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(path.join("binding.json"))
        .map_err(invalid)?;
    file.write_all(&bytes).map_err(invalid)?;
    file.sync_all().map_err(invalid)?;
    File::open(&path)
        .and_then(|dir| dir.sync_all())
        .map_err(invalid)?;
    File::open(config.join("code-rs-sessions"))
        .and_then(|dir| dir.sync_all())
        .map_err(invalid)?;
    Ok(())
}

pub(super) fn check_lease(name: &str) -> Result<(), AppError> {
    container::Lease::check_available(name).map_err(error)
}

pub(super) fn live(
    name: &str,
    binding: Option<&Binding>,
) -> Result<(RegistryRecord, std::sync::Arc<container::Lease>), AppError> {
    let lease = container::Lease::acquire(name).map_err(error)?;
    let record = container::read_record(name).map_err(error)?;
    if binding.is_some_and(|b| b.name != name || b.generation != record.generation) {
        return Err(mismatch());
    }
    container::check_marker(name).map_err(error)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const CHILD_CONFIG: &str = "LLXPRT_TEST_CLAIM_CONFIG";
    const CHILD_SESSION: &str = "LLXPRT_TEST_CLAIM_SESSION";
    const CHILD_READY: &str = "LLXPRT_TEST_CLAIM_READY";
    #[test]
    fn retired_claim_cleanup_cannot_remove_a_new_process_claim() {
        if let (Some(config), Some(session), Some(ready), Some(go)) = (
            std::env::var_os(CHILD_CONFIG),
            std::env::var_os(CHILD_SESSION),
            std::env::var_os(CHILD_READY),
            std::env::var_os(CHILD_GO),
        ) {
            let config = Path::new(&config);
            let id = SessionId::parse(session.to_str().unwrap()).unwrap();
            while location(config, &id).exists() {
                std::thread::yield_now();
            }
            let cwd = std::env::current_dir().unwrap();
            let store = prepare_claim(config, &id, &cwd).unwrap();
            fs::write(ready, b"claimed").unwrap();
            while !Path::new(&go).exists() {
                std::thread::yield_now();
            }
            release_unbound_claim(config, &id, store).unwrap();
            return;
        }

        let config = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let ready = config.path().join("child-ready");
        let go = config.path().join("child-go");
        let id = SessionId::fresh();
        let store = prepare_claim(config.path(), &id, cwd.path()).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::namespace::tests::retired_claim_cleanup_cannot_remove_a_new_process_claim",
                "--nocapture",
            ])
            .env(CHILD_CONFIG, config.path())
            .env(CHILD_SESSION, &id.id)
            .env(CHILD_READY, &ready)
            .env(CHILD_GO, &go)
            .spawn()
            .unwrap();

        release_unbound_claim(config.path(), &id, store).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !ready.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "child did not claim session"
            );
            std::thread::yield_now();
        }
        assert!(location(config.path(), &id).exists());
        assert!(matches!(
            SessionStore::open_existing(&id, &location(config.path(), &id), cwd.path()),
            Err(crate::session::StoreError::Busy)
        ));
        fs::write(&go, b"release").unwrap();
        assert!(child.wait().unwrap().success());
        assert!(!location(config.path(), &id).exists());
    }

    const CHILD_GO: &str = "LLXPRT_TEST_CLAIM_GO";

    #[test]
    fn failed_unbound_claim_can_be_released_without_a_guest_binding() {
        let config = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let id = SessionId::fresh();
        let store = prepare_claim(config.path(), &id, cwd.path()).unwrap();
        let claim_path = location(config.path(), &id);
        assert!(claim_path.exists());
        assert!(!claim_path.join("binding.json").exists());

        release_unbound_claim(config.path(), &id, store).unwrap();

        assert!(!claim_path.exists());
        assert!(existing(config.path(), &id, cwd.path(), None)
            .unwrap()
            .0
            .is_none());
    }

    #[test]
    fn pending_guest_claim_is_never_opened_as_a_local_session() {
        let config = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let id = SessionId::fresh();
        let store = prepare_claim(config.path(), &id, cwd.path()).unwrap();
        drop(store);

        assert!(existing(config.path(), &id, cwd.path(), None).is_err());
        let (store, binding) = existing(config.path(), &id, cwd.path(), Some("review")).unwrap();
        assert!(store.is_some());
        assert!(binding.is_none());
    }

    #[test]
    fn initial_guest_claim_holds_session_lock_before_external_lease() {
        if let (Some(config), Some(session)) = (
            std::env::var_os(CHILD_CONFIG),
            std::env::var_os(CHILD_SESSION),
        ) {
            let config = Path::new(&config);
            let id = SessionId::parse(session.to_str().unwrap()).unwrap();
            let session_root = location(config, &id);
            assert!(matches!(
                SessionStore::open_existing(&id, &session_root, &session_root),
                Err(crate::session::StoreError::Busy)
            ));
            return;
        }

        let config = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let id = SessionId::fresh();
        let store = prepare_claim(config.path(), &id, cwd.path()).unwrap();
        assert!(!store.session_dir().join("binding.json").exists());

        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::namespace::tests::initial_guest_claim_holds_session_lock_before_external_lease",
                "--nocapture",
            ])
            .env(CHILD_CONFIG, config.path())
            .env(CHILD_SESSION, &id.id)
            .status()
            .unwrap();
        assert!(status.success(), "competing process failed: {status}");
        let claim_path = location(config.path(), &id);
        assert!(!claim_path.join("binding.json").exists());
        drop(store);
        let (store, binding) = existing(config.path(), &id, cwd.path(), Some("review")).unwrap();
        assert!(binding.is_none());
        let store = store.unwrap();
        let record = RegistryRecord {
            name: "review".into(),
            generation: "generation-1".into(),
            container_id: "container-1".into(),
            worker_build: "build-1".into(),
            grants: Vec::new(),
        };
        bind(config.path(), &id, &store, &record).unwrap();
        assert_eq!(
            read_binding(&claim_path, &id).unwrap().generation,
            "generation-1"
        );
    }

    #[test]
    fn abandoned_guest_turn_is_recovered_once_on_the_next_open() {
        let config = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let id = SessionId::fresh();
        let store = prepare_claim(config.path(), &id, cwd.path()).unwrap();
        store
            .start_request(None, None, "interrupted guest turn", cwd.path())
            .unwrap();
        drop(store);

        let journal_path = location(config.path(), &id)
            .join("code-rs-sessions")
            .join(format!("{}.0001.log", id.id));
        let recovered = SessionStore::open_existing(&id, &location(config.path(), &id), cwd.path())
            .unwrap()
            .unwrap();
        let state = recovered.snapshot().unwrap();
        assert_eq!(state.branches.len(), 1);
        assert_eq!(
            state.branches[0].lifecycle,
            crate::session::Lifecycle::Interrupted
        );
        let journal = fs::read(&journal_path).unwrap();
        drop(recovered);

        let reopened = SessionStore::open_existing(&id, &location(config.path(), &id), cwd.path())
            .unwrap()
            .unwrap();

        let state = reopened.snapshot().unwrap();
        assert_eq!(state.branches.len(), 1);
        assert_eq!(
            state.branches[0].lifecycle,
            crate::session::Lifecycle::Interrupted
        );
        assert_eq!(fs::read(journal_path).unwrap(), journal);
    }

    #[test]
    fn retired_claim_directory_is_rejected_by_inode_identity() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("claim");
        fs::create_dir(&path).unwrap();
        let claimed = fs::symlink_metadata(&path).unwrap();
        fs::rename(&path, root.path().join("retired")).unwrap();
        fs::create_dir(&path).unwrap();

        let error = validate_claim_identity(&path, &claimed).unwrap_err();
        assert_eq!(error.key, "container-mismatch");
    }
}
