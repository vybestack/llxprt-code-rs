//! Index scalars are trusted only through a committed journal root. The bytes
//! used for recovery always come from a newly authenticated ledger frame.
use super::*;
use ledger::LedgerReference;
use pages::{corrupt, Draft, Index, Lookup};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(super) struct Fact {
    pub intent: SendIntent,
    pub status: Status,
    pub stage: Option<(LedgerReference, pages::Id)>,
    commands: u64,
}

fn next(n: u64) -> Result<u64, StoreError> {
    n.checked_add(1).ok_or_else(corrupt)
}

impl Fact {
    pub(super) fn reply(&self, dir: &openat::Dir) -> Result<Vec<u8>, StoreError> {
        let (r, extent) = self.stage.as_ref().ok_or_else(corrupt)?;
        match ledger::read_reference(dir, r)?.command {
            Command::Stage { identity, bytes }
                if identity == self.intent.identity && bytes.is_empty() =>
            {
                pages::open_bytes(dir, extent, self.intent.allowance.min(MAX_SESSION_BYTES))
            }
            _ => Err(corrupt()),
        }
    }

    pub(super) fn record(
        &self,
        dir: &openat::Dir,
        index: &impl Lookup,
    ) -> Result<gateway::TurnRecord, StoreError> {
        let mut turns = Vec::new();
        for ordinal in 0..self.commands {
            let r = index
                .get(dir, ("command", &self.intent.identity, ordinal))?
                .ok_or_else(corrupt)?;
            let entry = ledger::read_reference(dir, &r)?;
            apply_ledger_entry(&mut turns, &entry)?;
        }
        let mut record = turns.pop().ok_or_else(corrupt)?;
        if !turns.is_empty() || record.intent != self.intent || record.status != self.status {
            return Err(corrupt());
        }
        if record.response.is_some() {
            record.response = Some(self.reply(dir)?);
        }
        Ok(record)
    }
}

pub(super) fn count(
    dir: &openat::Dir,
    index: &impl Lookup,
    branch: &str,
) -> Result<u64, StoreError> {
    Ok(index.get(dir, ("count", branch))?.unwrap_or(0))
}

pub(super) fn at(
    dir: &openat::Dir,
    index: &impl Lookup,
    branch: &str,
    n: u64,
) -> Result<Fact, StoreError> {
    let id: String = index.get(dir, ("send", branch, n))?.ok_or_else(corrupt)?;
    index.get(dir, ("intent", id))?.ok_or_else(corrupt)
}

fn id(command: &Command) -> Result<&str, StoreError> {
    match command {
        Command::Intent(i) => Ok(&i.identity),
        Command::Stage { identity, .. }
        | Command::Admit { identity, .. }
        | Command::Reject { identity }
        | Command::Complete { identity, .. } => Ok(identity),
        Command::Recover { .. } => Err(corrupt()),
    }
}

/// Check before staging; a command cannot be validated against another owner's row.
pub(in crate::session) fn check(
    dir: &openat::Dir,
    index: &impl Lookup,
    branch: &str,
    owner: &str,
    command: &Command,
) -> Result<(), StoreError> {
    if matches!(command, Command::Recover { .. }) {
        return Ok(());
    }
    let fact: Option<Fact> = index.get(dir, ("intent", id(command)?))?;
    if fact.is_some() && matches!(command, Command::Intent(_)) {
        return Err(protocol_error(gateway::GatewayError::Identity));
    }
    let mut probe = Vec::new();
    if let Some(fact) = fact {
        if fact.intent.branch != branch || fact.intent.owner != owner {
            return Err(StoreError::Corrupt(
                "provider command crosses owner or branch fence".into(),
            ));
        }
        probe.push(fact.record(dir, index)?);
    }
    owner_fence(&probe, branch, owner, command)?;
    gateway::apply(&mut probe, command).map_err(protocol_error)
}

fn save(
    dir: &openat::Dir,
    index: &mut Draft,
    mut fact: Fact,
    reference: &LedgerReference,
) -> Result<(), StoreError> {
    let id = &fact.intent.identity;
    index.put(dir, ("command", id, fact.commands), reference)?;
    fact.commands = next(fact.commands)?;
    index.put(dir, ("intent", id), &fact)
}

