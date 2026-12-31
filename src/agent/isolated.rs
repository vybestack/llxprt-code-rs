//! One managed turn owns the process. A selected writer never reaches the
//! direct executor, even after cancellation or loss of the sandbox child.
use llxprt_env_primitives::writer::{Attachment, Reservation};
use serde_json::Value;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Mutex, OnceLock},
};

struct Writer {
    attachment: Attachment,
    written: u64,
    reservation: Reservation,
    root: PathBuf,
    child: Option<Child>,
    lost: bool,
}
static WRITER: OnceLock<Mutex<Writer>> = OnceLock::new();
const LOST: &str = "isolated writer lost";

pub(crate) fn selected() -> bool {
    WRITER.get().is_some()
}
pub(crate) fn start(token: &Reservation, tree: &Path) -> Result<u32, &'static str> {
    let root = llxprt_env_primitives::registry_dir().map_err(|_| LOST)?;
    let (lock, output) = token.attach(&root, tree)?;
    let mut child = Command::new(std::env::current_exe().map_err(|_| LOST)?)
        .env_clear()
        .arg("--isolated-writer-v1")
        .current_dir(tree)
        .stdin(Stdio::piped())
        .stdout(output)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| LOST)?;
    let mut ready = [0; 4];
    if child
        .stderr
        .as_mut()
        .is_none_or(|s| s.read_exact(&mut ready).is_err())
        || ready != *b"FIX2"
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(LOST);
    }
    let id = child.id();
    WRITER
        .set(Mutex::new(Writer {
            attachment: lock,
            written: 0,
            reservation: token.clone(),
            root,
            child: Some(child),
            lost: false,
        }))
        .map_err(|_| LOST)?;
    Ok(id)
}
impl Writer {
    fn verify(&mut self) -> Result<(), &'static str> {
        if self.lost
            || self.attachment.check_size(self.written).is_err()
            || self.reservation.verify(&self.root).is_err()
            || self
                .child
                .as_mut()
                .is_some_and(|c| !matches!(c.try_wait(), Ok(None)))
        {
            self.lost = true;
            return Err(LOST);
        }
        Ok(())
    }
    fn finish(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        self.verify()?;
        let mut child = self.child.take().ok_or(LOST)?;
        self.lost = true;
        let sent = child
            .stdin
            .take()
            .is_some_and(|mut input| input.write_all(bytes).is_ok());
        if !child.wait().is_ok_and(|s| s.success()) || !sent {
            return Err(LOST);
        }
        self.written = bytes.len() as u64;
        self.lost = false;
        self.verify()
    }
}
pub(crate) fn verify() -> Result<(), &'static str> {
    if let Some(w) = WRITER.get() {
        w.lock().map_err(|_| LOST)?.verify()?;
    }
    Ok(())
}
pub(crate) fn dispatch(name: &str, args: &Value) -> Result<(bool, String), &'static str> {
    let mut w = WRITER.get().ok_or(LOST)?.lock().map_err(|_| LOST)?;
    w.verify()?;
    let content = args["content"].as_str().filter(|s| s.len() <= 4096);
    if name != "write_file"
        || args["path"] != "result.txt"
        || args.as_object().is_none_or(|m| m.len() != 2)
        || content.is_none()
    {
        return Ok((false, "Only result.txt, maximum 4096 bytes".into()));
    }
    w.finish(content.ok_or(LOST)?.as_bytes())?;
    Ok((true, "Wrote result.txt".into()))
}
pub(crate) fn cleanup() -> bool {
    let Some(w) = WRITER.get() else { return true };
    let Ok(mut w) = w.lock() else { return false };
    if w.child.is_some() && w.finish(&[]).is_err() {
        if let Some(mut c) = w.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        return false;
    }
    w.verify().is_ok()
}
