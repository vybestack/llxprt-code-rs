use super::*;
use serde_json::json;

#[test]
fn parsed_profile_shell_policy_controls_execution() {
    let mut value: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/task-profile/astramedium.json"
    ))
    .unwrap();
    for (default, maximum, requested, succeeds) in [
        (1, -1, None, false),
        (2700, 1, Some(10), false),
        (1, -1, Some(4), true),
        (-1, -1, None, true),
    ] {
        value["ephemeralSettings"]["shell-default-timeout-seconds"] = json!(default);
        value["ephemeralSettings"]["shell-max-timeout-seconds"] = json!(maximum);
        let profile = crate::profile::parse_profile_value(&value, "astramedium").unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut config = cfg(root.path());
        config.shell.allow_shell = true;
        config.shell.timeouts = profile.ephemeral.shell_timeouts;
        let mut args = json!({"command": "sleep 2; printf finished"});
        if let Some(seconds) = requested {
            args["timeout_seconds"] = json!(seconds);
        }
        let (ok, output) = execute_tool(root.path(), "run_shell_command", args, &config);
        let result = if ok { Ok(output) } else { Err(output) };
        assert_eq!(result.is_ok(), succeeds, "{result:?}");
        if !succeeds {
            assert!(result.unwrap_err().contains("timed out"));
        }
    }
}
