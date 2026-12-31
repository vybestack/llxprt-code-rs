//! Minimal host-side primitives shared by the agent and environment manager.

pub mod lease;

use std::path::PathBuf;

/// Resolve the registry root and reject relative overrides at the boundary.
pub fn registry_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("LLXPRT_ENV_DIR").filter(|dir| !dir.is_empty()) {
        let path = PathBuf::from(dir);
        if !path.is_absolute() {
            return Err(format!(
                "registry override {} is not absolute",
                path.display()
            ));
        }
        return Ok(path);
    }
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or_else(|| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home).join(".config").join("llxprt-env"))
}

pub mod capacity;
pub mod writer;

#[cfg(target_os = "macos")]
pub mod seatbelt;
