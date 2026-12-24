//! Intent-before-send and atomic response admission under the existing session lock.
//! Payloads are bounded validated provider replies; no partial transport text is stored.
use super::*;
use crate::context_gateway::{
    self as gateway, Command, ExecutionIntent, SendIntent, SendPermit, Status,
};
use pages::Lookup as _;

pub(crate) struct Recovery {
    pub rounds: Vec<RoundRecord>,
    pub replies: Vec<Vec<u8>>,
}
impl SessionStore {
    /// Replay committed provider-ledger entries in sequence order into the
    /// protocol state used by recovery consumers.
    pub(crate) fn committed_provider_turns(&self) -> Result<Vec<gateway::TurnRecord>, StoreError> {
        self.locked(|| {
            self.with_loaded(|loaded| {
                ledger::audit(
                    &self.dir,
                    &loaded.sidecar_frontier.ledger,
                    &loaded.sidecar_frontier.root.provider,
                )
            })
        })
    }

    /// Explicitly read the provider ledger of a journal this handle sealed by publishing
    /// its successor. Normal operations on a sealed handle are fenced as stale.
    #[cfg(test)]
    pub(crate) fn sealed_provider_turns(&self) -> Result<Vec<gateway::TurnRecord>, StoreError> {
        self.locked_unfenced(|| {
            self.with_loaded(|loaded| {
                ledger::audit(
                    &self.dir,
                    &loaded.sidecar_frontier.ledger,
                    &loaded.sidecar_frontier.root.provider,
                )
            })
        })
    }

    pub(crate) fn publish_render_contract(
        &self,
        reserved: &ReservedRequest,
        publication: gateway::RenderPublication,
    ) -> Result<bool, StoreError> {
        self.locked(|| {
            let (should_publish, had_contract) = self.with_branch(reserved, |state| {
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
            // Reservation and Intent can be separated by arbitrarily long
            // preparation. Walk the committed lineage, not caller-supplied IDs.
            self.with_loaded(|loaded| {
                let root = &loaded.sidecar_frontier.root;
                let mut cursor = Some(reserved.branch_id.clone());
                for _ in 0..root.count {
                    let Some(id) = cursor else { break };
                    let row = root.get(&self.dir, &id)?.ok_or(StoreError::Stale)?;
                    log::round_archive::audit_branch(
                        &self.dir,
                        row.frontier.branch,
                        &row.frontier.rounds,
                    )?;
                    cursor = row.branch.parent_branch;
                }
                if cursor.is_some() {
                    return Err(pages::corrupt());
                }
                Ok(())
            })?;
            let (index, epoch) = self.current_index(reserved)?;
            intent.owner = reserved.owner.clone();
            intent.branch = reserved.branch_id.clone();
            intent.epoch = epoch;
            let committed: u64 = index.get(&self.dir, "intents")?.unwrap_or(0);
            intent.identity = match intent.kind {
                gateway::TurnKind::Conversation => {
                    format!(
                        "{}:{}:{}",
                        self.session_id,
                        self.journal_id(),
                        committed.checked_add(1).ok_or_else(pages::corrupt)?
                    )
                }
                gateway::TurnKind::Management => format!(
                    "{}:{}:{}:management:{}",
                    self.session_id,
                    self.journal_id(),
                    reserved.branch_id,
                    gateway::digest(intent.identity.as_bytes())
                ),
            };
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
            let (index, _) = self.current_index(reserved)?;
            let intent = permit.consume();
            let fact = index
                .get::<index::Fact>(&self.dir, ("intent", &intent.identity))?
                .ok_or_else(|| protocol_error(gateway::GatewayError::Transition))?;
            if fact.intent != intent || fact.status != Status::Intent {
                return Err(protocol_error(gateway::GatewayError::Transition));
            }
            fact.record(&self.dir, &index)?;
            Ok(intent)
        })
    }
    pub(crate) fn provider_command(
        &self,
        reserved: &ReservedRequest,
        command: Command,
    ) -> Result<(), StoreError> {
        self.locked(|| {
            self.with_branch(reserved, |state| {
                self.live_branch(state, reserved).map(|_| ())
            })?;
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
            let (index, _) = self.current_index(reserved)?;
            index
                .get(&self.dir, ("call", &reserved.branch_id, &call.id))?
                .ok_or_else(|| StoreError::Invalid("tool has no provider execution intent".into()))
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
            let old = self.old_records(reserved)?;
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

pub(super) mod bound_calls;
pub(crate) use bound_calls::AdmittedCall;
pub(super) mod ledger;

#[cfg(test)]
mod tests;

pub(super) mod index;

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
impl SessionStore {
    pub(super) fn check_promotion_boundary(
        &self,
        r: &ReservedRequest,
        rounds: usize,
    ) -> Result<(), StoreError> {
        let (idx, _) = self.current_index(r)?;
        let mut resolved = self.seed_progress(r).map_or(0, |p| p.0);
        for n in 0..index::count(&self.dir, &idx, &r.branch_id)? {
            let fact = index::at(&self.dir, &idx, &r.branch_id, n)?;
            match fact.status {
                Status::Rejected => continue,
                Status::Admitted => {
                    let record = fact.record(&self.dir, &idx)?;
                    if record.executions.is_empty()
                        || record.executions.iter().any(|e| e.completion.is_none())
                    {
                        return Err(StoreError::Stale);
                    }
                    resolved += 1;
                }
                _ => return Err(protocol_error(gateway::GatewayError::Indeterminate)),
            }
        }
        if resolved != rounds {
            return Err(StoreError::Stale);
        }
        Ok(())
    }
}
