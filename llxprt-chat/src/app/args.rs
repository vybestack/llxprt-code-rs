//! Launch arguments.

use llxprt_chat::bridge;
use llxprt_chat::chat::bindings::Bindings;
use llxprt_chat::terminal::CopyRoute;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct LaunchArgs {
    pub project: Option<String>,
    pub profile: String,
    pub cwd: PathBuf,
    pub resume: bool,
    pub session: Option<String>,
    pub promptset: Option<String>,
    pub localoauth: bool,
    pub yolo: bool,
    pub worker: PathBuf,
    /// Program given a confirmed link as its only argument.
    pub opener: PathBuf,
    /// Start with mouse reporting on.
    pub mouse: bool,
    pub copy_route: CopyRoute,
    pub hyperlinks: bool,
    pub bindings: Bindings,
}

pub fn parse_args(argv: &[String]) -> Result<LaunchArgs, String> {
    let mut args = LaunchArgs {
        project: std::env::var("LLXPRT_CHAT_PROJECTS").ok(),
        profile: String::new(),
        cwd: PathBuf::from("."),
        session: None,
        resume: false,
        promptset: None,
        localoauth: false,
        yolo: false,
        worker: PathBuf::new(),
        opener: PathBuf::from(if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        }),
        mouse: false,
        copy_route: CopyRoute::default(),
        hyperlinks: true,
        bindings: Bindings::default(),
    };
    let mut overrides = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        let (key, inline) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let next = |i: &mut usize| -> Result<String, String> {
            if let Some(v) = &inline {
                return Ok(v.clone());
            }
            *i += 1;
            argv.get(*i)
                .cloned()
                .ok_or_else(|| llxprt_chat::i18n::render("cli.missing", &[&key.to_string()]))
        };
        match key.as_str() {
            "--project" => {
                let name = next(&mut i)?;
                if name.trim().is_empty()
                    || name.starts_with("--")
                    || name.chars().any(char::is_control)
                {
                    return Err("expected a project name after --project".into());
                }
                args.project = Some(name);
            }
            "--profile" => {
                let name = next(&mut i)?;
                if name.trim().is_empty() || name.starts_with("--") {
                    return Err("missing value for --profile".into());
                }
                args.profile = name;
            }
            "--promptset" => {
                let name = next(&mut i)?;
                if name.starts_with('-')
                    || name.is_empty()
                    || name.len() > 64
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                {
                    return Err(llxprt_chat::i18n::text("cli.set").into());
                }
                args.promptset = Some(name);
            }
            "--cwd" => args.cwd = PathBuf::from(next(&mut i)?),
            "--continue" if inline.is_none() => args.resume = true,
            "--continue" => return Err("--continue takes no value".into()),
            "--session" => args.session = Some(next(&mut i)?),
            "--localoauth" => args.localoauth = true,
            "--yolo" if inline.is_none() => args.yolo = true,
            "--yolo" => return Err("--yolo takes no value".into()),
            "--worker" => args.worker = PathBuf::from(next(&mut i)?),
            "--opener" => args.opener = PathBuf::from(next(&mut i)?),
            "--mouse" => args.mouse = true,
            "--copy" => args.copy_route = next(&mut i)?.parse()?,
            "--no-hyperlinks" => args.hyperlinks = false,
            "--bind" => overrides.push(next(&mut i)?),
            "--help" | "-h" => return Err(llxprt_chat::i18n::text("cli.usage").to_string()),
            other => return Err(llxprt_chat::i18n::render("cli.unknown", &[other])),
        }
        i += 1;
    }
    args.bindings.remap(&overrides).map_err(|e| e.to_string())?;
    if args.cwd.as_os_str().is_empty() || !args.cwd.is_dir() {
        return Err(llxprt_chat::i18n::text("cli.cwd").to_string());
    }
    if let Some(session) = &args.session {
        if args.resume {
            return Err(llxprt_chat::i18n::text("cli.exclusive").into());
        }
        if session.trim().is_empty() {
            return Err(llxprt_chat::i18n::text("cli.session").into());
        }
    }
    if args.worker.as_os_str().is_empty() {
        args.worker = bridge::resolve_worker();
    }
    Ok(args)
}

#[test]
fn optional_profile_is_not_a_missing_option_value() {
    assert!(parse_args(&[]).unwrap().profile.is_empty());
    assert_eq!(
        parse_args(&["--profile".into(), "demo".into()])
            .unwrap()
            .profile,
        "demo"
    );
    for args in [
        vec!["--profile"],
        vec!["--profile="],
        vec!["--profile", "--mouse"],
    ] {
        assert!(parse_args(&args.into_iter().map(String::from).collect::<Vec<_>>()).is_err());
    }
}

#[test]
fn promptset_is_optional_and_takes_a_name() {
    assert_eq!(parse_args(&[]).unwrap().promptset, None);
    assert_eq!(
        parse_args(&["--promptset".into(), "bob".into()])
            .unwrap()
            .promptset
            .as_deref(),
        Some("bob")
    );
    for arg in ["--promptset", "--promptset=", "--promptset=../bob"] {
        assert!(parse_args(&[arg.into()]).is_err());
    }
}
