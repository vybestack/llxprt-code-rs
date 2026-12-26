//! Admission prepares both projections. Only the matching ToolResult advances
//! the durable context and releases the live projection to the next send.
use super::{SessionStore, StoreError, ToolResultProjection};
use crate::{
    context_ingress::{
        filter::{FilterRegistry, RuleVerdict},
        ingress::{IngressPayload, IngressSink, SinkRefusal, SpinePlacement},
    },
    context_kernel::canonical::digest,
    context_policy::runtime::ProposalOnlyController,
    context_store::spine::SpineFrame,
    session::log_file::{records::Admission, ContextCheckpoint},
};
use std::time::Instant;

const BULK_RESULT_BYTES: usize = 1024;
const INGRESS_WORK_BUDGET: usize = 1 << 20;
const DIGEST_SPAN_LIMIT: usize = 4;
const DIGEST_SPAN_BYTES: usize = 1024;
const ADMISSION_REGION_BUDGET: u64 = 33 << 20;
const ADMISSION_RECLAMATION_RESERVE: u64 = 1 << 20;
const ADMISSION_HEADROOM: u64 = 64 << 10;

#[derive(Default)]
pub(super) struct Runtime {
    policy: ProposalOnlyController,
    clock: crate::context_txn::executor::FencingClock,
    quarantine: Vec<Vec<u8>>,
}
struct Sink<'a> {
    start: u64,
    quarantine: &'a mut Vec<Vec<u8>>,
}
impl IngressSink for Sink<'_> {
    fn mode(&self) -> &'static str {
        "normal"
    }
    fn sanitized_append(&mut self, bytes: &[u8]) -> Result<SpinePlacement, SinkRefusal> {
        let end = self
            .start
            .checked_add(bytes.len() as u64)
            .ok_or(SinkRefusal::Vault)?;
        Ok(SpinePlacement {
            handle: SpineFrame::canonical_handle(self.start, bytes),
            range: self.start..end,
        })
    }
    fn vault_put(&mut self, raw: &[u8], _reason: &str) -> Result<String, SinkRefusal> {
        self.quarantine.push(raw.to_vec());
        Ok(format!("turn-quarantine-{}", self.quarantine.len()))
    }
}
struct ContextState<'a> {
    filters: FilterRegistry,
    checkpoint: ContextCheckpoint,
    runtime: &'a mut Runtime,
}
impl SessionStore {
    pub fn compact_tool_result(
        &self,
        tool: &str,
        result: &str,
    ) -> Result<(ToolResultProjection, Option<Admission>), StoreError> {
        if result.len() < BULK_RESULT_BYTES {
            return Ok((ToolResultProjection::verbatim(result.to_owned()), None));
        }
        let context = self.log()?.context().clone();
        if !context.checkpoint.mode.writable() {
            return Err(StoreError::Invalid("context store refused the turn".into()));
        }
        let mut filters = FilterRegistry::new();
        let invalid = |_| StoreError::Corrupt("invalid context rule history".into());
        filters.restore_histories(context.rules).map_err(invalid)?;
        filters
            .restore_vocabulary_snapshots(context.vocabularies)
            .map_err(invalid)?;
        let mut guard = self
            .ingress
            .lock()
            .map_err(|_| StoreError::Lock("ingress".into()))?;
        if guard.is_none() {
            let mut runtime = Runtime::default();
            runtime
                .policy
                .restore_history(vec![], context.epochs, context.checkpoint.logical_time)
                .map_err(|_| StoreError::Corrupt("invalid epoch history".into()))?;
            runtime.policy.begin_session_window();
            *guard = Some(runtime);
        }
        let mut state = ContextState {
            filters,
            checkpoint: context.checkpoint,
            runtime: guard.as_mut().expect("initialized ingress"),
        };
        let (projection, dropped, handle, end) =
            ingest_bulk(&mut state, tool, result.as_bytes()).map_err(StoreError::Invalid)?;
        let checkpoint = &mut state.checkpoint;
        let start = checkpoint.spine_len;
        checkpoint.spine_len = end;
        checkpoint.spine_digest = crate::context_kernel::canonical::digest_parts([
            checkpoint.spine_digest.to_le_bytes().as_slice(),
            handle.as_bytes(),
        ]);
        checkpoint.applied = checkpoint.applied.checked_add(1).ok_or(StoreError::Stale)?;
        checkpoint.revision = checkpoint
            .revision
            .checked_add(1)
            .ok_or(StoreError::Stale)?;
        checkpoint.logical_time = state.runtime.policy.logical_time();
        checkpoint
            .preserved
            .drain(..checkpoint.preserved.len().saturating_sub(64));
        let events = state
            .runtime
            .policy
            .events()
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|_| StoreError::Invalid("context policy event".into()))?;
        state.runtime.policy.clear_pending_events();
        Ok((
            projection,
            Some(Admission {
                previous: context.evidence_tip,
                checkpoint: state.checkpoint,
                events,
                start,
                handle,
                dropped,
            }),
        ))
    }
}
fn admission_executor(
    epoch: crate::context_txn::executor::Epoch,
    chain: (u64, crate::context_kernel::canonical::Digest),
    governed: u64,
    tool_declarations: usize,
) -> crate::context_txn::executor::Executor {
    use crate::context_txn::executor::Executor;
    let mut executor = Executor::resuming(
        epoch,
        chain.0,
        chain.1,
        crate::context_kernel::legality::RenderContract::generous(1),
    );
    executor.bind_port(std::rc::Rc::new(
        crate::context_txn::bound_port::BoundPort::new(
            session_port_margins(),
            tool_declarations,
            governed,
        ),
    ));
    executor
}

