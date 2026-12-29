//! Typed creation request. Built from inline flags or from a `--config`
//! JSON file; both forms validate identically.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::mounts::Mount;
use crate::EnvError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateRequest {
    pub runtime: String,
    pub layers: Vec<String>,
    pub mounts: Vec<Mount>,
    pub grants: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub network: String,
    pub gpu: Option<String>,
}

impl Default for CreateRequest {
    fn default() -> Self {
        CreateRequest {
            runtime: "docker".into(),
            layers: Vec::new(),
            mounts: Vec::new(),
            grants: Vec::new(),
            env: BTreeMap::new(),
            network: "off".into(),
            gpu: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    version: u64,
    #[serde(default)]
    runtime: Option<String>,
    #[serde(default)]
    layers: Vec<String>,
    #[serde(default)]
    mounts: Vec<String>,
    #[serde(default)]
    grants: Vec<String>,
    #[serde(default, deserialize_with = "unique_keys")]
    env: BTreeMap<String, String>,
    #[serde(default)]
    network: Option<String>,
    #[serde(default)]
    gpu: Option<String>,
}

pub fn from_config_file(path: &Path) -> Result<CreateRequest, EnvError> {
    if !path.is_absolute() {
        return Err(EnvError::Usage("--config path must be absolute".into()));
    }
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| EnvError::Usage(format!("--config {}: {e}", path.display())))?;
    // SAFETY: getuid has no preconditions.
    let owned = meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o022 == 0;
    if !meta.is_file() || !owned {
        return Err(EnvError::UnsafePath(format!(
            "--config {} must be a regular file that only you can write",
            path.display()
        )));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| EnvError::Usage(format!("--config {}: {e}", path.display())))?;
    let cfg: ConfigFile = serde_json::from_str(&text)
        .map_err(|e| EnvError::Usage(format!("--config {}: {e}", path.display())))?;
    if cfg.version != 1 {
        return Err(EnvError::Usage(format!(
            "--config version must be 1, got {}",
            cfg.version
        )));
    }
    let mut mounts = Vec::new();
    for m in &cfg.mounts {
        mounts.push(crate::mounts::parse_mount(m)?);
    }
    let req = CreateRequest {
        runtime: cfg.runtime.unwrap_or_else(|| "docker".into()),
        layers: cfg.layers,
        mounts,
        grants: cfg.grants,
        env: cfg.env,
        network: cfg.network.unwrap_or_else(|| "off".into()),
        gpu: cfg.gpu,
    };
    req.validate()?;
    let resolved_config = std::fs::canonicalize(path)
        .map_err(|e| EnvError::Usage(format!("--config {}: {e}", path.display())))?;
    for mount in req.mounts.iter().filter(|m| m.dest == "/workspace") {
        if let Ok(resolved_workspace) = std::fs::canonicalize(&mount.source) {
            if resolved_config.starts_with(resolved_workspace) {
                return Err(EnvError::UnsafePath(
                    "--config must be outside the workspace".into(),
                ));
            }
        }
    }
    Ok(req)
}

/// Serde rejects duplicate struct fields but keeps the last entry of
/// a duplicated map key, so the `env` object needs its own visitor.
fn unique_keys<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, String>, D::Error> {
    struct Unique;
    impl<'de> Visitor<'de> for Unique {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an object of string values")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut out = BTreeMap::new();
            while let Some((k, v)) = map.next_entry::<String, String>()? {
                if out.insert(k.clone(), v).is_some() {
                    return Err(serde::de::Error::custom(format!("duplicate key {k:?}")));
                }
            }
            Ok(out)
        }
    }
    d.deserialize_map(Unique)
}

/// GPU is a Linux-only, runtime-mediated opt-in. macOS has no
/// supported GPU device interface for Docker/Podman containers, so a
/// GPU request there is rejected outright rather than silently
/// dropped; remote runtimes are not supported either (the adapter
/// only talks to the local default context).
pub fn validate_gpu_host(gpu: &str) -> Result<(), EnvError> {
    if cfg!(target_os = "macos") {
        return Err(EnvError::Usage(format!(
            "GPU {gpu:?} is not supported on macOS: Docker/Podman on macOS expose no GPU device interface; run on a Linux host instead"
        )));
    }
    Ok(())
}

