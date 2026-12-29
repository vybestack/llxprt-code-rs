//! The model call that writes the summary. It runs before anything is published, so a
//! failure leaves the session as it was.
use super::super::*;
use super::render;
use crate::adapter::buckets::{Reissue, Rejection};
use crate::telemetry::{millis, ModelCall};
use serdes_ai::models::history::SharedHistory;

const LINE_BYTES: usize = 64 * 1024;
/// Smallest history share of a summary request worth sending.
const MIN_INPUT_BYTES: usize = 4096;

#[cfg(test)]
pub(in crate::agent) fn is_summary_call(requests: &[ModelRequest]) -> bool {
    match requests[0].parts.as_slice() {
        [serdes_ai::core::ModelRequestPart::SystemPrompt(system)] => {
            system.content == crate::agent::prompts::get("summary")
        }
        _ => false,
    }
}

/// JSON lines collected up to `limit` serialized bytes.
struct Piece {
    text: String,
    used: usize,
    limit: usize,
}

impl Piece {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            used: 0,
            limit,
        }
    }

    /// Adds `line`. When it does not fit, starts a new piece with it and returns the full one.
    fn push(&mut self, line: &str) -> Option<String> {
        let size = request_budget::serialized_len(&line);
        let full = (self.used > 0 && self.used + size > self.limit).then(|| {
            self.used = 0;
            std::mem::take(&mut self.text)
        });
        self.text.push_str(line);
        self.text.push('\n');
        self.used += size;
        full
    }
}

