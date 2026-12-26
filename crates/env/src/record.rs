use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::EnvError;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub cpus: f64,
    pub memory_bytes: u64,
    pub pids: u64,
    pub tmp_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            cpus: 2.0,
            memory_bytes: 4 * 1024 * 1024 * 1024,
            pids: 256,
            tmp_bytes: 256 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountRecord {
    pub source: String,
    pub dest: String,
    pub mode: String, // "ro" | "rw"
    pub kind: String, // "bind" | "volume"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_dev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ino: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub version: u32,
    pub name: String,
    pub generation: String,
    pub runtime: String,
    pub endpoint: String,
    pub container_id: String,
    pub container_name: String,
    pub image_ref: String,
    pub image_digest: String,
    pub worker_build: String,
    pub protocol: u64,
    pub layers: Vec<String>,
    pub mounts: Vec<MountRecord>,
    pub grants: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub network: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
    pub limits: Limits,
    pub created_at: String,
    #[serde(default)]
    pub volume_stamps: BTreeMap<String, String>,
    #[serde(default)]
    pub partial: Vec<String>,
}

impl Record {
    pub fn volume_stamp(&self, name: &str) -> Result<&str, EnvError> {
        self.volume_stamps
            .get(name)
            .map(String::as_str)
            .filter(|stamp| !stamp.is_empty())
            .ok_or_else(|| {
                EnvError::Isolation(format!("missing ownership evidence for volume {name}"))
            })
    }

    fn validate_volumes(&self) -> Result<(), EnvError> {
        let mut owned = std::collections::BTreeSet::new();
        for mount in &self.mounts {
            let valid = match (mount.kind.as_str(), mount.volume_id.as_deref()) {
                ("bind", None) => true,
                ("volume", Some(id)) => {
                    id == mount.source && !id.is_empty() && !id.starts_with('-') && owned.insert(id)
                }
                _ => false,
            };
            if !valid {
                return Err(EnvError::Isolation(
                    "invalid volume ownership record".into(),
                ));
            }
        }
        let mut pending = std::collections::BTreeSet::new();
        for id in &self.partial {
            if !owned.contains(id.as_str()) || !pending.insert(id) {
                return Err(EnvError::Isolation(
                    "invalid partial volume inventory".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), EnvError> {
        if self.version != 1 {
            return Err(EnvError::Usage(format!(
                "unsupported record version {}",
                self.version
            )));
        }
        crate::registry::validate_name(&self.name)?;
        self.validate_volumes()?;
        if self.protocol != crate::PROTOCOL_VERSION {
            return Err(EnvError::Isolation(format!(
                "protocol {} != expected {}",
                self.protocol,
                crate::PROTOCOL_VERSION
            )));
        }
        if self.generation.is_empty()
            || self.container_id.is_empty()
            || self.image_digest.is_empty()
        {
            return Err(EnvError::Isolation(
                "record missing container or image identity".into(),
            ));
        }
        if self.limits != Limits::default() {
            return Err(EnvError::Isolation(
                "record limits are not the v1 limits".into(),
            ));
        }
        for g in &self.grants {
            if !crate::is_known_tool(g) {
                return Err(EnvError::Usage(format!("unknown grant {g}")));
            }
        }
        Ok(())
    }

    /// Guest environment for the worker shell: fixed values plus the
    /// recorded toolchain variables. Never host-inherited.
    pub fn guest_env(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = vec![
            (
                "PATH".into(),
                "/usr/local/cargo/bin:/usr/local/bin:/usr/bin:/bin".into(),
            ),
            ("HOME".into(), "/home/agent".into()),
            ("USER".into(), "agent".into()),
            ("LANG".into(), "C.UTF-8".into()),
        ];
        if self.layers.iter().any(|l| l == "rust") {
            out.push(("CARGO_HOME".into(), "/deps/cargo".into()));
            out.push(("CARGO_TARGET_DIR".into(), "/build/target".into()));
            // Toolchain stays in the read-only image; only the
            // registry/caches live under /deps.
            out.push(("RUSTUP_HOME".into(), "/usr/local/rustup".into()));
        }
        if self.layers.iter().any(|l| l == "python") {
            out.push(("PIP_CACHE_DIR".into(), "/deps/pip".into()));
            out.push(("PYTHONPYCACHEPREFIX".into(), "/build/pycache".into()));
        }
        if self.layers.iter().any(|l| l == "node") {
            out.push(("npm_config_cache".into(), "/deps/npm".into()));
            out.push(("NODE_PATH".into(), "/deps/node_modules".into()));
        }
        for (k, v) in &self.env {
            out.push((k.clone(), v.clone()));
        }
        out
    }
}
