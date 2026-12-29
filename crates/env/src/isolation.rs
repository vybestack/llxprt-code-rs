//! Effective-restriction verification against observed runtime state.
//! `verify_inspect` is used at create, start and attach;
//! `verify_enforced` additionally reads the kernel's view once the
//! container runs. Running-environment reports must use both checks;
//! stopped environments cannot provide a live kernel view. Fail closed.

use serde_json::Value;

use crate::runtime::Runtime;
use crate::{EnvError, Limits, MountRecord, Record};

fn err(msg: impl Into<String>) -> EnvError {
    EnvError::Isolation(msg.into())
}

/// An array or object field that is absent, null or empty.
fn is_empty(v: &Value) -> bool {
    v.is_null()
        || v.as_array().is_some_and(Vec::is_empty)
        || v.as_object().is_some_and(serde_json::Map::is_empty)
}

fn first_container(inspect_json: &str) -> Result<Value, EnvError> {
    let parsed: Value =
        serde_json::from_str(inspect_json).map_err(|e| err(format!("inspect parse: {e}")))?;
    parsed
        .get(0)
        .cloned()
        .ok_or_else(|| err("inspect returned no container"))
}

pub fn verify_inspect(rec: &Record, inspect_json: &str) -> Result<(), EnvError> {
    let c = first_container(inspect_json)?;
    verify_identity(rec, &c)?;
    verify_privileges(&c)?;
    verify_namespaces(&c["HostConfig"])?;
    verify_limits(&c["HostConfig"])?;
    verify_network(rec, &c)?;
    verify_environment(&c["Config"]["Env"])?;
    verify_mounts(rec, &c)?;
    verify_devices(rec, &c["HostConfig"])?;
    verify_mount_identities(rec)
}

fn verify_identity(rec: &Record, c: &Value) -> Result<(), EnvError> {
    let id = c["Id"].as_str().unwrap_or("");
    if id != rec.container_id {
        return Err(err(format!(
            "container id drift: record {} != observed {id}",
            rec.container_id
        )));
    }
    let digest = |s: &str| s.trim_start_matches("sha256:").to_string();
    let image = c["Image"].as_str().unwrap_or("");
    if digest(image) != digest(&rec.image_digest) {
        return Err(err(format!(
            "image digest drift: record {} != observed {image}",
            rec.image_digest
        )));
    }
    // Podman echoes a locally built tag with a `localhost/` prefix.
    let reference = c["Config"]["Image"].as_str().unwrap_or("");
    if reference.trim_start_matches("localhost/") != rec.image_ref {
        return Err(err(format!(
            "image drift: record {} != observed {reference:?}",
            rec.image_ref
        )));
    }
    verify_generation(rec, c)?;
    Ok(())
}

fn verify_generation(rec: &Record, c: &Value) -> Result<(), EnvError> {
    let label = c["Config"]["Labels"]["llxprt.generation"].as_str();
    if label != Some(rec.generation.as_str()) {
        return Err(err(format!(
            "generation label drift: record {} != observed {label:?}",
            rec.generation
        )));
    }
    Ok(())
}

fn verify_privileges(c: &Value) -> Result<(), EnvError> {
    let host = &c["HostConfig"];
    if c["Config"]["User"].as_str() != Some("agent") {
        return Err(err("container user is not agent"));
    }
    if host["ReadonlyRootfs"].as_bool() != Some(true) {
        return Err(err("root filesystem is not read-only"));
    }
    if host["Privileged"].as_bool() != Some(false) {
        return Err(err("container is privileged"));
    }
    if !is_empty(&host["CapAdd"]) {
        return Err(err(format!("CapAdd is not empty: {}", host["CapAdd"])));
    }
    // Docker echoes `ALL`. Podman expands it into names but reports
    // the resulting capability sets, which must then both be empty.
    let dropped_all = host["CapDrop"]
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v == "ALL"));
    let sets_empty = ["EffectiveCaps", "BoundingCaps"]
        .iter()
        .all(|f| c.get(f).is_some_and(is_empty));
    let no_residual = ["EffectiveCaps", "BoundingCaps"]
        .iter()
        .all(|f| is_empty(&c[*f]));
    if !(sets_empty || dropped_all && no_residual) {
        return Err(err("capabilities not dropped (ALL)"));
    }
    let options = host["SecurityOpt"].as_array();
    let only_no_new_privileges = options.is_some_and(|a| {
        !a.is_empty()
            && a.iter().all(|v| {
                matches!(
                    v.as_str(),
                    Some("no-new-privileges" | "no-new-privileges:true")
                )
            })
    });
    if !only_no_new_privileges {
        return Err(err(format!(
            "security options must be exactly no-new-privileges, observed {}",
            host["SecurityOpt"]
        )));
    }
    Ok(())
}

