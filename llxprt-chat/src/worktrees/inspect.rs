//! Observes the repository of one authorized workspace.

use super::sessions::{self, Records};
use super::{Activity, Files, Identity, Inventory, Target, Upstream, Usage, WorktreeFacts};
use crate::probe::command::Cancel;
use crate::probe::git::{Git, TreeRecord};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// More trees than this make the listing unavailable, not partial.
const MAX_TREES: usize = 64;

const OPERATIONS: [(&str, &str); 6] = [
    ("MERGE_HEAD", "merge"),
    ("rebase-merge", "rebase"),
    ("rebase-apply", "rebase or apply"),
    ("CHERRY_PICK_HEAD", "cherry-pick"),
    ("REVERT_HEAD", "revert"),
    ("BISECT_LOG", "bisect"),
];

pub struct Inspector {
    worker: PathBuf,
}

/// What every tree of one inspection is judged against.
struct Shared<'a> {
    main: Git<'a>,
    repository: (u64, u64),
    target: Option<Target>,
    records: Records,
    usage: &'a Usage,
    /// Canonical path of every listed tree, in listing order.
    paths: Vec<PathBuf>,
    current: Option<usize>,
    cancel: &'a Cancel,
}

fn file_id(path: &Path) -> std::io::Result<(u64, u64)> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

fn real(path: &Path) -> PathBuf {
    // A missing directory keeps its listed spelling and is reported as such.
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The innermost listed tree holding `path`.
fn holder(paths: &[PathBuf], path: &Path) -> Option<usize> {
    (0..paths.len())
        .filter(|i| path.starts_with(&paths[*i]))
        .max_by_key(|i| paths[*i].as_os_str().len())
}

fn common_dir(git: &Git<'_>) -> Result<PathBuf, String> {
    git.line(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .map(PathBuf::from)
        .map_err(|e| e.to_string())
}

impl Inspector {
    pub fn new(worker: PathBuf) -> Self {
        Self { worker }
    }

    /// List and inspect the trees of the repository holding `cwd`.
    pub fn inspect(&self, cwd: &Path, usage: &Usage, cancel: &Cancel) -> Result<Inventory, String> {
        let main = Git::open(cwd, cancel).map_err(|e| e.to_string())?;
        let listed = main.worktrees().map_err(|e| e.to_string())?;
        if listed.len() > MAX_TREES {
            return Err(format!("more than {MAX_TREES} worktrees"));
        }
        let repository = common_dir(&main)?;
        let target = match listed.first() {
            Some(TreeRecord {
                branch: Some(name),
                head: Some(oid),
                ..
            }) => Some(Target {
                name: name.clone(),
                oid: oid.clone(),
            }),
            _ => None,
        };
        let paths: Vec<PathBuf> = listed.iter().map(|r| real(&r.path)).collect();
        let shared = Shared {
            repository: file_id(&repository).map_err(|e| e.to_string())?,
            current: holder(&paths, &real(cwd)),
            records: sessions::read(&self.worker, cancel),
            main,
            target,
            usage,
            paths,
            cancel,
        };
        let trees = listed
            .into_iter()
            .enumerate()
            .map(|(index, record)| shared.facts(index, record))
            .collect();
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        Ok(Inventory { repository, trees })
    }
}

impl Shared<'_> {
    fn facts(&self, index: usize, record: TreeRecord) -> WorktreeFacts {
        let inside = |other: &PathBuf| other != &self.paths[index];
        let nested = self
            .paths
            .iter()
            .any(|p| inside(p) && p.starts_with(&self.paths[index]));
        let mut facts = WorktreeFacts {
            identity: None,
            main: index == 0,
            current: self.current == Some(index),
            locked: record.locked.map(|why| {
                if why.is_empty() {
                    "no reason recorded".into()
                } else {
                    why
                }
            }),
            upstream: self.upstream(record.branch.as_deref()),
            merged: self.merged(record.head.as_deref()),
            target: self.target.clone(),
            files: Err("not inspected".into()),
            ownership: ownership(&record.path),
            activity: self.activity(index),
            nested,
            head_moved: None,
            observed_at: Instant::now(),
            branch: record.branch,
            head: record.head,
            path: record.path,
        };
        if record.bare {
            facts.files = Err("bare repository".into());
        } else if let Some(why) = record.prunable {
            facts.files = Err(format!("prunable: {why}"));
        } else if let Err(why) = self.inside(&mut facts) {
            facts.files = Err(why);
        }
        facts
    }

    /// Facts that can only be read from within the tree.
    fn inside(&self, facts: &mut WorktreeFacts) -> Result<(), String> {
        let git = Git::open(&facts.path, self.cancel).map_err(|e| e.to_string())?;
        let text = |e: std::io::Error| e.to_string();
        let top = git
            .line(&["rev-parse", "--show-toplevel"])
            .map_err(|e| e.to_string())?;
        let admin = git
            .line(&["rev-parse", "--absolute-git-dir"])
            .map_err(|e| e.to_string())?;
        let identity = Identity {
            repository: file_id(&common_dir(&git)?).map_err(text)?,
            tree: file_id(&facts.path).map_err(text)?,
            admin: file_id(Path::new(&admin)).map_err(text)?,
        };
        if identity.repository != self.repository
            || file_id(Path::new(&top)).map_err(text)? != identity.tree
        {
            return Err("path belongs to another repository or tree".into());
        }
        facts.identity = Some(identity);
        facts.files = Ok(files(&git, Path::new(&admin))?);
        let moved = git
            .line(&["log", "-g", "-n1", "--date=unix", "--format=%gd", "HEAD"])
            .ok();
        facts.head_moved = moved.and_then(|entry| {
            let stamp = entry.split("@{").nth(1)?.trim_end_matches('}');
            stamp.parse().ok()
        });
        Ok(())
    }

    fn merged(&self, head: Option<&str>) -> Result<bool, String> {
        let (Some(head), Some(target)) = (head, &self.target) else {
            return Err("no tip or no named target".into());
        };
        let output = self
            .main
            .run(&["merge-base", "--is-ancestor", head, &target.oid])
            .map_err(|e| e.to_string())?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(output.stderr),
        }
    }

    fn upstream(&self, branch: Option<&str>) -> Upstream {
        let Some(branch) = branch else {
            return Upstream::None;
        };
        let read = || -> Result<Upstream, String> {
            let error = |e: crate::probe::git::GitError| e.to_string();
            let reference = format!("refs/heads/{branch}");
            let name = self
                .main
                .line(&["for-each-ref", "--format=%(upstream)", &reference])
                .map_err(error)?;
            if name.is_empty() {
                return Ok(Upstream::None);
            }
            let range = format!("{name}...{reference}");
            let counts = self
                .main
                .line(&["rev-list", "--left-right", "--count", &range])
                .map_err(error)?;
            let mut counts = counts.split_whitespace().map(str::parse::<u64>);
            let (Some(Ok(behind)), Some(Ok(ahead))) = (counts.next(), counts.next()) else {
                return Err("unreadable ahead count".into());
            };
            let name = name.trim_start_matches("refs/remotes/");
            Ok(Upstream::Tracking {
                name: crate::probe::git::short_ref(name),
                ahead,
                behind,
            })
        };
        read().unwrap_or_else(Upstream::Unknown)
    }

    fn activity(&self, index: usize) -> Activity {
        let sessions: Vec<_> = self
            .records
            .uses
            .iter()
            .filter(|(cwd, _)| holder(&self.paths, &real(cwd)) == Some(index))
            .map(|(_, used)| used.clone())
            .collect();
        let uses = |id: &Option<String>| {
            // A prompt without a session runs in the worker's default one.
            let id = id.as_deref().unwrap_or("default");
            sessions.iter().any(|s| s.id == id)
        };
        Activity {
            queued: self.usage.queued.iter().filter(|q| uses(q)).count(),
            running: self.usage.running.as_ref().is_some_and(uses),
            unknown: self.records.unknown.clone(),
            sessions,
        }
    }
}

