//! One outstanding managed host operation. The synced ToolStart position,
//! never the provider's call ID, identifies it on the owner's private pipes.
use super::*;
use std::sync::mpsc;
// Compact v1 success JSON: 82 bytes of framing and fixed fields, plus
// project-<32 hex>, run-<32 hex> and session-<32 hex>. Errors are smaller.
pub(crate) const RECEIPT_BYTES: usize = 82 + 40 + 36 + 40;

struct Host {
    run: &'static str,
    epoch: u64,
    writer: bool,
    pending: Mutex<Option<Pending>>,
}
struct Pending {
    round: usize,
    ordinal: usize,
    send: mpsc::SyncSender<Value>,
}
static HOST: OnceLock<Host> = OnceLock::new();
pub(crate) fn install(run: &'static str, epoch: u64, writer: bool) {
    assert!(HOST
        .set(Host {
            run,
            epoch,
            writer,
            pending: Mutex::default()
        })
        .is_ok());
}
pub(crate) fn enabled() -> bool {
    HOST.get().is_some()
}
pub(crate) fn spec() -> Option<crate::tools::ToolSpec> {
    let host = HOST.get()?;
    let mut classes = vec!["discussion", "gpu-test"];
    let mut description =
        String::from("Queue a named child. Returns IDs, not completion. Up to four starts.");
    if host.writer {
        classes.push("writer");
        description.push_str(" Writer may only write result.txt once.");
    }
    let properties = vec![
        ("name".into(), json!({"type":"string"}), true),
        ("instruction".into(), json!({"type":"string"}), true),
        (
            "profile".into(),
            json!({"type":"string","enum":["same"]}),
            true,
        ),
        (
            "resource".into(),
            json!({"type":"string","enum":classes}),
            true,
        ),
    ];
    Some(crate::tools::ToolSpec {
        name: "session_start".into(),
        description,
        properties,
    })
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reply {
    round: usize,
    ordinal: usize,
    result: Value,
}
pub(super) fn deliver(reply: Reply) -> bool {
    let Some(host) = HOST.get() else { return false };
    let Some(p) = host.pending.lock().unwrap().take() else {
        return false;
    };
    (p.round, p.ordinal) == (reply.round, reply.ordinal) && p.send.try_send(reply.result).is_ok()
}
pub(crate) fn invoke(
    name: &str,
    args: &str,
    round: usize,
    ordinal: usize,
) -> Result<(bool, String), ()> {
    let host = HOST.get().ok_or(())?;
    if name != "session_start" || args.len() > 16384 {
        return Ok((false, "operation denied".into()));
    }
    let (send, recv) = mpsc::sync_channel(1);
    *host.pending.lock().map_err(|_| ())? = Some(Pending {
        round,
        ordinal,
        send,
    });
    let event = json!({"kind":"session.start","v":1,"run":host.run,"epoch":host.epoch,"round":round,"ordinal":ordinal,"receipt_bytes":RECEIPT_BYTES,"args":args});
    {
        let mut out = io::stdout().lock();
        writeln!(out, "{event}")
            .and_then(|()| out.flush())
            .map_err(|_| ())?;
    }
    while !cancelled() {
        match recv.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(result) => return Ok((result["ok"] == true, result.to_string())),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        }
    }
    Err(())
}
