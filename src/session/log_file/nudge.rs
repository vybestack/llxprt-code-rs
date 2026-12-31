//! Format 20. The turn writer, not the pipe reader, publishes user input.
//! A torn input/message pair can be inspected but cannot authorize a send.
use super::{
    records::*,
    store::{Batch, Result},
    RecordKind, Request, Store, StoreError,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub(crate) const MARKER: &str = "user-nudge-v1";
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub id: String,
    pub nudge: String,
}
impl Input {
    pub fn valid(&self) -> bool {
        (1..=128).contains(&self.id.len())
            && self
                .id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
            && !self.nudge.trim().is_empty()
            && self.nudge.len() <= 8192
    }
    pub(crate) fn message(&self) -> Message {
        let mut m = crate::session::conversation::user_request(&self.nudge);
        m.kind = MARKER.into();
        m
    }
}
#[derive(Serialize, Deserialize)]
pub(super) enum RecordV1 {
    Incorporate(Input),
    TooLate(Input),
}
impl Payload for RecordV1 {
    const KIND: RecordKind = RecordKind::Nudge;
    const LIMIT: usize = 64 * 1024;
    fn validate(&self) -> std::result::Result<(), PayloadError> {
        let (Self::Incorporate(i) | Self::TooLate(i)) = self;
        i.valid()
            .then_some(())
            .ok_or(PayloadError::Limit(Self::KIND))
    }
}
/// Bounded per attempt. Carry the ID set and the exact next-send batch over a cut.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Ledger {
    seen: BTreeSet<String>,
    pub pending: Vec<String>,
    #[serde(skip)]
    pub expected: Option<String>,
}
impl Ledger {
    pub fn empty(&self) -> bool {
        self.seen.is_empty()
    }
    pub fn record(&mut self, record: RecordV1, ready: bool) -> Result<()> {
        let input = match record {
            RecordV1::Incorporate(i) => {
                if !ready || self.pending.len() >= 8 {
                    return Err(StoreError::Transition);
                }
                self.expected = Some(i.nudge.clone());
                self.pending.push(i.id.clone());
                i
            }
            RecordV1::TooLate(i) => i,
        };
        if self.seen.len() >= 64 || !self.seen.insert(input.id) {
            return Err(StoreError::Transition);
        }
        Ok(())
    }
    pub fn message(&mut self, m: &Message) -> Result<()> {
        if let Some(text) = self.expected.take() {
            let [serdes_ai::core::ModelRequestPart::UserPrompt(p)] = m.parts.as_slice() else {
                return Err(StoreError::Transition);
            };
            if m.kind != MARKER || p.content.as_text() != Some(text.as_str()) {
                return Err(StoreError::Transition);
            }
        } else if m.kind == MARKER {
            return Err(StoreError::Transition);
        }
        Ok(())
    }
}
impl Store {
    /// An admitted terminal answer recovered after a crash needs only local
    /// finalization. Its attempt already owns the IDs in the durable ledger.
    pub(crate) fn accepts_nudges(&self) -> bool {
        self.version() == crate::session::NUDGE_STORE_VERSION
            && self
                .active
                .as_ref()
                .is_some_and(|turn| !turn.has_admitted_answer())
    }

    pub(crate) fn record_inputs(
        &mut self,
        r: &Request,
        inputs: &[Input],
        messages: Option<&[Message]>,
    ) -> Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let turn = self.current(r)?;
        let mut batch = Batch::new(&self.log, Some(turn.tip));
        for (i, input) in inputs.iter().enumerate() {
            if let Some(messages) = messages {
                batch.push(&RecordV1::Incorporate(input.clone()))?;
                batch.push(&messages[i])?;
            } else {
                batch.push(&RecordV1::TooLate(input.clone()))?;
            }
        }
        self.commit_turn(turn.clone(), batch, 0, true)
    }
    /// Inspect the latest attempt, including failed or interrupted deliveries. No resend.
    pub fn latest_nudges(&self) -> Result<Vec<Delivery>> {
        match self.latest_start()? {
            Some(start) => Ok(self.project(start, false)?.nudges),
            None => Ok(vec![]),
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Unsent,
    TooLate,
    Unknown,
    Sent,
}
pub struct Delivery {
    pub input: Input,
    pub status: Status,
    pub intent: Option<String>,
}
impl Delivery {
    pub(super) fn from_record(record: RecordV1) -> Self {
        let (input, status) = match record {
            RecordV1::TooLate(i) => (i, Status::TooLate),
            RecordV1::Incorporate(i) => (i, Status::Unsent),
        };
        Self {
            input,
            status,
            intent: None,
        }
    }
    pub(super) fn link(items: &mut [Self], send: &SendIntent) -> Result<()> {
        for id in &send.nudge_ids {
            let item = items
                .iter_mut()
                .find(|i| i.input.id == *id && matches!(i.status, Status::Unsent | Status::Unknown))
                .ok_or(StoreError::Corrupt)?;
            item.intent = Some(send.identity.clone());
            item.status = Status::Unknown;
        }
        Ok(())
    }
}
