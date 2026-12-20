//! A pressure cut changes the reservation as well as the saved prefix. Keep the
//! turn clock, accounting and issued tool IDs; never reuse a provider permit.
use super::*;
use crate::context_policy::cache::CutTrigger;

/// A cut replaces only the request handle. The same store owns both generations
/// during publication; a borrowed active request never holds the promotion slot.
pub(super) struct Active<'a>(&'a SessionStore, std::borrow::Cow<'a, ReservedRequest>);
impl Active<'_> {
    pub(super) fn pair(&self) -> (&SessionStore, &ReservedRequest) {
        (self.0, &self.1)
    }
}

impl Turn<'_> {
    pub(super) fn active<'s>(
        &self,
        store: &'s SessionStore,
        reserved: &'s ReservedRequest,
    ) -> Active<'s> {
        Active(
            store,
            match self.promoted.borrow().as_ref() {
                Some(request) => std::borrow::Cow::Owned(request.clone()),
                None => std::borrow::Cow::Borrowed(reserved),
            },
        )
    }

    pub(super) fn pressure(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        history: &mut History,
        rounds: &[RoundRecord],
        tools: &[crate::tools::ToolSpec],
    ) -> Result<bool, AgentError> {
        self.cut(
            store,
            reserved,
            history,
            rounds,
            tools,
            CutTrigger::BudgetPressure,
        )
    }
    pub(super) fn cut(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        history: &mut History,
        rounds: &[RoundRecord],
        tools: &[crate::tools::ToolSpec],
        trigger: CutTrigger,
    ) -> Result<bool, AgentError> {
        if store.seed_progress(reserved) == Some((rounds.len(), history.shape().len())) {
            return Ok(false);
        }
        let original = history.shape().total_bytes(tools);
        let original_requests = history.requests().map_err(AgentError::from_store)?.clone();
        if !self.compact_history(
            store,
            reserved,
            history,
            rounds,
            trigger == CutTrigger::BudgetPressure,
        )? {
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

        if history.shape().total_bytes(tools) >= original {
            *history = History::resident(original_requests);
            return Ok(false);
        }
        // A smaller but still oversized candidate is the basis for the terminal
        // diagnostic. It never replaces the pinned log input or authorizes a send.
        if history.over_budget(tools, self.context_limit) {
            return Ok(false);
        }
        self.check_time_limit(store, reserved, rounds)?;
        let records = history.requests().map_err(AgentError::from_store)?;
        let promoted = store
            .promote(reserved, records.clone(), trigger)
            .map_err(AgentError::from_store)?;
        self.promoted.replace(Some(promoted));
        self.checkpoint_pending.set(Some(trigger));
        self.calibration.borrow_mut().clear();
        self.baseline.borrow_mut().take();
        self.baseline_restored.set(true);
        self.latest_usage.set(Default::default());
        Ok(true)
    }
}
