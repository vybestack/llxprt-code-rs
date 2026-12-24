//! Opt-in image retention tests (#467): creating an environment with a
//! replacement worker must leave the images of existing environments alone.

#[allow(dead_code)] // each test binary uses part of the harness
mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{checked, Harness};
use sha2::{Digest as _, Sha256};

/// Images built from this test's workers. No other build has those
/// worker bytes, so the images are ours to remove.
struct OwnImages {
    runtime: &'static str,
    workers: Vec<String>,
}

impl OwnImages {
    fn list(&self, worker: &str, extra: &[&str]) -> Vec<String> {
        let filter = format!("label=llxprt.worker_build={worker}");
        let out = Command::new(self.runtime)
            .args(["images", "--filter", &filter])
            .args(extra)
            .output()
            .expect("list images");
        checked("images", &out)
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn tags(&self, worker: &str) -> Vec<String> {
        let mut tags = self.list(worker, &["--format", "{{.Repository}}:{{.Tag}}"]);
        tags.retain(|tag| !tag.ends_with(":<none>"));
        tags.sort();
        tags
    }

    fn rmi(&self, image: &str) {
        let _ = Command::new(self.runtime).args(["rmi", image]).output();
    }

    /// A copy of the configured worker made unique to this run. Bytes
    /// after the ELF image do not change how it executes.
    fn worker(&mut self, dir: &Path, name: &str) -> PathBuf {
        let source = std::env::var_os("LLXPRT_WORKER_BIN").expect("LLXPRT_WORKER_BIN");
        let path = dir.join(name);
        std::fs::copy(source, &path).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        write!(file, "{}", path.display()).unwrap();
        drop(file);
        let digest = Sha256::digest(std::fs::read(&path).unwrap());
        self.workers
            .push(digest.iter().map(|b| format!("{b:02x}")).collect());
        path
    }
}

impl Drop for OwnImages {
    fn drop(&mut self) {
        for worker in &self.workers {
            for tag in self.tags(worker) {
                self.rmi(&tag);
            }
            // Untagged build steps of the same worker, children first.
            for id in self.list(worker, &["-a", "-q", "--no-trunc"]) {
                self.rmi(&id);
            }
        }
    }
}

struct Built {
    reference: String,
    digest: String,
}

fn create(h: &Harness, name: &str, worker: &Path) -> Built {
    let out = h
        .env_command(&["create", name, "--runtime", h.runtime, "--layer", "python"])
        .env("LLXPRT_WORKER_BIN", worker)
        .output()
        .expect("spawn llxprt-env");
    checked(&format!("create {name}"), &out);
    let record = h.record(name);
    let built = Built {
        reference: record["image_ref"].as_str().unwrap().to_string(),
        digest: record["image_digest"].as_str().unwrap().to_string(),
    };
    println!("{name}: {} -> {}", built.reference, built.digest);
    built
}

/// The image a reference names now, or why it names none.
fn resolve(h: &Harness, reference: &str) -> Result<String, String> {
    let out = h.rt(&["image", "inspect", "--format", "{{.Id}}", reference]);
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn worker_replacement(runtime: &'static str) {
    // Declared before the harness so containers are removed first.
    let mut images = OwnImages {
        runtime,
        workers: Vec::new(),
    };
    let Some(h) = Harness::new(runtime, "i") else {
        return;
    };
    let old_worker = images.worker(&h.dir, "worker-old");
    let new_worker = images.worker(&h.dir, "worker-new");
    let (old, new, again) = (h.name("old"), h.name("new"), h.name("again"));

    let first = create(&h, &old, &old_worker);
    let first_tags = images.tags(&images.workers[0]);
    assert_eq!(first_tags.len(), 2, "base and layer: {first_tags:?}");

    let second = create(&h, &new, &new_worker);
    assert_ne!(first.digest, second.digest);
    assert_eq!(resolve(&h, &first.digest), Ok(first.digest.clone()));
    assert_eq!(images.tags(&images.workers[0]), first_tags);
    assert_eq!(resolve(&h, &first.reference), Ok(first.digest.clone()));

    // Rebuilding the old worker must not move or duplicate its tags.
    let repeated = create(&h, &again, &old_worker);
    assert_eq!(repeated.reference, first.reference);
    assert_eq!(repeated.digest, first.digest);
    assert_eq!(images.tags(&images.workers[0]), first_tags);

    h.ok(&["start", &old]);
    assert_eq!(h.json("inspect", &old)["isolation"], "verified");
    let usage = h.json("usage", &old);
    for volume in usage["volumes"].as_array().unwrap() {
        assert!(volume["bytes"].as_u64().is_some(), "{volume}");
    }
    h.ok(&["stop", &old]);

    for name in [&old, &new, &again] {
        h.ok(&["clean", name, "--yes"]);
    }
    assert_eq!(resolve(&h, &first.reference), Ok(first.digest), "kept");
}

#[test]
fn docker_worker_replacement_keeps_images() {
    worker_replacement("docker");
}

#[test]
fn podman_worker_replacement_keeps_images() {
    worker_replacement("podman");
}
