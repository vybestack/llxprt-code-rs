//! Built-in workspace, Git and system sources and every built-in field.

use super::{
    Catalog, Context, ContextSource, Field, Key, Policy, Reading, Scope, Source, SourceId, CONTEXT,
};
use crate::chat::state::AppState;
use crate::probe::command::Cancel;
use crate::probe::git::{Git, GitError, Head};
use crate::probe::system::{self, Disk, Memory};
use std::path::PathBuf;
use std::time::Duration;

/// The verified workspace directory.
pub const DIRECTORY: SourceId<PathBuf> = SourceId::new("directory");
/// `None` outside a repository.
pub const HEAD: SourceId<Option<Head>> = SourceId::new("head");
pub const TREES: SourceId<usize> = SourceId::new("trees");
pub const DISK: SourceId<Disk> = SourceId::new("disk");
pub const MEMORY: SourceId<Memory> = SourceId::new("memory");

/// A source keyed by workspace and refreshed when a turn moves.
struct Probe<T> {
    every: Duration,
    /// Reads the workspace, so it must still be the verified directory.
    pinned: bool,
    read: fn(&Scope, &Cancel) -> Reading<T>,
}

impl<T> Source<T> for Probe<T> {
    fn key(&self, scope: &Scope) -> Key {
        Key {
            identity: format!("{:?}{:?}", scope.cwd, scope.identity),
            revision: scope.turn_mark.clone(),
        }
    }
    fn policy(&self) -> Policy {
        Policy {
            every: self.every,
            debounce: Duration::ZERO,
        }
    }
    fn read(&self, scope: &Scope, cancel: &Cancel) -> Reading<T> {
        if self.pinned {
            if let Err(error) = scope.verify_workspace() {
                return match error.kind() {
                    std::io::ErrorKind::PermissionDenied => Reading::Denied,
                    _ => Reading::Unknown(error.to_string()),
                };
            }
        }
        (self.read)(scope, cancel)
    }
}

fn io_reading<T>(error: std::io::Error) -> Reading<T> {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        Reading::Denied
    } else {
        Reading::Failed(error.to_string())
    }
}

fn directory(scope: &Scope, _: &Cancel) -> Reading<PathBuf> {
    Reading::Value(scope.cwd.clone())
}

fn head(scope: &Scope, cancel: &Cancel) -> Reading<Option<Head>> {
    match Git::open(&scope.cwd, cancel).and_then(|git| git.head()) {
        Ok(head) => Reading::Value(Some(head)),
        Err(GitError::NotRepository) => Reading::Value(None),
        Err(GitError::Denied) => Reading::Denied,
        Err(error) => Reading::Failed(error.to_string()),
    }
}

fn trees(scope: &Scope, cancel: &Cancel) -> Reading<usize> {
    match Git::open(&scope.cwd, cancel).and_then(|git| git.worktrees()) {
        Ok(records) => Reading::Value(records.len()),
        Err(error @ GitError::NotRepository) => Reading::Unknown(error.to_string()),
        Err(GitError::Denied) => Reading::Denied,
        Err(error) => Reading::Failed(error.to_string()),
    }
}

fn disk(scope: &Scope, _: &Cancel) -> Reading<Disk> {
    match system::disk(&scope.cwd) {
        Ok(disk) => Reading::Value(disk),
        Err(error) => io_reading(error),
    }
}

fn memory(_: &Scope, cancel: &Cancel) -> Reading<Memory> {
    match system::memory(cancel) {
        Ok(memory) => Reading::Value(memory),
        Err(why) => Reading::Failed(why),
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / f64::from(1u32 << 30))
}

fn head_text(head: &Option<Head>) -> String {
    match head {
        Some(Head::Branch(name)) => name.clone(),
        Some(Head::Unborn(name)) => format!("{name} (unborn)"),
        Some(Head::Detached(oid)) => format!("detached @{}", &oid[..oid.len().min(7)]),
        None => "not a repository".into(),
    }
}

