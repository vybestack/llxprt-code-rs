//! `context.get`: a read-only estimate of the next discussion request.

use super::{config_root, err, ok, Request, UiReply};
use crate::agent::context_projection::{self, Projection, Route, TERMINAL_RESERVE_TOKENS};
use crate::cli::{self, AppError};
use crate::profile::Profile;
use crate::session::read_view::ReadView;
use crate::session::{ReservedRequest, SessionId, StoreError};
use std::path::{Path, PathBuf};

const DATA_KEYS: [&str; 5] = [
    "draft",
    "overrides",
    "target",
    "use_local",
    "session_revision",
];

struct Failure {
    code: &'static str,
    message: String,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Self::new("session", error.to_string())
    }
}

impl From<AppError> for Failure {
    fn from(error: AppError) -> Self {
        Self::new(error.key, error.message)
    }
}

pub(super) fn context_get(req: Request) -> (UiReply, i32) {
    let root = match config_root(&req) {
        Ok(root) => root,
        Err(reply) => return *reply,
    };
    match project(&req, &root) {
        Ok(data) => ok(req.id, data),
        Err(failure) => err(req.id, failure.code, failure.message, false, 2),
    }
}

/// What the caller asked to have estimated.
struct Query<'a> {
    draft: Option<&'a str>,
    expected_revision: Option<&'a str>,
    profile: String,
    session: SessionId,
    cwd: PathBuf,
}

fn invalid(message: &str) -> Failure {
    Failure::new("invalid_context_request", message)
}

fn query(req: &Request) -> Result<Query<'_>, Failure> {
    let data = match &req.data {
        None => None,
        Some(data) => Some(
            data.as_object()
                .ok_or_else(|| invalid("data must be an object"))?,
        ),
    };
    if let Some(key) = data
        .into_iter()
        .flat_map(|data| data.keys())
        .find(|key| !DATA_KEYS.contains(&key.as_str()))
    {
        return Err(invalid(&format!("unknown data field {key}")));
    }
    let text = |key: &str| match data.and_then(|data| data.get(key)) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| invalid(&format!("{key} must be a string"))),
    };
    let draft = text("draft")?;
    let expected_revision = text("session_revision")?;
    if draft.is_some_and(|draft| draft.len() > crate::session::MAX_PROMPT_BYTES) {
        return Err(Failure::new(
            "prompt_too_large",
            "prompt exceeds the 512 KiB byte limit",
        ));
    }
    let profile = req
        .profile
        .clone()
        .ok_or_else(|| Failure::new("missing_profile", "context.get requires profile"))?;
    let session = SessionId::parse(req.session.as_deref().unwrap_or("default"))
        .map_err(|message| Failure::new("session", message))?;
    let cwd = req
        .cwd
        .as_ref()
        .ok_or_else(|| Failure::new("missing_cwd", "context.get requires cwd"))?
        .canonicalize()
        .ok()
        .filter(|cwd| cwd.is_dir())
        .ok_or_else(|| Failure::new("cwd", "cwd is not a directory"))?;
    Ok(Query {
        draft,
        expected_revision,
        profile,
        session,
        cwd,
    })
}

/// The profile a turn would run under and the route it would send on. No
/// credential is read.
fn resolve_route(
    req: &Request,
    root: &Path,
    profile_name: &str,
) -> Result<(Profile, Route), Failure> {
    let pinned = crate::ui_turn::resolve_without_credentials(
        root,
        profile_name,
        req.profile_revision,
        req.data.as_ref(),
    )
    .map_err(|e| Failure::new(e.code(), e.to_string()))?;
    let args = turn_args(req, profile_name, pinned)?;
    let config_home = crate::config::ConfigHomeRoot::discover()
        .map_err(|message| Failure::new("config-home", message))?;
    let settings = cli::resolve_settings_in(&args, config_home.as_path())?;
    let profile = cli::run::turn_profile(&args, &settings)?;
    let dependencies =
        crate::model_api::RuntimeDependencies::production(config_home, req.localoauth, false);
    let (target, contract) = crate::model_api::describe_route(
        &profile,
        &dependencies,
        settings.provider.model_params_mode.value,
    )
    .map_err(|message| Failure::new("model-config", message))?;
    let route = Route {
        target,
        contract,
        context_limit: profile.ephemeral.context_limit,
        max_output_tokens: profile.ephemeral.max_output_tokens,
    };
    Ok((profile, route))
}

