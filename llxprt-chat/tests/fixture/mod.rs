//! Disposable Git repositories and a scripted `sessions.list` worker.
#![allow(dead_code)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Repo {
    pub dir: tempfile::TempDir,
    pub main: PathBuf,
    /// Test tooling, outside the inventoried fixture.
    tools: tempfile::TempDir,
}

pub fn git(cwd: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "f")
        .env("GIT_AUTHOR_EMAIL", "f@example.test")
        .env("GIT_COMMITTER_NAME", "f")
        .env("GIT_COMMITTER_EMAIL", "f@example.test")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

pub fn write(path: &Path, text: &str) {
    std::fs::write(path, text).expect("fixture write");
}

impl Repo {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().canonicalize().expect("canonical").join("repo");
        std::fs::create_dir(&main).expect("repo dir");
        git(&main, &["init", "-q", "-b", "main"]);
        write(&main.join(".gitignore"), "*.log\n");
        write(&main.join("tracked.txt"), "one\n");
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "base"]);
        let tools = tempfile::tempdir().expect("tempdir");
        Self { dir, main, tools }
    }

    pub fn root(&self) -> &Path {
        self.main.parent().expect("parent")
    }

    pub fn add(&self, name: &str, args: &[&str]) -> PathBuf {
        let path = self.root().join(name);
        let mut all = vec!["worktree", "add", "-q"];
        all.extend_from_slice(args);
        all.push(path.to_str().expect("utf8 fixture path"));
        git(&self.main, &all);
        path
    }

    pub fn commit(&self, tree: &Path, file: &str, text: &str) {
        write(&tree.join(file), text);
        git(tree, &["add", file]);
        git(tree, &["commit", "-q", "-m", file]);
    }

    /// A worker that answers `sessions.list` with `data`.
    pub fn worker(&self, data: &serde_json::Value) -> PathBuf {
        let path = self.tools.path().join("sessions-worker");
        let reply = serde_json::json!({"v": 1, "id": "sessions", "ok": true, "data": data});
        write(
            &path,
            &format!("#!/bin/sh\ncat >/dev/null\ncat <<'REPLY'\n{reply}\nREPLY\n"),
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    /// Every file under the fixture plus refs and the worktree list.
    pub fn inventory(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut all = Vec::new();
        walk(self.root(), &mut all);
        all.sort();
        all.push(("refs".into(), git(&self.main, &["for-each-ref"])));
        all.push((
            "trees".into(),
            git(&self.main, &["worktree", "list", "--porcelain", "-z"]),
        ));
        all
    }
}

fn walk(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
    for entry in std::fs::read_dir(dir).expect("read fixture") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            let bytes = std::fs::read(&path).expect("fixture file");
            out.push((path, bytes));
        }
    }
}
