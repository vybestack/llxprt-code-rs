//! The request history of one attempt: a saved prefix that is read back from disk, plus
//! the requests added since it was saved.
//!
//! Routes that write their body a record at a time never hold the history in memory. After
//! the pending requests are sealed, the attempt keeps only a pin on the saved prefix, the
//! per-record sizes the budget and admission checks need, and whatever has been added
//! since. Everything else that needs the requests as a vector (compaction, routes that
//! still serialize from memory) collects them under the bounded adapter limit first.
use super::*;
use crate::request_source::ReplayTarget;
use crate::request_source::{RequestSource, SliceSource};
use crate::session::prefix::{collect_bounded, PinnedPrefix, COLLECT_BUDGET};
use crate::session::StoreError;
use serdes_ai::core::ModelRequestPart;
use serdes_ai::models::history::{RecordFeed, RecordSource, SharedHistory, SourceError};
use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

/// What the budget and admission checks need to know about each request, kept so they do
/// not read the saved prefix again.
#[derive(Clone, Copy)]
struct Entry {
    /// Estimated bytes of the request's quoted send projection.
    quoted: usize,
    /// Estimated bytes of the unquoted request, as the memory profile reports them.
    raw: usize,
    /// The request carries a model reply.
    reply: bool,
    tool_return: bool,
}

#[derive(Clone, Default)]
pub(super) struct Shape {
    entries: Vec<Entry>,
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
        let has = |wanted: fn(&ModelRequestPart) -> bool| request.parts.iter().any(wanted);
        self.entries.push(Entry {
            quoted,
            raw: request_budget::estimate_one_request(request),
            reply: has(|part| matches!(part, ModelRequestPart::ModelResponse(_))),
            tool_return: has(|part| matches!(part, ModelRequestPart::ToolReturn(_))),
        });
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
        self.entries.get(index).is_some_and(|entry| entry.reply)
    }

    pub(super) fn quoted_at(&self, index: usize) -> usize {
        self.entries[index].quoted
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
    *requests = std::mem::take(
        history
            .requests()
            .expect("a resident history has no prefix to read"),
    );
    out
}

pub(super) struct History {
    target: Arc<OnceLock<send_projection::Origin>>,
    /// The newest pin, which appends continue from.
    base: Option<PinnedPrefix>,
    /// The prefix the attempt started from. A send reads it from disk and verifies it.
    origin: Option<PinnedPrefix>,
    /// Requests sealed since `origin`, kept as built. A saved record cannot say whether a
    /// raw-text tool argument was text or a JSON string, so a send reads this attempt's own
    /// requests from here, as the in-memory path did.
    kept: Arc<Vec<ModelRequest>>,
    pending: Vec<ModelRequest>,
    shape: Shape,
}

