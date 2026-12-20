use super::{
    records::*,
    store::{Batch, Result},
    Record, RecordKind, Store, StoreError,
};

impl Store {
    pub(super) fn recover(&mut self) -> Result<()> {
        let scan = self.log.scan_back_to(RecordKind::Head)?;
        if let Some(frame) = scan.found {
            let head = Head::decode(&frame)?;
            if !self.head.workspace.cwd.is_empty() && head.workspace != self.head.workspace {
                return Err(StoreError::Invalid("workspace identity"));
            }
            if head.seed_tip.or(head.active_tip) != frame.back
                || head.next_branch_seq == 0
                || head.first_turn == 0
                || head.latest_completed.is_some_and(|p| p >= frame.offset)
            {
                return Err(StoreError::Corrupt);
            }
            self.head = head;
        }
        self.check_link()?;
        if self.head.seed_tip.is_some() {
            self.restore_turn(&self.log.read_at(super::Offset::FIRST)?, &scan.suffix)?;
        } else if let Some((start, rest)) = scan.suffix.split_first() {
            if self.head.workspace.cwd.is_empty() {
                self.head.workspace = TurnStart::decode(start)?.workspace;
            }
            self.restore_turn(start, rest)?;
        }
        Ok(())
    }
    fn restore_turn(&mut self, start: &Record, rest: &[Record]) -> Result<()> {
        let mut turn = self.begin(start)?;
        if let Some(tip) = self.head.seed_tip {
            turn.resume(super::rollover::Seed::decode(start)?, tip);
        }
        let (closing, events) = match rest.split_last() {
            Some((frame, events)) if frame.kind == RecordKind::TurnEnd => (Some(frame), events),
            _ => (None, rest),
        };
        for frame in events {
            turn.apply(frame).map_err(|_| StoreError::Corrupt)?;
        }
        // A terminal conversation reply and its Message need only local finalization.
        // Keep the original attempt until selection, never a send permit.
        if closing.is_none() && self.log.writable && turn.has_admitted_answer() {
            self.admitted = Some(turn);
            return Ok(());
        }
        self.close_recovered(turn, closing)
    }

    pub(super) fn close_recovered(
        &mut self,
        turn: super::reduce::Turn,
        closing: Option<&Record>,
    ) -> Result<()> {
        let mut batch = Batch::new(
            &self.log,
            closing.map_or(Some(turn.tip), |f| Some(f.offset)),
        );
        let (pos, end) = if let Some(frame) = closing {
            let end = TurnEnd::decode(frame)?;
            if frame.back != Some(turn.tip) || turn.end(end.outcome.clone())? != end {
                return Err(StoreError::Corrupt);
            }
            (frame.offset, end)
        } else {
            let end = turn.end(turn.interruption())?;
            (batch.push(&end)?, end)
        };
        let head = turn.advance(
            &self.head,
            pos,
            matches!(end.outcome, Outcome::Completed { .. }),
        )?;
        batch.push(&head)?;
        if self.log.writable {
            self.write(batch, true)?;
        } else {
            self.preview = Some(end);
        }
        self.head = head;
        Ok(())
    }
}
