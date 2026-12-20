//! Scoped byte accounting at existing artifact read/write boundaries.
use super::StoreOperation;
use std::cell::RefCell;
thread_local! { static CURRENT: RefCell<Option<StoreOperation>> = const { RefCell::new(None) }; }

pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, StoreOperation) {
    struct Restore(Option<StoreOperation>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let restore = Restore(CURRENT.with(|slot| slot.replace(Some(StoreOperation::default()))));
    let result = f();
    let operation = CURRENT.with(|slot| slot.borrow_mut().take().unwrap_or_default());
    drop(restore);
    (result, operation)
}

pub(crate) fn artifact(name: &str, bytes: usize, written: bool) {
    CURRENT.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(operation) = slot.as_mut() else {
            return;
        };
        // Journal objects are named by their ciphertext SHA-256. They and the round
        // archive have their own counters so segment bytes stay the transaction log.
        let object = name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit());
        let counter = if object || matches!(name, "round-segment" | "journal-object") {
            if written {
                &mut operation.object_written_bytes
            } else {
                &mut operation.object_read_bytes
            }
        } else if name.ends_with(".log") {
            if written {
                &mut operation.segment_written_bytes
            } else {
                &mut operation.segment_read_bytes
            }
        } else if name == "session.manifest.json" {
            if written {
                &mut operation.manifest_written_bytes
            } else {
                &mut operation.manifest_read_bytes
            }
        } else if name.starts_with("snapshot-") && name.ends_with(".json") {
            if written {
                &mut operation.snapshot_written_bytes
            } else {
                &mut operation.snapshot_read_bytes
            }
        } else {
            return;
        };
        *counter = counter.saturating_add(bytes as u64);
    });
}
