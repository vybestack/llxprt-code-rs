//! The pre-send input estimate, computed before any provider body is serialized.
//!
//! A request that extends the last accepted reply is estimated from what the provider
//! reported for that exchange (its input count and its reply's output count) plus an
//! estimate for the content added since. When nothing provably matches (the first call,
//! another provider, model, tools or instructions, a rewritten prefix, a missing count,
//! or a restart whose association the stored records cannot establish) the estimate is
//! made from neutral content and tool schema sizes instead.
use super::calibration;
use crate::adapter::{assistant_request, LlmResult};
use crate::agent::history::{Audit, Shape};
use crate::agent::{RoundFailure, Turn};
use crate::session::log_file::AdmittedCall;
use crate::session::{ReservedRequest, SessionStore};
use crate::telemetry::ModelCall;
use serdes_ai::core::{ModelRequest, ModelRequestPart, ModelResponsePart};

/// Terminal reserve added to the output reserve before comparing with the context limit.
pub(in crate::agent) const TERMINAL_RESERVE_TOKENS: u64 = 0;

/// Identity of one send: the branch, request-prefix epoch and render contract it uses.
pub(in crate::agent) struct SendBasis<'a> {
    pub branch_id: &'a str,
    pub epoch: u64,
    pub contract_hash: &'a str,
}

/// The last accepted exchange: the first `sent_len` requests were sent, the provider
/// counted `input` tokens for them, and its reply (`output` tokens when reported) is
/// the request at `sent_len` of any request that extends them.
pub(in crate::agent) struct Baseline {
    branch_id: String,
    epoch: u64,
    contract_hash: String,
    sent_len: usize,
    input: u64,
    output: Option<u64>,
}

/// Provider-reported counts of the most recent call; absent when it did not complete or
/// reported nothing.
#[derive(Clone, Copy, Default)]
pub(in crate::agent) struct ReportedUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
}

pub(in crate::agent) struct InputEstimate {
    pub tokens: u64,
    /// Built on provider-reported usage rather than neutral content alone.
    pub anchored: bool,
}

/// Everything decided about a send before its body exists.
pub(in crate::agent) struct Admission {
    pub neutral_bytes: usize,
    pub estimate: InputEstimate,
    pub bound: calibration::Bound,
}

fn tokens(bytes: usize) -> u64 {
    (bytes as u64).div_ceil(3)
}

fn reply_parts(request: &ModelRequest) -> Option<&[ModelResponsePart]> {
    request.parts.iter().find_map(|part| match part {
        ModelRequestPart::ModelResponse(response) => Some(response.parts.as_slice()),
        _ => None,
    })
}

impl Baseline {
    fn applies(&self, shape: &Shape, basis: &SendBasis) -> bool {
        self.branch_id == basis.branch_id
            && self.epoch == basis.epoch
            && self.contract_hash == basis.contract_hash
            && shape.is_reply(self.sent_len)
    }
}

/// Whether the replayed request carries the same reply content the provider returned.
fn replays(request: &ModelRequest, reply: &LlmResult) -> Result<bool, serde_json::Error> {
    let received = assistant_request(reply);
    match (reply_parts(request), reply_parts(&received)) {
        (Some(replayed), Some(received)) => {
            Ok(serde_json::to_value(replayed)? == serde_json::to_value(received)?)
        }
        _ => Ok(false),
    }
}

/// The size of one send and the bound on it, from the accepted reply it extends (if any)
/// and the calibration observations.
pub(in crate::agent) fn admit(
    shape: &Shape,
    tools: &[crate::tools::ToolSpec],
    basis: &SendBasis,
    baseline: Option<&Baseline>,
    observations: &[calibration::Observation],
) -> Admission {
    let neutral_bytes = shape
        .quoted_estimate()
        .saturating_add(crate::adapter::estimate_tool_schema_bytes(tools));
    let estimate = input_estimate(baseline, shape, neutral_bytes, basis);
    let margin = calibration::margin(basis.contract_hash, observations);
    Admission {
        neutral_bytes,
        bound: calibration::Bound::new(estimate.tokens, margin),
        estimate,
    }
}

fn input_estimate(
    baseline: Option<&Baseline>,
    shape: &Shape,
    neutral_bytes: usize,
    basis: &SendBasis,
) -> InputEstimate {
    let Some(baseline) = baseline.filter(|b| b.applies(shape, basis)) else {
        return InputEstimate {
            tokens: tokens(neutral_bytes),
            anchored: false,
        };
    };
    let output = baseline
        .output
        .unwrap_or_else(|| tokens(shape.quoted_at(baseline.sent_len)));
    let added = shape.bytes_after(baseline.sent_len);
    InputEstimate {
        tokens: baseline
            .input
            .saturating_add(output)
            .saturating_add(tokens(added)),
        anchored: true,
    }
}

/// The context limit when the estimate, its margin and the reserves cannot fit it.
/// Neutral content with no learned margin is left to the host byte guard.
pub(in crate::agent) fn refusal(
    admission: &Admission,
    context_limit: Option<u64>,
    reserve: Option<u64>,
) -> Option<u64> {
    let limit = context_limit?;
    ((admission.estimate.anchored || admission.bound.margin.is_some())
        && admission
            .bound
            .exceeds(limit, reserve?, TERMINAL_RESERVE_TOKENS))
    .then_some(limit)
}

