//! Bounded shell-tool execution and diagnostics.

use super::*;

fn shell_timeout_request(
    args: &BTreeMap<String, JsonValue>,
    policy: ShellTimeoutPolicy,
) -> Result<(Option<std::time::Duration>, String, bool), String> {
    let requested = match args.get("timeout_seconds") {
        None => policy.default,
        Some(JsonValue::Number(value)) if value.as_i64() == Some(-1) => None,
        Some(JsonValue::Number(value)) => Some(std::time::Duration::from_secs(
            value
                .as_u64()
                .filter(|seconds| *seconds > 0)
                .ok_or_else(|| {
                    "argument 'timeout_seconds' must be -1 (unlimited) or a positive integer"
                        .to_string()
                })?,
        )),
        Some(_) => return Err("argument 'timeout_seconds' must be an integer".into()),
    };
    let effective = if args.contains_key("timeout_seconds") {
        policy.clamp(requested)
    } else {
        policy.resolve(None)
    };
    let label = requested.map_or_else(
        || "unlimited".to_string(),
        |timeout| format!("{}s", timeout.as_secs()),
    );
    Ok((effective, label, effective != requested))
}

/// Tells the model where the whole output is, or that the rest of it is gone.
fn saved_note(saved: &Result<crate::process::SavedOutput, String>) -> String {
    match saved {
        Ok(saved) if saved.bytes == saved.total => format!(
            "\n[output truncated; all {} bytes saved to {}; read parts of it with tail, grep or sed -n]",
            saved.total,
            saved.path.display()
        ),
        Ok(saved) => format!(
            "\n[output truncated; first {} of {} bytes saved to {}; read parts of it with tail, grep or sed -n]",
            saved.bytes,
            saved.total,
            saved.path.display()
        ),
        Err(error) => {
            format!("\n[output truncated; the rest was lost because it could not be saved: {error}]")
        }
    }
}

fn saved_output_note(
    saved: Option<&Result<crate::process::SavedOutput, String>>,
    max_output: usize,
) -> String {
    let note = saved.map(saved_note).unwrap_or_default();
    if note.len() < max_output {
        return note;
    }
    // A file the model is never told about would only be litter.
    if let Some(Ok(saved)) = saved {
        let _ = std::fs::remove_file(&saved.path);
    }
    String::new()
}

/// Run a shell command via the shared bounded runner. Nonzero exit, a signal, or a timeout
/// is an `Err` carrying the captured output (the model sees `ok=false`).
pub(super) fn shell_tool(
    fd: i32,
    args: &BTreeMap<String, JsonValue>,
    policy: ShellTimeoutPolicy,
    max_output: usize,
    guest_env: &[(String, String)],
) -> Result<String, String> {
    reject_unknown(args, &["command", "timeout_seconds"])?;
    let command = arg_str(args, "command", true)?.unwrap();
    if command.trim().is_empty() {
        return Err("command must not be empty".into());
    }
    let (timeout, requested_label, clamped) = shell_timeout_request(args, policy)?;
    let o = crate::process::run_cmd(crate::process::CmdSpec {
        program: "/bin/sh".to_string(),
        args: vec!["-c".to_string(), command.to_string()],
        cwd: None,
        cwd_fd: Some(fd),
        env_add: guest_env.to_vec(),
        timeout,
        max_output,
        save_overflow: true,
    })?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    // Every model-visible shell string (success or failure diagnostic) is bounded as one
    // value, framing and combined output included, to `max_output`.
    let clamp_note = if clamped {
        format!(
            " (requested timeout {requested_label}; effective timeout {}s)",
            timeout.map_or(0, |timeout| timeout.as_secs())
        )
    } else {
        String::new()
    };
    let framing = if o.timed_out {
        format!(
            "command timed out after {} ms{}; partial filesystem effects may remain. Do not treat a created directory as a usable worktree; verify repository identity before destructive Git actions. Preserve this failed attempt; output:\n",
            timeout.map_or(0, |timeout| timeout.as_millis()),
            clamp_note,
        )
    } else {
        match o.status {
            Some(0) if clamped => {
                format!(
                    "[requested timeout {requested_label}; effective timeout {}s]\n",
                    timeout.map_or(0, |timeout| timeout.as_secs())
                )
            }
            Some(0) => String::new(),
            Some(code) => format!("command exited with {code}{clamp_note}; output:\n"),
            None => format!("command was killed by a signal{clamp_note}; output:\n"),
        }
    };
    let note = saved_output_note(o.saved.as_ref(), max_output);
    let max_output = max_output - note.len();
    let bounded = if clamped || o.timed_out {
        // Reserve the diagnostic before truncating payload; large output must not
        // displace timeout safety guidance or the requested/effective disclosure. Tiny budgets still
        // bound the framing itself, just like every other tool diagnostic.
        let framing = truncate(&framing, max_output);
        let payload = truncate(combined.trim_end(), max_output - framing.len());
        format!("{framing}{payload}")
    } else {
        truncate(&format!("{framing}{}", combined.trim_end()), max_output)
    };
    let bounded = bounded + &note;
    if o.timed_out {
        Err(bounded)
    } else {
        match o.status {
            Some(0) => Ok(bounded),
            Some(_) | None => Err(bounded),
        }
    }
}
