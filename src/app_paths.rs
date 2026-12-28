use std::path::PathBuf;

/// The platform config directory used by llxprt-code-rs for profiles.
///
/// `LLXPRT_CONFIG_HOME` wins, then the legacy `LLXPRT_CONFIG_DIR` alias, then the
/// platform default: Windows `%AppData%\llxprt-code-rs`, macOS
/// `~/Library/Application Support/llxprt-code-rs`, otherwise `$XDG_CONFIG_HOME/llxprt-code-rs`
/// falling back to `~/.config/llxprt-code-rs`.
pub fn std_profile_dir() -> Result<PathBuf, String> {
    for name in ["LLXPRT_CONFIG_HOME", "LLXPRT_CONFIG_DIR"] {
        if let Some(path) = absolute_env_path(name)? {
            return Ok(path);
        }
    }
    let designed_dir = if cfg!(target_os = "windows") {
        absolute_env_path("AppData")?.map(|path| path.join("llxprt-code-rs"))
    } else if cfg!(target_os = "macos") {
        home_dir()?.map(|path| path.join("Library/Application Support/llxprt-code-rs"))
    } else if let Some(path) = absolute_env_path("XDG_CONFIG_HOME")? {
        Some(path.join("llxprt-code-rs"))
    } else {
        home_dir()?.map(|path| path.join(".config/llxprt-code-rs"))
    };
    designed_dir.ok_or_else(|| "absolute configuration directory is unavailable".to_string())
}

fn absolute_env_path(name: &str) -> Result<Option<PathBuf>, String> {
    std::env::var_os(name)
        .map(|value| require_absolute_path(name, PathBuf::from(value)))
        .transpose()
}

fn require_absolute_path(name: &str, path: PathBuf) -> Result<PathBuf, String> {
    (!path.as_os_str().is_empty() && path.is_absolute())
        .then_some(path)
        .ok_or_else(|| format!("{name} must name a nonempty absolute directory"))
}

fn home_dir() -> Result<Option<PathBuf>, String> {
    absolute_env_path("HOME")?
        .map_or_else(|| absolute_env_path("USERPROFILE"), |path| Ok(Some(path)))
}
pub fn chat_dir() -> Result<PathBuf, String> {
    std_profile_dir().map(|home| home.join("chat"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_selectors_require_nonempty_absolute_paths() {
        assert!(require_absolute_path("TEST_CONFIG", PathBuf::new()).is_err());
        assert!(require_absolute_path("TEST_CONFIG", PathBuf::from("relative")).is_err());
        assert_eq!(
            require_absolute_path("TEST_CONFIG", PathBuf::from("/absolute/config")).unwrap(),
            PathBuf::from("/absolute/config")
        );
    }
}
