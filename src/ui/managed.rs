//! A managed invocation owns the process. No stream state is installed for
//! ordinary UI or standalone turns.
use super::*;
use crate::agent::isolated;
use crate::session::{ReservedRequest, SessionStore};
use serde_json::{json, Value};
use std::{
    io::Write,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
    thread,
    time::Duration,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    epoch: u64,
    config_identity: (u64, u64),
    cwd_identity: (u64, u64),
    expected_head: Value,
    environment: String,
    reservation: Option<llxprt_env_primitives::writer::Reservation>,
    limits: Limits,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    wall_ms: u64,
    tool_calls: u32,
}
struct Owner {
    request: Request,
    grant: Grant,
}
static OWNER: OnceLock<Owner> = OnceLock::new();
static HEAD: OnceLock<Value> = OnceLock::new();
static SUPPORT: AtomicBool = AtomicBool::new(false);
pub(crate) fn supports_nudges() -> bool {
    SUPPORT.load(Ordering::Acquire)
}
pub(crate) fn ack(kind: &str, id: &str, status: &str) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let o = OWNER.get().expect("managed control");
    let mut out = io::stdout().lock();
    let event = json!({"kind":kind,"v":1,"run":o.request.id,"epoch":o.grant.epoch,"seq":SEQ.fetch_add(1,Ordering::Relaxed),"id":id,"status":status});
    if writeln!(out, "{event}").and_then(|()| out.flush()).is_err() {
        cancel();
    }
}
pub(crate) fn cancel() {
    if !CANCEL.swap(true, Ordering::AcqRel) {
        thread::spawn(|| {
            thread::sleep(Duration::from_secs(5));
            std::process::exit(7)
        });
    }
}
static CANCEL: AtomicBool = AtomicBool::new(false);
fn cancelled() -> bool {
    CANCEL.load(Ordering::Acquire)
}
fn validate_presence(existing: bool) -> Result<(), AppError> {
    let grant = &OWNER.get().ok_or_else(reject)?.grant;
    if existing == grant.expected_head.is_null() || cancelled() {
        return Err(reject());
    }
    Ok(())
}
fn reject() -> AppError {
    AppError::new(
        Code::Usage,
        "managed_mismatch",
        "managed destination or grant mismatch",
    )
}
fn identity(path: &Path) -> Option<(u64, u64)> {
    let m = path.symlink_metadata().ok()?;
    (m.is_dir() && path.canonicalize().ok()? == path).then(|| (m.dev(), m.ino()))
}
fn head(store: &SessionStore) -> Result<Value, AppError> {
    let log = store.log().map_err(|_| reject())?;
    let r = &OWNER.get().ok_or_else(reject)?.request;
    cursor(&log, r)
}
fn cursor(log: &crate::session::log_file::Store, r: &Request) -> Result<Value, AppError> {
    use sha2::{Digest, Sha256};
    let h = log.head();
    // The initial journal label is shared. Pin the generation file identity
    // as well as the authenticated cursor while the native lock is held.
    let session = parse_session(r).map_err(|_| reject())?;
    let generation = h.generation.checked_add(1).ok_or_else(reject)?;
    let path = config_root(r)
        .map_err(|_| reject())?
        .join("code-rs-sessions")
        .join(format!("{}.{generation:04}.log", session.id));
    let file = path.symlink_metadata().map_err(|_| reject())?;
    if !file.is_file() {
        return Err(reject());
    }
    let encoded = serde_json::to_value(h).map_err(|_| reject())?;
    let identity: [u8; 32] = Sha256::digest(encoded.to_string()).into();
    Ok(
        json!({"file":[file.dev(),file.ino()],"journal":h.journal_id,"generation":h.generation,"tip":h.active_tip.map(|o|o.get()),"identity":identity,"next_branch":h.next_branch_seq}),
    )
}
// Read only after the native writer has released its handle. Never bypass
// contention: a busy or changed journal cannot supply our committed tail.
fn recent(r: &Request, reply: &UiReply) -> Option<Value> {
    tail(r, reply.data.as_ref()?["branch_id"].as_str()?, HEAD.get()?)
}
fn tail(r: &Request, branch: &str, h: &Value) -> Option<Value> {
    use crate::session::history_page::{page_history, PageMode, PageRequest};
    let page = page_history(&PageRequest {
        config_root: crate::session::paths::config_root().ok()?,
        session: parse_session(r).ok()?,
        branch: Some(branch.into()),
        cursor: None,
        mode: PageMode::Tail,
        byte_limit: 2048,
    })
    .ok()?;
    if h["journal"] != page.journal || h["generation"] != page.generation {
        return None;
    }
    let value = serde_json::to_value(page).ok()?;
    (value.to_string().len() <= 16384).then_some(value)
}
/// Called before configuring or reserving a turn, while holding the native lock.
fn validate(
    store: &SessionStore,
    existing: bool,
    config: &Path,
) -> Result<crate::profile::Profile, AppError> {
    let owner = OWNER.get().ok_or_else(reject)?;
    let r = &owner.request;
    let g = &owner.grant;
    let current = head(store)?;
    if cancelled()
        || identity(config) != Some(g.config_identity)
        || identity(r.cwd.as_deref().ok_or_else(reject)?) != Some(g.cwd_identity)
        || store.verify_workspace_identity(g.cwd_identity).is_err()
        || (if g.expected_head.is_null() {
            existing || !current["tip"].is_null()
        } else {
            !existing || current != g.expected_head || current["tip"].is_null()
        })
    {
        return Err(reject());
    }
    if let Some(token) = &g.reservation {
        let pid =
            isolated::start(token, r.cwd.as_deref().ok_or_else(reject)?).map_err(|reason| {
                AppError::new(
                    Code::Usage,
                    if reason == "attachment_busy" {
                        "attachment_busy"
                    } else {
                        "containment_required"
                    },
                    "writer unavailable",
                )
            })?;
        SANDBOX.set(pid).map_err(|_| reject())?;
    }
    crate::ui_turn::resolve_turn(
        config,
        r.profile.as_deref().ok_or_else(reject)?,
        r.profile_revision,
        None,
    )
    .map_err(|_| reject())
}
static SANDBOX: OnceLock<u32> = OnceLock::new();
fn started(store: &SessionStore, r: &ReservedRequest) -> Result<(), AppError> {
    let o = OWNER.get().ok_or_else(reject)?;
    if cancelled() || r.replay || r.retry {
        return Err(reject());
    }
    let supported = store.log().map_err(|_| reject())?.accepts_nudges();
    SUPPORT.store(supported, Ordering::Release);
    let cursor = head(store)?;
    let event = json!({"sandbox":SANDBOX.get(),"kind":"started","file":cursor["file"],"nudges":supported,"id":o.request.id,"epoch":o.grant.epoch,"session":o.request.session,"turn":r.turn,"attempt":r.attempt,"branch":r.branch_id,"journal":cursor["journal"],"prompt":r.prompt.chars().take(512).collect::<String>()});
    let mut out = io::stdout().lock();
    writeln!(out, "{event}")
        .and_then(|_| out.flush())
        .map_err(|_| reject())
}
fn completed(store: &SessionStore) -> Result<(), AppError> {
    HEAD.set(head(store)?).map_err(|_| reject())
}
fn valid_policy(r: &Request, g: &Grant) -> bool {
    match (
        &g.reservation,
        r.tools,
        g.environment.as_str(),
        g.limits.tool_calls,
    ) {
        (None, Some(ToolsPolicy::Native), "delegate" | "delegate:blue", 4) => true,
        (None, Some(ToolsPolicy::None), "discussion", 0) => true,
        (Some(t), Some(ToolsPolicy::Native), "writer", 1) => {
            cfg!(target_os = "macos")
                && t.allocation.run == r.id
                && t.allocation.epoch == g.epoch
                && t.allocation.device.is_none()
        }
        _ => false,
    }
}
fn prepare(line: &[u8]) -> Option<Owner> {
    let mut r = parse_request(line).ok()?;
    let data = r.data.take()?;
    let grant: Grant = serde_json::from_value(data.get("managed")?.clone()).ok()?;
    if data.as_object()?.len() != 1
        || r.v != 1
        || r.op != "turn.run"
        || !valid_policy(&r, &grant)
        || r.scope.is_some()
        || r.mode.is_some()
        || r.limit.is_some()
        || r.cursor.is_some()
        || r.byte_limit.is_some()
        || r.revision.is_some()
        || r.localoauth
        || r.branch.is_some()
        || r.promptset.is_some()
        || r.avoid_emoji
        || r.profile_revision? == 0
        || grant.epoch == 0
        || !(1..=900000).contains(&grant.limits.wall_ms)
        || identity(&config_root(&r).ok()?)? != grant.config_identity
        || identity(r.cwd.as_deref()?)? != grant.cwd_identity
    {
        return None;
    }
    Some(Owner { request: r, grant })
}
pub fn run_managed() -> ! {
    let mut reader = cli::jsonl::Reader::default();
    let Some(owner) = reader
        .next(REQUEST_CAP, &CANCEL)
        .ok()
        .flatten()
        .and_then(|l| prepare(&l))
    else {
        let (reply, _) = err(
            String::new(),
            "invalid_managed",
            "invalid managed turn".into(),
            false,
            2,
        );
        println!("{}", json!({"kind":"final","result":reply}));
        std::process::exit(2)
    };
    let owner = OWNER.get_or_init(|| owner);
    if matches!(
        owner.grant.environment.as_str(),
        "delegate" | "delegate:blue"
    ) {
        crate::jsonl::host::install(
            &owner.request.id,
            owner.grant.epoch,
            owner.grant.environment == "delegate:blue",
        );
    }
    crate::jsonl::install_owner_cancel(&CANCEL);
    cli::run::install_managed(cli::run::ManagedHooks {
        validate_presence,
        validate,
        started,
        completed,
    });
    // The deadline and EOF watchdogs also cover blocking setup and provider calls.
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(owner.grant.limits.wall_ms));
        cancel();
    });
    cli::jsonl::managed(
        reader,
        owner.request.id.clone(),
        owner.grant.epoch,
        cli::jsonl::ControlHooks {
            ack,
            supports_nudges,
            cancel,
        },
    );
    let (reply, code) = run_turn(owner.request.clone());
    let cleanup = if isolated::cleanup() {
        "verified"
    } else {
        "unconfirmed"
    };
    cli::jsonl::stop();
    cli::jsonl::late(&cli::jsonl::take());
    println!(
        "{}",
        json!({"kind":"final","cleanup":cleanup,"result":reply,"epoch":owner.grant.epoch,"head":HEAD.get(),"history":recent(&owner.request,&reply).unwrap_or_else(||json!({"gap":true}))})
    );
    std::process::exit(code)
}

