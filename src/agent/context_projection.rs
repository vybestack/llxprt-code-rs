//! The size of the next request, built the way a turn builds it but read-only: the same
//! saved prefix, reasoning projection, admission estimate and compaction thresholds. No
//! model call, credential read or store write happens here.

use super::history::{History, SendView};
use super::request_budget::{baseline, calibration};
use super::*;
use crate::context_gateway::RenderPublication;
use crate::request_source::ReplayTarget;
use crate::session::read_view::ReadView;
use crate::session::StoreError;
use crate::telemetry::bounds::RequestContract;

pub(crate) struct Route {
    pub target: ReplayTarget,
    pub contract: RequestContract,
    pub context_limit: Option<u64>,
    pub max_output_tokens: Option<u64>,
}

pub(crate) enum Projection {
    Estimate {
        tokens: u64,
        /// Built on the provider's count for the previous request.
        anchored: bool,
        margin: Option<u64>,
    },
    /// The turn would compact first, so its request cannot be known without doing it.
    CompactionRequired,
}

pub(crate) const TERMINAL_RESERVE_TOKENS: u64 = baseline::TERMINAL_RESERVE_TOKENS;

/// `view` is `None` for a session that does not exist yet. Without a `draft` the estimate
/// covers everything the next request holds except its new prompt.
pub(crate) fn project(
    view: Option<&ReadView>,
    next: &ReservedRequest,
    route: &Route,
    system: &config::AgentPrompt,
    draft: Option<&str>,
) -> Result<Projection, StoreError> {
    if !history_within(&next.history, materialization_budget(route.context_limit)) {
        return Ok(Projection::CompactionRequired);
    }
    let mut history = unsent_history(view, next, &system.text, draft)?;
    let policy_changed = !next.history.is_empty() && history.refresh_system(system)?;
    // The same checks, with the same declarations, that start compaction in a turn.
    if history.over_budget(&crate::tools::tool_specs(false), route.context_limit) {
        return Ok(Projection::CompactionRequired);
    }
    // A discussion turn sends no tool declarations.
    let publication = gateway::publication(
        Some(route.contract.clone()),
        route.context_limit,
        route.max_output_tokens,
        true,
        &[],
    )
    .map_err(StoreError::Invalid)?;
    let scope = match view {
        Some(view) => view.journal_id(),
        None => "",
    };
    let feed = history.unsealed_feed().projected(
        route.target.clone(),
        scope,
        &publication.contract_hash,
    )?;
    admit_next(
        view,
        next,
        route,
        &publication,
        &SendView::Saved(&feed),
        policy_changed,
    )
}

/// The turn's admission check over the request it would send.
fn admit_next(
    view: Option<&ReadView>,
    next: &ReservedRequest,
    route: &Route,
    publication: &RenderPublication,
    requests: &SendView<'_>,
    policy_changed: bool,
) -> Result<Projection, StoreError> {
    // A new system head cannot inherit the previous request's token baseline.
    let parent = next.history.last().map(|turn| turn.branch_id.as_str());
    let saved = match (view, parent, policy_changed) {
        (Some(view), Some(parent), false) => view
            .sent_prefix(parent)?
            .0
            .map(|prefix| (view, parent, prefix)),
        _ => None,
    };
    let epoch = saved.as_ref().map_or(0, |(_, _, prefix)| prefix.epoch());
    let basis = baseline::SendBasis {
        branch_id: &next.branch_id,
        epoch,
        contract_hash: &publication.contract_hash,
    };
    let accepted = match &saved {
        Some((view, parent, prefix)) => match view.admitted_call(parent)? {
            Some(call) => {
                baseline::restored(&call, prefix.head().records as usize, requests, &basis)
                    .map_err(|_| {
                        StoreError::Corrupt("the accepted reply cannot be replayed".into())
                    })?
            }
            None => None,
        },
        None => None,
    };
    let observations: Vec<_> = match view {
        Some(view) => view
            .calibration_pairs()?
            .into_iter()
            .map(|pair| calibration::Observation {
                contract_hash: pair.contract_hash,
                estimated_input: pair.estimated_input,
                observed_input: pair.observed_input,
            })
            .collect(),
        None => Vec::new(),
    };
    let admission = baseline::admit(
        &requests.shape(),
        &[],
        &basis,
        accepted.as_ref(),
        &observations,
    );
    if baseline::refusal(&admission, route.context_limit, route.max_output_tokens).is_some() {
        return Ok(Projection::CompactionRequired);
    }
    Ok(Projection::Estimate {
        tokens: admission.estimate.tokens,
        anchored: admission.estimate.anchored,
        margin: admission.bound.margin,
    })
}

/// The history a turn would hold before its first send.
fn unsent_history(
    view: Option<&ReadView>,
    next: &ReservedRequest,
    system: &str,
    draft: Option<&str>,
) -> Result<History, StoreError> {
    let prompt = draft.map(user_request);
    let (Some(view), Some(parent)) = (view, next.history.last()) else {
        let mut requests = vec![system_request(system)];
        requests.extend(prompt);
        return Ok(History::resident(requests));
    };
    match view.sent_prefix(&parent.branch_id)? {
        (Some(prefix), _) => {
            let mut tail = Vec::new();
            if let Some(last) = parent.round_count.checked_sub(1) {
                let round = view.round(&parent.branch_id, last, parent.round_count)?;
                tail.extend(persisted_round_requests(&round));
            }
            tail.extend(prompt);
            super::send_projection::tag_parent(&mut tail, next, |branch| {
                view.admitted_call(branch)
            })?;
            History::saved(prefix, tail)
        }
        (None, true) => Err(StoreError::Corrupt(
            "completed request prefix is missing".into(),
        )),
        (None, false) => {
            let mut requests = history_requests(system, &next.history, |turn_index, ordinal| {
                let turn = &next.history[turn_index];
                view.round(&turn.branch_id, ordinal, turn.round_count)
            })?;
            requests.extend(prompt);
            Ok(History::resident(requests))
        }
    }
}
