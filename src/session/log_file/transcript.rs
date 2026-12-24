//! Lookback adapter. A branch owns its display rounds, so filtering by turn
//! cannot change which branch a round ordinal addresses.
use super::{
    format::OVERHEAD,
    generations,
    records::{Head, Outcome, Payload},
    rollover::Seed,
    store::Result,
    views::Projection,
    Cancellation, LogError, LogFile, Offset, Store, StoreError,
};
use crate::session::{RoundRecord, StreamRetryRecord};

#[derive(Clone, Copy)]
pub enum TranscriptSelection<'a> {
    Selected,
    Branch(&'a str),
    All,
}

pub struct TranscriptView {
    pub session_id: String,
    pub journal_id: String,
    pub generation: u64,
    pub branches: Vec<TranscriptBranch>,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptLifecycle {
    Pending,
    Completed,
    Failed,
    Interrupted,
}

/// The fields used by lookback's heading and JSON renderers, without cursor
/// state. Telemetry is the terminal observation, not a retry.
pub struct TranscriptBranch {
    pub branch_id: String,
    pub parent_branch: Option<String>,
    pub parent_turn: u32,
    pub parent_attempt: u32,
    pub turn: u32,
    pub attempt: u32,
    pub prompt: String,
    pub retry: bool,
    pub lifecycle: TranscriptLifecycle,
    pub stream_retries: Vec<StreamRetryRecord>,
    pub summary: String,
    pub error: String,
    pub telemetry: Option<serde_json::Value>,
    pub cancellation: Option<Cancellation>,
    pub round_count: usize,
    pub rounds: Vec<RoundRecord>,
}

fn mark_continued(view: &mut TranscriptView, seed: &Seed) {
    // The tail is a snapshot at a successful cut. The successor proves
    // this attempt continued rather than dying at the cut.
    if let Some(branch) = view
        .branches
        .last_mut()
        .filter(|b| b.branch_id == seed.start.branch)
    {
        branch.lifecycle = TranscriptLifecycle::Pending;
        branch.cancellation = None;
    }
}

impl Store {
    pub fn transcript(&self, selection: TranscriptSelection<'_>) -> Result<TranscriptView> {
        let branches = match selection {
            TranscriptSelection::Selected => self
                .selected_starts()?
                .into_iter()
                .map(|start| self.display(self.project(start, false)?))
                .collect::<Result<_>>()?,
            TranscriptSelection::Branch(label) => {
                let (start, _) = self.branch_bounds(label)?;
                vec![self.display(self.project(start, false)?)?]
            }
            TranscriptSelection::All => self.all_attempts()?,
        };
        Ok(TranscriptView {
            session_id: self.log.name.clone(),
            generation: self.generation(),
            journal_id: self.journal_id().to_owned(),
            branches,
        })
    }

    /// Keep the current lock while opening the immediate predecessor. Never
    /// select the latest file as a fallback for a missing retained generation.
    pub fn previous_transcript(
        &self,
        selection: TranscriptSelection<'_>,
    ) -> Result<TranscriptView> {
        let (previous, seed) = self.predecessor()?;
        let mut view = previous.transcript(selection)?;
        mark_continued(&mut view, &seed);
        Ok(view)
    }

    /// Walks back from the newest generation. Each older file is opened once and checked
    /// against the Seed of the file after it.
    pub fn journal_transcript(
        &self,
        journal_id: &str,
        selection: TranscriptSelection<'_>,
    ) -> Result<TranscriptView> {
        if self.journal_id() == journal_id {
            return self.transcript(selection);
        }
        let generations = generations::list(&self.log.dir, &self.log.name)?;
        let mut newer: Option<Self> = None;
        for &generation in generations.iter().rev().skip(1) {
            let seed = newer.as_ref().unwrap_or(self).seed()?;
            let older = self.ancestor(generation, &seed)?;
            if older.journal_id() == journal_id {
                let mut view = older.transcript(selection)?;
                mark_continued(&mut view, &seed);
                return Ok(view);
            }
            newer = Some(older);
        }
        Err(StoreError::Invalid("journal not retained"))
    }

