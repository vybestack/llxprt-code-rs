//! A managed invocation owns the process. No stream state is installed for
//! ordinary UI or standalone turns. The only allowed control is writer loss.
use super::*;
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
    use sha2::{Digest, Sha256};
    let h = log.head();
    let encoded = serde_json::to_value(h).map_err(|_| reject())?;
    let identity: [u8; 32] = Sha256::digest(encoded.to_string()).into();
    Ok(
        json!({"journal":h.journal_id,"generation":h.generation,"tip":h.active_tip.map(|o|o.get()),"identity":identity,"next_branch":h.next_branch_seq}),
    )
}
// Read only after the native writer has released its handle. Never bypass
// contention: a busy or changed journal cannot supply our committed tail.
fn recent(r: &Request, reply: &UiReply) -> Option<Value> {
    use crate::session::history_page::{page_history, PageMode, PageRequest};
    let data = reply.data.as_ref()?;
    let page = page_history(&PageRequest {
        config_root: crate::session::paths::config_root().ok()?,
        session: parse_session(r).ok()?,
        branch: Some(data["branch_id"].as_str()?.into()),
        cursor: None,
        mode: PageMode::Tail,
        byte_limit: 2048,
    })
    .ok()?;
    let h = HEAD.get()?;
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
    crate::ui_turn::resolve_turn(
        config,
        r.profile.as_deref().ok_or_else(reject)?,
        r.profile_revision,
        None,
    )
    .map_err(|_| reject())
}
fn started(store: &SessionStore, r: &ReservedRequest) -> Result<(), AppError> {
    let o = OWNER.get().ok_or_else(reject)?;
    if cancelled() || r.replay || r.retry {
        return Err(reject());
    }
    let event = json!({"kind":"started","id":o.request.id,"epoch":o.grant.epoch,"session":o.request.session,"turn":r.turn,"attempt":r.attempt,"branch":r.branch_id,"journal":head(store)?["journal"],"prompt":r.prompt.chars().take(512).collect::<String>()});
    let mut out = io::stdout().lock();
    writeln!(out, "{event}")
        .and_then(|_| out.flush())
        .map_err(|_| reject())
}
fn completed(store: &SessionStore) -> Result<(), AppError> {
    HEAD.set(head(store)?).map_err(|_| reject())
}
fn prepare(line: &[u8]) -> Option<Owner> {
    let mut r = parse_request(line).ok()?;
    let data = r.data.take()?;
    let grant: Grant = serde_json::from_value(data.get("managed")?.clone()).ok()?;
    if data.as_object()?.len() != 1
        || r.v != 1
        || r.op != "turn.run"
        || r.tools != Some(ToolsPolicy::None)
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
        || grant.environment != "discussion"
        || grant.limits.tool_calls != 0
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
        CANCEL.store(true, Ordering::Release);
    });
    thread::spawn(move || {
        let _ = reader.next(0, &CANCEL);
        CANCEL.store(true, Ordering::Release);
        thread::sleep(Duration::from_secs(5));
        std::process::exit(7)
    });
    let (reply, code) = run_turn(owner.request.clone());
    println!(
        "{}",
        json!({"kind":"final","result":reply,"epoch":owner.grant.epoch,"head":HEAD.get(),"history":recent(&owner.request,&reply).unwrap_or_else(||json!({"gap":true}))})
    );
    std::process::exit(code)
}