fn validate_env_pair(name: &str, value: &str, has_rust: bool) -> Result<(), EnvError> {
    if value.contains('$') || value.contains('`') || value.contains('\n') {
        return Err(EnvError::Usage(format!(
            "env {name} value must be a literal string, no expansion"
        )));
    }
    if name.contains('=') || name.contains('\0') || name.is_empty() {
        return Err(EnvError::Usage(format!("invalid env name {name:?}")));
    }
    match name {
        "CARGO_BUILD_JOBS" => {
            if !has_rust {
                return Err(EnvError::Usage(
                    "CARGO_BUILD_JOBS requires the rust layer".into(),
                ));
            }
            if value.is_empty()
                || !value.chars().all(|c| c.is_ascii_digit())
                || value.parse::<u32>().unwrap_or(0) == 0
            {
                return Err(EnvError::Usage(format!(
                    "CARGO_BUILD_JOBS must be a positive decimal, got {value:?}"
                )));
            }
        }
        "RUST_BACKTRACE" => {
            if !has_rust {
                return Err(EnvError::Usage(
                    "RUST_BACKTRACE requires the rust layer".into(),
                ));
            }
            if !matches!(value, "0" | "1" | "full") {
                return Err(EnvError::Usage(format!(
                    "RUST_BACKTRACE must be 0, 1 or full, got {value:?}"
                )));
            }
        }
        other => {
            return Err(EnvError::Usage(format!(
                "env variable {other} is not configurable"
            )))
        }
    }
    Ok(())
}

impl CreateRequest {
    pub fn validate(&self) -> Result<(), EnvError> {
        self.validate_runtime()?;
        crate::layers::validate_layers(&self.layers)?;
        self.validate_grants()?;
        self.validate_network()?;
        self.validate_gpu()?;
        self.validate_env()
    }

    fn validate_runtime(&self) -> Result<(), EnvError> {
        match self.runtime.as_str() {
            "docker" | "podman" => Ok(()),
            other => Err(EnvError::Usage(format!(
                "runtime {other:?} must be docker or podman"
            ))),
        }
    }

    fn validate_grants(&self) -> Result<(), EnvError> {
        for grant in &self.grants {
            if !llxprt_tools::is_known_tool_name(grant) {
                return Err(EnvError::Usage(format!("unknown grant {grant:?}")));
            }
        }
        if self
            .grants
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            != self.grants.len()
        {
            return Err(EnvError::Usage("duplicate grant".into()));
        }
        Ok(())
    }

    fn validate_network(&self) -> Result<(), EnvError> {
        match self.network.as_str() {
            "off" | "on" => Ok(()),
            other => Err(EnvError::Usage(format!(
                "network {other:?} must be off or on"
            ))),
        }
    }

    fn validate_gpu(&self) -> Result<(), EnvError> {
        let Some(gpu) = &self.gpu else {
            return Ok(());
        };
        if gpu.is_empty()
            || gpu == "all"
            || gpu.contains(',')
            || gpu.contains('*')
            || gpu.contains('/')
            || gpu.chars().any(|c| c.is_whitespace())
        {
            return Err(EnvError::Usage(format!(
                "gpu {gpu:?} must be a single runtime identifier, no wildcards or paths"
            )));
        }
        validate_gpu_host(gpu)
    }

    fn validate_env(&self) -> Result<(), EnvError> {
        let has_rust = self.layers.iter().any(|layer| layer == "rust");
        for (name, value) in &self.env {
            validate_env_pair(name, value, has_rust)?;
        }
        Ok(())
    }

    pub fn parse_env_pair(raw: &str) -> Result<(String, String), EnvError> {
        let (k, v) = raw
            .split_once('=')
            .ok_or_else(|| EnvError::Usage(format!("--env {raw:?} must be VAR=VALUE")))?;
        if k.is_empty() || v.is_empty() {
            return Err(EnvError::Usage(format!("--env {raw:?} has an empty part")));
        }
        Ok((k.to_string(), v.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use tempfile::tempdir;

    use super::from_config_file;
    use crate::EnvError;

    #[test]
    fn rejects_config_reached_through_symlinked_workspace_ancestor() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let config = workspace.join("config.json");
        let contents = format!(
            r#"{{"version":1,"mounts":["{}:/workspace"]}}"#,
            workspace.display()
        );
        std::fs::write(&config, contents).unwrap();
        let alias = temp.path().join("workspace-alias");
        symlink(&workspace, &alias).unwrap();

        let result = from_config_file(&alias.join("config.json"));

        let is_expected = match result {
            Err(EnvError::UnsafePath(message)) => {
                message == "--config must be outside the workspace"
            }
            _ => false,
        };
        assert!(is_expected);
    }

    #[test]
    fn accepts_config_in_a_legitimate_sibling_path() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("project");
        let sibling = temp.path().join("project-config");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let config = sibling.join("config.json");
        let contents = format!(
            r#"{{"version":1,"mounts":["{}:/workspace"]}}"#,
            workspace.display()
        );
        std::fs::write(&config, contents).unwrap();

        assert!(from_config_file(&config).is_ok());
    }
}
