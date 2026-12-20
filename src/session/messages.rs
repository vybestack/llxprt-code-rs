//! A generation and authenticated message positions pin the selected history.
//! Hold the mutex for one positional read, never during provider transport.
use super::*;
use session_log::{Offset, records::Message};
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
        seed: Vec<Message>,
        trigger: crate::context_policy::cache::CutTrigger,
    ) -> Result<ReservedRequest, StoreError> {
        let next = self.log()?.promote(
            &r.request,
            seed,
            session_log::SeedCarry {
                trigger,
                ..Default::default()
            },
        )?;
        Ok(ReservedRequest::new(next, Vec::new()))
    }
}
impl PinnedPrefix {
    pub(crate) fn records(&self) -> Cursor {
        Cursor {
            pin: self.clone(),
            next: 0,
            current: None,
        }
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
        let Some(&offset) = self.pin.offsets.get(self.next) else {
            return Ok(false);
        };
        let log = self
            .pin
            .store
            .lock()
            .map_err(|_| StoreError::Lock("store mutex poisoned".into()))?;
        self.current = Some(log.pinned_message(self.pin.generation, offset)?);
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