fn add_sources(catalog: &mut Catalog, worker: PathBuf) {
    let probe = |seconds| (Duration::from_secs(seconds), true);
    let (every, pinned) = probe(5);
    catalog.add_source(
        DIRECTORY,
        Probe {
            every,
            pinned,
            read: directory,
        },
    );
    catalog.add_source(
        HEAD,
        Probe {
            every,
            pinned,
            read: head,
        },
    );
    let (every, pinned) = probe(30);
    catalog.add_source(
        TREES,
        Probe {
            every,
            pinned,
            read: trees,
        },
    );
    let (every, pinned) = probe(15);
    catalog.add_source(
        DISK,
        Probe {
            every,
            pinned,
            read: disk,
        },
    );
    catalog.add_source(
        MEMORY,
        Probe {
            every: Duration::from_secs(10),
            pinned: false,
            read: memory,
        },
    );
    catalog.add_source(CONTEXT, ContextSource::new(worker));
}

fn add_directory_and_git(catalog: &mut Catalog) {
    catalog.add_field(Field {
        id: "directory",
        label: "Directory",
        short: "dir",
        source: DIRECTORY,
        show: |path| {
            let name = path.file_name().unwrap_or(path.as_os_str());
            name.to_string_lossy().into_owned()
        },
        detail: |path| path.display().to_string(),
    });
    catalog.add_field(Field {
        id: "branch",
        label: "Git branch",
        short: "git",
        source: HEAD,
        show: head_text,
        detail: |head| format!("HEAD: {}", head_text(head)),
    });
}

fn add_system(catalog: &mut Catalog) {
    catalog.add_field(Field {
        id: "disk",
        label: "Disk free",
        short: "disk",
        source: DISK,
        show: |disk| format!("disk {} GiB free", gib(disk.free)),
        detail: |disk| {
            format!(
                "workspace volume, {} of {} GiB available",
                gib(disk.free),
                gib(disk.total)
            )
        },
    });
    catalog.add_field(Field {
        id: "memory",
        label: "Memory",
        short: "RAM",
        source: MEMORY,
        show: |m| format!("RAM {}/{} GiB", gib(m.used), gib(m.total)),
        detail: |m| m.accounting.into(),
    });
}

fn add_context_and_trees(catalog: &mut Catalog) {
    catalog.add_field(Field {
        id: "context",
        label: "Context",
        short: "ctx",
        source: CONTEXT,
        show: Context::summary,
        detail: Context::detail,
    });
    catalog.add_field(Field {
        id: "trees",
        label: "Worktrees",
        short: "trees",
        source: TREES,
        show: |n| format!("{n} {}", if *n == 1 { "tree" } else { "trees" }),
        detail: |n| format!("{n} records including main"),
    });
}

type StateText = fn(&AppState) -> Option<String>;

fn add_optional(catalog: &mut Catalog) {
    catalog.add_field(Field {
        id: "volume",
        label: "Volume size",
        short: "volume",
        source: DISK,
        show: |disk| format!("volume {} GiB", gib(disk.total)),
        detail: |disk| format!("workspace volume total {} GiB", gib(disk.total)),
    });
    catalog.add_field(Field {
        id: "model",
        label: "Next model",
        short: "model",
        source: CONTEXT,
        show: |c| format!("model {}", c.model.as_deref().unwrap_or("?")),
        detail: |_| "resolved by the worker for the next request".into(),
    });
    let chat: [(&str, &str, StateText); 6] = [
        ("session", "Session", |s| {
            let chat = &s.chat;
            chat.chat_label.clone().or_else(|| chat.session_id.clone())
        }),
        ("tools", "Tool policy", |s| {
            Some(s.chat.tools.status().into())
        }),
        ("turn", "Confirmed turn", |s| {
            let saved = s.chat.reader.doc.window.back()?;
            Some(format!("turn {}.{}", saved.turn?, saved.attempt?))
        }),
        ("following", "Following", |s| {
            let following = s.chat.reader.view.anchor.is_none();
            Some(if following { "following" } else { "detached" }.into())
        }),
        ("waiting", "Waiting prompts", |s| {
            Some(format!("{} waiting", s.chat.queue.len()))
        }),
        ("chord", "Palette key", |s| s.bindings.keys("palette")),
    ];
    for (id, label, show) in chat {
        catalog.add_state_field(id, label, show);
    }
}

/// Every built-in contribution. Replacements register the same way.
pub fn builtin(worker: PathBuf) -> Catalog {
    let mut catalog = Catalog::default();
    add_sources(&mut catalog, worker);
    add_directory_and_git(&mut catalog);
    add_system(&mut catalog);
    add_context_and_trees(&mut catalog);
    add_optional(&mut catalog);
    catalog
}
