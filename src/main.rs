//! Binary entry: explicit profile finalization precedes the single stdout envelope.

use llxprt_code_rs::{cli, memory_profile::Profiler};

/// `ui` is handled before ordinary prompt parsing: it reads one capped JSON
/// request from stdin and prints one reply. Returns only for other commands.
fn run_ui_if_requested() {
    let argv: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    #[cfg(target_os = "macos")]
    if argv.len() == 1 && argv[0] == "--isolated-writer-v1" {
        std::process::exit(if llxprt_env_primitives::seatbelt::run().is_ok() {
            0
        } else {
            4
        });
    }
    if argv.first().is_none_or(|a| a != "ui") {
        return;
    }
    let rest = &argv[1..];
    let mut version_ok = false;
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == "--api-version" {
            version_ok = rest.get(i + 1).is_some_and(|v| v == "1");
            i += 2;
        } else if let Some(v) = rest[i]
            .to_str()
            .and_then(|s| s.strip_prefix("--api-version="))
        {
            version_ok = v == "1";
            i += 1;
        } else {
            i += 1;
        }
    }
    if !version_ok {
        let reply = serde_json::json!({
            "v": 1, "id": "", "ok": false,
            "error": {"code": "unsupported_version",
                      "message": "ui requires --api-version 1",
                      "retryable": false, "exit": 2}
        });
        println!("{reply}");
        std::process::exit(2);
    }
    if rest.iter().any(|a| a == "--jsonl") {
        llxprt_code_rs::ui::run_managed();
    }
    llxprt_code_rs::ui::run_stdin();
}

fn main() {
    run_ui_if_requested();
    if std::env::args_os().skip(1).eq(["--session-state-versions"]) {
        println!("{}", cli::session_state_versions());
        return;
    }
    let session_hint = cli::session_hint();
    let mut args = cli::parse_args_fallback(&session_hint);
    let resolved = if args.oauth_login || args.command.is_some() || args.print_config {
        llxprt_code_rs::session::SessionId::parse(&args.session).map(|s| s.id)
    } else {
        llxprt_code_rs::ui::session_names::resolve(&args.session, args.cwd.as_deref())
    };
    args.session = match resolved {
        Ok(id) => id,
        Err(message) => {
            let outcome = Err(cli::AppError::new(cli::Code::Usage, "session", message));
            cli::jsonl::finish(cli::json(&outcome, &session_hint));
            std::process::exit(cli::Code::Usage as i32);
        }
    };
    let session_hint = if args.command.is_some() {
        session_hint
    } else {
        args.session.clone()
    };
    if let Err(error) = cli::validate_cli_limits(&args) {
        let outcome = Err(error);
        cli::jsonl::finish(cli::json(&outcome, &session_hint));
        std::process::exit(cli::exit_code(&outcome));
    }
    if render_transcript(&args) {
        return;
    }
    if args.oauth_login {
        match cli::oauth_login(args.localoauth, &args.oauth_bucket) {
            Ok(storage) => println!(
                "{}",
                serde_json::json!({"session_id": args.session, "status": "ok", "oauth_storage": storage})
            ),
            Err(error) => {
                let outcome = Err(error);
                cli::jsonl::finish(cli::json(&outcome, &session_hint));
                std::process::exit(cli::exit_code(&outcome));
            }
        }
        return;
    }
    if args.print_config {
        print_config(&args, &session_hint);
        return;
    }
    let profiler = match args.mem_profile.as_deref() {
        Some(path) => match Profiler::initialize(path) {
            Ok(profiler) => Some(profiler),
            Err(error) => exit_profile_error(&session_hint, error, "ok"),
        },
        None => None,
    };
    let mut guard = cli::RunGuard::default();
    let mut outcome = cli::run_guarded(args, profiler.clone(), &mut guard);
    if let Some(profiler) = profiler {
        if outcome
            .as_ref()
            .err()
            .is_none_or(|error| error.code != cli::Code::Profiling)
        {
            let pre_exit = profiler.event("pre_exit", guard.profile_sample());
            if let Err(error) = pre_exit.and_then(|()| profiler.finalize(outcome_class(&outcome))) {
                let status = session_status(&outcome);
                outcome = Err(profile_error(error, status, &outcome));
            }
        }
    }
    let value = guard.json(&outcome, &session_hint);
    let code = cli::exit_code(&outcome);
    cli::jsonl::finish(value);
    std::process::exit(code);
}

fn print_config(args: &cli::Args, session_hint: &str) {
    match cli::print_config(args) {
        Ok(settings) => println!("{settings}"),
        Err(error) => {
            println!("{}", cli::json(&Err(error), session_hint));
            std::process::exit(cli::Code::Config as i32);
        }
    }
}

fn render_transcript(args: &cli::Args) -> bool {
    if let Some(options) = &args.command {
        match options.render() {
            Ok(output) => print!("{output}"),
            Err(error) => {
                let code = error.code as i32;
                let error = cli::AppError::new(error.code, error.key, error.message);
                println!("{}", cli::json(&Err(error), options.session()));
                std::process::exit(code);
            }
        }
        true
    } else {
        false
    }
}

fn outcome_class(outcome: &Result<cli::RunOutcome, cli::AppError>) -> &'static str {
    match outcome {
        Ok(_) => "ok",
        Err(error) => match error.code {
            cli::Code::Config => "config",
            cli::Code::Session => "session",
            cli::Code::Model => "model",
            cli::Code::Turn | cli::Code::Usage => "turn",
            cli::Code::Profiling => "turn",
        },
    }
}

fn session_status(outcome: &Result<cli::RunOutcome, cli::AppError>) -> String {
    match outcome {
        Ok(_) => "ok".into(),
        Err(error) => error.key.to_string(),
    }
}

fn profile_error(
    error: llxprt_code_rs::memory_profile::ProfilingError,
    status: String,
    outcome: &Result<cli::RunOutcome, cli::AppError>,
) -> cli::AppError {
    let mut app = cli::AppError::profiling(error);
    app.session_status = Some(status.into_boxed_str());
    app.observations = Some(Box::new(cli::FailureObservations {
        telemetry: None,
        retry_attempts: match outcome {
            Ok(run) => Some(run.run.retry_attempts),
            Err(error) => error.retry_attempts(),
        },
    }));
    app
}

fn exit_profile_error(
    session: &str,
    error: llxprt_code_rs::memory_profile::ProfilingError,
    status: &str,
) -> ! {
    let mut app = cli::AppError::profiling(error);
    app.session_status = Some(status.into());
    cli::jsonl::finish(cli::json(&Err(app), session));
    std::process::exit(cli::Code::Profiling as i32)
}