fn verify_namespaces(host: &Value) -> Result<(), EnvError> {
    // Empty means the engine's private default. `shareable`, `host`
    // and `container:ID` all expose the namespace to someone else.
    for field in [
        "PidMode",
        "IpcMode",
        "UTSMode",
        "UsernsMode",
        "CgroupnsMode",
        "CgroupMode",
    ] {
        let mode = host[field].as_str().unwrap_or("");
        if !matches!(mode, "" | "private") {
            return Err(err(format!("{field} is not private: {mode}")));
        }
    }
    if host["IpcMode"].as_str() != Some("private") {
        return Err(err("IpcMode is not private"));
    }
    Ok(())
}

fn verify_limits(host: &Value) -> Result<(), EnvError> {
    let want = Limits::default();
    let nano_cpus = (want.cpus * 1e9) as u64;
    for (field, expected) in [
        ("Memory", want.memory_bytes),
        // Equal to Memory: no swap beyond the memory limit.
        ("MemorySwap", want.memory_bytes),
        ("NanoCpus", nano_cpus),
        ("PidsLimit", want.pids),
    ] {
        if host[field].as_u64() != Some(expected) {
            return Err(err(format!(
                "{field} limit {} != required {expected}",
                host[field]
            )));
        }
    }
    let tmpfs = host["Tmpfs"]
        .as_object()
        .ok_or_else(|| err("/tmp tmpfs is missing"))?;
    let bounded = tmpfs.len() == 1
        && tmpfs.get("/tmp").and_then(Value::as_str).is_some_and(|v| {
            v.split(',')
                .any(|o| o == "size=256m" || o == "size=268435456")
        });
    if !bounded {
        return Err(err(format!(
            "/tmp tmpfs size not enforced: {}",
            host["Tmpfs"]
        )));
    }
    Ok(())
}

fn verify_network(rec: &Record, c: &Value) -> Result<(), EnvError> {
    let host = &c["HostConfig"];
    let mode = host["NetworkMode"].as_str().unwrap_or("");
    let attached: Vec<&str> = c["NetworkSettings"]["Networks"]
        .as_object()
        .map(|m| m.keys().map(String::as_str).collect())
        .unwrap_or_default();
    match rec.network.as_str() {
        "off" if mode == "none" && attached.iter().all(|n| *n == "none") => {}
        "on" if mode == "bridge" && attached.iter().all(|n| matches!(*n, "bridge" | "podman")) => {}
        other => {
            return Err(err(format!(
                "network {other} but NetworkMode is {mode} with networks {attached:?}"
            )))
        }
    }
    if !is_empty(&host["PortBindings"]) || host["PublishAllPorts"].as_bool() == Some(true) {
        return Err(err("published ports are not allowed"));
    }
    Ok(())
}

fn verify_environment(env: &Value) -> Result<(), EnvError> {
    for entry in env.as_array().into_iter().flatten() {
        let name = entry.as_str().unwrap_or("").split('=').next().unwrap_or("");
        if name.to_ascii_lowercase().ends_with("_proxy") {
            return Err(err(format!(
                "proxy variable {name} is set in the container"
            )));
        }
    }
    Ok(())
}

fn verify_mounts(rec: &Record, c: &Value) -> Result<(), EnvError> {
    let observed = c["Mounts"]
        .as_array()
        .ok_or_else(|| err("inspect missing Mounts"))?;
    for want in &rec.mounts {
        let found = observed
            .iter()
            .find(|m| m["Destination"].as_str() == Some(&want.dest))
            .ok_or_else(|| err(format!("mount {} missing from runtime", want.dest)))?;
        verify_mount(want, found)?;
    }
    if observed.len() != rec.mounts.len() {
        return Err(err("container has mounts the record does not list"));
    }
    Ok(())
}

