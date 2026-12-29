use super::*;
use serde_json::json;
use std::time::Duration;

#[test]
fn shell_clamp_disclosure_survives_capped_large_output() {
    let d = tempfile::tempdir().unwrap();
    let config = ToolConfig {
        ws: WorkspaceCap::open(d.path()).unwrap(),
        max_output_bytes: 1024,
        digest_size_floor: DEFAULT_DIGEST_SIZE_FLOOR,
        shell: ShellConfig {
            timeouts: ShellTimeoutPolicy {
                default: Some(Duration::from_secs(2)),
                maximum: Some(Duration::from_secs(3)),
            },
            max_shell_output: 1024,
            allow_shell: true,

            guest_env: Vec::new(),
        },
    };
    // Prepare the oversized payload outside the timed command. Generating it with a
    // shell loop makes this output-cap assertion depend on runner scheduling and can
    // turn the successful case into an unrelated timeout under full-suite load.
    let capped_output = format!("secret-fixture {}", "é".repeat(2048));
    assert!(capped_output.len() > config.shell.max_shell_output);
    std::fs::write(d.path().join("capped-output"), capped_output).unwrap();

    for (requested, label) in [(99, "99s"), (-1, "unlimited")] {
        for (ending, expected_ok, diagnostic) in [
            ("exit 0", true, ""),
            ("exit 7", false, "command exited with 7"),
            // SIGKILL (not SIGTERM): SIGKILL cannot be caught, blocked, or ignored, so this
            // signal-death cell stays Err even when the harness environment ignores SIGTERM.
            ("kill -KILL $$", false, "command was killed by a signal"),
        ] {
            let command = format!("cat capped-output; {ending}");
            let (ok, output) = execute_tool(
                d.path(),
                "run_shell_command",
                json!({"command": command, "timeout_seconds": requested}),
                &config,
            );
            assert_eq!(ok, expected_ok, "{output}");
            assert!(output.len() <= 1024, "{} bytes", output.len());
            assert!(output.contains("[truncated"), "{output}");
            assert!(output.contains(diagnostic), "{output}");
            let disclosure = format!("requested timeout {label}; effective timeout 3s");
            assert!(output.contains(&disclosure), "{output}");
            let scrubbed = crate::redact::scrub_secrets(&output, &["secret-fixture".into()]);
            assert!(!scrubbed.contains("secret-fixture"), "{scrubbed}");
            assert!(scrubbed.contains(&disclosure), "{scrubbed}");
            let saved = output.split("saved to ").nth(1).unwrap();
            std::fs::remove_file(saved.split(';').next().unwrap()).unwrap();
        }
    }
}