fn session_port_margins() -> crate::context_txn::budget::Margins {
    crate::context_txn::budget::Margins::V1
}
fn sequence_admission(
    state: &mut ContextState,
    parent_version: u64,
    payload_bound: u64,
    effect_bytes: u64,
    effect: Option<crate::context_kernel::events::EventKind>,
    budget: &crate::context_txn::budget::Budget,
    floor: u64,
) -> Result<(), String> {
    use crate::context_txn::executor::CommitOutcome;
    let epoch = state.runtime.clock.acquire();
    let mut executor = admission_executor(epoch, state.checkpoint.kernel_chain, 0, 0);
    executor.arm_region_accounting(budget.commit_ceiling());
    executor.admit_region_units(state.checkpoint.region_admitted);
    executor
        .propose("admit-ingress", parent_version)
        .map_err(|error| executor_refusal(&error))?;
    executor
        .snapshot()
        .map_err(|error| executor_refusal(&error))?;
    executor
        .generate()
        .map_err(|error| executor_refusal(&error))?;
    executor
        .validate(payload_bound, budget, floor, 0, 0, effect_bytes)
        .map_err(|error| executor_refusal(&error))?;
    match executor.commit_fenced(parent_version, &state.runtime.clock, effect, payload_bound) {
        Ok(CommitOutcome::Applied) => {
            state.checkpoint.kernel_chain = executor.chain_head();
            state.checkpoint.region_admitted = state
                .checkpoint
                .region_admitted
                .saturating_add(payload_bound);
            Ok(())
        }
        Ok(CommitOutcome::RebaseNoOp) => {
            Err("executor reported a rebase no-op for an unmoved parent".to_string())
        }
        Err(error) => Err(executor_refusal(&error)),
    }
}
/// Stable textual refusal for the executor seam.
pub(super) fn executor_refusal(error: &crate::context_txn::executor::ExecutorError) -> String {
    use crate::context_txn::executor::ExecutorError;
    match error {
        ExecutorError::Audit(error) => format!("admission shadow audit failed: {error:?}"),
        ExecutorError::CapabilityNotLanded { op } => {
            format!("operation {op} has not landed in this phase")
        }
        ExecutorError::PreconditionFailed { which } => {
            format!("admission precondition {which} failed")
        }
        ExecutorError::StaleParent { expected, actual } => format!(
            "admission parent moved from {expected} to {actual}; refusing to commit stale state"
        ),
        ExecutorError::Fenced { held, mine } => {
            format!("admission fenced: held {held}, mine {mine}")
        }
        ExecutorError::AuthorityDenied { op, by } => {
            format!("admission of {op} denied for principal {by:?}")
        }
        ExecutorError::IllegalTransition { from, to } => {
            format!("admission transition {from:?} to {to:?} is illegal")
        }
        ExecutorError::NotRebaseSafe => "admission row is not rebase-safe".to_string(),
        ExecutorError::BoundDisagrees { claimed, computed } => {
            format!("admission bound {claimed} disagrees with the computed bound {computed}")
        }
        ExecutorError::Illegal { which, predicate } => {
            format!("admission legality gate rejected the projection: {which} ({predicate})")
        }
        ExecutorError::RegionOverBudget {
            admitted,
            projected,
            ceiling,
        } => format!(
            "admission region over budget: {admitted} admitted plus {projected} projected exceeds {ceiling}"
        ),
    }
}
fn content_digest_handle(bytes: &[u8]) -> String {
    format!("content-{:016x}", digest(bytes))
}
fn ingest_bulk(
    state: &mut ContextState,
    tool: &str,
    bytes: &[u8],
) -> Result<(ToolResultProjection, Option<String>, String, u64), String> {
    let started = Instant::now();
    let pressure = normalized_pressure(bytes.len());
    let proposal = state
        .runtime
        .policy
        .propose_bulk(tool, bytes.len(), pressure);
    if proposal.admission == crate::context_policy::governor::Admission::Quiesce {
        state.runtime.policy.abort_bulk(proposal);
        return Err("policy governor quiesced before bulk admission".to_string());
    }
    let result = ingest_bulk_committed(state, tool, bytes);
    match result {
        Ok(record) => {
            let elapsed = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            state.runtime.policy.complete_bulk(
                proposal,
                bytes,
                record.0.persisted.len(),
                normalized_pressure(record.0.persisted.len()),
                elapsed,
            );
            Ok(record)
        }
        Err(reason) => {
            state.runtime.policy.abort_bulk(proposal);
            Err(reason)
        }
    }
}

