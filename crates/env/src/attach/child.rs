//! Runtime exec child lifecycle: bounded waiting, SIGTERM/SIGKILL
//! termination, and termination evidence from `top`.
//!
//! A dead runtime client, a closed pipe, or a released lock is not proof
//! the worker stopped. Termination is verified only when `top` lists exactly
//! the container init and its idle command.

use crate::Record;
use std::process::Child;
use std::time::{Duration, Instant};

/// Wait up to `timeout` for the child to exit. Returns the exit
/// code, or `None` if still running at the deadline.
pub fn wait_bounded(child: &mut Child, timeout: Duration) -> Option<i32> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
}

/// SIGTERM the child, wait `grace`, then SIGKILL and wait briefly.
/// This kills the runtime client; it does not by itself prove the
/// worker stopped. Callers must follow with `verify_terminated`.
pub fn terminate(child: &mut Child, grace: Duration) {
    let pid = child.id() as i32;
    kill_pid(pid, 15); // SIGTERM
    if wait_bounded(child, grace).is_some() {
        return;
    }
    kill_pid(pid, 9); // SIGKILL
    let _ = wait_bounded(child, Duration::from_secs(5));
}

fn kill_pid(pid: i32, signal: i32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe {
        kill(pid, signal);
    }
}

/// Longest to wait for an exited exec to leave the process table.
const SETTLE: Duration = Duration::from_secs(5);
/// The managed image's `CMD`, run under its init.
const IDLE: &str = "sleep infinity";

