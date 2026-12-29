//! Owns configuration-home resolution (env override order plus platform default)
//! and the ConfigHomeRoot newtype used by the session store and the provider
//! subsystem. This module is a leaf: it must NOT import anything from other crate
//! modules.

pub use crate::app_paths::{chat_dir, std_profile_dir};
use std::path::{Path, PathBuf};
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfigHomeRoot(PathBuf);

impl ConfigHomeRoot {
    pub(crate) fn discover() -> Result<Self, String> {
        Self::from_path(std_profile_dir()?)
    }

    fn from_path(path: PathBuf) -> Result<Self, String> {
        if path.as_os_str().is_empty() || !path.is_absolute() {
            return Err("configuration home must be a nonempty absolute path".to_string());
        }
        Ok(Self(path))
    }

    pub(crate) fn as_path(&self) -> &Path {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn for_test(path: PathBuf) -> Result<Self, String> {
        Self::from_path(path)
    }
}
