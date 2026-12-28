//! The request history of one attempt: a saved prefix that is read back from disk, plus
//! the requests added since it was saved.
//!
//! Routes that write their body a record at a time never hold the history in memory. After
//! the pending requests are sealed, the attempt keeps only a pin on the saved prefix, the
//! per-record sizes the budget and admission checks need, and whatever has been added
//! since. Compaction reads the history a record at a time as well. What still needs the
//! requests as a vector (routes that serialize from memory, a changed system prompt)
//! collects them under the bounded adapter limit first.
use super::*;
use crate::context_gateway::{CallLedger, GatewayError, RequestHash};
use crate::context_kernel::security::{legal_quotes_in, SecurityError};
use crate::request_source::ReplayTarget;
use crate::request_source::RequestSource;
use crate::session::log_file::{self, AdmittedCall};
use crate::session::messages::{collect_bounded, PinnedPrefix, COLLECT_BUDGET};
use crate::session::StoreError;
use serdes_ai::core::ModelRequestPart;
use serdes_ai::models::history::{Notes, RecordFeed, RecordSource, SharedHistory, SourceError};
use std::borrow::Cow;
use std::sync::{Arc, Mutex, OnceLock};

/// What the budget and admission checks need to know about each request, kept so they do
/// not read the saved prefix again.
#[derive(Clone, Copy)]
struct Entry {
    /// Estimated bytes of the request's quoted send projection.
    quoted: usize,
    /// Estimated bytes of the unquoted request, as the memory profile reports them.
    raw: usize,
    /// How many model replies the request carries.
    replies: usize,
    tool_return: bool,
    kind: compression::Kind,
}

#[derive(Clone, Default)]
pub(super) struct Shape {
    entries: Vec<Entry>,
    /// The position in `tags` of each reply's host tags, in history order.
    replies: Vec<usize>,
    /// Each distinct tag once: a long history repeats a few of them.
    tags: Vec<send_projection::ReplyTag>,
}

impl Shape {
    pub(super) fn of(requests: &[ModelRequest]) -> Self {
        let mut shape = Self::default();
        for request in requests {
            shape.push(request);
        }
        shape
    }

    /// The sizes of requests that are already quoted for the wire, so nothing is quoted twice.
    pub(super) fn of_quoted(requests: &[ModelRequest]) -> Self {
        let mut shape = Self::default();
        for request in requests {
            shape.push_sized(request, request_budget::estimate_one_request(request));
        }
        shape
    }

    fn push(&mut self, request: &ModelRequest) {
        let sizing = send_projection::request_for_sizing(request);
        self.push_sized(request, request_budget::estimate_one_request(&sizing));
    }

    fn push_sized(&mut self, request: &ModelRequest, quoted: usize) {
        let known = self.replies.len();
        for part in &request.parts {
            if let ModelRequestPart::ModelResponse(response) = part {
                self.push_tag(send_projection::ReplyTag::of(response));
            }
        }
        self.entries.push(Entry {
            quoted,
            raw: request_budget::estimate_one_request(request),
            replies: self.replies.len() - known,
            tool_return: request
                .parts
                .iter()
                .any(|part| matches!(part, ModelRequestPart::ToolReturn(_))),
            kind: compression::Kind::of(request),
        });
    }

    fn push_tag(&mut self, tag: send_projection::ReplyTag) {
        let known = self.tags.iter().position(|seen| *seen == tag);
        self.replies.push(known.unwrap_or(self.tags.len()));
        if known.is_none() {
            self.tags.push(tag);
        }
    }

    fn pop(&mut self) {
        if let Some(entry) = self.entries.pop() {
            self.replies.truncate(self.replies.len() - entry.replies);
        }
    }

