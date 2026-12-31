//! `llxprt-env` CLI. Exit 0 success, 2 usage, 1 operational.
//! Reports go to stdout, diagnostics to stderr.

use std::process::ExitCode;

use llxprt_env::recipe::CreateRequest;
use llxprt_env::EnvError;

fn main() -> ExitCode {
    match real_main(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::from(0),
        Err(EnvError::Usage(msg)) => {
            eprintln!("error: {msg}\n{}", usage());
            ExitCode::from(2)
        }
        Err(e @ EnvError::InvalidName(_)) => {
            eprintln!("error: {e}\n{}", usage());
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

fn usage() -> &'static str {
    "usage: llxprt-env create NAME [--runtime docker|podman] [--layer LAYER]... \
     [--mount SRC:DST[:ro|rw]]... [--grant TOOL]... [--env VAR=VALUE]... \
     [--network off|on] [--gpu ID]\n\
     llxprt-env create NAME --config FILE\n\
     llxprt-env start NAME | stop NAME | inspect NAME | usage NAME | clean NAME [--yes]\n\
     llxprt-env attach NAME | resources | clear-quarantine RUN EPOCH"
}

fn real_main(args: Vec<String>) -> Result<(), EnvError> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(EnvError::Usage("missing command".into()));
    };
    match cmd {
        "clear-quarantine" if args.len() == 3 => {
            let root = llxprt_env::registry::registry_dir()?;
            let epoch = args[2]
                .parse()
                .map_err(|_| EnvError::Usage("invalid epoch".into()))?;
            llxprt_env_primitives::writer::clear_quarantine(&root, &args[1], epoch)
                .map_err(|reason| EnvError::Io(reason.into()))?;
            println!("quarantine cleared");
            Ok(())
        }
        "resources" if args.len() == 1 => {
            let root = llxprt_env::registry::registry_dir()?;
            println!("{}", llxprt_env_primitives::writer::inventory(&root));
            Ok(())
        }
        "create" => cmd_create(&args[1..]),
        "start" => {
            let name = single_name(&args[1..], "start")?;
            llxprt_env::lifecycle::start(&name)?;
            println!("started {name}");
            Ok(())
        }
        "stop" => {
            let name = single_name(&args[1..], "stop")?;
            llxprt_env::lifecycle::stop(&name)?;
            println!("stopped {name}");
            Ok(())
        }
        "inspect" => {
            let name = single_name(&args[1..], "inspect")?;
            let report = llxprt_env::lifecycle::inspect(&name)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&InspectJson::from(report))
                    .map_err(|e| EnvError::Io(e.to_string()))?
            );
            Ok(())
        }
        "usage" => {
            let name = single_name(&args[1..], "usage")?;
            let report = llxprt_env::lifecycle::usage(&name)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&report).map_err(|e| EnvError::Io(e.to_string()))?
            );
            Ok(())
        }
        "clean" => cmd_clean(&args[1..]),
        "attach" => {
            let name = single_name(&args[1..], "attach")?;
            llxprt_env::attach::run(&name).map_err(EnvError::Runtime)?;
            Ok(())
        }
        other => Err(EnvError::Usage(format!("unknown command {other:?}"))),
    }
}

fn single_name(args: &[String], cmd: &str) -> Result<String, EnvError> {
    if args.len() != 1 {
        return Err(EnvError::Usage(format!("{cmd} requires exactly one NAME")));
    }
    llxprt_env::registry::validate_name(&args[0])?;
    Ok(args[0].clone())
}

