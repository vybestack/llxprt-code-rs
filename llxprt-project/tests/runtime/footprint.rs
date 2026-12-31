use super::*;

#[test]
#[ignore = "opt-in macOS process sampling"]
fn four_admitted() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    resources::inventory(root, false);
    let mut runs = vec![];
    for i in 0..4 {
        let name = format!("peer{i}");
        let p = call(
            root,
            json!({"op":"project.create","key":name,"name":name,"workspace":root.join("tree"),"profile":"trial"}),
        );
        runs.push(json!({"op":"session.submit","project":p["project"],"session":p["session"],"prompt":name,"key":format!("run{i}"),"tools":if i==0 {"writer:blue"} else {"none"},"wall_ms":20000}));
    }
    for i in 0..496 {
        let name = format!("saved-{i}");
        let q = json!({"v":1,"op":"session.register","key":name,"name":name,"session":name,"project":runs[0]["project"]});
        llxprt_project::Catalog::fixture(root.into())
            .execute(llxprt_project::Request::parse(q.to_string().as_bytes()).unwrap())
            .unwrap();
    }
    let inode = root.join("tree").metadata().unwrap().ino();
    inventory(root, inode, None);
    assert!(!root.join(".llxprt-project/owner").try_exists().unwrap());
    println!("before idle 0/0/0 (no owner)");
    let mut held = vec![];
    for r in &mut runs {
        let prompt = r["prompt"].clone();
        *r = call(root, r.take());
        let (s, b) = read_body(wait(|| l.accept().ok()).0);
        assert_eq!(
            b["messages"].as_array().unwrap().last().unwrap()["content"],
            prompt
        );
        held.push(s);
    }
    let writer = resources::live(root, &runs[0]);
    inventory(root, inode, Some(&runs[0]));
    activity(root, &runs, "running");
    let peak = sample(
        owner(root),
        writer["snapshot"]["sandbox"].as_i64().unwrap() as i32,
    );
    for s in held {
        answer(s);
    }
    for r in &runs {
        assert_eq!(end(root, r)["state"], "succeeded");
    }
    idle(root);
    resources::gone(&writer);
    inventory(root, inode, None);
    activity(root, &runs, "succeeded");
    assert_eq!(
        l.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    tmp.close().unwrap();
    println!(
        "peak bytes/fds/processes {peak:?}; after idle 0/0/0; four distinct POSTs; scratch removed"
    );
    assert!(
        peak.0 > 0 && peak.1 > 0 && peak.2 == 6,
        "missing runtime footprint: {peak:?}"
    );
}

use rusqlite::{Connection, OpenFlags};
use std::os::unix::fs::MetadataExt;
fn db(root: &Path) -> Connection {
    Connection::open_with_flags(
        root.join(".llxprt-project/catalog.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
}
fn no_git_trees(dir: &Path) {
    for entry in dir.read_dir().unwrap() {
        let entry = entry.unwrap();
        assert_ne!(entry.file_name(), ".git");
        if entry.file_type().unwrap().is_dir() {
            no_git_trees(&entry.path());
        }
    }
}
fn inventory(root: &Path, inode: u64, writer: Option<&Value>) {
    let sessions: i64 = db(root)
        .query_one("SELECT count(*) FROM member", [], |row| row.get(0))
        .unwrap();
    assert_eq!(sessions, 500);
    let resources = call(root, json!({"op":"resources.list"}));
    let reserved = writer.is_some();
    assert_eq!(resources["gpu"], json!([]));
    assert_eq!(resources["writer"]["reserved"], reserved);
    assert_eq!(
        root.join(".config/llxprt-env/writer.claim")
            .try_exists()
            .unwrap(),
        reserved
    );
    if let Some(run) = writer {
        assert_eq!(resources["writer"]["allocation"]["run"], run["run"]);
    }
    let tree = root.join("tree");
    assert_eq!(tree.metadata().unwrap().ino(), inode);
    assert_eq!(tree.read_dir().unwrap().count(), 1);
    no_git_trees(root);
    println!(
        "sessions={sessions} writer leases={} attached trees=1 Git worktrees=0",
        u8::from(reserved)
    );
}
fn activity(root: &Path, runs: &[Value], state: &str) {
    let count: i64 = db(root)
        .query_one("SELECT count(*) FROM run", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 4);
    for run in runs {
        let id = run["run"].as_str().unwrap();
        let v = call(root, json!({"op":"run.events","run":id,"after_seq":0}));
        assert_eq!(v["state"], state);
        let bytes = v.to_string().len();
        let (rows, sealed): (usize, usize) = db(root)
            .query_one(
                "SELECT count(*),sum(length(body)) FROM event WHERE run=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!((1..=32).contains(&rows) && sealed <= 1024 * 1024 && bytes <= 65536);
        println!("{state}: {rows} events {sealed} sealed bytes {bytes} response bytes");
    }
}

fn sample(owner: i32, sandbox: i32) -> (u64, usize, usize) {
    assert!(owner > 1 && sandbox > 1);
    let mut pids = vec![owner];
    let mut i = 0;
    while i < pids.len() {
        let mut children = [0i32; 16];
        // SAFETY: fixed writable PID buffer, scoped to the held owner's descendants.
        let n = unsafe {
            libc::proc_listchildpids(
                pids[i],
                children.as_mut_ptr().cast(),
                size_of_val(&children) as i32,
            )
        };
        assert!(n >= 0 && children.last() == Some(&0));
        pids.extend(children.into_iter().filter(|&p| p > 1));
        i += 1;
    }
    assert_eq!(pids.len(), 6, "owner, four workers and sandbox: {pids:?}");
    assert!(pids.contains(&sandbox));
    let mut peak = (0, 0, pids.len());
    for _ in 0..20 {
        let mut rss = 0;
        let mut fds = 0;
        for &pid in &pids {
            let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
            let mut files = [std::mem::MaybeUninit::<libc::proc_fdinfo>::uninit(); 1024];
            let size = size_of_val(&info) as i32;
            let capacity = size_of_val(&files) as i32;
            // SAFETY: matching libproc layouts and byte capacities. Read task info
            // only after a complete result; count FD records without reading them.
            unsafe {
                assert_eq!(
                    libc::proc_pidinfo(
                        pid,
                        libc::PROC_PIDTASKINFO,
                        0,
                        info.as_mut_ptr().cast(),
                        size
                    ),
                    size
                );
                rss += info.assume_init().pti_resident_size;
                let n = libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDLISTFDS,
                    0,
                    files.as_mut_ptr().cast(),
                    capacity,
                );
                assert!(n > 0 && n < capacity && n % libc::PROC_PIDLISTFD_SIZE == 0);
                fds += (n / libc::PROC_PIDLISTFD_SIZE) as usize;
            }
        }
        peak.0 = peak.0.max(rss);
        peak.1 = peak.1.max(fds);
        thread::sleep(Duration::from_millis(25));
    }
    peak
}