    /// The host tags of every reply, in history order.
    fn reply_tags(&self) -> impl Iterator<Item = &send_projection::ReplyTag> {
        self.replies.iter().map(|&index| &self.tags[index])
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// The estimate of the quoted send projection.
    pub(super) fn quoted_estimate(&self) -> usize {
        self.entries
            .iter()
            .fold(REQUEST_FIXED_OVERHEAD_BYTES, |bytes, entry| {
                bytes.saturating_add(entry.quoted)
            })
    }

    /// The estimate of the unquoted requests.
    pub(super) fn raw_estimate(&self) -> usize {
        self.entries
            .iter()
            .fold(REQUEST_FIXED_OVERHEAD_BYTES, |bytes, entry| {
                bytes.saturating_add(entry.raw)
            })
    }

    /// The complete outgoing estimate, tool schemas included.
    pub(super) fn total_bytes(&self, tools: &[crate::tools::ToolSpec]) -> usize {
        self.quoted_estimate()
            .saturating_add(crate::adapter::estimate_tool_schema_bytes(tools))
    }

    pub(super) fn is_reply(&self, index: usize) -> bool {
        self.entries
            .get(index)
            .is_some_and(|entry| entry.replies > 0)
    }

    pub(super) fn quoted_at(&self, index: usize) -> usize {
        self.entries[index].quoted
    }

    pub(super) fn kind(&self, index: usize) -> compression::Kind {
        self.entries[index].kind
    }

    /// Estimated bytes of the requests after `index`.
    pub(super) fn bytes_after(&self, index: usize) -> usize {
        self.entries[index + 1..]
            .iter()
            .fold(0usize, |bytes, entry| bytes.saturating_add(entry.quoted))
    }

    pub(super) fn has_tool_returns(&self) -> bool {
        self.entries.iter().any(|entry| entry.tool_return)
    }
}

/// Runs `f` on a resident history built from `requests` and writes the result back, so a
/// test keeps editing a plain vector while the code under test takes a [`History`].
#[cfg(test)]
pub(super) fn through_history<T>(
    requests: &mut Vec<ModelRequest>,
    f: impl FnOnce(&mut History) -> T,
) -> T {
    let mut history = History::resident(std::mem::take(requests));
    let out = f(&mut history);
    *requests = std::mem::take(history.requests().expect("the saved prefix is readable"));
    out
}

pub(super) struct History {
    target: Arc<OnceLock<send_projection::Origin>>,
    checked: Arc<Mutex<Option<Checked>>>,
    /// The requests saved by the last seal. A send reads them from disk and verifies them.
    origin: Option<PinnedPrefix>,
    /// Requests added since then.
    pending: Vec<ModelRequest>,
    shape: Shape,
}

impl History {
    pub(super) fn resident(requests: Vec<ModelRequest>) -> Self {
        let shape = Shape::of(&requests);
        Self {
            origin: None,
            target: Arc::default(),
            checked: Arc::default(),
            pending: requests,
            shape,
        }
    }

    /// A saved prefix plus requests that follow it. The prefix is read once, a record at a
    /// time, to learn the sizes the checks need.
    pub(super) fn saved(base: PinnedPrefix, tail: Vec<ModelRequest>) -> Result<Self, StoreError> {
        let mut shape = Shape::default();
        let mut cursor = base.records();
        while cursor.advance()? {
            shape.push(cursor.current());
        }
        for request in &tail {
            shape.push(request);
        }
        Ok(Self {
            origin: Some(base),
            target: Arc::default(),
            checked: Arc::default(),
            pending: tail,
            shape,
        })
    }

    /// A changed policy needs a checkpoint. Keep the saved conversation, including
    /// any compaction, and collect it only when the agent head must change.
    pub(super) fn refresh_system(
        &mut self,
        system: &config::AgentPrompt,
    ) -> Result<bool, StoreError> {
        let unchanged =
            |head: &str| !head.starts_with(config::AGENT_INTRO) || system.same_policy(head);
        if let Some(origin) = &self.origin {
            let mut cursor = origin.records();
            if !cursor.advance()? {
                return Ok(false);
            }
            let [ModelRequestPart::SystemPrompt(head)] = cursor.current().parts.as_slice() else {
                return Ok(false);
            };
            if head.dynamic_ref.is_some() || unchanged(&head.content) {
                return Ok(false);
            }
        }
        let Some(ModelRequestPart::SystemPrompt(head)) = self
            .requests()?
            .first_mut()
            .and_then(|request| request.parts.first_mut())
        else {
            // Direct library callers can commit turns without an agent. There is
            // no inherited permission note to replace in those histories.
            return Ok(false);
        };
        if head.dynamic_ref.is_some() || unchanged(&head.content) {
            return Ok(false);
        }
        head.content.clone_from(&system.text);
        self.reindex();
        Ok(true)
    }

    pub(super) fn push(&mut self, mut request: ModelRequest) {
        if let Some(target) = self.target.get() {
            target.tag_batch(&mut request, self.shape.len());
        }
        self.shape.push(&request);
        self.pending.push(request);
    }

