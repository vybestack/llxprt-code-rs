//! `turn.run`: one discussion turn under an explicit tools policy.
use super::*;

/// The fields a turn cannot run without, checked before anything is read.
struct Turn {
    profile: String,
    cwd: PathBuf,
    prompt: String,
    session: String,
    tools: ToolsPolicy,
}

type Refusal = Box<(UiReply, i32)>;

fn refuse(req: &Request, code: &'static str, message: &str) -> Refusal {
    Box::new(err(req.id.clone(), code, message.to_string(), false, 2))
}

fn required(req: &Request) -> Result<Turn, Refusal> {
    let Some(profile) = req.profile.clone() else {
        return Err(refuse(req, "missing_profile", "turn.run requires profile"));
    };
    let Some(cwd) = req.cwd.clone() else {
        return Err(refuse(req, "missing_cwd", "turn.run requires cwd"));
    };
    let Some(prompt) = req.prompt.clone() else {
        return Err(refuse(req, "missing_prompt", "turn.run requires prompt"));
    };
    let Some(tools) = req.tools else {
        return Err(refuse(
            req,
            "missing_tools",
            "turn.run requires an explicit tools policy",
        ));
    };
    if tools == ToolsPolicy::Reads {
        return Err(refuse(
            req,
            "unsupported_tools_policy",
            "reads tools policy is not supported",
        ));
    }
    if prompt.len() > crate::session::MAX_PROMPT_BYTES {
        return Err(refuse(
            req,
            "prompt_too_large",
            "prompt exceeds the 512 KiB byte limit",
        ));
    }
    let Some(session) = req.session.clone() else {
        return Err(refuse(req, "missing_session", "turn.run requires session"));
    };
    if let Err(message) = crate::session::SessionId::parse(&session) {
        return Err(refuse(req, "session", &message));
    }
    if !cwd.is_dir() {
        return Err(refuse(req, "cwd", "cwd is not a directory"));
    }
    Ok(Turn {
        profile,
        cwd,
        prompt,
        session,
        tools,
    })
}

/// Branch, request id and profile name checks that follow target resolution.
fn check_identity(req: &Request, profile: &str) -> Result<(), Refusal> {
    if let Some(branch) = &req.branch {
        if let Err(message) = crate::session::SessionId::parse(branch) {
            return Err(refuse(req, "branch", &message));
        }
    }
    if req.id.trim().is_empty() {
        return Err(refuse(req, "missing_id", "turn.run requires a request id"));
    }
    if req.id.len() > 128 || !req.id.chars().all(|c| !c.is_control()) {
        return Err(refuse(
            req,
            "invalid_id",
            "request id exceeds 128 bytes or contains control characters",
        ));
    }
    if profile.trim().is_empty() {
        return Err(refuse(
            req,
            "missing_profile",
            "turn.run requires a non-empty profile",
        ));
    }
    Ok(())
}

/// Resolve the turn target before dispatch: saved-profile connection, explicit
/// target and use-local overrides must reach the worker request, not merely the
/// revision check. Also says whether the target signs in with local OAuth.
fn pin(req: &Request, profile: &str) -> Result<(crate::profile::Profile, bool), Refusal> {
    let Ok(root) = config_root(req) else {
        return Err(refuse(req, "config", "configuration root unavailable"));
    };
    let pinned =
        crate::ui_turn::resolve_turn(&root, profile, req.profile_revision, req.data.as_ref())
            .map_err(|e| refuse(req, e.code(), &e.to_string()))?;
    let localoauth = req.localoauth
        || req
            .data
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .and_then(|m| m.get("target"))
            .and_then(|t| t.get("connection"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| {
                crate::connections::get_connection(&root, id)
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.auth_source.kind == "local-oauth")
            });
    Ok((pinned, localoauth))
}

fn turn_args(
    turn: Turn,
    pinned: crate::profile::Profile,
    localoauth: bool,
    branch: Option<String>,
) -> cli::Args {
    cli::Args {
        ui_pinned_profile: Some(pinned),
        container: None,
        session_state_versions: false,
        unattended: false,
        command: None,
        emit: vec![crate::transcript::Emit::All],
        session: turn.session,
        turn: None,
        branch,
        profile: Some(turn.profile),
        profile_load: None,
        cwd: Some(turn.cwd),
        prompt: Some(turn.prompt),
        avoid_emoji: false,
        promptset: None,
        cache_observations: None,
        telemetry_output: None,
        mem_profile: None,
        allow_insecure_http: false,
        localoauth,
        oauth_login: false,
        oauth_bucket: "default".into(),
        allow_shell: turn.tools == ToolsPolicy::Yolo,
        max_tool_calls: None,
        turn_time: None,
        max_shell_output: None,
        max_tool_output: None,
        max_turn_output: None,
        digest_size_floor: None,
        model_params_mode: None,
        request_timeout: None,
        print_config: false,
    }
}

pub(super) fn run_turn(req: Request) -> (UiReply, i32) {
    let prepared = required(&req).and_then(|turn| {
        let (pinned, localoauth) = pin(&req, &turn.profile)?;
        check_identity(&req, &turn.profile)?;
        Ok((turn, pinned, localoauth))
    });
    let (turn, pinned, localoauth) = match prepared {
        Ok(prepared) => prepared,
        Err(reply) => return *reply,
    };
    let session_id = turn.session.clone();
    let tools = turn.tools;
    let mut args = turn_args(turn, pinned, localoauth, req.branch.clone());
    args.avoid_emoji = req.avoid_emoji;
    args.promptset.clone_from(&req.promptset);
    let mut outcome = if matches!(tools, ToolsPolicy::Native | ToolsPolicy::Yolo) {
        cli::run_profiled(args, None)
    } else {
        cli::run_discussion(args)
    };
    if let Err(error) = &mut outcome {
        if error.key == "session-store" {
            if let Some(reason) = workspace::mismatch(&req) {
                error.message = reason;
            }
        }
    }
    reply(req.id, &session_id, &outcome)
}

/// Wrap the headless envelope in the UI reply without a second answer: the
/// envelope's summary is the only summary carried.
fn reply(
    id: String,
    session_id: &str,
    outcome: &Result<cli::RunOutcome, AppError>,
) -> (UiReply, i32) {
    match outcome {
        Ok(_) => {
            let value = cli::json(outcome, session_id);
            (
                UiReply {
                    v: API_VERSION,
                    id,
                    ok: true,
                    data: Some(value),
                    error: None,
                },
                0,
            )
        }
        Err(error) => {
            // A worker error is still exactly one reply: carry the
            // envelope as data so the caller can inspect session
            // identity, while `ok:false` plus the typed error and
            // nonzero exit keep the failure visible at the boundary.
            let value = cli::json(outcome, session_id);
            (
                UiReply {
                    v: API_VERSION,
                    id,
                    ok: false,
                    data: Some(value),
                    error: Some(UiError {
                        code: error.envelope_code.unwrap_or(error.key),
                        message: error.message.clone(),
                        retryable: false,
                        exit: Some(error.code as i32),
                    }),
                },
                error.code as i32,
            )
        }
    }
}