/// Verify termination from the runtime's process inventory. Any failure to
/// obtain or parse the inventory is unconfirmed.
pub fn verify_terminated(
    runtime: &dyn crate::runtime::Runtime,
    record: &Record,
) -> Result<(), String> {
    let unconfirmed = |what: &str| {
        format!(
            "container-interrupted: {what} in container {}; termination unconfirmed",
            record.container_id
        )
    };
    let deadline = Instant::now() + SETTLE;
    loop {
        let inspect = runtime
            .inspect_container(&record.container_id)
            .map_err(|_| unconfirmed("runtime inspect failed"))?;
        if !same_running_container(&inspect, &record.container_id) {
            return Err(unconfirmed(
                "runtime identity changed or exec remains pending",
            ));
        }
        verify_no_pending_execs(runtime, record, &inspect)
            .map_err(|_| unconfirmed("runtime exec state is malformed or pending"))?;
        let out = runtime
            .run(&["top", &record.container_id])
            .map_err(|_| unconfirmed("runtime top failed"))?;
        if only_idle_init(&String::from_utf8_lossy(&out.stdout)) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(unconfirmed("unexpected processes remain"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Reject pending exec sessions. Podman retains completed session IDs in
/// `ExecIDs`, so those IDs are accepted only when `top` confirms no exec
/// process remains in the container.
pub(crate) fn verify_no_pending_execs(
    runtime: &dyn crate::runtime::Runtime,
    record: &Record,
    inspect: &str,
) -> Result<(), String> {
    let unconfirmed = || {
        format!(
            "container-quarantined: exec state is malformed or pending in container {}",
            record.container_id
        )
    };
    let parsed: serde_json::Value = serde_json::from_str(inspect).map_err(|_| unconfirmed())?;
    let container = parsed
        .as_array()
        .and_then(|items| items.first())
        .ok_or_else(unconfirmed)?;
    let ids = parse_exec_ids(container.get("ExecIDs"), &record.runtime).ok_or_else(unconfirmed)?;
    if ids.is_empty() {
        return Ok(());
    }
    if record.runtime != "podman" {
        return Err(unconfirmed());
    }
    let top = runtime
        .run(&["top", &record.container_id])
        .map_err(|_| unconfirmed())?;
    if only_idle_init(&String::from_utf8_lossy(&top.stdout)) {
        Ok(())
    } else {
        Err(unconfirmed())
    }
}

/// A stopped container with an observed zero init PID proves that no exec
/// process can remain. Its retained Podman IDs are historical; Docker IDs
/// are not treated that way because Docker does not retain completed IDs.
pub(crate) fn verify_stopped_execs(record: &Record, inspect: &str) -> Result<(), String> {
    let unconfirmed = || {
        format!(
            "container-quarantined: stopped exec state is malformed or inconclusive in container {}",
            record.container_id
        )
    };
    let parsed: serde_json::Value = serde_json::from_str(inspect).map_err(|_| unconfirmed())?;
    let container = parsed
        .as_array()
        .and_then(|items| items.first())
        .ok_or_else(unconfirmed)?;
    if container["Id"].as_str() != Some(&record.container_id)
        || container["State"]["Running"].as_bool() != Some(false)
        || container["State"]["Pid"].as_u64() != Some(0)
        || container["State"]["Restarting"].as_bool() != Some(false)
    {
        return Err(unconfirmed());
    }
    let ids = parse_exec_ids(container.get("ExecIDs"), &record.runtime).ok_or_else(unconfirmed)?;
    if record.runtime == "docker" && !ids.is_empty() {
        return Err(unconfirmed());
    }
    Ok(())
}

fn parse_exec_ids<'a>(
    exec_ids: Option<&'a serde_json::Value>,
    runtime: &str,
) -> Option<Vec<&'a str>> {
    let exec_ids = exec_ids?;
    if exec_ids.is_null() && runtime == "docker" {
        return Some(Vec::new());
    }
    let ids = exec_ids.as_array()?;
    if ids.iter().any(|id| {
        !id.as_str()
            .is_some_and(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    }) {
        return None;
    }
    ids.iter().map(serde_json::Value::as_str).collect()
}

fn same_running_container(inspect: &str, expected_id: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(inspect) else {
        return false;
    };
    let Some(container) = parsed.as_array().and_then(|containers| containers.first()) else {
        return false;
    };
    container["Id"].as_str() == Some(expected_id)
        && container["State"]["Running"].as_bool() == Some(true)
}

/// Docker and Podman differ in columns, but both name `PID` and `PPID` and
/// put the command last.
fn only_idle_init(table: &str) -> bool {
    let mut lines = table.lines();
    let header: Vec<&str> = lines.next().unwrap_or("").split_whitespace().collect();
    let column = |name: &str| header.iter().position(|field| *field == name);
    let (Some(pid), Some(ppid), Some(command)) = (
        column("PID"),
        column("PPID"),
        column("CMD").or_else(|| column("COMMAND")),
    ) else {
        return false;
    };
    let rows: Vec<(&str, &str, String)> = lines
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            Some((
                *fields.get(pid)?,
                *fields.get(ppid)?,
                fields.get(command..)?.join(" "),
            ))
        })
        .collect();
    let [first, second] = rows.as_slice() else {
        return false;
    };
    let pair = |init: &(&str, &str, String), idle: &(&str, &str, String)| {
        init.2.ends_with(&format!("tini -- {IDLE}")) && idle.1 == init.0 && idle.2 == IDLE
    };
    pair(first, second) || pair(second, first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn wait_bounded_returns_exit_code() {
        let mut child = Command::new("true").spawn().unwrap();
        assert_eq!(wait_bounded(&mut child, Duration::from_secs(5)), Some(0));
    }

    fn record(runtime: &str) -> Record {
        Record {
            version: 1,
            name: "test".into(),
            generation: "generation-1".into(),
            runtime: runtime.into(),
            endpoint: "local".into(),
            container_id: "container-1".into(),
            container_name: "test".into(),
            image_ref: "image:tag".into(),
            image_digest: "sha256:image".into(),
            worker_build: "build".into(),
            protocol: crate::PROTOCOL_VERSION,
            layers: Vec::new(),
            mounts: Vec::new(),
            grants: Vec::new(),
            env: Default::default(),
            network: "off".into(),
            gpu: None,
            limits: crate::Limits::default(),
            created_at: "now".into(),
            volume_stamps: Default::default(),
            partial: Vec::new(),
        }
    }

    #[test]
    fn docker_null_exec_ids_are_empty_but_malformed_values_are_rejected() {
        let null = serde_json::Value::Null;
        assert_eq!(parse_exec_ids(None, "docker"), None);
        assert_eq!(parse_exec_ids(Some(&null), "docker"), Some(Vec::new()));
        assert_eq!(parse_exec_ids(Some(&null), "podman"), None);
        for malformed in [serde_json::json!({}), serde_json::json!(["unfinished"])] {
            assert_eq!(parse_exec_ids(Some(&malformed), "docker"), None);
        }
        let valid_id =
            serde_json::json!(["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]);
        assert!(parse_exec_ids(Some(&valid_id), "docker").is_some());
    }

    #[test]
    fn stopped_exec_evidence_accepts_historical_podman_ids_only() {
        let podman = record("podman");
        let historical = serde_json::json!([{
            "Id": "container-1",
            "State": {"Running": false, "Pid": 0, "Restarting": false},
            "ExecIDs": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]
        }])
        .to_string();
        assert!(verify_stopped_execs(&podman, &historical).is_ok());

        let docker = record("docker");
        let null_exec_ids = serde_json::json!([{
            "Id": "container-1",
            "State": {"Running": false, "Pid": 0, "Restarting": false},
            "ExecIDs": null
        }])
        .to_string();
        assert!(verify_stopped_execs(&docker, &null_exec_ids).is_ok());
        let docker_exec_id = serde_json::json!([{
            "Id": "container-1",
            "State": {"Running": false, "Pid": 0, "Restarting": false},
            "ExecIDs": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]
        }])
        .to_string();
        assert!(verify_stopped_execs(&docker, &docker_exec_id).is_err());
        let malformed = historical.replace(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "not-an-id",
        );
        assert!(verify_stopped_execs(&podman, &malformed).is_err());
        let inconclusive = historical.replace("\"Pid\":0", "\"Pid\":1");
        assert!(verify_stopped_execs(&podman, &inconclusive).is_err());
        let missing_exec_ids = serde_json::json!([{
            "Id": "container-1",
            "State": {"Running": false, "Pid": 0, "Restarting": false}
        }])
        .to_string();
        assert!(verify_stopped_execs(&podman, &missing_exec_ids).is_err());
        assert!(verify_stopped_execs(&docker, &missing_exec_ids).is_err());
    }

    #[test]
    fn wait_bounded_times_out_on_live_child() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        assert_eq!(wait_bounded(&mut child, Duration::from_millis(50)), None);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn terminate_kills_a_live_child() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        terminate(&mut child, Duration::from_secs(5));
        assert!(matches!(child.try_wait(), Ok(Some(_))));
    }

    #[test]
    fn terminate_is_noop_on_exited_child() {
        let mut child = Command::new("true").spawn().unwrap();
        let _ = child.wait();
        terminate(&mut child, Duration::from_secs(1));
    }

    #[test]
    fn inventory_accepts_only_the_init_and_idle_command() {
        // Captured from `docker top` on a managed environment.
        let idle = "UID   PID    PPID   C  STIME  TTY  TIME      CMD\n\
                    10001 60543  60520  0  02:47  ?    00:00:00  /usr/bin/tini -- sleep infinity\n\
                    10001 60554  60543  0  02:47  ?    00:00:00  sleep infinity\n";
        assert!(only_idle_init(idle));
        let busy = format!("{idle}10001 60999 60520 0 02:48 ? 00:00:00 sleep 30\n");
        assert!(!only_idle_init(&busy));
        assert!(!only_idle_init(""));
    }

    // verify_terminated needs a real runtime; covered by the
    // opt-in Docker integration test in tests/attach_docker.rs.
}
#[cfg(test)]
mod close_evidence_tests {
    use super::*;

    #[test]
    fn runtime_close_evidence_uses_process_inventory_not_exec_session_cache() {
        let expected = "container-1";
        assert!(same_running_container(
            r#"[{"Id":"container-1","State":{"Running":true},"ExecIDs":[]}]"#,
            expected
        ));
        assert!(same_running_container(
            r#"[{"Id":"container-1","State":{"Running":true},"ExecIDs":null}]"#,
            expected
        ));
        assert!(same_running_container(
            r#"[{"Id":"container-1","State":{"Running":true}}]"#,
            expected
        ));
        assert!(!same_running_container(
            r#"[{"Id":"other","State":{"Running":true},"ExecIDs":[]}]"#,
            expected
        ));
        assert!(!same_running_container(
            r#"[{"Id":"container-1","State":{"Running":false},"ExecIDs":[]}]"#,
            expected
        ));
        assert!(same_running_container(
            r#"[{"Id":"container-1","State":{"Running":true},"ExecIDs":["finished-exec"]}]"#,
            expected
        ));
        assert!(same_running_container(
            r#"[{"Id":"container-1","State":{"Running":true},"ExecIDs":{}}]"#,
            expected
        ));
    }
}
