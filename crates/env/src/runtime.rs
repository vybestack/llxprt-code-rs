//! Local runtime adapters (Docker, Podman). The only code that knows
//! runtime client setup. Argument vectors only, cleared client
//! environment, trusted absolute client paths, local endpoints only.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};

use crate::{EnvError, Record};

/// Install locations searched for runtime clients. `PATH` is not
/// consulted: a project-supplied entry must not choose the client.
const CLIENT_DIRS: &[&str] = &[
    "/usr/bin",
    "/usr/local/bin",
    "/opt/homebrew/bin",
    "/opt/podman/bin",
];

pub trait Runtime {
    fn kind(&self) -> &'static str;
    fn endpoint(&self) -> &str;
    /// A client command with the cleared environment already applied.
    fn command(&self) -> Command;
    /// Engine-specific `create`/`run` flags needed to meet the
    /// isolation contract.
    fn create_flags(&self) -> &'static [&'static str];
    /// Engine-specific `build` flags.
    fn build_flags(&self) -> &'static [&'static str];
    fn run(&self, args: &[&str]) -> Result<Output, EnvError>;
    fn version(&self) -> Result<String, EnvError>;
    fn inspect_container(&self, id: &str) -> Result<String, EnvError>;
    fn inspect_image(&self, reference: &str) -> Result<String, EnvError>;
    fn is_running(&self, id: &str) -> Result<bool, EnvError>;
    fn is_present(&self, id: &str) -> Result<bool, EnvError>;
    fn create_volume(&self, name: &str, generation: &str, image: &str) -> Result<String, EnvError>;
    fn volume_stamp(&self, name: &str, generation: &str, image: &str) -> Result<String, EnvError>;
    fn verify_volume(
        &self,
        name: &str,
        generation: &str,
        image: &str,
        expected: &str,
    ) -> Result<(), EnvError> {
        if self.volume_stamp(name, generation, image)? != expected {
            return Err(EnvError::Isolation(format!(
                "volume ownership changed: {name}"
            )));
        }
        Ok(())
    }
    fn volume_exists(&self, name: &str) -> Result<bool, EnvError>;
    fn remove_volume(
        &self,
        name: &str,
        generation: &str,
        image: &str,
        expected: &str,
    ) -> Result<(), EnvError>;
    fn stop(&self, id: &str) -> Result<(), EnvError>;
    fn start(&self, id: &str) -> Result<(), EnvError>;
    fn remove_container(&self, id: &str) -> Result<(), EnvError>;
    /// One-shot live sample. `Ok(None)` when the runtime cannot
    /// report one; callers keep the reading unavailable.
    fn stats(&self, id: &str) -> Result<Option<StatsSample>, EnvError>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatsSample {
    pub cpu_percent: Option<f64>,
    pub memory_bytes: Option<u64>,
    pub pids: Option<u64>,
}

/// Parse a single `stats --no-stream` line. Both engines are asked
/// for `CPUPerc|MemUsage|PIDs` and report `MemUsage` as
/// `<used> / <limit>` with human sizes, e.g. `748KiB / 7.652GiB` or
/// `0B / 0B`. Unparseable or absent fields stay `None`.
pub fn parse_stats(line: &str) -> Option<StatsSample> {
    let mut parts = line.split('|');
    let cpu = parts.next()?.trim().trim_end_matches('%');
    let mem = parts.next()?.trim();
    let pids = parts.next()?.trim();
    if cpu.is_empty() && mem.is_empty() && pids.is_empty() {
        return None;
    }
    Some(StatsSample {
        cpu_percent: cpu.parse().ok(),
        memory_bytes: mem.split('/').next().and_then(parse_human_bytes),
        pids: pids.parse().ok(),
    })
}

fn parse_human_bytes(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| c.is_ascii_alphabetic())?);
    let value: f64 = num.trim().parse().ok()?;
    let mult: u64 = match unit.trim() {
        "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        "kB" | "KB" => 1_000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "TB" => 1_000_000_000_000,
        _ => return None,
    };
    Some((value * mult as f64) as u64)
}

/// Restrictions shared by the environment container and helpers that
/// mount its volumes.
pub(crate) fn restriction_args(rt: &dyn Runtime) -> Vec<&'static str> {
    let mut args = vec![
        "--user",
        "agent",
        "--read-only",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges:true",
        "--ipc",
        "private",
        "--cgroupns",
        "private",
    ];
    args.extend_from_slice(rt.create_flags());
    args
}