impl History {
    pub(super) fn resident(requests: Vec<ModelRequest>) -> Self {
        let shape = Shape::of(&requests);
        Self {
            base: None,
            origin: None,
            target: Arc::default(),
            kept: Arc::default(),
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
            origin: Some(base.clone()),
            base: Some(base),
            target: Arc::default(),
            kept: Arc::default(),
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
        if let Some(base) = &self.base {
            let mut cursor = base.records();
            if cursor.advance()?
                && matches!(cursor.current().parts.as_slice(),
                [ModelRequestPart::SystemPrompt(p)] if system.same_policy(&p.content))
            {
                return Ok(false);
            }
        }
        let Some(ModelRequestPart::SystemPrompt(head)) = self
            .requests()?
            .first_mut()
            .and_then(|request| request.parts.first_mut())
        else {
            return Err(StoreError::Corrupt("missing agent system prompt".into()));
        };
        if system.same_policy(&head.content) {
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
            self.shape.entries.pop();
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

    /// All requests as one vector, collected under the bounded adapter limit. The saved
    /// prefix is released: the history is resident from here on.
    pub(super) fn requests(&mut self) -> Result<&mut Vec<ModelRequest>, StoreError> {
        if self.base.take().is_some() {
            let mut all = match self.origin.take() {
                Some(origin) => collect_bounded(&origin, COLLECT_BUDGET)?,
                None => Vec::new(),
            };
            all.extend(std::mem::take(&mut self.kept).iter().cloned());
            all.append(&mut self.pending);
            self.pending = all;
        }
        Ok(&mut self.pending)
    }

    /// Recomputes the sizes after the vector from [`Self::requests`] was edited.
    pub(super) fn reindex(&mut self) {
        debug_assert!(self.base.is_none(), "only a resident history is edited");
        self.shape = Shape::of(&self.pending);
    }

    /// Saves everything the attempt holds as the branch's prefix and keeps only a pin on it.
    ///
    /// A checkpoint, or a history that is resident because it was collected, proves its
    /// bytes against the saved prefix and seals from the first change. Otherwise only the
    /// requests added since the pin are sealed.
    pub(super) fn seal(
        &mut self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        trigger: Option<crate::context_policy::cache::CutTrigger>,
    ) -> Result<u64, StoreError> {
        let epoch = if trigger.is_some() || self.base.is_none() {
            let epoch = store.record_request_prefix(reserved, &self.pending, trigger)?;
            self.base = Some(
                store
                    .pin_current_prefix(&reserved.branch_id)?
                    .expect("a saved prefix has a head"),
            );
            self.origin = None;
            self.kept = Arc::new(std::mem::take(&mut self.pending));
            epoch
        } else {
            let (epoch, pinned) =
                store.append_request_prefix(reserved, self.base.as_ref(), &self.pending)?;
            self.base = Some(pinned);
            Arc::make_mut(&mut self.kept).append(&mut self.pending);
            epoch
        };
        Ok(epoch)
    }

    /// The requests a seal would make the send read, without saving anything.
    pub(super) fn unsealed_feed(&self) -> Arc<SavedFeed> {
        Arc::new(SavedFeed {
            target: Arc::default(),
            plan: None,
            origin: self.base.clone(),
            live: Arc::new(self.pending.clone()),
            shape: self.shape.clone(),
        })
    }

    /// The saved prefix as a feed of quoted requests, for routes that stream their body.
    pub(super) fn feed(&self) -> Arc<SavedFeed> {
        assert!(
            self.base.is_some(),
            "the history was sealed before it was sent"
        );
        debug_assert!(self.pending.is_empty());
        Arc::new(SavedFeed {
            target: Arc::clone(&self.target),
            plan: None,
            origin: self.origin.clone(),
            live: Arc::clone(&self.kept),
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
    fn new(pinned: Option<&PinnedPrefix>, live: Arc<Vec<ModelRequest>>) -> Self {
        let disk = pinned.map(|pinned| {
            let mut cursor = pinned.records();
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

/// A pinned prefix that opens a fresh quoted pass each time, so a reissue regenerates its
/// body from the same view.
pub(super) struct SavedFeed {
    target: Arc<OnceLock<send_projection::Origin>>,
    plan: Option<Arc<send_projection::Plan>>,
    origin: Option<PinnedPrefix>,
    live: Arc<Vec<ModelRequest>>,
    shape: Shape,
}

impl SavedFeed {
    fn source(&self) -> QuotedSource {
        let mut source = QuotedSource::new(self.origin.as_ref(), Arc::clone(&self.live));
        source.pass = self.plan.as_ref().map(send_projection::Plan::pass);
        source
    }

    pub(super) fn project(
        &self,
        target: ReplayTarget,
        context: (&SessionStore, &ReservedRequest),
        contract: &str,
    ) -> Result<Arc<Self>, StoreError> {
        let (store, reserved) = context;
        let origin = send_projection::Origin::new(target.clone(), reserved);
        if self.target.get_or_init(|| origin.clone()) != &origin {
            return Err(StoreError::Stale);
        }
        self.projected(
            target,
            &format!("{}:{}", store.session_id, store.journal_id()),
            contract,
        )
    }

    /// The feed as `target` would read it; `scope` names the session journal.
    pub(super) fn projected(
        &self,
        target: ReplayTarget,
        scope: &str,
        contract: &str,
    ) -> Result<Arc<Self>, StoreError> {
        let plan = send_projection::Plan::scan(&mut self.source(), target, scope, contract)?;
        let mut feed = Self {
            target: Arc::clone(&self.target),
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

    /// WebSocket sends one frame; reject an oversized resident projection before collection.
    pub(super) fn frame(&self) -> Result<SharedHistory, StoreError> {
        if self.shape.quoted_estimate() > COLLECT_BUDGET {
            return Err(StoreError::Invalid(
                "WebSocket history exceeds collection bound".into(),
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
}

/// The first `count` requests of a source.
pub(super) struct Take<S> {
    inner: S,
    left: usize,
}

impl<S: RequestSource> Take<S> {
    pub(super) fn new(inner: S, count: usize) -> Self {
        Self { inner, left: count }
    }
}

impl<S: RequestSource> RequestSource for Take<S> {
    type Error = S::Error;

    fn advance(&mut self) -> Result<bool, Self::Error> {
        if self.left == 0 {
            return Ok(false);
        }
        let advanced = self.inner.advance()?;
        self.left -= 1;
        Ok(advanced)
    }

    fn current(&self) -> &ModelRequest {
        self.inner.current()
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

    /// A fresh pass over the quoted requests. A saved prefix is read and authenticated as
    /// the pass advances.
    pub(super) fn source(&self) -> Box<dyn RequestSource<Error = StoreError> + '_> {
        match self {
            Self::Resident(history) => Box::new(SliceSource::with_error(history)),
            Self::Saved(feed) => Box::new(feed.source()),
        }
    }

    /// The quoted request at `index`.
    pub(super) fn request_at(&self, index: usize) -> Result<ModelRequest, StoreError> {
        let mut source = self.source();
        for _ in 0..=index {
            if !source.advance()? {
                return Err(StoreError::Corrupt("request history ended early".into()));
            }
        }
        Ok(source.current().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompts(count: usize) -> Vec<ModelRequest> {
        (0..count)
            .map(|index| {
                crate::adapter::user_request(&format!("prompt {index} {}", "x".repeat(64)))
            })
            .collect()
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
        let saved = prompts(4);
        store
            .record_request_prefix(&reserved, &saved, None)
            .unwrap();
        let base = store
            .pin_current_prefix(&reserved.branch_id)
            .unwrap()
            .unwrap();
        let tail = vec![crate::adapter::user_request("unsaved tail")];
        let mut history = History::saved(base, tail).unwrap();
        history.seal(&store, &reserved, None).unwrap();
        let feed = history.feed();

        let first = texts(feed.open().unwrap().as_mut()).unwrap();
        let again = texts(feed.open().unwrap().as_mut()).unwrap();
        assert_eq!(first.len(), 5);
        assert_eq!(first, again, "a reissue reads the same pinned view");

        // Damage the third record after the view was pinned and preflight read it.
        let pack = store
            .session_dir
            .join("context/committed/prefix-data-0.bin");
        let mut bytes = std::fs::read(&pack).unwrap();
        let each = bytes.len() / 4;
        bytes[each * 2 + 75] ^= 0x40;
        std::fs::write(&pack, bytes).unwrap();
        // Failure on the last requested record must not turn into a verified end.
        let mut limited = Take::new(feed.source(), 3);
        assert!(limited.advance().unwrap());
        assert!(limited.advance().unwrap());
        for _ in 0..2 {
            assert!(matches!(limited.advance(), Err(StoreError::Corrupt(_))));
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
