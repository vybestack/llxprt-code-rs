//! Host-owned transport reissues. Failed/partial responses never reach tools or history.
use super::*;
use crate::adapter::buckets::{Reissue, Rejection};

impl Turn<'_> {
    pub(super) fn retry_stream(
        &self,
        history: &mut History,
        tools: &[crate::tools::ToolSpec],
        context: (&SessionStore, &ReservedRequest, usize),
    ) -> Result<LlmResult, RoundFailure> {
        let (store, reserved, round) = context;
        self.install_preview_sink(reserved.turn, round);
        if self.telemetry_round.replace(round) != round {
            self.telemetry_attempt.set(0);
        }
        if let Some(pool) = self.backend.buckets() {
            let preferred = store
                .log()
                .map_err(RoundFailure::RetryStore)?
                .codex_bucket();
            pool.begin(preferred.as_ref().map(|b| b.name.as_str()))
                .map_err(RoundFailure::Buckets)?;
        }
        let trigger = self.checkpoint_pending.get();
        if self.backend.streams_history() {
            // Save first, then send from the saved prefix: nothing of the history stays
            // in memory while the body is written, and every reissue reads the same pin.
            let epoch = history
                .seal(store, reserved)
                .map_err(RoundFailure::RetryStore)?;
            self.checkpoint_pending.set(None);
            self.backend
                .set_context_epoch(epoch.saturating_add(store.generation()));
            let feed = history.feed();
            return self.send_attempts(&SendView::Saved(&feed), tools, context, (epoch, trigger));
        }
        let requests = history.requests().map_err(RoundFailure::RetryStore)?;
        let epoch = store
            .seal_messages(reserved, requests.len())
            .map_err(RoundFailure::RetryStore)?;
        self.checkpoint_pending.set(None);
        self.backend
            .set_context_epoch(epoch.saturating_add(store.generation()));
        let projection = super::send_projection::SendProjection::new(requests);
        self.send_attempts(
            &SendView::Resident(projection.history()),
            tools,
            context,
            (epoch, trigger),
        )
    }

    fn send_attempts(
        &self,
        requests: &SendView<'_>,
        tools: &[crate::tools::ToolSpec],
        context: (&SessionStore, &ReservedRequest, usize),
        cut: (u64, Option<crate::context_policy::cache::CutTrigger>),
    ) -> Result<LlmResult, RoundFailure> {
        let (store, reserved, round) = context;
        let (epoch, trigger) = cut;
        let mut retried_unsent = false;
        let mut retry = 0;
        let mut ordinal = 0usize;
        loop {
            let ordinal_byte = u8::try_from(ordinal)
                .map_err(|_| RoundFailure::Model("provider retry ordinal exhausted".into()))?;
            let result = self.gateway_round(requests, tools, ordinal > 0, (store, reserved), epoch);
            if result.is_ok() {
                self.observe_retry_epoch(store, reserved, epoch, trigger)?;
            }
            if let Err(RoundFailure::ModelTransport(failure)) = &result {
                if self.retry_bucket(failure)? {
                    ordinal += 1;
                    continue;
                }
            }
            if result.is_err() {
                self.reset_preview_sink(reserved.turn, round);
            } else {
                self.commit_preview_sink(reserved.turn, round);
            }
            if retried_unsent {
                return result;
            }
            let events = match result {
                Err(RoundFailure::StreamInterrupted(events))
                    if retry < super::rate_limit::MAX_RETRIES =>
                {
                    events
                }
                Err(RoundFailure::ModelTransport(failure))
                    if failure.permits_replay()
                        || (retry == 0 && self.can_retry_unsent(round, requests, &failure)) =>
                {
                    retried_unsent = failure.connection_refused_before_send();
                    let started = std::time::Instant::now();
                    let result = self.rate_limit_delay(failure.clone(), retry);
                    if !matches!(result, Err(RoundFailure::TransportRetryStopped { .. })) {
                        self.observed_retry(Some(&failure), started.elapsed());
                    }
                    result?;
                    retry += 1;
                    ordinal += 1;
                    continue;
                }
                other => return other,
            };
            let record = crate::session::StreamRetryRecord {
                round,
                retry: ordinal_byte.checked_add(1).ok_or_else(|| {
                    RoundFailure::Model("provider retry ordinal exhausted".into())
                })?,
                delay_ms: 250 * (1 << retry),
                events,
            };
            // Persistence is required even with live emission disabled. Never store
            // provider prose or partial text/args.
            store
                .record_stream_retry(reserved, record.clone())
                .map_err(RoundFailure::RetryStore)?;
            self.emitter
                .lock()
                .expect("transcript mutex poisoned")
                .stream_retry(reserved.turn, &record)
                .map_err(RoundFailure::RetryTranscript)?;
            let started = std::time::Instant::now();
            let result = self.retry_delay(std::time::Duration::from_millis(record.delay_ms));
            self.observed_retry(None, started.elapsed());
            result?;
            retry += 1;
            ordinal += 1;
        }
    }

    fn retry_bucket(&self, failure: &TransportFailure) -> Result<bool, RoundFailure> {
        let (Some(pool), Some(reason)) = (self.backend.buckets(), Rejection::classify(failure))
        else {
            return Ok(false);
        };
        let started = std::time::Instant::now();
        if let Reissue::Backoff = pool.reject(reason).map_err(RoundFailure::Buckets)? {
            self.rate_limit_delay(failure.clone(), 0)?;
        }
        self.observed_retry(Some(failure), started.elapsed());
        Ok(true)
    }

    fn observe_retry_epoch(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        epoch: u64,
        trigger: Option<crate::context_policy::cache::CutTrigger>,
    ) -> Result<(), RoundFailure> {
        if let Some(call) = self.observations.borrow().rounds.last() {
            store
                .observe_epoch_usage(
                    reserved,
                    epoch,
                    call.input_tokens,
                    call.cached_input_tokens,
                    trigger == Some(crate::context_policy::cache::CutTrigger::BudgetPressure),
                )
                .map_err(RoundFailure::RetryStore)?;
        }
        Ok(())
    }

    fn can_retry_unsent(
        &self,
        round: usize,
        requests: &SendView<'_>,
        failure: &TransportFailure,
    ) -> bool {
        // A refused connect proves the provider accepted nothing because no route follows
        // redirects: HTTP routes send single POSTs with redirects disabled, and the Codex
        // WebSocket reconnects within a call only after the server refused the request.
        failure.connection_refused_before_send()
            && self.backend.provider_class()
                == crate::context_gateway::ProviderClass::StatelessAttested
            && round == 1
            && self.telemetry_attempt.get() == 1
            && !requests.shape().has_tool_returns()
    }
}

#[cfg(test)]
mod tests;