    /// Takes back the newest request while it is still unsaved.
    pub(super) fn pop_pending(&mut self) {
        if self.pending.pop().is_some() {
            self.shape.pop();
        }
    }

    pub(super) fn shape(&self) -> &Shape {
        &self.shape
    }

    /// Whether the complete outgoing estimate is over the configured context budget.
    pub(super) fn over_budget(
        &self,
        tools: &[crate::tools::ToolSpec],
        context_limit: Option<u64>,
    ) -> bool {
        self.shape.total_bytes(tools) > materialization_budget(context_limit)
    }

    /// The refusal message for a history over the context budget.
    pub(super) fn exceeded_message(
        &self,
        tools: &[crate::tools::ToolSpec],
        context_limit: Option<u64>,
    ) -> String {
        let estimate = self
            .shape
            .raw_estimate()
            .saturating_add(crate::adapter::estimate_tool_schema_bytes(tools));
        request_budget::context_exceeded_total(estimate, context_limit)
    }

    /// The request at `at`, read from disk when it is part of the saved prefix.
    pub(super) fn record(&self, at: usize) -> Result<Cow<'_, ModelRequest>, StoreError> {
        self.read(at, |origin| origin.message(at))
    }

    /// [`Self::record`] for a caller that already holds the store.
    pub(super) fn record_in(
        &self,
        store: &log_file::Store,
        at: usize,
    ) -> Result<Cow<'_, ModelRequest>, log_file::StoreError> {
        self.read(at, |origin| origin.message_in(store, at))
    }

    fn read<E>(
        &self,
        at: usize,
        saved: impl FnOnce(&PinnedPrefix) -> Result<ModelRequest, E>,
    ) -> Result<Cow<'_, ModelRequest>, E> {
        match &self.origin {
            Some(origin) if at < origin.len() => saved(origin).map(Cow::Owned),
            Some(origin) => Ok(Cow::Borrowed(&self.pending[at - origin.len()])),
            None => Ok(Cow::Borrowed(&self.pending[at])),
        }
    }

    /// Continues from the messages a compaction published.
    pub(super) fn restart(&mut self, base: PinnedPrefix) -> Result<(), StoreError> {
        let target = Arc::clone(&self.target);
        *self = Self::saved(base, Vec::new())?;
        self.target = target;
        Ok(())
    }

    /// All requests as one vector, collected under the bounded adapter limit. The saved
    /// prefix is released: the history is resident from here on.
    pub(super) fn requests(&mut self) -> Result<&mut Vec<ModelRequest>, StoreError> {
        if let Some(origin) = self.origin.take() {
            let mut all = collect_bounded(&origin, COLLECT_BUDGET)?;
            all.append(&mut self.pending);
            self.pending = all;
        }
        Ok(&mut self.pending)
    }

    /// Recomputes the sizes after the vector from [`Self::requests`] was edited.
    pub(super) fn reindex(&mut self) {
        debug_assert!(self.origin.is_none(), "only a resident history is edited");
        self.shape = Shape::of(&self.pending);
    }

    /// Reply and result boundaries have already recorded every message, so the pending
    /// ones are released here and a send, or its retry, reads them back.
    pub(super) fn seal(
        &mut self,
        store: &SessionStore,
        reserved: &ReservedRequest,
    ) -> Result<u64, StoreError> {
        let epoch = store.seal_messages(reserved, self.shape.len())?;
        self.origin = Some(store.pin_messages(reserved)?);
        self.pending = Vec::new();
        Ok(epoch)
    }

    /// The requests a seal would make the send read, without saving anything.
    pub(super) fn unsealed_feed(&self) -> Arc<SavedFeed> {
        Arc::new(SavedFeed {
            target: Arc::default(),
            checked: Arc::default(),
            notes: Arc::default(),
            resume: None,
            plan: None,
            origin: self.origin.clone(),
            live: Arc::new(self.pending.clone()),
            shape: self.shape.clone(),
        })
    }

    /// The saved prefix as a feed of quoted requests, for routes that stream their body.
    pub(super) fn feed(&self) -> Arc<SavedFeed> {
        debug_assert!(self.pending.is_empty());
        Arc::new(SavedFeed {
            target: Arc::clone(&self.target),
            checked: Arc::clone(&self.checked),
            notes: Arc::default(),
            resume: None,
            plan: None,
            origin: self.origin.clone(),
            live: Arc::default(),
            shape: self.shape.clone(),
        })
    }
}