fn ingest_bulk_committed(
    state: &mut ContextState,
    tool: &str,
    bytes: &[u8],
) -> Result<(ToolResultProjection, Option<String>, String, u64), String> {
    use crate::context_ingress::{capture::CaptureSource, ingress::IngressTxn};
    let parent_version = state.checkpoint.applied;
    let effect_bytes = bytes.len() as u64;
    let bound = effect_bytes + crate::context_txn::budget::Margins::V1.commit_frame;
    let budget = crate::context_txn::budget::Budget {
        b: ADMISSION_REGION_BUDGET,
        r: ADMISSION_RECLAMATION_RESERVE,
        h: ADMISSION_HEADROOM,
    };
    let effect = crate::context_kernel::events::EventKind::OperationCommit {
        class: crate::context_kernel::events::OperationClass::AdmitIngress,
        subject: crate::context_txn::executor::SESSION_SCOPE,
        argument: effect_bytes,
    };
    sequence_admission(
        state,
        parent_version,
        bound,
        effect_bytes,
        Some(effect),
        &budget,
        bytes.len() as u64,
    )?;
    let mut txn = IngressTxn::new(bytes.len(), INGRESS_WORK_BUDGET);
    let mut sink = Sink {
        start: state.checkpoint.spine_len,
        quarantine: &mut state.runtime.quarantine,
    };
    txn.capture(CaptureSource::ToolResult, bytes)
        .map_err(|_| "context ingress capture refused")?;
    let records = txn
        .commit(&mut sink)
        .map_err(|_| "context ingress refused")?;
    let record = records
        .first()
        .ok_or_else(|| "ingress committed no records".to_string())?;
    let spine = record
        .spine
        .as_ref()
        .ok_or_else(|| "ingress committed no sanitized record".to_string())?;
    let handle = content_digest_handle(&record.sanitized);
    let payload = IngressPayload {
        handle: spine.handle.clone(),
        ranges: vec![spine.range.clone()],
        bytes: record.sanitized.clone(),
        segments: record.segments.clone(),
    };
    let projection = verdict_projection(state, tool, &payload, &handle);
    let sanitized = std::str::from_utf8(&payload.bytes).map_err(|_| "invalid sanitized result")?;
    let dropped = (projection.live != sanitized).then(|| sanitized.to_owned());
    Ok((projection, dropped, spine.handle.clone(), spine.range.end))
}
fn verdict_projection(
    state: &mut ContextState,
    tool: &str,
    payload: &IngressPayload,
    handle: &str,
) -> ToolResultProjection {
    match state
        .filters
        .verdict(tool, &payload.segments, payload.bytes.len())
    {
        RuleVerdict::PassVerbatim => {
            let verbatim = String::from_utf8_lossy(&payload.bytes).into_owned();
            ToolResultProjection {
                live: verbatim.clone(),
                persisted: verbatim,
            }
        }
        RuleVerdict::DropBulk => {
            let stub = format!(
                "CTXDROP v1 tool={tool} bytes={} handle={}\n",
                payload.bytes.len(),
                payload.handle
            );
            ToolResultProjection {
                live: stub.clone(),
                persisted: stub,
            }
        }
        RuleVerdict::Digest => {
            let digest = state.filters.digest(
                tool,
                &payload.handle,
                payload.ranges.clone(),
                &payload.bytes,
                &payload.segments,
            );
            let record = digest_record(state, tool, payload, handle, &digest);
            ToolResultProjection {
                live: String::from_utf8_lossy(&payload.bytes).into_owned(),
                persisted: record,
            }
        }
    }
}

