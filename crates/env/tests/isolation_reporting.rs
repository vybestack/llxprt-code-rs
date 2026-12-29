//! Real-runtime coverage for inspect's running/stopped isolation report.

#[allow(dead_code)]
mod common;

use common::Harness;

struct UnpauseOnDrop<'a> {
    harness: &'a Harness,
    id: &'a str,
}

impl Drop for UnpauseOnDrop<'_> {
    fn drop(&mut self) {
        self.harness.rt(&["unpause", self.id]);
    }
}

#[test]
fn podman_running_report_requires_kernel_enforcement_probe() {
    let Some(h) = Harness::new("podman", "ir") else {
        return;
    };
    let name = h.name("running");
    h.create(&name, &[]);
    h.ok(&["start", &name]);

    let report = h.json("inspect", &name);

    assert_eq!(report["observed_running"], true);
    assert_eq!(report["isolation"], "verified");
}

#[test]
fn podman_stopped_report_preserves_inspect_verification() {
    let Some(h) = Harness::new("podman", "is") else {
        return;
    };
    let name = h.name("stopped");
    h.create(&name, &[]);

    let report = h.json("inspect", &name);

    assert_eq!(report["observed_running"], false);
    assert_eq!(report["isolation"], "verified");
}

#[test]
fn podman_paused_report_is_not_observed_running() {
    let Some(h) = Harness::new("podman", "ip") else {
        return;
    };
    let name = h.name("paused");
    h.create(&name, &[]);
    h.ok(&["start", &name]);

    let id = h.id(&name);
    h.rt_ok(&["pause", &id]);
    let report = {
        let _unpause = UnpauseOnDrop {
            harness: &h,
            id: &id,
        };
        h.json("inspect", &name)
    };

    assert_eq!(report["observed_running"], false);
    assert_eq!(report["isolation"], "verified");
    assert_eq!(
        h.rt_ok(&["inspect", "--format", "{{.State.Paused}}", &id]),
        "false"
    );
}

#[test]
fn generation_label_mismatch_is_rejected_by_docker_and_podman_reports() {
    for runtime in ["docker", "podman"] {
        let Some(h) = Harness::new(runtime, "ig") else {
            continue;
        };
        let name = h.name("generation");
        h.create(&name, &[]);

        let path = h.registry.join(format!("{name}.json"));
        let mut record = h.record(&name);
        record["generation"] = serde_json::Value::String("different-generation".into());
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

        let report = h.json("inspect", &name);
        assert!(report["isolation"]
            .as_str()
            .is_some_and(|reason| reason.contains("generation label drift")));
    }
}

#[test]
fn docker_and_podman_stop_uses_authoritative_stopped_state_with_exec_sessions() {
    for runtime in ["docker", "podman"] {
        let Some(h) = Harness::new(runtime, "ix") else {
            continue;
        };
        let name = h.name("pending-exec");
        h.create(&name, &[]);
        h.ok(&["start", &name]);
        let id = h.id(&name);
        h.detach(&id, "sleep 60");

        h.ok(&["stop", &name]);
        let report = h.json("inspect", &name);
        assert_eq!(report["observed_running"], false);
        assert_eq!(report["isolation"], "verified");
    }
}