/// Never open a writer to diagnose an orphan. A busy journal supplies no proof.
pub(super) fn evidence(
    r: &Request,
    session: &crate::session::SessionId,
    root: &Path,
) -> Option<Value> {
    use crate::session::log_file::{nudge::Status, Store};
    let cwd = r.cwd.as_deref()?;
    let log = Store::open_read_only(&root.join("code-rs-sessions"), &session.id, cwd).ok()?;
    let workspace = &log.head().workspace;
    if identity(cwd)? != (workspace.dev, workspace.ino) {
        return None;
    }
    let latest = log.page_heading(None, true).ok()??;
    let (branch, turn, attempt) = (latest.branch_id, latest.turn, latest.attempt);
    let head = cursor(&log, r).ok()?;
    let deliveries: Vec<_> = log
        .latest_nudges()
        .ok()?
        .into_iter()
        .map(|d| {
            let status = match d.status {
                Status::Sent => "sent",
                Status::TooLate | Status::Unsent => "unsent",
                Status::Unknown => "unknown",
            };
            json!({"id":d.input.id,"status":status})
        })
        .collect();
    drop(log);
    let history = tail(r, &branch, &head);
    Some(
        json!({"session":session.id,"branch":branch,"turn":turn,"attempt":attempt,"head":head,"history":history,"deliveries":deliveries}),
    )
}
