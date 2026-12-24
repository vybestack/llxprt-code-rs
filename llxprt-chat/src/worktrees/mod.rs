//! Worktree facts, the reasons removal would be refused, and the dry
//! run. Nothing here removes, prunes, fetches or writes.

mod inspect;
mod sessions;

pub use inspect::Inspector;
pub use sessions::SessionUse;

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A preview older than this must be taken again.
const PREVIEW_LIFE: Duration = Duration::from_secs(60);

/// Chat-side work that will use a session's workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    /// Session of every waiting prompt, in any chat.
    pub queued: Vec<Option<String>>,
    pub running: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inventory {
    pub repository: PathBuf,
    pub trees: Vec<WorktreeFacts>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    pub tracked: usize,
    pub untracked: usize,
    pub ignored: usize,
    /// Index entries marked assume-unchanged or skip-worktree.
    pub hidden: usize,
    pub submodules: usize,
    pub operation: Option<&'static str>,
    /// Hash of the status listing, to notice a changed set of paths.
    pub digest: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Upstream {
    None,
    Tracking {
        name: String,
        ahead: u64,
        behind: u64,
    },
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub oid: String,
}

/// Device and inode of the repository, the tree and its admin directory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Identity {
    pub repository: (u64, u64),
    pub tree: (u64, u64),
    pub admin: (u64, u64),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Activity {
    /// Sessions recorded in this tree. Observed use, not ownership.
    pub sessions: Vec<SessionUse>,
    pub queued: usize,
    pub running: bool,
    /// Why session use cannot be fully known.
    pub unknown: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeFacts {
    pub identity: Option<Identity>,
    pub path: PathBuf,
    pub main: bool,
    pub current: bool,
    pub locked: Option<String>,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub upstream: Upstream,
    pub target: Option<Target>,
    /// Ancestry of the exact tip in the named target.
    pub merged: Result<bool, String>,
    pub files: Result<Files, String>,
    /// Filesystem reasons the tree may not be this user's to judge.
    pub ownership: Vec<String>,
    pub activity: Activity,
    /// Another listed worktree lives inside this one.
    pub nested: bool,
    /// Unix time HEAD last moved, from this tree's reflog.
    pub head_moved: Option<u64>,
    pub observed_at: Instant,
}

fn short(oid: &str) -> &str {
    &oid[..oid.len().min(10)]
}

fn ago(unix: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(unix, |d| d.as_secs());
    format!("{}s ago", now.saturating_sub(unix))
}

impl WorktreeFacts {
    fn file_blockers(&self, reasons: &mut Vec<String>) {
        let files = match &self.files {
            Ok(files) => files,
            Err(why) => return reasons.push(format!("incomplete: {why}")),
        };
        for (count, what) in [
            (files.tracked, "tracked change(s)"),
            (files.untracked, "untracked (at risk)"),
            (files.ignored, "ignored (at risk)"),
        ] {
            if count > 0 {
                reasons.push(format!("{count} {what}"));
            }
        }
        if files.hidden > 0 {
            reasons.push(format!("index hides changes to {} path(s)", files.hidden));
        }
        if files.submodules > 0 {
            reasons.push("submodule contents are not inspected".into());
        }
        if let Some(operation) = files.operation {
            reasons.push(format!("{operation} in progress"));
        }
    }

    fn activity_blockers(&self, reasons: &mut Vec<String>) {
        let activity = &self.activity;
        for session in activity.sessions.iter().filter(|s| s.active) {
            reasons.push(format!("active session {}", session.id));
        }
        if activity.running {
            reasons.push("a running turn uses it".into());
        }
        if activity.queued > 0 {
            reasons.push(format!("{} queued prompt(s) use it", activity.queued));
        }
        if let Some(why) = &activity.unknown {
            reasons.push(format!("ownership unknown: {why}"));
        }
    }

    /// Every reason this tree could not be removed. Unknown blocks.
    pub fn blockers(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.main {
            reasons.push("main worktree".into());
        }
        if self.current {
            reasons.push("current worktree".into());
        }
        if let Some(why) = &self.locked {
            reasons.push(format!("locked: {why}"));
        }
        if self.branch.is_none() {
            reasons.push("detached HEAD".into());
        }
        if self.identity.is_none() {
            reasons.push("identity unverified".into());
        }
        if self.nested {
            reasons.push("contains another worktree".into());
        }
        reasons.extend(self.ownership.iter().cloned());
        self.file_blockers(&mut reasons);
        match (&self.merged, &self.target) {
            (Ok(true), Some(_)) => {}
            (Ok(false), Some(target)) => reasons.push(format!("not merged into {}", target.name)),
            (Err(why), _) => reasons.push(format!("merge state unknown: {why}")),
            (_, None) => reasons.push("merge target unknown".into()),
        }
        self.activity_blockers(&mut reasons);
        reasons
    }

    pub fn label(&self) -> String {
        let branch = match &self.branch {
            Some(branch) => format!("branch {branch}"),
            None => "detached HEAD".into(),
        };
        let status = match self.blockers().len() {
            0 => "eligible".to_string(),
            n => format!("blocked {n}"),
        };
        let marks = [(self.main, " · main"), (self.current, " · current")];
        let marks: String = marks.iter().filter(|m| m.0).map(|m| m.1).collect();
        format!("{branch} · {status}{marks} · {}", self.path.display())
    }

    fn history_lines(&self) -> [String; 3] {
        let moved = match self.head_moved {
            Some(at) => format!("{} (this tree's reflog; entries expire)", ago(at)),
            None => "unknown (no reflog entry)".into(),
        };
        // The worker keeps lease times, not when a session last used a tree.
        let used = match self.activity.sessions.iter().find(|s| s.active) {
            Some(s) => format!("now, active session {}", s.id),
            None => "unknown (no use times are recorded)".into(),
        };
        [
            "created: unknown (no creation record)".into(),
            format!("last write: unknown (file writes are not recorded); HEAD moved: {moved}"),
            format!("last used: {used}"),
        ]
    }

    /// The facts behind the verdict, one topic per line.
    pub fn details(&self) -> Vec<String> {
        let upstream = match &self.upstream {
            Upstream::None => "upstream: none".into(),
            Upstream::Tracking {
                name,
                ahead,
                behind,
            } => format!(
                "upstream {name} (local, may be stale): {ahead} ahead, {behind} behind; \
                 pushed is not merged"
            ),
            Upstream::Unknown(why) => format!("upstream unknown: {why}"),
        };
        let merged = match (&self.merged, &self.target) {
            (Ok(true), Some(t)) => format!("merged into {} @{}", t.name, short(&t.oid)),
            (Ok(false), Some(t)) => format!("not merged into {} @{}", t.name, short(&t.oid)),
            _ => "merge state: unknown".into(),
        };
        let files = match &self.files {
            Ok(f) => format!(
                "files: {} tracked changes, {} untracked, {} ignored",
                f.tracked, f.untracked, f.ignored
            ),
            Err(why) => format!("files: unknown ({why})"),
        };
        let sessions: Vec<String> = self
            .activity
            .sessions
            .iter()
            .map(|s| format!("session {}{}", s.id, if s.active { " active" } else { "" }))
            .collect();
        let mut lines = vec![
            format!("path: {}", self.path.display()),
            format!("branch: {}", self.branch.as_deref().unwrap_or("detached")),
            format!(
                "HEAD: {}",
                self.head.as_deref().map(short).unwrap_or("unknown")
            ),
            merged,
            upstream,
            files,
            format!("lock: {}", self.locked.as_deref().unwrap_or("none")),
            format!(
                "use: {}; {} queued; exclusive ownership not established",
                if sessions.is_empty() {
                    "no recorded session".into()
                } else {
                    sessions.join(", ")
                },
                self.activity.queued
            ),
        ];
        lines.extend(self.history_lines());
        lines.push(format!(
            "observed {}s ago",
            self.observed_at.elapsed().as_secs()
        ));
        lines
    }

    /// What differs from an earlier observation of the same path.
    fn changes(&self, preview: &Self) -> Vec<&'static str> {
        [
            (self.identity != preview.identity, "path identity"),
            (
                (&self.branch, &self.head) != (&preview.branch, &preview.head),
                "branch tip",
            ),
            (self.target != preview.target, "target"),
            (self.files != preview.files, "files"),
            (self.locked != preview.locked, "lock"),
            (self.ownership != preview.ownership, "ownership"),
            (
                self.activity.sessions != preview.activity.sessions,
                "session use",
            ),
            (
                (self.activity.queued, self.activity.running)
                    != (preview.activity.queued, preview.activity.running),
                "queue",
            ),
        ]
        .into_iter()
        .filter_map(|(differs, what)| differs.then_some(what))
        .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Removal would have been allowed at this instant. Nothing ran.
    Passed,
    Refused(Vec<String>),
}

/// Compare the preview with a fresh inspection.
pub fn recheck(preview: &WorktreeFacts, now: &Result<Inventory, String>) -> Outcome {
    let mut reasons = Vec::new();
    let age = preview.observed_at.elapsed();
    if age > PREVIEW_LIFE {
        reasons.push(format!(
            "stale preview: observed {}s ago; reopen Worktrees",
            age.as_secs()
        ));
    }
    match now {
        Err(why) => reasons.push(format!("inspection unavailable: {why}")),
        Ok(inventory) => match inventory.trees.iter().find(|t| t.path == preview.path) {
            None => reasons.push("changed since preview: tree is no longer listed".into()),
            Some(tree) => {
                let changes = tree.changes(preview);
                if !changes.is_empty() {
                    reasons.push(format!("changed since preview: {}", changes.join(", ")));
                }
                reasons.extend(tree.blockers());
            }
        },
    }
    if reasons.is_empty() {
        Outcome::Passed
    } else {
        Outcome::Refused(reasons)
    }
}