/// Refuses a session that moved on or belongs to another workspace.
fn check_session(view: Option<&ReadView>, query: &Query<'_>) -> Result<Option<String>, Failure> {
    let revision = view.map(|view| {
        let state = view.state();
        format!("{}:{}", state.next_branch_seq, state.provider_epoch)
    });
    if query
        .expected_revision
        .is_some_and(|expected| revision.as_deref() != Some(expected))
    {
        return Err(Failure::new(
            "stale_revision",
            "the session changed since that revision",
        ));
    }
    // The same path and directory identity a reservation requires.
    let identity = crate::tools::WorkspaceCap::open(&query.cwd)
        .map_err(|message| Failure::new("cwd", message))?
        .identity();
    if view.is_some_and(|view| !view.state().pins(&query.cwd, identity)) {
        return Err(Failure::new(
            "workspace_mismatch",
            "the session is pinned to a different workspace",
        ));
    }
    Ok(revision)
}

fn next_request(
    view: Option<&ReadView>,
    branch: Option<&str>,
    prompt: &str,
) -> Result<ReservedRequest, Failure> {
    let unknown = |message: String| Failure::new("unknown_branch", message);
    let Some(view) = view else {
        return match branch {
            Some(_) => Err(unknown("the session has no branches".into())),
            None => Ok(first_request(prompt)),
        };
    };
    if let Some(branch) = branch {
        if view.branch(branch)?.is_none() {
            return Err(unknown(format!("unknown branch {branch}")));
        }
    }
    Ok(view.next_request(branch, prompt)?)
}

/// `basis`, `reason`, `estimated_input` and `margin` of the reply.
type Estimate = (&'static str, Option<&'static str>, Option<u64>, Option<u64>);

fn estimate(
    view: Option<&ReadView>,
    next: &ReservedRequest,
    route: &Route,
    profile: &Profile,
    query: &Query<'_>,
) -> Result<Estimate, Failure> {
    if query.draft.is_some() && next.replay {
        return Ok(("unavailable", Some("replay"), None, None));
    }
    let system = crate::agent::agent_prompt(
        &query.cwd,
        crate::agent::CodingAgent::prompt_reason_note(profile)
            .as_deref()
            .unwrap_or(""),
        false,
        Some(0),
    );
    Ok(
        match context_projection::project(view, next, route, &system, query.draft)? {
            Projection::Estimate {
                tokens,
                anchored,
                margin,
            } => {
                let basis = if anchored {
                    "provider-anchored"
                } else {
                    "neutral-content"
                };
                (basis, None, Some(tokens), margin)
            }
            Projection::CompactionRequired => {
                ("unavailable", Some("compaction_required"), None, None)
            }
        },
    )
}

fn project(req: &Request, root: &Path) -> Result<serde_json::Value, Failure> {
    let query = query(req)?;
    let (profile, route) = resolve_route(req, root, &query.profile)?;
    let view = ReadView::open(&query.session, root)?;
    let view = view.as_ref();
    let revision = check_session(view, &query)?;
    let prompt = query.draft.unwrap_or_default();
    let next = next_request(view, req.branch.as_deref(), prompt)?;
    let (basis, reason, estimated, margin) = estimate(view, &next, &route, &profile, &query)?;
    let parent = next.history.last().map(|turn| turn.branch_id.clone());
    Ok(serde_json::json!({
        "basis": basis,
        "reason": reason,
        "estimated_input": estimated,
        "configured_limit": route.context_limit,
        "output_reserve": route.max_output_tokens,
        "terminal_reserve": TERMINAL_RESERVE_TOKENS,
        "margin": margin,
        "includes_draft": query.draft.is_some(),
        "as_of": {
            "session": query.session.id,
            "session_revision": revision,
            "branch_id": parent,
            "journal": view.map(|view| view.journal_id().to_string()),
            "generation": view.map(ReadView::generation),
            "profile": query.profile,
            "profile_revision": req.profile_revision,
            "model": profile.model,
        },
    }))
}

fn first_request(prompt: &str) -> ReservedRequest {
    ReservedRequest {
        branch_id: String::new(),
        turn: 1,
        attempt: 1,
        replay: false,
        retry: false,
        round_count: 0,
        summary: String::new(),
        prompt: prompt.to_string(),
        history: Default::default(),
        owner: String::new(),
    }
}

/// The settings inputs of the matching `turn.run`.
fn turn_args(req: &Request, profile: &str, pinned: Profile) -> Result<cli::Args, Failure> {
    use clap::Parser as _;
    let mut args = cli::Args::try_parse_from(["llxprt-code-rs"])
        .map_err(|error| Failure::new("usage", error.to_string()))?;
    args.ui_pinned_profile = Some(pinned);
    args.profile = Some(profile.to_string());
    args.cwd = req.cwd.clone();
    args.localoauth = req.localoauth;
    Ok(args)
}