fn normalized_pressure(bytes: usize) -> f64 {
    (bytes as f64 / BULK_RESULT_BYTES as f64).min(1.0)
}
fn digest_record(
    state: &mut ContextState,
    tool: &str,
    payload: &IngressPayload,
    handle: &str,
    digest: &crate::context_ingress::filter::Digest,
) -> String {
    let mut record = format!(
        "CTXDIGEST v1 tool={tool} bytes={} class={} rule={} vocab={} handle={handle}\n",
        payload.bytes.len(),
        digest.class.name(),
        digest.rule_version,
        digest.vocabulary_version,
    );
    let mut budget = DIGEST_SPAN_BYTES;
    let mut carried = 0usize;
    for span in digest.preserved.iter() {
        if carried >= DIGEST_SPAN_LIMIT {
            break;
        }
        let text = String::from_utf8_lossy(&payload.bytes[span.span.clone()]).into_owned();
        if text.len() > budget {
            break;
        }
        budget = budget.saturating_sub(text.len());
        carried += 1;
        record.push_str(&text);
        record.push('\n');
    }
    let elided = digest.preserved.len().saturating_sub(carried);
    if elided > 0 {
        record.push_str(&format!("preserved_spans_elided={elided}\n"));
    }
    if !digest.summary.is_empty() {
        state
            .checkpoint
            .preserved
            .push(String::from_utf8_lossy(&digest.summary).into_owned());
    }
    let floor = state.filters.rules().size_floor;
    record.push_str(&format!("floor={floor}\n"));
    if matches!(tool, "read_file" | "search_file_content") {
        record.push_str(&crate::tools::read_window::digest_re_fetch_line(floor));
        record.push('\n');
    }
    record
}

impl SessionStore {
    pub fn context_read_page(
        &self,
        range: std::ops::Range<u64>,
        limit: usize,
    ) -> Result<crate::context_store::spine::Page, String> {
        self.log()
            .map_err(|e| e.to_string())?
            .context_page(range, limit)
            .map_err(|e| e.to_string())
    }
    pub fn epoch_cache(&self) -> Result<crate::context_policy::cache::EpochCache, StoreError> {
        Ok(self.log()?.epoch_cache()?)
    }
    pub(super) fn close_ingress(
        &self,
        r: &super::ReservedRequest,
        completed: bool,
    ) -> Result<(), StoreError> {
        let runtime = self
            .ingress
            .lock()
            .map_err(|_| StoreError::Lock("ingress".into()))?
            .take();
        if !completed {
            return Ok(());
        }
        let mut log = self.log()?;
        // Text-only turns have no bulk ingress, but still need a wrap-up verdict.
        let mut runtime = match runtime {
            Some(mut runtime) => {
                runtime.policy.finish_session_window();
                runtime
            }
            None => {
                let Some(active) = log.current_request()? else {
                    return Ok(());
                };
                if active.replay || active.branch_id != r.branch_id {
                    return Ok(());
                }
                let mut runtime = Runtime::default();
                let context = log.context();
                runtime
                    .policy
                    .restore_history(
                        vec![],
                        context.epochs.clone(),
                        context.checkpoint.logical_time,
                    )
                    .map_err(|_| StoreError::Corrupt("invalid epoch history".into()))?;
                runtime
            }
        };
        let mut checkpoint = log.context().checkpoint.clone();
        let room = ADMISSION_REGION_BUDGET.saturating_sub(checkpoint.region_admitted);
        runtime
            .policy
            .wrap_up(64 << 10, room, checkpoint.mode.writable());
        use crate::context_policy::progress::TerminalOutcome;
        checkpoint.terminal = match runtime.policy.terminal_outcome() {
            Some("wrap_up") => Some(TerminalOutcome::WrapUp),
            Some("disarmed") => Some(TerminalOutcome::Disarmed),
            Some(reason) => {
                checkpoint.quiesce = Some(reason.into());
                Some(TerminalOutcome::Quiesced)
            }
            None => None,
        };
        checkpoint.terminal_fit_available = runtime.policy.terminal_fit_room();
        checkpoint.terminal_fit_saturated = runtime.policy.terminal_fit_saturated();
        checkpoint.logical_time = runtime.policy.logical_time();
        checkpoint.revision = checkpoint
            .revision
            .checked_add(1)
            .ok_or(StoreError::Stale)?;
        let refused = checkpoint.quiesce.is_some();
        log.record_context(&r.request, checkpoint)?;
        if refused {
            return Err(StoreError::Invalid(
                "context policy quiesced, refusing completion".into(),
            ));
        }
        Ok(())
    }
}

impl SessionStore {
    pub(crate) fn checkpoint_system(
        &self,
        r: &super::ReservedRequest,
        head: &super::log_file::records::Message,
    ) -> Result<(), StoreError> {
        use crate::context_policy::cache::CutTrigger;
        let ingress = self
            .ingress
            .lock()
            .map_err(|_| StoreError::Lock("ingress".into()))?;
        let mut log = self.log()?;
        let checkpoint = &log.context().checkpoint;
        if !checkpoint.mode.writable()
            || checkpoint.quiesce.is_some()
            || ingress.as_ref().is_some_and(|runtime| {
                !runtime
                    .policy
                    .checkpoint_allowed(CutTrigger::ExplicitRequest)
            })
        {
            return Err(StoreError::Invalid(
                "policy governor refused the system checkpoint".into(),
            ));
        }
        Ok(log.replace_system(&r.request, head)?)
    }
}