impl Turn<'_> {
    /// Summarize what `keep` leaves out, together with every user prompt. A history larger
    /// than the summary model's context is sent in pieces, each folded into the summary of
    /// the ones before it. Only the piece being filled is in memory.
    pub(super) fn write_summary(
        &self,
        store: &SessionStore,
        history: &History,
        keep: &[bool],
        round: usize,
    ) -> Result<String, RoundFailure> {
        let (backend, context_limit) = match &self.compression.summarizer {
            Some(summarizer) => (&*summarizer.backend, summarizer.context_limit),
            None => (&*self.backend, self.context_limit),
        };
        let output = backend.max_output_tokens().unwrap_or(0) as usize;
        let input = materialization_budget(context_limit)
            .saturating_sub(output.saturating_mul(3))
            .saturating_sub(
                REQUEST_FIXED_OVERHEAD_BYTES + 2 * crate::agent::prompts::get("summary").len(),
            );
        if input < MIN_INPUT_BYTES {
            return Err(RoundFailure::Model(
                "the summary model's context limit leaves no room for the history".into(),
            ));
        }
        let carried = input / 4;
        backend.set_continuation_scope(&crate::context_gateway::digest(
            format!("compression:{}:{}", store.journal_id(), store.generation()).as_bytes(),
        ));
        let limit = input - carried;
        let mut summary = String::new();
        let mut piece = Piece::new(limit);
        for (at, keep) in keep.iter().enumerate() {
            if *keep && !history.shape().kind(at).user_turn {
                continue;
            }
            let mut lines = Vec::new();
            let request = history.record(at).map_err(RoundFailure::RetryStore)?;
            render::render(&request, LINE_BYTES.min(limit / 4), &mut |line| {
                lines.push(line);
            });
            drop(request);
            for line in lines {
                if let Some(full) = piece.push(&line) {
                    summary = self.fold_piece(store, backend, (&summary, carried), &full, round)?;
                }
            }
        }
        self.fold_piece(store, backend, (&summary, carried), &piece.text, round)
    }

    /// The summary of `piece` and of what `summary` already covers.
    fn fold_piece(
        &self,
        store: &SessionStore,
        backend: &dyn ChatBackend,
        (summary, carried): (&str, usize),
        piece: &str,
        round: usize,
    ) -> Result<String, RoundFailure> {
        let mut history = String::new();
        if !summary.is_empty() {
            if request_budget::serialized_len(&summary) > carried {
                return Err(RoundFailure::Model(
                    "the summary is too long to continue with the rest of the history".into(),
                ));
            }
            let earlier = crate::adapter::system_request(summary);
            render::render(&super::as_summary(earlier), usize::MAX, &mut |line| {
                history.push_str(&line);
                history.push('\n');
            });
        }
        history.push_str(piece);
        let request = SharedHistory::new(vec![
            system_request(crate::agent::prompts::get("summary")),
            user_request(
                &crate::agent::prompts::get("summary-input").replace("{history}", &history),
            ),
        ]);
        self.summary_text(store, backend, &request, round)
    }

    fn summary_text(
        &self,
        store: &SessionStore,
        backend: &dyn ChatBackend,
        request: &SharedHistory,
        round: usize,
    ) -> Result<String, RoundFailure> {
        let reply = self.summary_reply(store, backend, request, round)?;
        finish_check(&reply).map_err(RoundFailure::FinishReason)?;
        if !reply.calls.is_empty() {
            return Err(RoundFailure::Model(
                "the summary model called a tool instead of writing a summary".into(),
            ));
        }
        let text = reply.text.trim();
        if text.is_empty() {
            return Err(RoundFailure::Model("the summary is empty".into()));
        }
        Ok(text.to_owned())
    }

    /// The same transport retry limits as a turn's own sends.
    fn summary_reply(
        &self,
        store: &SessionStore,
        backend: &dyn ChatBackend,
        request: &SharedHistory,
        round: usize,
    ) -> Result<LlmResult, RoundFailure> {
        if let Some(pool) = backend.buckets() {
            let preferred = match self.compression.summarizer {
                Some(_) => None,
                None => store
                    .log()
                    .map_err(RoundFailure::RetryStore)?
                    .codex_bucket(),
            };
            pool.begin(preferred.as_ref().map(|bucket| bucket.name.as_str()))
                .map_err(RoundFailure::Buckets)?;
        }
        let mut retry = 0;
        let mut reattempt = false;
        loop {
            let result = self.observed_summary(backend, request, round, reattempt);
            reattempt = true;
            match result {
                Err(RoundFailure::ModelTransport(failure)) => {
                    if let (Some(pool), Some(reason)) =
                        (backend.buckets(), Rejection::classify(&failure))
                    {
                        if let Reissue::Backoff =
                            pool.reject(reason).map_err(RoundFailure::Buckets)?
                        {
                            self.rate_limit_delay(failure, 0)?;
                        }
                        continue;
                    }
                    if !failure.permits_replay() && !failure.connection_refused_before_send() {
                        return Err(RoundFailure::ModelTransport(failure));
                    }
                    self.rate_limit_delay(failure, retry)?;
                    retry += 1;
                }
                Err(RoundFailure::StreamInterrupted(_)) if retry < rate_limit::MAX_RETRIES => {
                    self.retry_delay(std::time::Duration::from_millis(250 << retry))?;
                    retry += 1;
                }
                other => return other,
            }
        }
    }

    /// One send, recorded as attempt 0 of the round that needed the room.
    fn observed_summary(
        &self,
        backend: &dyn ChatBackend,
        request: &SharedHistory,
        round: usize,
        reattempt: bool,
    ) -> Result<LlmResult, RoundFailure> {
        let started = std::time::Instant::now();
        let collector = serdes_ai::models::telemetry::Collector::default();
        let result = self
            .send_on(
                backend,
                &SendView::Resident(request),
                &[],
                reattempt,
                &collector,
            )
            .and_then(|reply| {
                provider_validation::validate(&reply, &self.secrets)?;
                // The output counts the session model's calls, so another model's stay out.
                if self.compression.summarizer.is_none() {
                    self.publish_cache_observation()?;
                }
                Ok(reply)
            });
        let observed = collector.take_observation();
        let bytes = request_budget::estimate_request_bytes(request) as u64;
        let mut call = ModelCall {
            round: round as u64,
            request_estimate_bytes: bytes,
            request_token_estimate: bytes.div_ceil(3),
            wall_ms: millis(started.elapsed()),
            ttft_ms: observed.first_body_ms,
            wait_ms: observed.first_body_ms,
            connect_queue_ms: observed.headers_ms,
            ..Default::default()
        };
        self.fill_usage(backend, &mut call, &result);
        self.observations.borrow_mut().push_call(call);
        result
    }
}