// Docker exposes CreatedAt only to the second. A same-name replacement can
// share that second. Read the directory inode and birth time, never its files.
fn docker_volume_stamp(
    rt: &dyn Runtime,
    image: &str,
    name: &str,
    created: &str,
) -> Result<String, EnvError> {
    let mount = format!("type=volume,source={name},target=/measured,readonly,volume-nocopy");
    let mut args = vec!["run", "--rm", "--pull=never", "--network", "none"];
    args.extend(restriction_args(rt));
    args.extend_from_slice(&[
        "--entrypoint",
        "/usr/bin/stat",
        "--mount",
        &mount,
        image,
        "-c",
        "%i:%w",
        "/measured",
    ]);
    let out = rt.run(&args)?;
    let identity = std::str::from_utf8(&out.stdout)
        .ok()
        .map(str::trim)
        .filter(|v| {
            v.split_once(':').is_some_and(|(inode, birth)| {
                inode.parse::<u64>().is_ok() && !birth.is_empty() && birth != "-"
            })
        })
        .ok_or_else(|| {
            EnvError::Isolation(format!("missing ownership identity for volume {name}"))
        })?;
    Ok(format!("{created}:{identity}"))
}

pub struct Adapter {
    kind_name: &'static str,
    client: PathBuf,
    endpoint: String,
    env: Vec<(&'static str, String)>,
}

fn resolve_client(kind: &str) -> Result<PathBuf, EnvError> {
    CLIENT_DIRS
        .iter()
        .map(|dir| Path::new(dir).join(kind))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| EnvError::RuntimeUnavailable(kind.to_string()))
}

fn base_env() -> Result<Vec<(&'static str, String)>, EnvError> {
    Ok(vec![
        (
            "HOME",
            crate::registry::home_dir()?.to_string_lossy().into_owned(),
        ),
        ("PATH", "/usr/local/bin:/usr/bin:/bin".to_string()),
    ])
}

/// A Docker client configuration of our own. The user's
/// `config.json` can inject proxy variables into every build and
/// container and names credential stores; neither may reach a guest.
fn docker_client_config() -> Result<String, EnvError> {
    let dir = crate::registry::ensure_registry_dir()?.join("docker-client");
    std::fs::create_dir_all(&dir)?;
    let plugins = crate::registry::home_dir()?.join(".docker/cli-plugins");
    let config = serde_json::json!({ "cliPluginsExtraDirs": [plugins] }).to_string();
    let mut staged = tempfile_in(&dir)?;
    staged.0.write_all(config.as_bytes())?;
    std::fs::rename(&staged.1, dir.join("config.json"))?;
    Ok(dir.to_string_lossy().into_owned())
}

fn tempfile_in(dir: &Path) -> Result<(std::fs::File, PathBuf), EnvError> {
    let path = dir.join(format!(".config-{}", crate::registry::new_generation()));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok((file, path))
}