/// Requests read from a pinned prefix and then from the attempt's own, each quoted for the
/// wire as it is yielded.
pub(super) struct QuotedSource {
    pass: Option<send_projection::Pass>,
    failed: bool,
    disk: Option<DiskRead>,
    live: Arc<Vec<ModelRequest>>,
    next: usize,
    current: Option<ModelRequest>,
}

/// Reads the next saved request, verified, or `None` at the verified end of the prefix.
type DiskRead = Box<dyn FnMut() -> Result<Option<ModelRequest>, StoreError> + Send>;

impl QuotedSource {
    /// Skips the first `from` saved requests.
    fn new(pinned: Option<&PinnedPrefix>, live: Arc<Vec<ModelRequest>>, from: usize) -> Self {
        let disk = pinned.map(|pinned| {
            let mut cursor = pinned.records_from(from);
            Box::new(move || {
                Ok(if cursor.advance()? {
                    Some(cursor.take_current())
                } else {
                    None
                })
            }) as DiskRead
        });
        Self {
            pass: None,
            failed: false,
            disk,
            live,
            next: 0,
            current: None,
        }
    }
}

impl RequestSource for QuotedSource {
    type Error = StoreError;

    fn advance(&mut self) -> Result<bool, StoreError> {
        self.current = None;
        if self.failed {
            return Err(StoreError::Corrupt("failed projection".into()));
        }
        self.failed = true;
        let saved = match self.disk.as_mut() {
            Some(read) => {
                let request = read()?;
                if request.is_none() {
                    self.disk = None;
                }
                request
            }
            None => None,
        };
        let mut request = match saved {
            Some(request) => request,
            None => match self.live.get(self.next) {
                Some(request) => {
                    self.next += 1;
                    request.clone()
                }
                None => {
                    if let Some(pass) = &self.pass {
                        pass.finish()?;
                    }
                    self.failed = false;
                    return Ok(false);
                }
            },
        };
        if let Some(pass) = &mut self.pass {
            pass.apply(&mut request)?;
        }
        self.failed = false;
        send_projection::quote_in_place(&mut request);
        self.current = Some(request);
        Ok(true)
    }

    fn current(&self) -> &ModelRequest {
        self.current.as_ref().expect("a request is current")
    }
}

impl RecordSource for QuotedSource {
    fn advance(&mut self) -> Result<bool, SourceError> {
        RequestSource::advance(self).map_err(|error| SourceError(error.to_string()))
    }

    fn current(&self) -> &ModelRequest {
        RequestSource::current(self)
    }
}

/// The state of a send's checks after the last record of `pin`. The next send continues
/// from here and reads only the records added since. It holds no message content; the
/// upload still reads and authenticates every record it writes.
struct Checked {
    pin: PinnedPrefix,
    pass: send_projection::Pass,
    shape: Shape,
    audit: AuditState,
    notes: Arc<Notes>,
}

/// A pinned prefix that opens a fresh quoted pass each time, so a reissue regenerates its
/// body from the same view.
pub(super) struct SavedFeed {
    target: Arc<OnceLock<send_projection::Origin>>,
    /// Where the last send's checks stopped, shared with the history's later feeds.
    checked: Arc<Mutex<Option<Checked>>>,
    /// Where the provider's own scan stopped, valid while the checks continue.
    notes: Arc<Notes>,
    /// The end of the last send's records and the projection state there.
    resume: Option<(usize, send_projection::Pass)>,
    plan: Option<Arc<send_projection::Plan>>,
    origin: Option<PinnedPrefix>,
    live: Arc<Vec<ModelRequest>>,
    shape: Shape,
}

impl SavedFeed {
    fn source(&self) -> QuotedSource {
        let mut source = QuotedSource::new(self.origin.as_ref(), Arc::clone(&self.live), 0);
        source.pass = self.plan.as_ref().map(send_projection::Plan::pass);
        source
    }

