//! A pressure cut changes the reservation as well as the saved prefix. Keep the
//! turn clock, accounting and issued tool IDs; never reuse a provider permit.
use super::*;
use std::rc::Rc;

/// Keep a snapshot for the duration of one operation, not a borrow of the
/// promotion slot. A later round can replace the owner without retaining a chain.
pub(super) enum Active<'a> {
    Original(&'a SessionStore, &'a ReservedRequest),
    Child(Rc<(SessionStore, ReservedRequest)>),
}
impl Active<'_> {
    pub(super) fn pair(&self) -> (&SessionStore, &ReservedRequest) {
        match self {
            Self::Original(store, reserved) => (store, reserved),
            Self::Child(pair) => (&pair.0, &pair.1),
        }
    }
}

impl Turn<'_> {
    pub(super) fn active<'s>(
        &self,
        store: &'s SessionStore,
        reserved: &'s ReservedRequest,
    ) -> Active<'s> {
        match self.promoted.borrow().as_ref() {
            Some(pair) => Active::Child(Rc::clone(pair)),
            None => Active::Original(store, reserved),
        }
    }

    pub(super) fn pressure(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        history: &mut History,
        rounds: &[RoundRecord],
        tools: &[crate::tools::ToolSpec],
    ) -> Result<bool, AgentError> {
        // Only completed tool batches have checkpoints. An empty follow-up can
        // request a summary, but it does not advance the tool frontier.
        let completed = rounds.iter().filter(|r| !r.calls.is_empty()).count();
        // The receipt identifies the request already cut, including on reclaim.
        // A retry of that seed cannot spend another cut; an append can.
        if store.seed_progress(reserved) == Some((completed, history.shape().len())) {
            return Ok(false);
        }
        let head = store
            .promotion_head(reserved)
            .map_err(AgentError::from_store)?;
        let original = history.shape().total_bytes(tools);
        if !self.compact_provider_context(store, reserved, history, rounds)? {
            return Ok(false);
        }
        self.checkpoint_pending.set(None);
        let records = history.requests().map_err(AgentError::from_store)?;
        for part in records.iter_mut().flat_map(|request| &mut request.parts) {
            if let serdes_ai::core::ModelRequestPart::ModelResponse(response) = part {
                send_projection::public_only(response).map_err(AgentError::from_store)?;
            }
        }
        history.reindex();
        // Leave an oversized candidate with the caller for its before/after
        // diagnostic. No locator change or corrective send is allowed.
        if history.over_budget(tools, self.context_limit)
            || history.shape().total_bytes(tools) >= original
        {
            return Ok(false);
        }
        self.check_time_limit(store, reserved, rounds)?;
        let records = history.requests().map_err(AgentError::from_store)?;
        let promoted = store
            .promote(reserved, head, records, completed)
            .map_err(AgentError::from_store)?;
        self.promoted.replace(Some(Rc::new(promoted)));
        self.calibration.borrow_mut().clear();
        self.baseline.borrow_mut().take();
        self.baseline_restored.set(true);
        self.latest_usage.set(Default::default());
        Ok(true)
    }
    pub(super) fn seed_history(
        &self,
        store: &SessionStore,
        r: &ReservedRequest,
        count: usize,
    ) -> Result<History, crate::session::StoreError> {
        let pin = store
            .pin_current_prefix(&r.branch_id)?
            .ok_or_else(|| crate::session::StoreError::Corrupt("journal seed missing".into()))?;
        let mut requests =
            crate::session::prefix::collect_bounded(&pin, crate::session::prefix::COLLECT_BUDGET)?;
        if requests.len() < count {
            return Err(crate::session::StoreError::Corrupt(
                "journal seed truncated".into(),
            ));
        }
        requests.truncate(count);
        Ok(History::resident(requests))
    }
}
