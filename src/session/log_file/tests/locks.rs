use crate::session::log_file::*;
use std::{
    env, fs,
    io::{self, BufRead, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Stdio},
    sync::Barrier,
    thread,
};
use tempfile::tempdir;

#[test]
fn busy_until_drop() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let owner = LogFile::create(root, "alpha", 1).unwrap();
    assert_eq!(
        fs::metadata(root.join("alpha.0001.log")).unwrap().mode() & 0o777,
        0o600
    );
    assert!(matches!(
        LogFile::open(root, "alpha", 1),
        Err(LogError::Busy)
    ));
    drop(owner);
    let owner = LogFile::open(root, "alpha", 1).unwrap();
    assert!(matches!(
        LogFile::open(root, "alpha", 1),
        Err(LogError::Busy)
    ));
    drop(owner);
    LogFile::open(root, "alpha", 1).unwrap();
}

#[test]
fn killed_owner_releases_lock() {
    const CHILD: &str = "LLXPRT_TEST_SESSION_LOG_OWNER";
    if let Some(root) = env::var_os(CHILD) {
        let _owner = LogFile::open(Path::new(&root), "alpha", 1).unwrap();
        writeln!(io::stdout(), "\nlocked").unwrap();
        io::stdout().flush().unwrap();
        // EOF also releases the lock if the parent fails before killing us.
        let _ = io::stdin().read_exact(&mut [0]);
        return;
    }
    let dir = tempdir().unwrap();
    LogFile::create(dir.path(), "alpha", 1).unwrap();
    let mut child = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "session::log_file::tests::locks::killed_owner_releases_lock",
            "--nocapture",
        ])
        .env(CHILD, dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = io::BufReader::new(child.stdout.take().unwrap());
    assert!(output
        .by_ref()
        .lines()
        .any(|line| line.unwrap() == "locked"));
    let second = LogFile::open(dir.path(), "alpha", 1);
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(matches!(second, Err(LogError::Busy)));
    LogFile::open(dir.path(), "alpha", 1).unwrap();
}

#[test]
fn simultaneous_sessions_share_a_complete_key() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let barrier = &Barrier::new(8);
    thread::scope(|scope| {
        for i in 0..8 {
            scope.spawn(move || {
                let name = format!("session{i}");
                barrier.wait();
                let mut log = LogFile::create(root, &name, 1).unwrap();
                log.append(None, RecordKind::Head, b"ok").unwrap();
            });
        }
    });
    for i in 0..8 {
        LogFile::open(root, &format!("session{i}"), 1).unwrap();
    }
}