    pub(super) fn project(
        &self,
        target: ReplayTarget,
        context: (&SessionStore, &ReservedRequest),
        contract: &str,
        audit: &mut Audit,
    ) -> Result<Arc<Self>, StoreError> {
        let (store, reserved) = context;
        let origin = send_projection::Origin::new(target.clone(), reserved);
        if self.target.get_or_init(|| origin.clone()) != &origin {
            return Err(StoreError::Stale);
        }
        let plan = send_projection::Plan::new(
            self.shape.reply_tags(),
            target,
            &format!("{}:{}", store.session_id, store.journal_id()),
            contract,
        );
        let mut feed = Self {
            target: Arc::clone(&self.target),
            checked: Arc::clone(&self.checked),
            notes: Arc::default(),
            resume: None,
            plan: Some(plan),
            origin: self.origin.clone(),
            live: Arc::clone(&self.live),
            shape: Shape::default(),
        };
        let mut source = feed.source();
        if let Some(checked) = self.take_checked(feed.plan.as_deref(), audit) {
            let from = checked.pin.len();
            source = QuotedSource::new(self.origin.as_ref(), Arc::clone(&self.live), from);
            feed.resume = Some((from, checked.pass.clone()));
            feed.notes = checked.notes;
            source.pass = Some(checked.pass);
            feed.shape = checked.shape;
            audit.resume(checked.audit);
        }
        while let Some(request) = source.next_request()? {
            feed.shape
                .push_sized(request, request_budget::estimate_one_request(request));
            audit.push(request);
        }
        if let (true, Some(pin), Some(pass), Some(state)) = (
            self.live.is_empty(),
            &self.origin,
            source.pass.take(),
            audit.state(),
        ) {
            *self.checked.lock().expect("checked mutex poisoned") = Some(Checked {
                pin: pin.clone(),
                pass,
                shape: feed.shape.clone(),
                audit: state,
                notes: Arc::clone(&feed.notes),
            });
        }
        Ok(Arc::new(feed))
    }

    /// The earlier checks, when this send would repeat them exactly.
    fn take_checked(&self, plan: Option<&send_projection::Plan>, audit: &Audit) -> Option<Checked> {
        let checked = self
            .checked
            .lock()
            .expect("checked mutex poisoned")
            .take()?;
        let same = self.origin.as_ref()?.extends(&checked.pin)
            && checked.pass.follows(plan?)
            && audit.continues(&checked.audit);
        same.then_some(checked)
    }

    /// Projects a feed for callers that already own its journal scope.
    pub(super) fn projected(
        &self,
        target: ReplayTarget,
        scope: &str,
        contract: &str,
    ) -> Result<Arc<Self>, StoreError> {
        let plan = send_projection::Plan::new(self.shape.reply_tags(), target, scope, contract);
        let mut feed = Self {
            target: Arc::clone(&self.target),
            checked: Arc::clone(&self.checked),
            notes: Arc::default(),
            resume: None,
            plan: Some(plan),
            origin: self.origin.clone(),
            live: Arc::clone(&self.live),
            shape: Shape::default(),
        };
        let mut source = feed.source();
        while let Some(request) = source.next_request()? {
            feed.shape
                .push_sized(request, request_budget::estimate_one_request(request));
        }
        Ok(Arc::new(feed))
    }

    /// Only backends that explicitly request a resident projection pay for collection.
    pub(super) fn frame(&self) -> Result<SharedHistory, StoreError> {
        if self.shape.quoted_estimate() > COLLECT_BUDGET {
            return Err(StoreError::Invalid(
                "Resident history exceeds collection bound".into(),
            ));
        }
        let mut records = Vec::with_capacity(self.shape.len());
        let mut pass = self.source();
        while RequestSource::advance(&mut pass)? {
            records.push(pass.current.take().expect("advanced record"));
        }
        Ok(SharedHistory::new(records))
    }
}

impl RecordFeed for SavedFeed {
    fn open(&self) -> Result<Box<dyn RecordSource>, SourceError> {
        Ok(Box::new(self.source()))
    }

    /// The replay projection depends on every earlier record, so a pass can start only
    /// where its state was kept: after the last send's records, or at the end.
    fn open_at(&self, at: usize) -> Result<Option<Box<dyn RecordSource>>, SourceError> {
        if at >= self.shape.len() {
            return Ok(Some(Box::new(QuotedSource::new(None, Arc::default(), 0))));
        }
        let Some((_, pass)) = self.resume.as_ref().filter(|(from, _)| *from == at) else {
            return Ok(None);
        };
        let mut source = QuotedSource::new(self.origin.as_ref(), Arc::clone(&self.live), at);
        source.pass = Some(pass.clone());
        Ok(Some(Box::new(source)))
    }

