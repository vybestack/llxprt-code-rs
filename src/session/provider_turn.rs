//! Intent-before-send and atomic response admission under the existing session lock.
//! Payloads are bounded validated provider replies; no partial transport text is stored.
use super::*;
use crate::context_gateway::{
    self as gateway, Command, ExecutionIntent, SendIntent, SendPermit, Status,
};

pub(crate) struct Recovery {
    pub rounds: Vec<RoundRecord>,
    pub replies: Vec<Vec<u8>>,
}
impl SessionStore {
    /// Replay committed provider-ledger entries in sequence order into the
    /// protocol state used by recovery consumers.
    pub(crate) fn committed_provider_turns(&self) -> Result<Vec<gateway::TurnRecord>, StoreError> {
        self.locked(|| {
            let _ = self.read()?;
            self.replay_committed_provider_turns()
        })
    }

    fn replay_committed_provider_turns(&self) -> Result<Vec<gateway::TurnRecord>, StoreError> {
        self.with_provider_turns(|turns| Ok(turns.to_vec()))
    }

    /// Runs `f` on the committed provider turns. The records are cached with
    /// their ledger cursor and only frames committed after it are replayed, so
    /// each call reads what was appended since the last one. A failed catch-up
    /// discards the cache, so the next use replays from the start.
    fn with_provider_turns<T>(
        &self,
        f: impl FnOnce(&[gateway::TurnRecord]) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let generation = self
            .cache
            .lock()
            .map_err(|_| StoreError::Lock("session cache lock poisoned".into()))?
            .as_ref()
            .expect("session state loaded before provider replay")
            .sidecar_frontier
            .ledger
            .generation;
        let mut guard = self
            .provider_turns
            .lock()
            .map_err(|_| StoreError::Lock("provider turn cache poisoned".into()))?;
        if guard.0.generation != generation {
            *guard = Default::default();
        }
        let (cursor, turns) = &mut *guard;
        let caught_up = ledger::replay_from(
            &self.dir,
            generation,
            *cursor,
            turns,
            &mut apply_ledger_entry,
        );
        match caught_up {
            Ok(next) => *cursor = next,
            Err(error) => {
                *guard = Default::default();
                return Err(error);
            }
        }
        f(&guard.1)
    }