fn ownership(path: &Path) -> Vec<String> {
    let mut reasons = Vec::new();
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                reasons.push("path is a symlink".into());
            }
            // SAFETY: geteuid has no preconditions and cannot fail.
            if meta.uid() != unsafe { libc::geteuid() } {
                reasons.push("owned by another user".into());
            }
        }
        Err(error) => reasons.push(format!("path unreadable: {error}")),
    }
    reasons
}

fn files(git: &Git<'_>, admin: &Path) -> Result<Files, String> {
    let status = git
        .stdout(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignored=matching",
            "--ignore-submodules=all",
        ])
        .map_err(|e| e.to_string())?;
    let index = git
        .stdout(&["ls-files", "-v", "--stage", "-z"])
        .map_err(|e| e.to_string())?;
    let mut digest = DefaultHasher::new();
    status.hash(&mut digest);
    let mut files = Files {
        tracked: 0,
        untracked: 0,
        ignored: 0,
        hidden: 0,
        submodules: 0,
        operation: OPERATIONS
            .iter()
            .find(|(file, _)| admin.join(file).exists())
            .map(|(_, name)| *name),
        digest: digest.finish(),
    };
    for entry in status.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        match entry.get(..2) {
            Some(b"??") => files.untracked += 1,
            Some(b"!!") => files.ignored += 1,
            _ => files.tracked += 1,
        }
    }
    // `tag mode object stage\tpath`: a lower-case or `S` tag is hidden.
    for entry in index.split(|b| *b == 0).filter(|e| e.len() > 8) {
        if entry[0].is_ascii_lowercase() || entry[0] == b'S' {
            files.hidden += 1;
        }
        if &entry[2..8] == b"160000" {
            files.submodules += 1;
        }
    }
    Ok(files)
}