pub(in crate::agent) fn restored_read_only(
    audit: &Audit,
    shape: &Shape,
    basis: &SendBasis,
) -> Result<Option<Baseline>, String> {
    let Some((sent, call, replayed)) = audit.resumed().filter(|(sent, ..)| shape.is_reply(*sent))
    else {
        return Ok(None);
    };
    let reply: LlmResult =
        serde_json::from_slice(&call.reply).map_err(|error| error.to_string())?;
    if reply.usage.request_tokens != call.reported_input
        || reply.usage.response_tokens != call.output_tokens
    {
        return Ok(None);
    }
    let Some(input) = call.input_tokens else {
        return Ok(None);
    };
    let output = if replays(replayed, &reply).map_err(|error| error.to_string())? {
        call.output_tokens
    } else {
        None
    };
    Ok(Some(Baseline {
        branch_id: basis.branch_id.into(),
        epoch: basis.epoch,
        contract_hash: basis.contract_hash.into(),
        sent_len: sent,
        input,
        output,
    }))
}

impl Turn<'_> {
    pub(in crate::agent) fn restore_calibration(
        &self,
        store: &SessionStore,
    ) -> Result<(), crate::session::StoreError> {
        *self.calibration.borrow_mut() = store
            .calibration_pairs()?
            .into_iter()
            .map(|pair| calibration::Observation {
                contract_hash: pair.contract_hash,
                estimated_input: pair.estimated_input,
                observed_input: pair.observed_input,
            })
            .collect();
        Ok(())
    }

    /// Estimate and bound the input of `requests` (the quoted send projection).
    pub(in crate::agent) fn admission(
        &self,
        shape: &Shape,
        tools: &[crate::tools::ToolSpec],
        basis: &SendBasis,
    ) -> Admission {
        admit(
            shape,
            tools,
            basis,
            self.baseline.borrow().as_ref(),
            &self.calibration.borrow(),
        )
    }

    pub(in crate::agent) fn admission_refusal(&self, admission: &Admission) -> Option<u64> {
        refusal(
            admission,
            self.context_limit,
            self.backend.max_output_tokens(),
        )
    }

    pub(in crate::agent) fn settle_estimate(
        &self,
        basis: &SendBasis,
        admission: &Admission,
        call: &mut ModelCall,
        completed: bool,
    ) {
        self.latest_usage.set(ReportedUsage {
            input: call.input_tokens,
            output: call.output_tokens,
        });
        let Some(observed_input) = call.input_tokens.filter(|_| completed) else {
            return;
        };
        call.calibration_miss_tokens = admission.bound.miss_tokens(observed_input);
        let mut observations = self.calibration.borrow_mut();
        if observations.len() == crate::telemetry::MAX_RECORDS {
            observations.remove(0);
        }
        observations.push(calibration::Observation {
            contract_hash: basis.contract_hash.into(),
            estimated_input: admission.estimate.tokens,
            observed_input,
        });
    }

    /// The reply of the send that just completed is accepted: later requests that extend
    /// it start from what the provider reported, or from neutral content when it
    /// reported no input count.
    pub(in crate::agent) fn accept_reply(&self, basis: &SendBasis, sent_len: usize) {
        let reported = self.latest_usage.get();
        *self.baseline.borrow_mut() = reported.input.map(|input| Baseline {
            branch_id: basis.branch_id.into(),
            epoch: basis.epoch,
            contract_hash: basis.contract_hash.into(),
            sent_len,
            input,
            output: reported.output,
        });
    }

    /// On a turn's first send, the resumed branch's last reply and the number of requests
    /// that were sent for it, when it was made under this contract.
    pub(in crate::agent) fn resumed_call(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        contract_hash: &str,
    ) -> Result<Option<(usize, AdmittedCall)>, RoundFailure> {
        if self.baseline_restored.replace(true) {
            return Ok(None);
        }
        let Some(parent) = reserved.history.last() else {
            return Ok(None);
        };
        let Some(inherited) = store
            .inherited_prefix(&reserved.branch_id, &parent.branch_id)
            .map_err(RoundFailure::RetryStore)?
        else {
            return Ok(None);
        };
        let call = store
            .last_admitted_call(&parent.branch_id)
            .map_err(RoundFailure::RetryStore)?;
        Ok(call
            .filter(|call| call.contract_hash == contract_hash)
            .map(|call| (inherited.requests, call)))
    }

    /// Adopt the resumed reply as the baseline when the stored records prove it produced
    /// the prefix this request extends.
    pub(in crate::agent) fn restore_baseline(
        &self,
        audit: &Audit,
        shape: &Shape,
        basis: &SendBasis,
    ) -> Result<(), RoundFailure> {
        let model = |error: &dyn std::fmt::Display| RoundFailure::Model(error.to_string());
        let Some((sent, call, replayed)) =
            audit.resumed().filter(|(sent, ..)| shape.is_reply(*sent))
        else {
            return Ok(());
        };
        let reply: LlmResult = serde_json::from_slice(&call.reply).map_err(|e| model(&e))?;
        if reply.usage.request_tokens != call.reported_input
            || reply.usage.response_tokens != call.output_tokens
        {
            return Ok(());
        }
        let Some(input) = call.input_tokens else {
            return Ok(());
        };
        let output = if replays(replayed, &reply).map_err(|e| model(&e))? {
            call.output_tokens
        } else {
            None
        };
        *self.baseline.borrow_mut() = Some(Baseline {
            branch_id: basis.branch_id.into(),
            epoch: basis.epoch,
            contract_hash: basis.contract_hash.into(),
            sent_len: sent,
            input,
            output,
        });
        Ok(())
    }
}
