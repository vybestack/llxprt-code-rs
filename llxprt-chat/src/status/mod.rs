//! Typed, pluggable status fields and the scoped sources they read.

mod context;
mod monitor;
mod sources;

pub use context::{Context, ContextSource, CONTEXT};
pub use monitor::{Catalog, CatalogError, Monitor};
pub use sources::{builtin, DIRECTORY, DISK, HEAD, MEMORY, TREES};

use crate::probe::command::Cancel;
use std::marker::PhantomData;
use std::path::PathBuf;
use std::time::Duration;

/// Fields shown before the user arranges the bar.
pub const DEFAULT_LAYOUT: [&str; 6] = ["directory", "branch", "disk", "memory", "context", "trees"];

pub fn default_layout() -> Vec<String> {
    DEFAULT_LAYOUT.map(String::from).to_vec()
}

/// What the readings are about. Captured by value for each read, so a
/// late result can never be attributed to a newer scope.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub cwd: PathBuf,
    /// Device and inode of the workspace verified at launch.
    pub identity: Option<(u64, u64)>,
    /// Changes when a turn starts or ends.
    pub context_route: String,
    pub turn_mark: String,
    pub running: bool,
    pub profile: String,
    pub profile_revision: Option<u64>,
    pub session: Option<String>,
    pub branch: Option<String>,
    /// The turn's `data` object: target and overrides.
    pub target: serde_json::Value,
    pub draft: String,
    pub localoauth: bool,
}

impl Scope {
    pub fn pin_identity(&mut self) {
        self.identity = identity(&self.cwd).ok();
    }

    /// The workspace is still the directory that was verified.
    pub fn verify_workspace(&self) -> Result<(), std::io::Error> {
        let now = identity(&self.cwd)?;
        match self.identity {
            Some(pinned) if pinned == now => Ok(()),
            _ => Err(std::io::Error::other("workspace identity changed")),
        }
    }
}

fn identity(path: &std::path::Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

/// The outcome of one read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading<T> {
    Value(T),
    Unknown(String),
    Denied,
    Failed(String),
}

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub every: Duration,
    /// Quiet time required after a revision change before reading.
    pub debounce: Duration,
}

/// A new `identity` discards the old value at once; a new `revision`
/// keeps it, marked stale, until the replacement arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub identity: String,
    pub revision: String,
}

pub trait Source<T>: Send + Sync {
    fn deferred(&self, _scope: &Scope) -> Option<&'static str> {
        None
    }
    fn key(&self, scope: &Scope) -> Key;
    fn policy(&self) -> Policy;
    fn read(&self, scope: &Scope, cancel: &Cancel) -> Reading<T>;
}

#[derive(Debug)]
pub struct SourceId<T> {
    pub name: &'static str,
    value: PhantomData<fn() -> T>,
}

impl<T> Clone for SourceId<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for SourceId<T> {}

impl<T> SourceId<T> {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            value: PhantomData,
        }
    }
}

/// One presentation of a source's value.
pub struct Field<T> {
    pub id: &'static str,
    pub label: &'static str,
    /// Stands in for the value while there is none.
    pub short: &'static str,
    pub source: SourceId<T>,
    pub show: fn(&T) -> String,
    pub detail: fn(&T) -> String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cell {
    pub text: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldInfo {
    pub id: String,
    pub label: String,
}
