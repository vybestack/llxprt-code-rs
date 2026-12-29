//! Lifecycle operations: create, start, stop, inspect, usage, clean.
//! Every mutation takes the per-name lease; reads do not.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::recipe::CreateRequest;
use crate::runtime::{
    adapter_for, adapter_for_record, image_id_for, restriction_args, worker_build_for, Runtime,
};
use crate::{EnvError, Limits, MountRecord, Record};

pub const PRIVATE_ROOTS: &[&str] = &["/workspace", "/deps", "/build"];

/// Creation and attachment must agree on the same installed Linux worker.
pub(crate) fn installed_worker() -> Result<(PathBuf, String), EnvError> {
    let path = match std::env::var_os("LLXPRT_WORKER_BIN") {
        Some(p) => PathBuf::from(p),
        None => std::env::current_exe()?.with_file_name("llxprt-code-rs-tools"),
    };
    if !path.is_absolute() || !path.is_file() {
        return Err(EnvError::Runtime(format!(
            "Linux worker binary {} not found; set LLXPRT_WORKER_BIN",
            path.display()
        )));
    }
    let mut file = std::fs::File::open(&path)?;
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest)?;
    Ok((path, format!("{:x}", digest.finalize())))
}

/// Build one image from an isolated context holding only the
/// Dockerfile and the worker binary: no project context, no host
/// files. The worker is copied in under the fixed name the base
/// recipe expects; layer builds still copy it (harmlessly unused)
/// so every layer uses the identical isolated-context rule.
///
/// The build writes a one-off tag, and the returned managed tag comes
/// from the ID `image inspect` reports for it. The ID printed by
/// `build` is not usable: under Docker's containerd store it is the
/// config digest, which names no image.
fn build_image(
    rt: &dyn Runtime,
    layers: &[String],
    dockerfile: &str,
    worker: &Path,
    build_dir: &Path,
) -> Result<String, EnvError> {
    std::fs::create_dir_all(build_dir)?;
    std::fs::write(build_dir.join("Dockerfile"), dockerfile)?;
    std::fs::copy(worker, build_dir.join("llxprt-code-rs-tools"))?;
    let ctx = build_dir.to_string_lossy().into_owned();
    let file = build_dir.join("Dockerfile").to_string_lossy().into_owned();
    let staged = format!("llxprt-env:build-{}", crate::registry::new_generation());
    let mut args = vec!["build"];
    args.extend_from_slice(rt.build_flags());
    args.extend_from_slice(&["-t", &staged, "-f", &file, &ctx]);
    rt.run(&args)?;
    let id = image_id_for(&rt.inspect_image(&staged)?)?;
    let reference = crate::layers::image_tag(layers, &id);
    rt.run(&["tag", &staged, &reference])?;
    rt.run(&["rmi", &staged])?;
    Ok(reference)
}

fn build_image_chain(
    runtime: &dyn Runtime,
    request: &CreateRequest,
    worker: &Path,
    worker_sha: &str,
    build_root: &Path,
) -> Result<(String, String), EnvError> {
    let mut image_ref = build_image(
        runtime,
        &[],
        &crate::layers::base_dockerfile(worker_sha),
        worker,
        &build_root.join("base"),
    )?;
    for (index, layer) in request.layers.iter().enumerate() {
        image_ref = build_image(
            runtime,
            &request.layers[..=index],
            &crate::layers::layer_dockerfile(layer, &image_ref)?,
            worker,
            &build_root.join(layer),
        )?;
    }
    let inspect = runtime.inspect_image(&image_ref)?;
    let stamped = worker_build_for(&inspect)?;
    if stamped != worker_sha {
        return Err(EnvError::Isolation(format!(
            "image worker build {stamped} != built worker {worker_sha}"
        )));
    }
    Ok((image_ref, image_id_for(&inspect)?))
}
struct CreateIdentity<'a> {
    name: &'a str,
    request: &'a CreateRequest,
    generation: &'a str,
    container_name: &'a str,
    worker_sha: &'a str,
}