    pub(crate) fn publish_render_contract(
        &self,
        reserved: &ReservedRequest,
        publication: gateway::RenderPublication,
    ) -> Result<bool, StoreError> {
        self.locked(|| {
            let (should_publish, had_contract) = self.with_read(|state| {
                self.live_branch(state, reserved)?;
                Ok((
                    state.render_contracts.last() != Some(&publication),
                    !state.render_contracts.is_empty(),
                ))
            })?;
            if !should_publish {
                return Ok(false);
            }
            self.append_event(log::Event::RenderContract {
                branch_id: reserved.branch_id.clone(),
                owner: reserved.owner.clone(),
                publication,
            })?;
            Ok(had_contract)
        })
    }
    pub(crate) fn provider_intent(
        &self,
        reserved: &ReservedRequest,
        mut intent: SendIntent,
    ) -> Result<SendPermit, StoreError> {
        self.locked(|| {
            let state = self.read()?;
            self.live_branch(&state, reserved)?;
            intent.owner = reserved.owner.clone();
            intent.branch = reserved.branch_id.clone();
            intent.epoch = state.provider_epoch;
            let committed = self.with_provider_turns(|turns| Ok(turns.len()))?;
            intent.identity = match intent.kind {
                gateway::TurnKind::Conversation => {
                    format!("{}:{}", self.session_id, committed + 1)
                }
                gateway::TurnKind::Management => format!(
                    "{}:{}:management:{}",
                    self.session_id,
                    reserved.branch_id,
                    gateway::digest(intent.identity.as_bytes())
                ),
            };
            self.check_provider_command(reserved, &Command::Intent(intent.clone()))?;
            self.append_event(log::Event::Provider {
                branch_id: reserved.branch_id.clone(),
                owner: reserved.owner.clone(),
                command: Command::Intent(intent.clone()),
            })?;
            Ok(SendPermit::new(intent))
        })
    }
    /// Send admission is fenced again after all pre-send serialization and publication.
    pub(crate) fn admit_send(
        &self,
        reserved: &ReservedRequest,
        permit: SendPermit,
    ) -> Result<SendIntent, StoreError> {
        self.locked(|| {
            let state = self.read()?;
            self.live_branch(&state, reserved)?;
            let intent = permit.consume();
            let open = self.with_provider_turns(|turns| {
                Ok(turns
                    .iter()
                    .any(|r| r.intent == intent && r.status == Status::Intent))
            })?;
            if !open {
                return Err(protocol_error(gateway::GatewayError::Transition));
            }
            Ok(intent)
        })
    }
    pub(crate) fn provider_command(
        &self,
        reserved: &ReservedRequest,
        command: Command,
    ) -> Result<(), StoreError> {
        self.locked(|| {
            let state = self.read()?;
            self.live_branch(&state, reserved)?;
            self.check_provider_command(reserved, &command)?;
            self.append_event(log::Event::Provider {
                branch_id: reserved.branch_id.clone(),
                owner: reserved.owner.clone(),
                command,
            })
        })
    }
    /// Validated response and the complete per-call intent set have one visibility point.
    pub(crate) fn admit_provider_response(
        &self,
        reserved: &ReservedRequest,
        identity: &str,
        bytes: Vec<u8>,
        executions: Vec<ExecutionIntent>,
    ) -> Result<(), StoreError> {
        self.provider_command(
            reserved,
            Command::Stage {
                identity: identity.into(),
                bytes,
            },
        )?;
        self.provider_command(
            reserved,
            Command::Admit {
                identity: identity.into(),
                executions,
            },
        )
    }
    pub(crate) fn complete_provider_tool(
        &self,
        reserved: &ReservedRequest,
        call: &ToolCallRecord,
    ) -> Result<(), StoreError> {
        let identity = self.locked(|| {
            let state = self.read()?;
            self.live_branch(&state, reserved)?;
            self.with_provider_turns(|turns| {
                turns
                    .iter()
                    .rev()
                    .find(|r| {
                        r.intent.branch == reserved.branch_id
                            && r.status == Status::Admitted
                            && r.executions.iter().any(|c| c.id == call.id)
                    })
                    .map(|r| r.intent.identity.clone())
                    .ok_or_else(|| {
                        StoreError::Invalid("tool has no provider execution intent".into())
                    })
            })
        })?;
        self.provider_command(
            reserved,
            Command::Complete {
                identity,
                call: call.id.clone(),
                ok: call.ok,
                result: call.result.clone(),
            },
        )
    }
    /// Fresh owner refuses any unresolved send; missing tool completions become paired
    /// indeterminate results. No repeat of a side-effecting execution is authorized.
    pub(crate) fn recover_provider_turns(
        &self,
        reserved: &ReservedRequest,
    ) -> Result<Recovery, StoreError> {
        self.locked(|| {
            let state = self.read()?;
            self.live_branch(&state, reserved)?;
            let old: Vec<_> = self.with_provider_turns(|turns| {
                Ok(turns
                    .iter()
                    .filter(|r| {
                        r.intent.branch == reserved.branch_id && r.intent.owner != reserved.owner
                    })
                    .cloned()
                    .collect())
            })?;
            if old.is_empty() {
                return Ok(Recovery {
                    rounds: Vec::new(),
                    replies: Vec::new(),
                });
            }
            let unresolved = old.iter().any(|r| {
                matches!(
                    r.status,
                    Status::Intent | Status::Pending | Status::Indeterminate
                )
            });
            self.append_event(log::Event::Provider {
                branch_id: reserved.branch_id.clone(),
                owner: reserved.owner.clone(),
                command: Command::Recover {
                    branch: reserved.branch_id.clone(),
                },
            })?;
            if unresolved {
                return Err(protocol_error(gateway::GatewayError::Indeterminate));
            }
            recovered_calls(old)
        })
    }
}
fn apply_ledger_entry(
    turns: &mut Vec<gateway::TurnRecord>,
    entry: &ledger::LedgerEntry,
) -> Result<(), StoreError> {
    owner_fence(turns, &entry.branch, &entry.owner, &entry.command)?;
    gateway::apply(turns, &entry.command).map_err(|error| {
        StoreError::Corrupt(format!("invalid provider ledger transition: {error}"))
    })
}