    fn all_attempts(&self) -> Result<Vec<TranscriptBranch>> {
        let mut branches = Vec::new();
        let mut pos = Offset::FIRST.get();
        while pos < self.log.end {
            let view = self.project(Offset::new(pos)?, false)?;
            let next = view.after_end;
            branches.push(self.display(view)?);
            let Some(after_end) = next else { break };
            if after_end == self.log.end {
                break;
            }
            // Account for the publication frame too, including its tag. A
            // crash after TurnEnd can leave the last branch without one.
            let frame = self.log.read_at(Offset::new(after_end)?)?;
            let head = Head::decode(&frame)?;
            if head.active_tip != frame.back {
                return Err(StoreError::Corrupt);
            }
            pos = after_end + (OVERHEAD + frame.body.len()) as u64;
        }
        Ok(branches)
    }

    fn display(&self, mut view: Projection) -> Result<TranscriptBranch> {
        let cancellation = view.cancellation(&[]);
        // ToolStart is interruption evidence, not a completed tool round.
        // Keep the round when an earlier call in this batch did finish.
        if cancellation.as_ref().is_some_and(|c| !c.tools.is_empty())
            && view.rounds.last().is_some_and(|r| r.calls.is_empty())
        {
            view.rounds.pop();
        }
        let start = view.start;
        let (parent_branch, parent_turn, parent_attempt) = match start.parent {
            Some(pos) => {
                let parent = self.read_start(&self.log.read_at(self.parent_start(pos)?)?)?;
                (Some(parent.branch), parent.turn, parent.attempt)
            }
            None => (None, 0, 0),
        };
        let mut summary = String::new();
        let mut error = String::new();
        let lifecycle = match view.outcome {
            Some(Outcome::Completed { summary: text }) => {
                summary = text;
                TranscriptLifecycle::Completed
            }
            Some(Outcome::Failed { error: text }) => {
                error = text;
                TranscriptLifecycle::Failed
            }
            Some(Outcome::Interrupted { .. }) => TranscriptLifecycle::Interrupted,
            None if cancellation.is_some() => TranscriptLifecycle::Interrupted,
            None => TranscriptLifecycle::Pending,
        };
        for round in &mut view.rounds {
            round.continuation = None;
        }
        Ok(TranscriptBranch {
            branch_id: start.branch,
            parent_branch,
            parent_turn,
            parent_attempt,
            turn: start.turn,
            attempt: start.attempt,
            prompt: start.prompt,
            retry: start.retry,
            lifecycle,
            summary,
            error,
            cancellation,
            telemetry: view.telemetry.map(|t| t.0),
            stream_retries: view.retries,
            round_count: view.rounds.len(),
            rounds: view.rounds,
        })
    }
}

impl Store {
    #[cfg(test)]
    pub(crate) fn previous_store(&self) -> Result<Self> {
        self.predecessor().map(|p| p.0)
    }
    fn predecessor(&self) -> Result<(Self, Seed)> {
        if self.generation() == 0 {
            return Err(StoreError::Invalid("no previous generation"));
        }
        let seed = self.seed()?;
        let previous = self.ancestor(self.log.generation - 1, &seed)?;
        Ok((previous, seed))
    }

    fn seed(&self) -> Result<Seed> {
        Ok(Seed::decode(&self.log.read_at(Offset::FIRST)?)?)
    }

    /// Opens an older generation. `seed` comes from the file that follows it.
    pub(super) fn ancestor(&self, generation: u64, seed: &Seed) -> Result<Self> {
        let mut old = LogFile::locked(
            self.log.dir.try_clone().map_err(LogError::Io)?,
            &self.log.name,
            generation,
            false,
        )?;
        old.restore_tail()?;
        seed.check(&old)?;
        Self::from_log(old, Some(self.head.workspace.clone()))
    }
}