fn cmd_create(args: &[String]) -> Result<(), EnvError> {
    let Some(name) = args.first() else {
        return Err(EnvError::Usage("create requires NAME".into()));
    };
    llxprt_env::registry::validate_name(name)?;
    let mut req = CreateRequest::default();
    let mut config: Option<std::path::PathBuf> = None;
    let mut inline = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                let v = take_value(args, &mut i)?;
                if config.is_some() {
                    return Err(EnvError::Usage("--config may be given once".into()));
                }
                config = Some(std::path::PathBuf::from(v));
            }
            "--runtime" => {
                inline = true;
                req.runtime = take_value(args, &mut i)?;
            }
            "--layer" => {
                inline = true;
                req.layers.push(take_value(args, &mut i)?);
            }
            "--mount" => {
                inline = true;
                req.mounts
                    .push(llxprt_env::mounts::parse_mount(&take_value(args, &mut i)?)?);
            }
            "--grant" => {
                inline = true;
                req.grants.push(take_value(args, &mut i)?);
            }
            "--env" => {
                inline = true;
                let (k, v) = CreateRequest::parse_env_pair(&take_value(args, &mut i)?)?;
                if req.env.contains_key(&k) {
                    return Err(EnvError::Usage(format!("duplicate --env {k}")));
                }
                req.env.insert(k, v);
            }
            "--network" => {
                inline = true;
                req.network = take_value(args, &mut i)?;
            }
            "--gpu" => {
                inline = true;
                if req.gpu.is_some() {
                    return Err(EnvError::Usage("--gpu may be given once".into()));
                }
                req.gpu = Some(take_value(args, &mut i)?);
            }
            other => return Err(EnvError::Usage(format!("unknown option {other:?}"))),
        }
        i += 1;
    }
    if let Some(path) = config {
        if inline {
            return Err(EnvError::Usage(
                "--config cannot be combined with inline options".into(),
            ));
        }
        req = llxprt_env::recipe::from_config_file(&path)?;
    }
    let rec = llxprt_env::lifecycle::create(name, &req)?;
    println!(
        "created {name} generation={} container={} image={}",
        rec.generation, rec.container_id, rec.image_digest
    );
    Ok(())
}

fn cmd_clean(args: &[String]) -> Result<(), EnvError> {
    let Some(name) = args.first() else {
        return Err(EnvError::Usage("clean requires NAME".into()));
    };
    llxprt_env::registry::validate_name(name)?;
    let mut yes = false;
    for a in &args[1..] {
        if a == "--yes" {
            yes = true;
        } else {
            return Err(EnvError::Usage(format!("unknown clean option {a:?}")));
        }
    }
    if !yes {
        let preview = llxprt_env::lifecycle::clean_preview(name)?;
        println!(
            "preview: would remove container {} and {} owned volume(s) ({}) for {name}; registry entry preserved until --yes",
            preview.container_id,
            preview.volumes.len(),
            preview.volumes.join(", ")
        );
        return Ok(());
    }
    llxprt_env::lifecycle::clean(name)?;
    println!("cleaned {name}");
    Ok(())
}

fn take_value(args: &[String], i: &mut usize) -> Result<String, EnvError> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| EnvError::Usage(format!("{} requires a value", args[*i - 1])))
}

#[derive(serde::Serialize)]
struct InspectJson {
    name: String,
    generation: String,
    runtime: String,
    container_id: String,
    container_name: String,
    image_ref: String,
    image_digest: String,
    worker_build: String,
    protocol: u64,
    layers: Vec<String>,
    mounts: Vec<llxprt_env::MountRecord>,
    grants: Vec<String>,
    env_names: Vec<String>,
    network: String,
    gpu: Option<String>,
    limits: llxprt_env::Limits,
    observed_state: Option<String>,
    observed_running: Option<bool>,
    observed_limits: Option<llxprt_env::lifecycle::ObservedLimits>,
    isolation: Option<String>,
    runtime_version: Option<String>,
}

impl From<llxprt_env::lifecycle::InspectReport> for InspectJson {
    fn from(r: llxprt_env::lifecycle::InspectReport) -> Self {
        InspectJson {
            name: r.record.name,
            generation: r.record.generation,
            runtime: r.record.runtime,
            container_id: r.record.container_id,
            container_name: r.record.container_name,
            image_ref: r.record.image_ref,
            image_digest: r.record.image_digest,
            worker_build: r.record.worker_build,
            protocol: r.record.protocol,
            layers: r.record.layers,
            mounts: r.record.mounts,
            grants: r.record.grants,
            env_names: r.record.env.keys().cloned().collect(),
            network: r.record.network,
            gpu: r.record.gpu,
            limits: r.record.limits,
            observed_state: r.observed_state,
            observed_running: r.observed_running,
            observed_limits: r.observed_limits,
            isolation: r.isolation,
            runtime_version: r.runtime_version,
        }
    }
}