fn verify_mount(want: &MountRecord, found: &Value) -> Result<(), EnvError> {
    let rw = found["RW"].as_bool();
    if rw != Some(want.mode == "rw") {
        return Err(err(format!(
            "mount {} mode drift: record {} != runtime rw={rw:?}",
            want.dest, want.mode
        )));
    }
    let observed = match want.kind.as_str() {
        "bind" => found["Source"].as_str(),
        _ => found["Name"].as_str(),
    };
    if found["Type"].as_str() != Some(&want.kind) || observed != Some(&want.source) {
        return Err(err(format!(
            "{} source drift for {}: record {} != runtime {observed:?}",
            want.kind, want.dest, want.source
        )));
    }
    Ok(())
}

fn verify_devices(rec: &Record, host: &Value) -> Result<(), EnvError> {
    for field in ["Devices", "DeviceCgroupRules", "VolumesFrom", "GroupAdd"] {
        if !is_empty(&host[field]) {
            return Err(err(format!(
                "HostConfig.{field} is not empty: {}",
                host[field]
            )));
        }
    }
    let requests = host["DeviceRequests"].as_array();
    match &rec.gpu {
        None if is_empty(&host["DeviceRequests"]) => Ok(()),
        None => Err(err("device request observed but no gpu was requested")),
        Some(gpu) => {
            let exact = requests.is_some_and(|a| {
                a.len() == 1
                    && a[0]["DeviceIDs"]
                        .as_array()
                        .is_some_and(|ids| ids.len() == 1 && ids[0] == gpu.as_str())
            });
            if exact {
                Ok(())
            } else {
                Err(err(format!(
                    "gpu {gpu} is not the only observed device request"
                )))
            }
        }
    }
}

/// Re-check recorded bind source identities against the live host.
pub fn verify_mount_identities(rec: &Record) -> Result<(), EnvError> {
    for m in rec.mounts.iter().filter(|m| m.kind == "bind") {
        let path = std::path::Path::new(&m.source);
        let (dev, ino) = crate::registry::stat_identity(path)
            .map_err(|e| err(format!("bind {} no longer safe: {e}", m.source)))?;
        if (Some(dev), Some(ino)) != (m.source_dev, m.source_ino) {
            return Err(err(format!(
                "bind source identity drift for {}: record {:?} != live ({dev}, {ino})",
                m.source,
                (m.source_dev, m.source_ino)
            )));
        }
    }
    Ok(())
}

/// Read the limits and privileges the kernel applies to a guest
/// process. Accepted CLI options are not proof of enforcement.
pub fn verify_enforced(rt: &dyn Runtime, rec: &Record) -> Result<(), EnvError> {
    const PROBE: &str = "cd /sys/fs/cgroup && cat memory.max memory.swap.max cpu.max pids.max && \
        stat -f -c '%b %S' /tmp && grep -E '^(CapEff|CapBnd|NoNewPrivs):' /proc/self/status";
    let out = rt
        .run(&[
            "exec",
            "--user",
            "agent",
            &rec.container_id,
            "sh",
            "-c",
            PROBE,
        ])
        .map_err(|e| err(format!("resource controls cannot be verified: {e}")))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let fields: Vec<Vec<&str>> = text
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    let want = Limits::default();
    let one = |i: usize| fields.get(i).and_then(|f| f.first()).copied();
    let number = |i: usize, j: usize| {
        fields
            .get(i)
            .and_then(|f| f.get(j))
            .and_then(|v| v.parse::<u64>().ok())
    };
    let cpus = number(2, 0)
        .zip(number(2, 1))
        .map(|(quota, period)| quota as f64 / period as f64);
    let tmp = number(4, 0).zip(number(4, 1)).map(|(b, s)| b * s);
    let zero_caps = "0000000000000000";
    let status = |i: usize| fields.get(i).and_then(|f| f.get(1)).copied();
    let checks = [
        ("memory.max", number(0, 0) == Some(want.memory_bytes)),
        ("memory.swap.max", one(1) == Some("0")),
        ("cpu.max", cpus == Some(want.cpus)),
        ("pids.max", number(3, 0) == Some(want.pids)),
        ("/tmp size", tmp == Some(want.tmp_bytes)),
        ("CapEff", status(5) == Some(zero_caps)),
        ("CapBnd", status(6) == Some(zero_caps)),
        ("NoNewPrivs", status(7) == Some("1")),
    ];
    match checks.iter().find(|(_, ok)| !ok) {
        Some((name, _)) => Err(err(format!(
            "{name} is not enforced in the running container: {}",
            text.replace('\n', "; ")
        ))),
        None => Ok(()),
    }
}