fn output_of(mut cmd: Command, what: &str) -> Result<Output, EnvError> {
    let out = cmd
        .output()
        .map_err(|e| EnvError::Runtime(format!("{what}: {e}")))?;
    if !out.status.success() {
        return Err(EnvError::Runtime(format!(
            "{what} exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out)
}

fn docker_adapter() -> Result<Adapter, EnvError> {
    let mut adapter = Adapter {
        kind_name: "docker",
        client: resolve_client("docker")?,
        endpoint: String::new(),
        env: base_env()?,
    };
    // Read the selected context with the user's configuration, then
    // pin its endpoint and drop that configuration.
    let out = adapter.run(&[
        "context",
        "inspect",
        "--format",
        "{{.Endpoints.docker.Host}}",
    ])?;
    let endpoint = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !endpoint.starts_with("unix://") {
        return Err(EnvError::RuntimeUnavailable(format!(
            "docker endpoint {endpoint:?} is not local; remote runtimes are unsupported"
        )));
    }
    adapter.endpoint = endpoint.clone();
    adapter.env.push(("DOCKER_HOST", endpoint));
    adapter.env.push(("DOCKER_CONFIG", docker_client_config()?));
    // Provenance attestations would give an identical rebuild a new
    // image ID.
    adapter
        .env
        .push(("BUILDX_NO_DEFAULT_ATTESTATIONS", "1".to_string()));
    Ok(adapter)
}

fn podman_adapter() -> Result<Adapter, EnvError> {
    let mut env = base_env()?;
    // containers.conf can inject environment, mounts and devices.
    env.push(("CONTAINERS_CONF", "/dev/null".to_string()));
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        env.push(("XDG_RUNTIME_DIR", dir));
    }
    let adapter = Adapter {
        kind_name: "podman",
        client: resolve_client("podman")?,
        endpoint: "unix://local".into(),
        env,
    };
    let out = adapter.run(&["system", "connection", "list", "--format", "json"])?;
    let connections: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| EnvError::Runtime(format!("podman connection list: {e}")))?;
    for c in connections.as_array().into_iter().flatten() {
        let local = c["IsMachine"].as_bool() == Some(true)
            || c["URI"].as_str().is_some_and(|u| u.starts_with("unix://"));
        if c["Default"].as_bool() == Some(true) && !local {
            return Err(EnvError::RuntimeUnavailable(format!(
                "podman connection {} is not local; remote runtimes are unsupported",
                c["Name"]
            )));
        }
    }
    Ok(adapter)
}

impl Runtime for Adapter {
    fn kind(&self) -> &'static str {
        self.kind_name
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.client);
        cmd.env_clear();
        cmd.envs(self.env.iter().map(|(k, v)| (*k, v.as_str())));
        cmd
    }

    fn create_flags(&self) -> &'static [&'static str] {
        match self.kind_name {
            // keep-id maps the invoking user onto the guest uid so an
            // `rw` bind is writable without extra privileges.
            "podman" => &[
                "--read-only-tmpfs=false",
                "--http-proxy=false",
                "--userns",
                "keep-id:uid=10001,gid=10001",
            ],
            _ => &[],
        }
    }

    fn build_flags(&self) -> &'static [&'static str] {
        match self.kind_name {
            "podman" => &["--http-proxy=false"],
            _ => &[],
        }
    }

    fn run(&self, args: &[&str]) -> Result<Output, EnvError> {
        let mut cmd = self.command();
        cmd.args(args);
        output_of(cmd, &format!("{} {}", self.kind_name, args.join(" ")))
    }

    fn version(&self) -> Result<String, EnvError> {
        // Both forms ask the engine, so a stopped daemon or machine
        // fails here instead of looking like a missing container.
        let args: &[&str] = match self.kind_name {
            "podman" => &["info", "--format", "{{.Version.Version}}"],
            _ => &["version", "--format", "{{.Server.Version}}"],
        };
        let out = self.run(args)?;
        let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if version.is_empty() {
            return Err(EnvError::RuntimeUnavailable(format!(
                "{} reported no server version",
                self.kind_name
            )));
        }
        Ok(version)
    }

    fn inspect_container(&self, id: &str) -> Result<String, EnvError> {
        let out = self.run(&["inspect", "--type", "container", id])?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn inspect_image(&self, reference: &str) -> Result<String, EnvError> {
        let out = self.run(&["image", "inspect", reference])?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn is_running(&self, id: &str) -> Result<bool, EnvError> {
        let json = self.inspect_container(id)?;
        let parsed: serde_json::Value =
            serde_json::from_str(&json).map_err(|e| EnvError::Runtime(e.to_string()))?;
        parsed[0]["State"]["Running"]
            .as_bool()
            .ok_or_else(|| EnvError::Runtime("inspect reported no running state".into()))
    }

    fn is_present(&self, id: &str) -> Result<bool, EnvError> {
        let filter = format!("id={id}");
        let out = self.run(&["ps", "-a", "-q", "--no-trunc", "--filter", &filter])?;
        Ok(String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .any(|found| found == id))
    }

    fn create_volume(&self, name: &str, generation: &str, image: &str) -> Result<String, EnvError> {
        // Docker treats an existing name as a successful create.
        if self.volume_exists(name)? {
            return Err(EnvError::AlreadyExists(name.into()));
        }
        let label = format!("llxprt.generation={generation}");
        self.run(&["volume", "create", "--label", &label, name])?;
        self.volume_stamp(name, generation, image)
    }

    fn volume_stamp(&self, name: &str, generation: &str, image: &str) -> Result<String, EnvError> {
        let out = self.run(&["volume", "inspect", name])?;
        let info: serde_json::Value =
            serde_json::from_slice(&out.stdout).map_err(|e| EnvError::Runtime(e.to_string()))?;
        if info[0]["Name"].as_str() != Some(name)
            || info[0]["Driver"].as_str() != Some("local")
            || info[0]["Labels"]["llxprt.generation"].as_str() != Some(generation)
        {
            return Err(EnvError::Isolation(format!(
                "cannot verify ownership of volume {name}"
            )));
        }
        let created = info[0]["CreatedAt"]
            .as_str()
            .filter(|stamp| !stamp.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                EnvError::Isolation(format!("missing ownership timestamp for volume {name}"))
            })?;
        if self.kind() == "docker" {
            return docker_volume_stamp(self, image, name, &created);
        }
        Ok(created)
    }

    fn volume_exists(&self, name: &str) -> Result<bool, EnvError> {
        let out = self.run(&["volume", "ls", "-q"])?;
        Ok(String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .any(|found| found == name))
    }

    fn remove_volume(
        &self,
        name: &str,
        generation: &str,
        image: &str,
        expected: &str,
    ) -> Result<(), EnvError> {
        self.verify_volume(name, generation, image, expected)?;
        self.run(&["volume", "rm", name])?;
        Ok(())
    }

    fn stop(&self, id: &str) -> Result<(), EnvError> {
        self.run(&["stop", "-t", "10", id])?;
        Ok(())
    }

    fn start(&self, id: &str) -> Result<(), EnvError> {
        self.run(&["start", id])?;
        Ok(())
    }

    fn remove_container(&self, id: &str) -> Result<(), EnvError> {
        self.run(&["rm", "-f", id])?;
        Ok(())
    }

    fn stats(&self, id: &str) -> Result<Option<StatsSample>, EnvError> {
        let out = self.run(&[
            "stats",
            "--no-stream",
            "--format",
            "{{.CPUPerc}}|{{.MemUsage}}|{{.PIDs}}",
            id,
        ])?;
        let text = String::from_utf8_lossy(&out.stdout);
        Ok(parse_stats(text.lines().next().unwrap_or("").trim()))
    }
}