fn create_volumes(
    runtime: &dyn Runtime,
    request: &CreateRequest,
    name: &str,
    generation: &str,
    gen8: &str,
    image: &str,
    created: &mut BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, EnvError> {
    let mut names = BTreeMap::new();
    for root in PRIVATE_ROOTS {
        if !request.mounts.iter().any(|mount| mount.dest == *root) {
            let volume = format!("llxprt-env-{name}-{gen8}-{}", root.trim_start_matches('/'));
            let stamp = runtime.create_volume(&volume, generation, image)?;
            created.insert(volume.clone(), stamp);
            names.insert(root.to_string(), volume);
        }
    }
    Ok(names)
}

fn mount_records(
    request: &CreateRequest,
    identities: &[(u64, u64)],
    volume_names: &BTreeMap<String, String>,
) -> Vec<MountRecord> {
    let mut records: Vec<_> = request
        .mounts
        .iter()
        .enumerate()
        .map(|(index, mount)| crate::mounts::to_record(mount, Some(identities[index]), None))
        .collect();
    for root in PRIVATE_ROOTS {
        if let Some(volume) = volume_names.get(*root) {
            records.push(MountRecord {
                source: volume.clone(),
                dest: root.to_string(),
                mode: "rw".into(),
                kind: "volume".into(),
                volume_id: Some(volume.clone()),
                source_dev: None,
                source_ino: None,
            });
        }
    }
    records.sort_by(|a, b| a.dest.cmp(&b.dest));
    records
}

fn draft_record(
    identity: &CreateIdentity<'_>,
    runtime: &dyn Runtime,
    image_ref: &str,
    image_digest: &str,
    mounts: &[MountRecord],
    volume_stamps: &BTreeMap<String, String>,
) -> Record {
    let request = identity.request;
    Record {
        version: 1,
        name: identity.name.to_string(),
        generation: identity.generation.to_string(),
        runtime: request.runtime.clone(),
        endpoint: runtime.endpoint().to_string(),
        container_id: String::new(),
        container_name: identity.container_name.to_string(),
        image_ref: image_ref.to_string(),
        image_digest: image_digest.to_string(),
        worker_build: identity.worker_sha.to_string(),
        protocol: crate::PROTOCOL_VERSION,
        layers: request.layers.clone(),
        mounts: mounts.to_vec(),
        grants: request.grants.clone(),
        env: request.env.clone(),
        network: request.network.clone(),
        gpu: request.gpu.clone(),
        limits: Limits::default(),
        created_at: crate::registry::now_rfc3339(),
        volume_stamps: volume_stamps.clone(),
        partial: Vec::new(),
    }
}

fn create_args(
    runtime: &dyn Runtime,
    draft: &Record,
    volume_names: &BTreeMap<String, String>,
    image_ref: &str,
    identity: &CreateIdentity<'_>,
) -> Vec<String> {
    let request = identity.request;
    let mut args = vec![
        "create".into(),
        "--name".into(),
        identity.container_name.into(),
    ];
    args.extend(restriction_args(runtime).into_iter().map(String::from));
    let network = if request.network == "off" {
        "none"
    } else {
        "bridge"
    };
    for arg in [
        "--network",
        network,
        "--cpus",
        "2",
        "--memory",
        "4g",
        "--memory-swap",
        "4g",
        "--pids-limit",
        "256",
        "--tmpfs",
        "/tmp:size=256m,mode=1777,exec",
    ] {
        args.push(arg.into());
    }
    for label in [
        format!("llxprt.env={}", identity.name),
        format!("llxprt.generation={}", identity.generation),
        format!("llxprt.worker_build={}", identity.worker_sha),
    ] {
        args.push("--label".into());
        args.push(label);
    }
    for (key, value) in draft.guest_env() {
        args.push("--env".into());
        args.push(format!("{key}={value}"));
    }
    for mount in &request.mounts {
        let readonly = if mount.mode == "ro" {
            "readonly=true"
        } else {
            "readonly=false"
        };
        args.push("--mount".into());
        args.push(format!(
            "type=bind,source={},target={},{}",
            mount.source.to_string_lossy(),
            mount.dest,
            readonly
        ));
    }
    for root in PRIVATE_ROOTS {
        if let Some(volume) = volume_names.get(*root) {
            args.push("--mount".into());
            args.push(format!("type=volume,source={volume},target={root}"));
        }
    }
    if let Some(gpu) = &request.gpu {
        args.push("--gpus".into());
        args.push(format!("device={gpu}"));
    }
    args.extend([image_ref.into(), "sleep".into(), "infinity".into()]);
    args
}

fn create_container_record(
    runtime: &dyn Runtime,
    args: Vec<String>,
    mut record: Record,
    build_root: &Path,
    created_container: &mut Option<String>,
) -> Result<(Record, String), EnvError> {
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = runtime.run(&arg_refs)?;
    let container_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if container_id.is_empty() {
        return Err(EnvError::Runtime("create returned no container id".into()));
    }
    record.container_id = container_id.clone();
    *created_container = Some(container_id.clone());
    let inspect = runtime.inspect_container(&record.container_id)?;
    crate::isolation::verify_inspect(&record, &inspect)?;
    if runtime.is_running(&record.container_id)? {
        return Err(EnvError::Isolation(
            "new container is running; expected stopped".into(),
        ));
    }
    std::fs::remove_dir_all(build_root)?;
    crate::registry::write_record(&record)?;
    Ok((record, container_id))
}

fn rollback_create(
    runtime: &dyn Runtime,
    container: Option<&str>,
    volumes: &BTreeMap<String, String>,
    generation: &str,
    image: &str,
    build_root: &Path,
) -> Result<(), String> {
    let mut failures = Vec::new();
    if let Some(id) = container {
        if let Err(error) = runtime.remove_container(id) {
            failures.push(format!("container {id}: {error}"));
        }
    }
    for (volume, stamp) in volumes {
        if let Err(error) = runtime.remove_volume(volume, generation, image, stamp) {
            failures.push(format!("volume {volume}: {error}"));
        }
    }
    if let Err(error) = std::fs::remove_dir_all(build_root) {
        if error.kind() != std::io::ErrorKind::NotFound {
            failures.push(format!("build directory {}: {error}", build_root.display()));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

pub fn create(name: &str, req: &CreateRequest) -> Result<Record, EnvError> {
    crate::registry::validate_name(name)?;
    req.validate()?;
    crate::registry::ensure_registry_dir()?;
    // Serialize the whole create under the stable per-name lease, and
    // re-check existence under it: two racing creates of one name
    // must not both build and register.
    let _lease = crate::registry::acquire_lease(name)?;
    if crate::registry::record_exists(name)? {
        return Err(EnvError::AlreadyExists(name.to_string()));
    }
    let rt = adapter_for(&req.runtime)?;
    let home = crate::registry::home_dir()?;
    let reg_dir = crate::registry::registry_dir()?;
    let identities = crate::mounts::validate_mounts(&req.mounts, &reg_dir, &home)?;
    let (worker, worker_sha) = installed_worker()?;

    let generation = crate::registry::new_generation();
    let gen8 = generation[..8].to_string();
    let container_name = format!("llxprt-env-{name}-{gen8}");

    let build_root = reg_dir.join("build").join(format!("{name}-{gen8}"));
    std::fs::create_dir_all(&build_root)?;
    let mut created_volumes = BTreeMap::new();
    let mut volume_image = String::new();
    let mut created_container: Option<String> = None;
    let result = (|| -> Result<Record, EnvError> {
        let (image_ref, image_digest) =
            build_image_chain(&*rt, req, &worker, &worker_sha, &build_root)?;
        volume_image = image_digest.clone();

        let volume_names = create_volumes(
            &*rt,
            req,
            name,
            &generation,
            &gen8,
            &volume_image,
            &mut created_volumes,
        )?;
        let mount_records = mount_records(req, &identities, &volume_names);
        let identity = CreateIdentity {
            name,
            request: req,
            generation: &generation,
            container_name: &container_name,
            worker_sha: &worker_sha,
        };
        let draft = draft_record(
            &identity,
            rt.as_ref(),
            &image_ref,
            &volume_image,
            &mount_records,
            &created_volumes,
        );
        let args = create_args(&*rt, &draft, &volume_names, &image_ref, &identity);
        let (record, _) =
            create_container_record(&*rt, args, draft, &build_root, &mut created_container)?;
        Ok(record)
    })();
    if result.is_err() {
        let cleanup = rollback_create(
            rt.as_ref(),
            created_container.as_deref(),
            &created_volumes,
            &generation,
            &volume_image,
            &build_root,
        );
        if let (Err(primary), Err(cleanup)) = (&result, cleanup) {
            return Err(EnvError::Runtime(format!(
                "{primary}; create rollback also failed: {cleanup}"
            )));
        }
    }
    result
}

pub fn start(name: &str) -> Result<Record, EnvError> {
    let _lease = crate::registry::acquire_lease(name)?;
    // Read under the lease so a concurrent mutation cannot slip a
    // different record between the check and the start.
    let rec = crate::registry::read_record(name)?;
    if crate::registry::active_marker(name)?.is_some() {
        return Err(EnvError::Quarantined(name.to_string()));
    }
    let rt = adapter_for_record(&rec)?;
    if !rt.is_present(&rec.container_id)? {
        return Err(EnvError::NotFound(format!(
            "container {} for {name}",
            rec.container_id
        )));
    }
    // Refuse drift before anything runs.
    crate::isolation::verify_inspect(&rec, &rt.inspect_container(&rec.container_id)?)?;
    // A protected tree, socket or submount may have appeared since creation.
    for m in rec.mounts.iter().filter(|m| m.kind == "bind") {
        crate::mounts::verify_protected(
            Path::new(&m.source),
            &crate::registry::registry_dir()?,
            &crate::registry::home_dir()?,
        )?;
        crate::mounts::scan_tree(Path::new(&m.source))?;
    }
    let was_running = rt.is_running(&rec.container_id)?;
    if !was_running {
        rt.start(&rec.container_id)?;
    }
    let verified = rt
        .inspect_container(&rec.container_id)
        .and_then(|inspect| crate::isolation::verify_inspect(&rec, &inspect))
        .and_then(|()| crate::isolation::verify_enforced(&*rt, &rec));
    if let Err(error) = verified {
        if !was_running {
            rt.stop(&rec.container_id)?;
        }
        return Err(error);
    }
    Ok(rec)
}

pub fn stop(name: &str) -> Result<Record, EnvError> {
    let _lease = crate::registry::acquire_lease(name)?;
    let rec = crate::registry::read_record(name)?;
    let rt = adapter_for_record(&rec)?;
    if rt.is_running(&rec.container_id)? {
        rt.stop(&rec.container_id)?;
    }
    let inspect = rt.inspect_container(&rec.container_id)?;
    crate::isolation::verify_stopped(&rec, &inspect)?;
    crate::attach::child::verify_stopped_execs(&rec, &inspect).map_err(EnvError::Quarantined)?;
    crate::registry::clear_active_marker(name)?;
    Ok(rec)
}

pub struct InspectReport {
    pub record: Record,
    pub observed_state: Option<String>,
    pub observed_running: Option<bool>,
    pub observed_limits: Option<ObservedLimits>,
    /// `verified`, or why the observed restrictions are refused.
    pub isolation: Option<String>,
    pub runtime_version: Option<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct ObservedLimits {
    pub nano_cpus: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub memory_swap_bytes: Option<u64>,
    pub pids: Option<u64>,
    pub tmpfs: Option<String>,
}

pub fn inspect(name: &str) -> Result<InspectReport, EnvError> {
    let rec = crate::registry::read_record(name)?;
    let mut report = InspectReport {
        record: rec.clone(),
        observed_state: None,
        observed_running: None,
        observed_limits: None,
        isolation: None,
        runtime_version: None,
    };
    // An unreachable runtime leaves the observed fields unavailable.
    let Ok(rt) = adapter_for_record(&rec) else {
        return Ok(report);
    };
    report.runtime_version = Some(rt.version()?);
    if rt.is_present(&rec.container_id)? {
        let inspect = rt.inspect_container(&rec.container_id)?;
        let parsed: serde_json::Value =
            serde_json::from_str(&inspect).map_err(|e| EnvError::Runtime(e.to_string()))?;
        let state = &parsed[0]["State"];
        report.observed_state = state["Status"].as_str().map(str::to_string);
        report.observed_running = state["Running"].as_bool();
        let host = &parsed[0]["HostConfig"];
        report.observed_limits = Some(ObservedLimits {
            nano_cpus: host["NanoCpus"].as_u64(),
            memory_bytes: host["Memory"].as_u64(),
            memory_swap_bytes: host["MemorySwap"].as_u64(),
            pids: host["PidsLimit"].as_u64(),
            tmpfs: host["Tmpfs"]["/tmp"].as_str().map(str::to_string),
        });
        let verified = crate::isolation::verify_inspect(&rec, &inspect).and_then(|()| {
            if report.observed_running == Some(true) {
                crate::isolation::verify_enforced(&*rt, &rec)
            } else {
                Ok(())
            }
        });
        report.isolation = Some(match verified {
            Ok(()) => "verified".to_string(),
            Err(e) => e.to_string(),
        });
    }
    Ok(report)
}

#[derive(Debug, serde::Serialize)]
pub struct VolumeUsage {
    pub dest: String,
    pub volume: String,
    /// `None` when the volume could not be measured.
    pub bytes: Option<u64>,
}

#[derive(Debug, serde::Serialize)]
pub struct BindUsage {
    pub dest: String,
    pub source: String,
    pub mode: String,
}

/// Current use. A reading is `None` when unavailable, for example on a
/// stopped container; configured limits are reported by `inspect`.
#[derive(Debug, serde::Serialize)]
pub struct UsageReport {
    pub name: String,
    pub volumes: Vec<VolumeUsage>,
    pub binds: Vec<BindUsage>,
    pub cpu_percent: Option<f64>,
    pub memory_bytes: Option<u64>,
    pub pids: Option<u64>,
}

/// Allocated bytes of a private volume, measured by a disposable,
/// networkless container that mounts it read-only. Engine volume
/// reports are rounded, or absent when the data lives in a VM.
fn volume_bytes(rt: &dyn Runtime, rec: &Record, volume: &str) -> Result<u64, EnvError> {
    let mount = format!("type=volume,source={volume},target=/measured,readonly");
    let mut args = vec!["run", "--rm", "--network", "none"];
    args.extend(restriction_args(rt));
    args.extend_from_slice(&["--entrypoint", "du", "--mount", &mount]);
    args.extend_from_slice(&[&rec.image_digest, "-s", "-B1", "/measured"]);
    let out = rt.run(&args)?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| EnvError::Runtime(format!("du reported no size for {volume}")))
}

pub fn usage(name: &str) -> Result<UsageReport, EnvError> {
    let rec = crate::registry::read_record(name)?;
    let rt = adapter_for_record(&rec)?;
    let mut report = UsageReport {
        name: name.to_string(),
        volumes: Vec::new(),
        binds: Vec::new(),
        cpu_percent: None,
        memory_bytes: None,
        pids: None,
    };
    // Sample before measuring volumes so the helpers cannot skew it.
    if rt.is_present(&rec.container_id)? && rt.is_running(&rec.container_id)? {
        if let Ok(Some(stats)) = rt.stats(&rec.container_id) {
            report.cpu_percent = stats.cpu_percent;
            report.memory_bytes = stats.memory_bytes;
            report.pids = stats.pids;
        }
    }
    for m in &rec.mounts {
        match &m.volume_id {
            Some(volume) if !rec.partial.is_empty() && !rec.partial.contains(volume) => continue,
            Some(volume) => report.volumes.push(VolumeUsage {
                dest: m.dest.clone(),
                volume: volume.clone(),
                // `run` would silently create a missing volume.
                bytes: if rt.volume_exists(volume)? {
                    rt.verify_volume(
                        volume,
                        &rec.generation,
                        &rec.image_digest,
                        rec.volume_stamp(volume)?,
                    )?;
                    volume_bytes(&*rt, &rec, volume).ok()
                } else {
                    None
                },
            }),
            None => report.binds.push(BindUsage {
                dest: m.dest.clone(),
                source: m.source.clone(),
                mode: m.mode.clone(),
            }),
        }
    }
    Ok(report)
}

pub struct CleanPreview {
    pub name: String,
    pub container_id: String,
    pub volumes: Vec<String>,
    pub state: String,
}

fn running(name: &str) -> EnvError {
    EnvError::Busy(format!("{name} (running; stop it before clean)"))
}

fn cleanup_plan(rec: &Record, rt: &dyn Runtime) -> Result<CleanPreview, EnvError> {
    if rt.is_present(&rec.container_id)? {
        if rt.is_running(&rec.container_id)? {
            return Err(running(&rec.name));
        }
        let inspect = rt.inspect_container(&rec.container_id)?;
        crate::isolation::verify_stopped(rec, &inspect)?;
        crate::attach::child::verify_stopped_execs(rec, &inspect).map_err(EnvError::Quarantined)?;
    }
    let mut volumes = Vec::new();
    for mount in rec.mounts.iter().filter(|m| m.kind == "volume") {
        let volume = mount
            .volume_id
            .as_ref()
            .ok_or_else(|| EnvError::Isolation("private volume has no identity".into()))?;
        // A partial cleanup has relinquished all names outside its remainder.
        if !rec.partial.is_empty() && !rec.partial.contains(volume) {
            continue;
        }
        if rt.volume_exists(volume)? {
            rt.verify_volume(
                volume,
                &rec.generation,
                &rec.image_digest,
                rec.volume_stamp(volume)?,
            )?;
            volumes.push(volume.clone());
        }
    }
    Ok(CleanPreview {
        name: rec.name.clone(),
        container_id: rec.container_id.clone(),
        volumes,
        state: "stopped".into(),
    })
}

fn cleanup_record(name: &str) -> Result<Record, EnvError> {
    let rec = crate::registry::read_record(name)?;
    if crate::registry::active_marker(name)?.is_some() {
        return Err(EnvError::Quarantined(name.to_string()));
    }
    Ok(rec)
}

pub fn clean_preview(name: &str) -> Result<CleanPreview, EnvError> {
    let _lease = crate::registry::acquire_lease(name)?;
    let rec = cleanup_record(name)?;
    let rt = adapter_for_record(&rec)?;
    cleanup_plan(&rec, &*rt)
}

pub fn clean(name: &str) -> Result<CleanPreview, EnvError> {
    // Keep the lease from the stopped check through the final registry update.
    let _lease = crate::registry::acquire_lease(name)?;
    let rec = cleanup_record(name)?;
    let rt = adapter_for_record(&rec)?;
    let preview = cleanup_plan(&rec, &*rt)?;
    if rt.is_present(&rec.container_id)? {
        rt.remove_container(&rec.container_id)?;
    }
    let mut remaining = Vec::new();
    for vol in &preview.volumes {
        if rt
            .remove_volume(
                vol,
                &rec.generation,
                &rec.image_digest,
                rec.volume_stamp(vol)?,
            )
            .is_err()
        {
            remaining.push(vol.clone());
        }
    }
    if remaining.is_empty() {
        crate::registry::remove_record(name)?;
        crate::registry::clear_active_marker(name)?;
    } else {
        let mut rec = rec;
        rec.partial = remaining.clone();
        crate::registry::update_record(&rec)?;
        return Err(EnvError::Runtime(format!(
            "partial clean of {name}: volumes still present: {}",
            remaining.join(", ")
        )));
    }
    Ok(preview)
}
