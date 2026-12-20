use super::*;
use crate::{
    context_policy::progress::TerminalOutcome, context_store::store::StoreMode,
    session::DigestFloorError,
};

#[test]
fn floor_is_staged_and_tightening_preserves_the_accepted_version() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let base = s.digest_size_floor();
    let before = s.log.end;
    s.set_digest_size_floor(base + 10).unwrap();
    assert_eq!(s.log.end, before);
    let Err(DigestFloorError::Refused { active, .. }) = s.set_digest_size_floor(base) else {
        panic!("expected refusal")
    };
    assert_eq!(active, base + 10);
    drop(s);
    let mut s = open(root);
    assert_eq!(s.digest_size_floor(), base);
    s.set_digest_size_floor(base + 10).unwrap();
    let r = start(&mut s, root);
    assert_eq!(s.sync_count(), 0);
    let _permit = s.send_intent(&r, intent(&r, "first")).unwrap();
    drop(s);
    let mut s = open(root);
    assert_eq!(s.digest_size_floor(), base + 10);
    assert!(s.set_digest_size_floor(base).is_err());
    assert_eq!(s.context().rules.len(), 2);
    drop(s);
    let mut view = Store::open_read_only(root, "chat", root).unwrap();
    assert!(view.set_digest_size_floor(base + 20).is_err());
    assert_eq!(view.digest_size_floor(), base + 10);
}

#[test]
fn policy_deltas_survive_interruption_and_failed_updates_do_not_leak() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    let checkpoint = ContextCheckpoint {
        revision: 2,
        kernel_chain: (14, 765),
        mode: StoreMode::ReadOnly,
        terminal: Some(TerminalOutcome::Quiesced),
        ..Default::default()
    };
    s.record_context(&r, checkpoint.clone()).unwrap();
    let mut invalid = checkpoint.clone();
    invalid.revision = 3;
    invalid.detail = Some("x".repeat(100_000));
    assert!(s.record_context(&r, invalid).is_err());
    let epoch = s.start_epoch(&r).unwrap();
    s.observe_epoch_usage(&r, epoch, Some(10), Some(3), true)
        .unwrap();
    assert!(s
        .observe_epoch_usage(&r, epoch + 1, None, None, false)
        .is_err());
    let cache = s.epoch_cache().unwrap();
    assert_eq!(cache.records()[0].armed_cached_tokens, 3);
    assert_eq!(s.sync_count(), 0);
    drop(s);
    for _ in 0..2 {
        let s = open(root);
        assert_eq!(s.epoch_cache().unwrap(), cache);
        assert_eq!(s.context().checkpoint, checkpoint);
    }
}