fn protocol_error(error: gateway::GatewayError) -> StoreError {
    StoreError::Invalid(error.to_string())
}

fn recovered_calls(old: Vec<gateway::TurnRecord>) -> Result<Recovery, StoreError> {
    let mut rounds = Vec::new();
    let mut replies = Vec::new();
    for r in old.into_iter().filter(|r| {
        r.status == Status::Admitted && r.intent.kind == gateway::TurnKind::Conversation
    }) {
        replies.push(
            r.response
                .clone()
                .ok_or_else(|| StoreError::Corrupt("admitted reply missing".into()))?,
        );
        if r.executions.is_empty() {
            continue;
        }
        rounds.push(RoundRecord {
            assistant: String::new(),
            thinking: String::new(),
            continuation: None,
            calls: r
                .executions
                .iter()
                .map(|call| {
                    let (ok, result) = call.completion.clone().unwrap_or((
                        false,
                        "indeterminate execution; not repeated after restart".into(),
                    ));
                    ToolCallRecord {
                        id: call.id.clone(),
                        name: call.tool.clone(),
                        args: call.args.clone(),
                        ok,
                        refused: false,
                        result,
                        result_live: String::new(),
                    }
                })
                .collect(),
        });
    }
    Ok(Recovery { rounds, replies })
}

mod bound_calls;
pub(super) mod ledger;

#[cfg(test)]
mod tests;

impl SessionStore {
    /// Checks that `command` is a legal transition from the committed turns
    /// without changing them; the ledger append is the only commit.
    fn check_provider_command(
        &self,
        reserved: &ReservedRequest,
        command: &Command,
    ) -> Result<(), StoreError> {
        self.with_provider_turns(|turns| {
            owner_fence(turns, &reserved.branch_id, &reserved.owner, command)?;
            let mut probe = probe_records(turns, command);
            gateway::apply(&mut probe, command).map_err(protocol_error)
        })
    }
}

/// The committed records `command` can observe. Every transition reads only
/// the record with its identity (identities are unique; `insert` checks that
/// against same-identity records), and recovery never fails, so applying to
/// these records gives the same verdict as applying to all of them.
fn probe_records(turns: &[gateway::TurnRecord], command: &Command) -> Vec<gateway::TurnRecord> {
    let identity = match command {
        Command::Intent(intent) => intent.identity.as_str(),
        Command::Stage { identity, .. }
        | Command::Admit { identity, .. }
        | Command::Reject { identity }
        | Command::Complete { identity, .. } => identity.as_str(),
        Command::Recover { .. } => return Vec::new(),
    };
    turns
        .iter()
        .filter(|r| r.intent.identity == identity)
        .cloned()
        .collect()
}

/// A command that names an earlier intent may only act on an intent of the
/// same branch and owner: a reservation must not stage, admit, reject or
/// complete another branch's send or its previous owner's send. Checked when
/// writing and again when replaying each committed ledger entry.
fn owner_fence(
    turns: &[gateway::TurnRecord],
    branch: &str,
    owner: &str,
    command: &Command,
) -> Result<(), StoreError> {
    let identity = match command {
        Command::Stage { identity, .. }
        | Command::Admit { identity, .. }
        | Command::Reject { identity }
        | Command::Complete { identity, .. } => identity,
        Command::Intent(_) | Command::Recover { .. } => return Ok(()),
    };
    if turns.iter().any(|r| {
        r.intent.identity == *identity && r.intent.branch == branch && r.intent.owner == owner
    }) {
        Ok(())
    } else {
        Err(StoreError::Corrupt(
            "provider command crosses owner or branch fence".into(),
        ))
    }
}