    fn notes(&self) -> Option<&Notes> {
        Some(&self.notes)
    }
}

/// The checks and hashes a send needs over its quoted requests, gathered in one pass so a
/// saved prefix is read once for all of them.
pub(super) struct Audit {
    contract: String,
    quotes: Result<(), SecurityError>,
    calls: Result<Arc<CallLedger>, GatewayError>,
    hash: Result<RequestHash, GatewayError>,
    len: usize,
    epoch: u64,
    /// The resumed branch's last reply and how many requests were sent for it.
    resumed: Option<(usize, AdmittedCall)>,
    /// The hash of those requests and the request that follows them.
    replayed: Option<(String, ModelRequest)>,
}

/// An [`Audit`] that has found nothing wrong so far.
struct AuditState {
    contract: String,
    epoch: u64,
    calls: Arc<CallLedger>,
    hash: RequestHash,
    len: usize,
}

impl Audit {
    /// Whether `state` was built for the same hash. A resumed branch's reply has to be
    /// found in the history itself, so that audit reads everything.
    fn continues(&self, state: &AuditState) -> bool {
        self.resumed.is_none() && self.epoch == state.epoch && self.contract == state.contract
    }

    fn resume(&mut self, state: AuditState) {
        self.calls = Ok(state.calls);
        self.hash = Ok(state.hash);
        self.len = state.len;
    }

    fn state(&self) -> Option<AuditState> {
        self.quotes.as_ref().ok()?;
        Some(AuditState {
            contract: self.contract.clone(),
            epoch: self.epoch,
            calls: Arc::clone(self.calls.as_ref().ok()?),
            hash: self.hash.as_ref().ok()?.clone(),
            len: self.len,
        })
    }

    pub(super) fn new(
        contract_hash: &str,
        epoch: u64,
        resumed: Option<(usize, AdmittedCall)>,
    ) -> Self {
        Self {
            contract: contract_hash.to_owned(),
            quotes: Ok(()),
            calls: Ok(Arc::default()),
            hash: RequestHash::new(contract_hash, epoch),
            len: 0,
            epoch,
            resumed,
            replayed: None,
        }
    }

    pub(super) fn push(&mut self, request: &ModelRequest) {
        if let (Some((sent, _)), Ok(hash)) = (&self.resumed, &self.hash) {
            if *sent == self.len {
                self.replayed = Some((hash.digest(), request.clone()));
            }
        }
        self.len += 1;
        if self.quotes.is_ok() {
            self.quotes = legal_quotes_in(request);
        }
        if let Err(error) = self
            .calls
            .as_mut()
            .map_or(Ok(()), |c| Arc::make_mut(c).push(request))
        {
            self.calls = Err(error);
        }
        if let Err(error) = self.hash.as_mut().map_or(Ok(()), |h| h.push(request)) {
            self.hash = Err(error);
        }
    }

    pub(super) fn quotes(&self) -> Result<(), SecurityError> {
        self.quotes.clone()
    }

    pub(super) fn calls(&self) -> Result<(), GatewayError> {
        self.calls.as_ref().map_err(Clone::clone)?.finish()
    }

