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
    system: Option<Message>,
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
            system: None,
        })
    }
    pub(crate) fn seal_messages(&self, r: &ReservedRequest, len: usize) -> Result<u64, StoreError> {
        let mut log = self.log()?;
        let history = log.history(&r.request)?;
        let stored = history.offsets().len();
        let projected_system = stored.checked_add(1) == Some(len)
            && history.cursor().next().transpose()?.is_some_and(|m| {
                matches!(
                    m.parts.first(),
                    Some(serdes_ai::core::ModelRequestPart::UserPrompt(_))
                )
            });
        if stored != len && !projected_system {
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
    // Library callers can reserve before constructing their agent. Only supply
    // a system message when the pinned lineage starts with a bare user prompt.
    pub(crate) fn with_system(
        mut self,
        system: impl FnOnce() -> Message,
    ) -> Result<Self, StoreError> {
        let mut cursor = self.records();
        if cursor.advance()?
            && matches!(
                cursor.current().parts.first(),
                Some(serdes_ai::core::ModelRequestPart::UserPrompt(_))
            )
        {
            let message = system();
            self.encoded_bytes = self.encoded_bytes.saturating_add(
                serde_json::to_vec(&message)
                    .map_err(|e| StoreError::Invalid(e.to_string()))?
                    .len(),
            );
            self.system = Some(message);
        }
        Ok(self)
    }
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
        if self.next == 0 && self.pin.system.is_some() {
            self.current = self.pin.system.clone();
            self.next += 1;
            return Ok(true);
        }
        let index = self.next - usize::from(self.pin.system.is_some());
        let Some(&offset) = self.pin.offsets.get(index) else {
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