/// Shell preflight run by the same runtime exec that starts the worker.
/// The worker is not executed unless every kernel-visible restriction holds.
pub(crate) fn attach_preflight() -> String {
    let limits = Limits::default();
    let nano_cpus = (limits.cpus * 1e9) as u64;
    format!(
        "set -eu; cd /sys/fs/cgroup; \\
        test \"$(cat memory.max)\" = \"{}\"; \\
        test \"$(cat memory.swap.max)\" = 0; \\
        cpu=$(cat cpu.max); quota=${{cpu%% *}}; period=${{cpu#* }}; \\
        test $((quota * 100000)) -eq $(({} * period)); \\
        test \"$(cat pids.max)\" = \"{}\"; \\
        tmp=$(stat -f -c '%b %S' /tmp); blocks=${{tmp%% *}}; size=${{tmp#* }}; \\
        test \"$((blocks * size))\" = \"{}\"; \\
        grep -q '^CapEff:[[:space:]]*0000000000000000$' /proc/self/status; \\
        grep -q '^CapBnd:[[:space:]]*0000000000000000$' /proc/self/status; \\
        grep -q '^NoNewPrivs:[[:space:]]*1$' /proc/self/status; \\
        printf 'LLXPRT-ENFORCED\\n'; cd /workspace; exec \"$@\"",
        limits.memory_bytes,
        nano_cpus / 10_000,
        limits.pids,
        limits.tmp_bytes
    )
}

pub fn verify_stopped(rec: &Record, inspect_json: &str) -> Result<(), EnvError> {
    let c = first_container(inspect_json)?;
    if c["Id"].as_str() != Some(&rec.container_id) {
        return Err(err("container id drift on stop verification"));
    }
    // Pid 0 means init is gone, and the kernel has killed everything
    // in its private PID namespace.
    if c["State"]["Running"].as_bool() != Some(false) || c["State"]["Pid"].as_u64() != Some(0) {
        return Err(err("container is running"));
    }
    if c["State"]["Restarting"].as_bool() == Some(true) {
        return Err(err("container is restarting"));
    }
    // Runtime exec-session IDs can outlive the processes they named,
    // especially on Podman. Running=false and Pid=0 are the engine's
    // authoritative evidence that no container process remains.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
            limits: Limits::default(),
            created_at: "now".into(),
            volume_stamps: Default::default(),
            partial: Vec::new(),
        }
    }

    #[test]
    fn stopped_state_not_exec_session_cache_proves_no_pending_process() {
        for runtime in ["docker", "podman"] {
            let rec = record(runtime);
            let stopped_with_old_exec_id = serde_json::json!([{
                "Id": "container-1",
                "State": {"Running": false, "Pid": 0, "Restarting": false},
                "ExecIDs": ["finished-exec"]
            }])
            .to_string();
            assert!(verify_stopped(&rec, &stopped_with_old_exec_id).is_ok());

            let running_pid = serde_json::json!([{
                "Id": "container-1",
                "State": {"Running": false, "Pid": 21, "Restarting": false}
            }])
            .to_string();
            assert!(verify_stopped(&rec, &running_pid).is_err());
        }
    }

    #[test]
    fn generation_label_must_match_record() {
        let rec = record("docker");
        assert!(verify_generation(
            &rec,
            &serde_json::json!({"Config":{"Labels":{"llxprt.generation":"generation-1"}}})
        )
        .is_ok());
        for labels in [
            serde_json::json!({}),
            serde_json::json!({"llxprt.generation":"other"}),
        ] {
            assert!(
                verify_generation(&rec, &serde_json::json!({"Config":{"Labels":labels}})).is_err()
            );
        }
    }
}
