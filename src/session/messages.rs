//! A generation and authenticated message positions pin the selected history.
//! Hold the mutex for one positional read, never during provider transport.
use super::*;
use log_file::{records::Message, Offset};
pub(crate) const COLLECT_BUDGET: usize = 128 << 20;

#[derive(Clone)]
pub(crate) struct PinnedPrefix {
    store: Arc<Mutex<Store>>,
    generation: u64,
    offsets: Arc<[Offset]>,
    encoded_bytes: usize,
}
impl SessionStore {
    pub(crate) fn pin_messages(&self, r: &ReservedRequest) -> Result<PinnedPrefix, StoreError> {
        let log = self.log()?;
        let (offsets, encoded_bytes) = log.history(&r.request)?.into_pin();
        Ok(PinnedPrefix {
            store: self.inner.clone(),
            generation: log.generation(),
            offsets: offsets.into(),
            encoded_bytes,
        })
    }
    pub(crate) fn seal_messages(&self, r: &ReservedRequest, len: usize) -> Result<u64, StoreError> {
        let mut log = self.log()?;
        if log.history(&r.request)?.offsets().len() != len {
            return Err(StoreError::Stale);
        }
        Ok(log.start_epoch(&r.request)?)
    }
    pub(crate) fn promote(
        &self,
        r: &ReservedRequest,
        seed: impl log_file::SeedMessages,
        trigger: crate::context_policy::cache::CutTrigger,
    ) -> Result<ReservedRequest, StoreError> {
        let next = self.log()?.promote(
            &r.request,
            seed,
            log_file::SeedCarry {
                trigger,
                ..Default::default()
            },
        )?;
        Ok(ReservedRequest::new(next, Vec::new()))
    }
}
impl PinnedPrefix {
    pub(crate) fn len(&self) -> usize {
        self.offsets.len()
    }
    pub(crate) fn message(&self, at: usize) -> Result<Message, StoreError> {
        let log = self
            .store
            .lock()
            .map_err(|_| StoreError::Lock("store mutex poisoned".into()))?;
        Ok(self.message_in(&log, at)?)
    }
    /// [Self::message] for a caller that already holds the store.
    pub(crate) fn message_in(
        &self,
        log: &Store,
        at: usize,
    ) -> Result<Message, log_file::StoreError> {
        log.pinned_message(self.generation, self.offsets[at])
    }
    pub(crate) fn records(&self) -> Cursor {
        self.records_from(0)
    }
    /// The records after the first `next`.
    pub(crate) fn records_from(&self, next: usize) -> Cursor {
        Cursor {
            pin: self.clone(),
            next,
            current: None,
        }
    }
    /// Whether this view is `earlier` with zero or more records added after it.
    pub(crate) fn extends(&self, earlier: &Self) -> bool {
        Arc::ptr_eq(&self.store, &earlier.store)
            && self.generation == earlier.generation
            && self.offsets.starts_with(&earlier.offsets)
    }
}
pub(crate) struct Cursor {
    pin: PinnedPrefix,
    next: usize,
    current: Option<Message>,
}
impl Cursor {
    pub(crate) fn advance(&mut self) -> Result<bool, StoreError> {
        self.current = None;
        if self.next == self.pin.len() {
            return Ok(false);
        }
        self.current = Some(self.pin.message(self.next)?);
        self.next += 1;
        Ok(true)
    }
    pub(crate) fn current(&self) -> &Message {
        self.current.as_ref().expect("advanced cursor")
    }
    pub(crate) fn take_current(&mut self) -> Message {
        self.current.take().expect("advanced cursor")
    }
}
pub(crate) fn collect_bounded(
    pin: &PinnedPrefix,
    budget: usize,
) -> Result<Vec<Message>, StoreError> {
    let charge = pin.encoded_bytes.saturating_add(
        pin.offsets
            .len()
            .saturating_mul(std::mem::size_of::<Message>()),
    );
    if charge > budget {
        return Err(StoreError::Invalid(format!(
            "request history needs about {charge} bytes, over the {budget} byte collection bound"
        )));
    }
    let mut result = Vec::with_capacity(pin.offsets.len());
    let mut cursor = pin.records();
    while cursor.advance()? {
        result.push(cursor.take_current());
    }
    Ok(result)
}