    pub(super) fn request_hash(&self) -> Result<String, GatewayError> {
        self.hash
            .as_ref()
            .map(RequestHash::digest)
            .map_err(Clone::clone)
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The resumed call's index and record, with the reply this history replays for it,
    /// when the requests before that reply are the ones the call was sent.
    pub(super) fn resumed(&self) -> Option<(usize, &AdmittedCall, &ModelRequest)> {
        let (sent, call) = self.resumed.as_ref()?;
        let (hash, reply) = self.replayed.as_ref()?;
        (*hash == call.request_hash).then_some((*sent, call, reply))
    }
}

/// The history one send reads: resident and already quoted, or saved and quoted as read.
pub(super) enum SendView<'a> {
    Resident(&'a SharedHistory),
    Saved(&'a Arc<SavedFeed>),
}

impl SendView<'_> {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Resident(history) => history.len(),
            Self::Saved(feed) => feed.shape.len(),
        }
    }

    pub(super) fn shape(&self) -> Cow<'_, Shape> {
        match self {
            Self::Resident(history) => Cow::Owned(Shape::of_quoted(history)),
            Self::Saved(feed) => Cow::Borrowed(&feed.shape),
        }
    }

    /// Runs `audit` over the quoted requests. A saved prefix is read and authenticated as
    /// the pass advances.
    pub(super) fn audit(&self, audit: &mut Audit) -> Result<(), StoreError> {
        match self {
            Self::Resident(history) => history.iter().for_each(|request| audit.push(request)),
            Self::Saved(feed) => {
                let mut source = feed.source();
                while let Some(request) = source.next_request()? {
                    audit.push(request);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serdes_ai::models::history::scan;

    fn prompts(count: usize) -> Vec<ModelRequest> {
        (0..count)
            .map(|index| {
                crate::adapter::user_request(&format!("prompt {index} {}", "x".repeat(64)))
            })
            .collect()
    }

    fn tagged_reply(contract: &str) -> ModelRequest {
        let mut response = serdes_ai::core::ModelResponse::text("answer");
        response.vendor_details = Some(serde_json::json!({ "host_render_contract": contract }));
        let mut request = ModelRequest::new();
        request
            .parts
            .push(ModelRequestPart::ModelResponse(response.into()));
        request
    }

    #[test]
    fn a_shape_keeps_each_distinct_reply_tag_once_and_in_order() {
        let mut requests = prompts(1);
        requests.extend(["a", "a", "b", "a"].map(tagged_reply));
        let mut shape = Shape::of(&requests);
        let matches = |shape: &Shape, contracts: &[&str]| {
            let wanted = contracts
                .iter()
                .map(|contract| Shape::of(&[tagged_reply(contract)]).tags.remove(0));
            shape.reply_tags().cloned().eq(wanted)
        };
        assert_eq!(shape.tags.len(), 2);
        assert!(!shape.is_reply(0));
        assert!(shape.is_reply(4));
        assert!(matches(&shape, &["a", "a", "b", "a"]));
        shape.pop();
        assert!(matches(&shape, &["a", "a", "b"]));
    }

    /// Admits one tool round with a 100 KiB result and adds its messages to `history`.
    fn large_round(
        store: &SessionStore,
        reserved: &ReservedRequest,
        history: &mut History,
        id: &str,
    ) {
        use crate::log_fixture::Fixture;
        let mut reply = LlmResult {
            thinking: String::new(),
            continuation: None,
            text: String::new(),
            calls: vec![crate::adapter::ToolCall {
                id: id.into(),
                name: "read_file".into(),
                args_json: "{}".into(),
            }],
            usage: Default::default(),
            finish_reason: None,
        };
        store.admit(reserved, &mut reply).unwrap();
        history.push(crate::adapter::assistant_request(&reply));
        let call = crate::session::ToolCallRecord {
            id: id.into(),
            name: "read_file".into(),
            args: "{}".into(),
            ok: true,
            refused: false,
            result: "digest".into(),
            result_live: "x".repeat(100 * 1024),
        };
        let message = store.complete_tool_message(reserved, &call, None).unwrap();
        history.push(message);
    }

    #[test]
    fn a_later_send_checks_only_the_added_records_and_agrees_with_a_full_check() {
        let (_cwd, store, reserved) = crate::agent::over_limit_tests::recovery_store("checked");
        store
            .log()
            .unwrap()
            .bind_root_system(&reserved.request, || {
                crate::adapter::system_request("instructions")
            })
            .unwrap();
        let target = ReplayTarget::new("provider", "api", "endpoint", "model", "codec");
        let check = |history: &History, contract: &str| {
            let mut audit = Audit::new(contract, 1, None);
            let before = store.io().payload_read_bytes;
            let feed = history
                .feed()
                .project(target.clone(), (&store, &reserved), contract, &mut audit)
                .unwrap();
            let read = store.io().payload_read_bytes - before;
            audit.quotes().unwrap();
            audit.calls().unwrap();
            let shape = &feed.shape;
            let sizes = (shape.len(), shape.quoted_estimate(), shape.raw_estimate());
            // A provider that scans the history before writing it continues the same way.
            let before = store.io().payload_read_bytes;
            let seen = scan(feed.as_ref(), |seen: &mut Vec<String>, request| {
                seen.push(serde_json::to_string(request).unwrap());
                Ok::<_, SourceError>(())
            })
            .unwrap();
            let scanned = store.io().payload_read_bytes - before;
            assert_eq!(*seen, texts(feed.open().unwrap().as_mut()).unwrap());
            (read, scanned, (audit.request_hash().unwrap(), sizes))
        };
        let mut history =
            History::saved(store.pin_messages(&reserved).unwrap(), Vec::new()).unwrap();
        check(&history, "contract");
        let mut reads = Vec::new();
        let mut scans = Vec::new();
        for n in 0..8 {
            large_round(&store, &reserved, &mut history, &format!("tool{n}"));
            history.seal(&store, &reserved).unwrap();
            let (read, scanned, continued) = check(&history, "contract");
            let fresh = History::saved(store.pin_messages(&reserved).unwrap(), Vec::new()).unwrap();
            assert_eq!(continued, check(&fresh, "contract").2, "round {n}");
            reads.push(read);
            scans.push(scanned);
        }
        // Early rounds are still in the frame cache. After that each check reads one round.
        for read in &reads[4..] {
            assert!((100 * 1024..150 * 1024).contains(read), "{reads:?}");
        }
        assert!(scans.iter().all(|read| *read < 150 * 1024), "{scans:?}");
        let (repeated, scanned, _) = check(&history, "contract");
        assert_eq!((repeated, scanned), (0, 0), "a retry adds nothing to check");
        let (changed, scanned, _) = check(&history, "another contract");
        assert!(
            changed > 300 * 1024 && scanned > 300 * 1024,
            "a new contract checks everything again"
        );
    }

    fn texts(source: &mut dyn RecordSource) -> Result<Vec<String>, SourceError> {
        let mut seen = Vec::new();
        while source.advance()? {
            seen.push(serde_json::to_string(source.current()).unwrap());
        }
        Ok(seen)
    }

    #[test]
    fn a_feed_regenerates_the_same_requests_and_stops_at_a_damaged_record() {
        let (_cwd, store, reserved) = crate::agent::over_limit_tests::recovery_store("feed-damage");
        use crate::log_fixture::Fixture;
        store
            .log()
            .unwrap()
            .bind_root_system(&reserved.request, || {
                crate::adapter::system_request("instructions")
            })
            .unwrap();
        // The third message alone exceeds the 256 KiB cache, so each pass reads it from disk.
        let mut round = super::super::over_limit_tests::compactable_round();
        round.assistant = "x".repeat(256 * 1024 + 1);
        store.publish(&reserved, &[round]).unwrap();
        let base = store.pin_messages(&reserved).unwrap();
        let offsets = store
            .log()
            .unwrap()
            .history(&reserved.request)
            .unwrap()
            .offsets()
            .to_vec();
        assert_eq!(offsets.len(), 3);
        let history = History::saved(base, prompts(2)).unwrap();
        let feed = history.unsealed_feed();

        let first = texts(feed.open().unwrap().as_mut()).unwrap();
        let again = texts(feed.open().unwrap().as_mut()).unwrap();
        assert_eq!(first.len(), 5);
        assert_eq!(first, again, "a reissue reads the same pinned view");

        let pack = store.session_dir.with_extension("0001.log");
        let original = std::fs::read(&pack).unwrap();
        let damage = |index: usize| {
            let mut bytes = original.clone();
            bytes[offsets[index].get() as usize + 28] ^= 0x40;
            std::fs::write(&pack, bytes).unwrap();
        };
        damage(0);
        let replay = texts(feed.open().unwrap().as_mut()).unwrap();
        assert_eq!(
            first, replay,
            "the pinned message keeps its authenticated bytes"
        );

        damage(2);
        // A failed record must not turn into a verified end when the pass is retried.
        let mut limited = feed.source();
        assert!(RequestSource::advance(&mut limited).unwrap());
        assert!(RequestSource::advance(&mut limited).unwrap());
        for _ in 0..2 {
            assert!(matches!(
                RequestSource::advance(&mut limited),
                Err(StoreError::Corrupt(_))
            ));
        }

        let mut source = feed.open().unwrap();
        let mut released = 0;
        let failure = loop {
            match source.advance() {
                Ok(true) => released += 1,
                Ok(false) => panic!("a damaged record ended the pass as if it were complete"),
                Err(error) => break error,
            }
        };
        assert_eq!(
            released, 2,
            "nothing at or after the damaged record is yielded"
        );
        assert!(
            source.advance().is_err(),
            "the source stays failed: {failure}"
        );
    }
}