pub(in crate::session) fn advance(
    dir: &openat::Dir,
    index: &mut Draft,
    command: &Command,
    reference: &LedgerReference,
) -> Result<(), StoreError> {
    if let Command::Recover { branch } = command {
        for n in 0..count(dir, index, branch)? {
            let mut fact = at(dir, index, branch, n)?;
            if matches!(fact.status, Status::Intent | Status::Pending) {
                fact.status = Status::Indeterminate;
                retire(dir, index, &mut fact)?;
            }
            save(dir, index, fact, reference)?;
        }
        return Ok(());
    }
    let identity = id(command)?;
    let mut fact: Fact = if let Command::Intent(intent) = command {
        let branch = &intent.branch;
        let n = count(dir, index, branch)?;
        index.put(dir, ("send", branch, n), &identity)?;
        index.put(dir, ("count", branch), &next(n)?)?;
        let total = index.get(dir, "intents")?.unwrap_or(0);
        index.put(dir, "intents", &next(total)?)?;
        Fact {
            intent: intent.clone(),
            status: Status::Intent,
            stage: None,
            commands: 0,
        }
    } else {
        index.get(dir, ("intent", identity))?.ok_or_else(corrupt)?
    };
    match command {
        Command::Stage { bytes, .. } => {
            fact.stage = Some((
                reference.clone(),
                pages::seal_bytes(dir, bytes, MAX_SESSION_BYTES)?,
            ));
            fact.status = Status::Pending;
        }
        Command::Admit { executions, .. } => {
            fact.status = Status::Admitted;
            for call in executions {
                index.put(dir, ("call", &fact.intent.branch, &call.id), &identity)?;
            }
        }
        Command::Reject { .. } => {
            retire(dir, index, &mut fact)?;
            fact.status = Status::Rejected;
        }
        _ => {}
    }
    save(dir, index, fact, reference)
}

impl SessionStore {
    pub(super) fn current_index(
        &self,
        reserved: &ReservedRequest,
    ) -> Result<(Index, u64), StoreError> {
        self.with_branch(reserved, |state| {
            self.live_branch(state, reserved)?;
            Ok(())
        })?;
        self.with_loaded(|loaded| {
            Ok((
                loaded.sidecar_frontier.root.provider.clone(),
                loaded.state.provider_epoch,
            ))
        })
    }

    pub(super) fn old_records(
        &self,
        reserved: &ReservedRequest,
    ) -> Result<Vec<gateway::TurnRecord>, StoreError> {
        let (index, _) = self.current_index(reserved)?;
        let mut old = vec![];
        for n in 0..count(&self.dir, &index, &reserved.branch_id)? {
            let fact = at(&self.dir, &index, &reserved.branch_id, n)?;
            if fact.intent.owner != reserved.owner {
                old.push(fact.record(&self.dir, &index)?);
            }
        }
        Ok(old)
    }
}

fn retire(dir: &openat::Dir, index: &mut Draft, fact: &mut Fact) -> Result<(), StoreError> {
    if let Some((_, extent)) = fact.stage.take() {
        let mut retired: Vec<pages::Id> = index.get(dir, "retired")?.unwrap_or_default();
        retired.push(extent);
        index.put(dir, "retired", &retired)?;
    }
    Ok(())
}

/// Carry tombstones through one retained checkpoint. Only after the following
/// manifest is durable can its predecessor no longer reference these bytes.
pub(in crate::session) fn checkpoint(
    dir: &openat::Dir,
    index: &mut Index,
) -> Result<Vec<pages::Id>, StoreError> {
    let expired: Vec<pages::Id> = index.get(dir, "expired")?.unwrap_or_default();
    let retired: Vec<pages::Id> = index.get(dir, "retired")?.unwrap_or_default();
    if !expired.is_empty() || !retired.is_empty() {
        let mut draft = index.clone().draft();
        draft.put(dir, "expired", &retired)?;
        draft.put(dir, "retired", &Vec::<pages::Id>::new())?;
        *index = draft.flush(dir)?;
    }
    Ok(expired)
}
