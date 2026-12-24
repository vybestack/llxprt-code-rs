//! The one read-only Git source. Fixed arguments, no shell, no
//! prompts, no optional writes, no configured helpers and no network.

use super::command::{self, Cancel, Limits, Output, ProbeError};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Index listings of large repositories exceed the ordinary cap.
const INDEX_BYTES: usize = 32 * 1024 * 1024;

const SETTINGS: [&str; 9] = [
    "core.fsmonitor=false",
    "core.hooksPath=/dev/null",
    "core.untrackedCache=false",
    "core.checkStat=default",
    "core.trustctime=true",
    "core.fileMode=true",
    "log.showSignature=false",
    "protocol.allow=never",
    "submodule.recurse=false",
];

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("not a git repository")]
    NotRepository,
    #[error("permission denied")]
    Denied,
    #[error(transparent)]
    Probe(#[from] ProbeError),
    #[error("git {args}: {message}")]
    Failed { args: String, message: String },
}

pub struct Git<'a> {
    dir: PathBuf,
    /// `-c` values that switch off every configured content filter.
    filters: Vec<String>,
    cancel: &'a Cancel,
}

impl<'a> Git<'a> {
    pub fn open(dir: &Path, cancel: &'a Cancel) -> Result<Self, GitError> {
        if let Err(error) = std::fs::read_dir(dir) {
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                return Err(GitError::Denied);
            }
        }
        let mut git = Self {
            dir: dir.to_path_buf(),
            filters: Vec::new(),
            cancel,
        };
        let probe = git.run(&["rev-parse", "--git-dir"])?;
        if !probe.status.success() {
            return Err(if probe.stderr.contains("not a git repository") {
                GitError::NotRepository
            } else {
                failed(&["rev-parse"], &probe)
            });
        }
        git.filters = filter_overrides(&git.stdout(&["config", "--list", "--name-only", "-z"])?)?;
        Ok(git)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.as_bytes().starts_with(b"GIT_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(&self.dir)
            .env("LC_ALL", "C")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["--no-pager", "--no-optional-locks"]);
        for setting in SETTINGS
            .iter()
            .copied()
            .chain(self.filters.iter().map(String::as_str))
        {
            command.args(["-c", setting]);
        }
        command.args(args);
        command
    }

    /// Run and hand back the exit status for the caller to interpret.
    pub fn run(&self, args: &[&str]) -> Result<Output, GitError> {
        let limits = Limits {
            bytes: INDEX_BYTES,
            ..Limits::default()
        };
        Ok(command::run(self.command(args), None, limits, self.cancel)?)
    }

    /// Output of a command that must succeed.
    pub fn stdout(&self, args: &[&str]) -> Result<Vec<u8>, GitError> {
        let output = self.run(args)?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(failed(args, &output))
        }
    }

    /// One line of a command that must succeed.
    pub fn line(&self, args: &[&str]) -> Result<String, GitError> {
        Ok(String::from_utf8_lossy(&self.stdout(args)?)
            .trim_end_matches('\n')
            .to_string())
    }

    pub fn head(&self) -> Result<Head, GitError> {
        let symbolic = self.run(&["symbolic-ref", "-q", "HEAD"])?;
        let born = self.run(&["rev-parse", "--verify", "-q", "HEAD"])?;
        let oid = String::from_utf8_lossy(&born.stdout).trim().to_string();
        match symbolic.status.code() {
            Some(0) => {
                let name = short_ref(String::from_utf8_lossy(&symbolic.stdout).trim());
                Ok(if born.status.success() {
                    Head::Branch(name)
                } else {
                    Head::Unborn(name)
                })
            }
            Some(1) if born.status.success() => Ok(Head::Detached(oid)),
            _ => Err(failed(&["symbolic-ref"], &symbolic)),
        }
    }

    pub fn worktrees(&self) -> Result<Vec<TreeRecord>, GitError> {
        parse_worktrees(&self.stdout(&["worktree", "list", "--porcelain", "-z"])?)
    }
}

fn failed(args: &[&str], output: &Output) -> GitError {
    GitError::Failed {
        args: args.join(" "),
        message: if output.stderr.is_empty() {
            output.status.to_string()
        } else {
            output.stderr.clone()
        },
    }
}

fn filter_overrides(names: &[u8]) -> Result<Vec<String>, GitError> {
    let drivers: BTreeSet<String> = names
        .split(|b| *b == 0)
        .filter_map(|name| {
            let name = String::from_utf8_lossy(name);
            let rest = name.strip_prefix("filter.")?;
            Some(rest.rsplit_once('.')?.0.to_string())
        })
        .collect();
    let mut overrides = Vec::new();
    for driver in drivers {
        // `-c` splits at the first `=`, so such a name cannot be disabled.
        if driver.contains('=') {
            return Err(GitError::Failed {
                args: "config".into(),
                message: format!("content filter {driver} cannot be disabled"),
            });
        }
        for setting in ["clean=", "smudge=", "process=", "required=false"] {
            overrides.push(format!("filter.{driver}.{setting}"));
        }
    }
    Ok(overrides)
}

pub fn short_ref(name: &str) -> String {
    name.strip_prefix("refs/heads/").unwrap_or(name).to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Head {
    Branch(String),
    Unborn(String),
    Detached(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeRecord {
    pub path: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub bare: bool,
    pub locked: Option<String>,
    pub prunable: Option<String>,
}

/// Parse `worktree list --porcelain -z`. A listing that does not end
/// with its record terminator is partial and rejected whole.
pub fn parse_worktrees(bytes: &[u8]) -> Result<Vec<TreeRecord>, GitError> {
    let partial = || GitError::Failed {
        args: "worktree list".into(),
        message: "partial listing".into(),
    };
    let mut records = Vec::new();
    let mut current: Option<TreeRecord> = None;
    let body = bytes.strip_suffix(b"\0").ok_or_else(partial)?;
    for field in body.split(|b| *b == 0) {
        if field.is_empty() {
            records.push(current.take().ok_or_else(partial)?);
            continue;
        }
        let split = field.iter().position(|b| *b == b' ');
        let (key, value) = match split {
            Some(at) => (&field[..at], &field[at + 1..]),
            None => (field, &field[field.len()..]),
        };
        let text = || String::from_utf8_lossy(value).into_owned();
        if key == b"worktree" {
            if current.is_some() {
                return Err(partial());
            }
            current = Some(TreeRecord {
                path: PathBuf::from(OsStr::from_bytes(value)),
                ..TreeRecord::default()
            });
            continue;
        }
        let record = current.as_mut().ok_or_else(partial)?;
        match key {
            b"HEAD" => record.head = Some(text()),
            b"branch" => record.branch = Some(short_ref(&text())),
            b"bare" => record.bare = true,
            b"locked" => record.locked = Some(text()),
            b"prunable" => record.prunable = Some(text()),
            _ => {}
        }
    }
    if current.is_some() || records.is_empty() {
        return Err(partial());
    }
    Ok(records)
}
