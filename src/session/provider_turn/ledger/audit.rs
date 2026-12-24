//! Replays the committed ledger and checks every turn against the indexed facts.
use super::*;

pub(in crate::session) fn audit(
    dir: &openat::Dir,
    end: &LedgerFrontier,
    index: &pages::Index,
) -> Result<Vec<TurnRecord>, StoreError> {
    replay_audited(dir, end, index, None, true)
}

/// A shared reader must verify the committed suffix without installing a
/// lagging sidecar manifest. Only the authenticated log supplies references.
pub(in crate::session) fn verify_through(
    dir: &openat::Dir,
    end: &LedgerFrontier,
    index: &pages::Index,
    scan: Option<&log::ReplayScan>,
) -> Result<(), StoreError> {
    replay_audited(dir, end, index, scan, false).map(|_| ())
}

fn replay_audited(
    dir: &openat::Dir,
    end: &LedgerFrontier,
    index: &pages::Index,
    scan: Option<&log::ReplayScan>,
    keep_replies: bool,
) -> Result<Vec<TurnRecord>, StoreError> {
    let mut turns = Vec::new();
    let mut cursor = replay_from(
        dir,
        end.generation,
        Default::default(),
        &mut turns,
        &mut super::super::apply_ledger_entry,
    )?;
    if let Some(scan) = scan {
        for advance in scan.frames.iter().flat_map(|f| &f.advances) {
            if let log::SidecarAdvance::Ledger {
                before,
                after,
                reference,
            } = advance
            {
                if after.sequence <= cursor.sequence {
                    continue;
                }
                if (cursor.sequence, cursor.offset, cursor.previous)
                    != (before.sequence, before.end_offset, before.head_digest)
                {
                    return Err(pages::corrupt());
                }
                super::super::apply_ledger_entry(&mut turns, &read_reference(dir, reference)?)?;
                cursor.sequence = after.sequence;
                cursor.offset = after.end_offset;
                cursor.previous = after.head_digest;
            }
        }
    }
    if (cursor.sequence, cursor.offset, cursor.previous)
        != (end.sequence, end.end_offset, end.head_digest)
    {
        return Err(pages::corrupt());
    }
    for turn in &mut turns {
        let fact: super::super::index::Fact = index
            .get(dir, ("intent", &turn.intent.identity))?
            .ok_or_else(pages::corrupt)?;
        if fact.intent != turn.intent || fact.status != turn.status {
            return Err(pages::corrupt());
        }
        if turn.response.is_some() {
            let reply = fact.reply(dir)?;
            turn.response = keep_replies.then_some(reply);
        }
    }
    Ok(turns)
}