pub fn adapter_for(kind: &str) -> Result<Box<dyn Runtime>, EnvError> {
    let adapter = match kind {
        "docker" => docker_adapter()?,
        "podman" => podman_adapter()?,
        other => {
            return Err(EnvError::Usage(format!(
                "runtime {other:?} must be docker or podman"
            )))
        }
    };
    adapter.version()?;
    Ok(Box::new(adapter))
}

pub fn adapter_for_record(rec: &Record) -> Result<Box<dyn Runtime>, EnvError> {
    let adapter = adapter_for(&rec.runtime)?;
    if adapter.endpoint() != rec.endpoint {
        return Err(EnvError::RuntimeUnavailable(format!(
            "{} endpoint changed: record {:?} != selected {:?}",
            rec.runtime,
            rec.endpoint,
            adapter.endpoint()
        )));
    }
    Ok(adapter)
}

/// Spawn the worker attach exec. Private to the helper; no TTY.
pub fn exec_attach(rt: &dyn Runtime, rec: &Record) -> Result<Child, EnvError> {
    let mut argv: Vec<String> = vec![
        "exec".into(),
        "-i".into(),
        "--user".into(),
        "agent".into(),
        "--workdir".into(),
        "/workspace".into(),
        rec.container_id.clone(),
        "/usr/local/bin/llxprt-code-rs-tools".into(),
        "--root".into(),
        "/workspace".into(),
        "--build".into(),
        rec.worker_build.clone(),
    ];
    if rec.grants.iter().any(|g| g == "run_shell_command") {
        argv.push("--allow-shell".into());
    }
    for (k, v) in rec.guest_env() {
        argv.push("--env".into());
        argv.push(format!("{k}={v}"));
    }
    let mut cmd = rt.command();
    cmd.args(&argv);
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.spawn()
        .map_err(|e| EnvError::Runtime(format!("exec attach spawn: {e}")))
}

fn first_image(image_inspect_json: &str) -> Result<serde_json::Value, EnvError> {
    let parsed: serde_json::Value = serde_json::from_str(image_inspect_json)
        .map_err(|e| EnvError::Runtime(format!("image inspect parse: {e}")))?;
    Ok(parsed[0].clone())
}

/// The worker build stamp recorded in the image config labels.
pub fn worker_build_for(image_inspect_json: &str) -> Result<String, EnvError> {
    first_image(image_inspect_json)?["Config"]["Labels"]["llxprt.worker_build"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| EnvError::Isolation("image missing llxprt.worker_build label".into()))
}

pub fn image_id_for(image_inspect_json: &str) -> Result<String, EnvError> {
    first_image(image_inspect_json)?["Id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| EnvError::Runtime("image inspect returned no Id".into()))
}
