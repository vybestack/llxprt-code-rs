//! Durable outgoing-request prefix authority. Payloads stay encrypted in the
//! existing vault, not in policy telemetry or plaintext transcript artifacts.
use crate::context_policy::cache::{CheckpointCut, CutTrigger, EpochError};
use crate::session::{HistoryTurn, ReservedRequest, SessionStore, StoreError};
use serde::{Deserialize, Serialize};
use serdes_ai::core::ModelRequest;
use sha2::{Digest, Sha256};
use std::io::{self, Write};

pub(crate) type RequestPrefixes = std::collections::BTreeMap<String, RequestPrefix>;

/// A branch's last sent request list, stored as ordered vault segments whose
/// request slices concatenate to the prefix. A later call that appends to the
/// prefix adds one segment for the new requests and shares the earlier ones,
/// so storage grows with the conversation, not with its square.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequestPrefix {
    pub epoch: u64,
    pub base: Option<(String, usize)>,
    pub segments: Vec<PrefixSegment>,
    pub requests: usize,
}

fn resolve_segments<'a>(
    prefixes: &'a RequestPrefixes,
    branch: &str,
) -> Result<Vec<&'a PrefixSegment>, StoreError> {
    const MAX_ANCESTRY: usize = 4096;
    let mut chain = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut current = branch;
    loop {
        if !seen.insert(current.to_string()) {
            return Err(StoreError::Corrupt(
                "context request prefix base cycle".into(),
            ));
        }
        let prefix = prefixes
            .get(current)
            .ok_or_else(|| StoreError::Corrupt("context request prefix base is missing".into()))?;
        chain.push(prefix);
        if chain.len() > MAX_ANCESTRY {
            return Err(StoreError::Corrupt(
                "context request prefix ancestry is too deep".into(),
            ));
        }
        match prefix.base.as_ref() {
            Some((base, _)) => current = base,
            None => break,
        }
    }

    let mut resolved: Vec<&PrefixSegment> = Vec::new();
    for prefix in chain.into_iter().rev() {
        let mut segments = if let Some((_, count)) = &prefix.base {
            let inherited_requests = resolved
                .iter()
                .try_fold(0usize, |total, segment| total.checked_add(segment.requests))
                .ok_or_else(|| {
                    StoreError::Corrupt("context request prefix count overflow".into())
                })?;
            if *count > inherited_requests {
                return Err(StoreError::Corrupt(
                    "context request prefix base exceeds its segment count".into(),
                ));
            }
            let mut remaining = *count;
            let mut take = 0;
            for segment in &resolved {
                if remaining == 0 {
                    break;
                }
                if segment.requests > remaining {
                    return Err(StoreError::Corrupt(
                        "context request prefix base splits a segment".into(),
                    ));
                }
                remaining -= segment.requests;
                take += 1;
            }
            if remaining != 0 {
                return Err(StoreError::Corrupt(
                    "context request prefix base count mismatch".into(),
                ));
            }
            resolved.truncate(take);
            resolved
        } else {
            Vec::new()
        };
        segments.extend(prefix.segments.iter());
        let requests = segments
            .iter()
            .try_fold(0usize, |total, segment| total.checked_add(segment.requests))
            .ok_or_else(|| StoreError::Corrupt("context request prefix count overflow".into()))?;
        if requests != prefix.requests {
            return Err(StoreError::Corrupt(
                "context request prefix length mismatch".into(),
            ));
        }
        resolved = segments;
    }
    Ok(resolved)
}

fn resolved_segments<'a>(
    prefixes: &'a RequestPrefixes,
    branch: &str,
) -> Result<Vec<&'a PrefixSegment>, StoreError> {
    resolve_segments(prefixes, branch)
}

/// One sealed slice of a prefix: the JSON array encoding of `requests`
/// consecutive requests, its SHA-256 and the vault handle holding it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrefixSegment {
    pub handle: String,
    pub digest: String,
    pub requests: usize,
}

fn encode(requests: &[ModelRequest]) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec(requests)
        .map_err(|e| StoreError::Invalid(format!("encode request prefix: {e}")))
}
#[cfg(test)]
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

struct HashWriter {
    hasher: Sha256,
    bytes: usize,
}

impl Write for HashWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.hasher.update(buffer);
        self.bytes = self
            .bytes
            .checked_add(buffer.len())
            .ok_or_else(|| io::Error::other("serialized request length overflow"))?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encoded_digest(requests: &[ModelRequest]) -> Result<(String, usize), StoreError> {
    let mut writer = HashWriter {
        hasher: Sha256::new(),
        bytes: 0,
    };
    serde_json::to_writer(&mut writer, requests)
        .map_err(|e| StoreError::Invalid(format!("encode request prefix: {e}")))?;
    Ok((format!("{:x}", writer.hasher.finalize()), writer.bytes))
}

/// Keyed digest of one sealed segment. The vault handle is part of the input,
/// so equal content sealed in two segments gets two unrelated digests and the
/// plaintext metadata does not show which segments hold the same requests.
fn segment_digest(
    key: &[u8],
    handle: &str,
    write: impl FnOnce(&mut super::keyed_digest::Hmac) -> Result<(), StoreError>,
) -> Result<String, StoreError> {
    let mut hmac = super::keyed_digest::Hmac::new(key);
    hmac.update(&(handle.len() as u64).to_le_bytes());
    hmac.update(handle.as_bytes());
    write(&mut hmac)?;
    Ok(hmac.finalize_hex())
}

/// `segment_digest` over the JSON encoding of `requests`, streamed without
/// building the encoding.
fn keyed_encoded_digest(
    key: &[u8],
    handle: &str,
    requests: &[ModelRequest],
) -> Result<String, StoreError> {
    segment_digest(key, handle, |hmac| {
        serde_json::to_writer(hmac, requests)
            .map_err(|e| StoreError::Invalid(format!("encode request prefix: {e}")))
    })
}

fn keyed_bytes_digest(key: &[u8], handle: &str, bytes: &[u8]) -> String {
    segment_digest(key, handle, |hmac| {
        hmac.update(bytes);
        Ok(())
    })
    .expect("hashing bytes cannot fail")
}

/// Opens one segment and checks its keyed digest; the bytes are what was sealed.
fn open_segment(
    state: &super::context_persist::ContextState,
    segment: &PrefixSegment,
) -> Result<Vec<u8>, StoreError> {
    let bytes = state
        .store
        .vault_get(&segment.handle)
        .map_err(|_| StoreError::Corrupt("context request prefix vault refused read".into()))?;
    let expected = keyed_bytes_digest(&state.prefix_digest_key, &segment.handle, &bytes);
    if !super::keyed_digest::constant_time_eq(expected.as_bytes(), segment.digest.as_bytes()) {
        return Err(StoreError::Corrupt(
            "context request prefix digest mismatch".into(),
        ));
    }
    Ok(bytes)
}

fn load(
    state: &super::context_persist::ContextState,
    branch: &str,
) -> Result<Vec<ModelRequest>, StoreError> {
    let prefix = state
        .request_prefixes
        .get(branch)
        .ok_or_else(|| StoreError::Corrupt("context request prefix is missing".into()))?;
    let segments = resolved_segments(&state.request_prefixes, branch)?;
    let mut requests = Vec::new();
    for segment in segments {
        let bytes = open_segment(state, segment)?;
        let slice: Vec<ModelRequest> = serde_json::from_slice(&bytes)
            .map_err(|e| StoreError::Corrupt(format!("context request prefix corrupt: {e}")))?;
        if slice.len() != segment.requests {
            return Err(StoreError::Corrupt(
                "context request prefix length mismatch".into(),
            ));
        }
        requests.extend(slice);
    }
    if requests.len() != prefix.requests {
        return Err(StoreError::Corrupt(
            "context request prefix length mismatch".into(),
        ));
    }
    Ok(requests)
}

/// Seals `requests` as one new segment.
fn seal(
    state: &mut super::context_persist::ContextState,
    requests: &[ModelRequest],
) -> Result<PrefixSegment, StoreError> {
    let bytes = encode(requests)?;
    let handle = state
        .store
        .vault_put(&bytes, "request-prefix")
        .map_err(|_| StoreError::Invalid("context request prefix vault refused write".into()))?;
    let digest = keyed_bytes_digest(&state.prefix_digest_key, &handle, &bytes);
    Ok(PrefixSegment {
        handle,
        digest,
        requests: requests.len(),
    })
}

impl SessionStore {
    /// Preserve the exact prior-turn wire projection on restart. A new turn
    /// appends the final response and its new prompt to the previous sent prefix.
    pub(crate) fn resume_request_prefix(
        &self,
        reserved: &ReservedRequest,
        fallback: impl FnOnce() -> Result<Vec<ModelRequest>, StoreError>,
        tail: impl FnOnce(&HistoryTurn) -> Result<Vec<ModelRequest>, StoreError>,
    ) -> Result<Vec<ModelRequest>, StoreError> {
        let mut guard = self
            .context
            .lock()
            .map_err(|_| StoreError::Lock("context mutex poisoned".into()))?;
        if guard.is_none() {
            *guard = Some(
                super::context_persist::recover_context_state(self).map_err(StoreError::Invalid)?,
            );
        }
        let state = guard
            .as_mut()
            .ok_or_else(|| StoreError::Lock("context state missing".into()))?;
        let Some(parent) = reserved.history.last() else {
            return fallback();
        };
        let Some(prefix) = state.request_prefixes.get(&parent.branch_id).cloned() else {
            // Store-only turns (no provider request ever sent) have no prefix.
            if state.policy.epoch_cache().records().is_empty() {
                return fallback();
            }
            return Err(StoreError::Corrupt(
                "completed request prefix is missing".into(),
            ));
        };
        let mut requests = load(state, &parent.branch_id)?;
        requests.extend(tail(parent)?);
        state.request_prefix_encoding.replace(None);
        state.request_prefixes.insert(
            reserved.branch_id.clone(),
            RequestPrefix {
                epoch: prefix.epoch,
                base: Some((parent.branch_id.clone(), prefix.requests)),
                segments: Vec::new(),
                requests: prefix.requests,
            },
        );
        Ok(requests)
    }

    /// Save before send, including failed sends: later retries must either
    /// append to these exact bytes or commit an explicit checkpoint first.
    pub(crate) fn record_request_prefix(
        &self,
        reserved: &ReservedRequest,
        requests: &[ModelRequest],
        trigger: Option<CutTrigger>,
    ) -> Result<u64, StoreError> {
        let mut guard = self
            .context
            .lock()
            .map_err(|_| StoreError::Lock("context mutex poisoned".into()))?;
        if guard.is_none() {
            *guard = Some(
                super::context_persist::recover_context_state(self).map_err(StoreError::Invalid)?,
            );
        }
        let state = guard
            .as_mut()
            .ok_or_else(|| StoreError::Lock("context state missing".into()))?;
        let prior = state.request_prefixes.get(&reserved.branch_id).cloned();
        let append = is_append(
            &state.request_prefixes,
            &state.prefix_digest_key,
            &reserved.branch_id,
            requests,
        )?;
        if !append && trigger.is_none() {
            return Err(StoreError::Invalid(EpochError::PrefixChanged.to_string()));
        }
        if let Some(trigger) = trigger {
            if !state.policy.checkpoint_allowed(trigger) {
                return Err(StoreError::Invalid(EpochError::GovernorRefused.to_string()));
            }
        }
        let (head_digest, bytes_len) = encoded_digest(requests)?;
        let epoch = if let Some(trigger) = trigger {
            // Checkpoints are rare; only they need the old prefix's full size.
            let old_bytes = prior
                .as_ref()
                .map(|_| load(state, &reserved.branch_id).and_then(|old| encoded_digest(&old)))
                .transpose()?
                .map_or(0, |(_, len)| len as u64);
            state
                .policy
                .checkpoint(CheckpointCut {
                    head_digest: head_digest.clone(),
                    head_requests: requests.len(),
                    trigger,
                    armed: trigger == CutTrigger::BudgetPressure,
                    bytes_reclaimed: old_bytes.saturating_sub(bytes_len as u64),
                    bytes_invalidated: old_bytes,
                    tokens_invalidated: None,
                })
                .map_err(|e| StoreError::Invalid(e.to_string()))?
        } else if let Some(prior) = &prior {
            prior.epoch
        } else {
            state
                .policy
                .epoch_cache_mut()
                .start(head_digest.clone(), requests.len())
                .map_err(|e| StoreError::Invalid(e.to_string()))?
        };
        let (base, segments) = match prior.as_ref().filter(|_| trigger.is_none()) {
            // An append seals only the new tail; inherited segments stay in the base chain.
            Some(prior) => {
                let mut segments = prior.segments.clone();
                if requests.len() > prior.requests {
                    segments.push(seal(state, &requests[prior.requests..])?);
                }
                (prior.base.clone(), segments)
            }
            // A first prefix or a checkpoint starts a new chain.
            None => (None, vec![seal(state, requests)?]),
        };
        let next = RequestPrefix {
            epoch,
            base,
            segments,
            requests: requests.len(),
        };
        retire(state, &reserved.branch_id, prior.as_ref(), &next)?;
        // Keep parent segments: branches can legitimately fork from that prefix.
        state.request_prefix_encoding.replace(None);
        state
            .request_prefixes
            .insert(reserved.branch_id.clone(), next);
        super::context_publish::persist_context(self, state)
            .map_err(|error| StoreError::Invalid(error.to_string()))?;
        Ok(epoch)
    }

    pub(crate) fn observe_epoch_usage(
        &self,
        epoch: u64,
        input: Option<u64>,
        cached: Option<u64>,
        pressure_cut: bool,
    ) -> Result<(), StoreError> {
        let mut guard = self
            .context
            .lock()
            .map_err(|_| StoreError::Lock("context mutex poisoned".into()))?;
        let state = guard
            .as_mut()
            .ok_or_else(|| StoreError::Lock("context state missing".into()))?;
        let armed = pressure_cut || state.policy.armed();
        state
            .policy
            .epoch_cache_mut()
            .observe(epoch, input, cached, armed)
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        super::context_publish::persist_context(self, state)
            .map_err(|error| StoreError::Invalid(error.to_string()))
    }
}

/// Erases prior segments that no remaining branch prefix reaches.
fn retire(
    state: &mut super::context_persist::ContextState,
    branch: &str,
    prior: Option<&RequestPrefix>,
    next: &RequestPrefix,
) -> Result<(), StoreError> {
    let Some(old) = prior else {
        return Ok(());
    };
    let reachable = next
        .segments
        .iter()
        .map(|segment| segment.handle.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let other_segments = state
        .request_prefixes
        .keys()
        .filter(|other| other.as_str() != branch)
        .map(|other| resolved_segments(&state.request_prefixes, other))
        .collect::<Result<Vec<_>, _>>()?;
    for segment in &old.segments {
        if reachable.contains(segment.handle.as_str()) {
            continue;
        }
        let retained = other_segments
            .iter()
            .flatten()
            .any(|item| item.handle == segment.handle);
        if !retained {
            state
                .store
                .vault_erase(&segment.handle)
                .map_err(|_| StoreError::Invalid("context prefix retirement failed".into()))?;
        }
    }
    Ok(())
}

fn check_shared_descriptor<'a>(
    checked: &mut std::collections::HashMap<&'a str, &'a PrefixSegment>,
    segment: &'a PrefixSegment,
) -> Result<bool, String> {
    match checked.get(segment.handle.as_str()) {
        Some(previous) if *previous != segment => {
            Err("context request prefix shared handle has conflicting descriptors".into())
        }
        Some(_) => Ok(false),
        None => {
            checked.insert(segment.handle.as_str(), segment);
            Ok(true)
        }
    }
}

/// Check recovered metadata after restoring the authenticated vault. Unknown
/// epochs and missing/tampered payloads cannot quietly mint a fresh prefix.
///
/// Each shared segment is opened and digest-checked once. The AEAD tag and the
/// digest together prove the bytes are the sealed encoding of `requests`
/// requests, so recovery does not decode them; `load` decodes at use.
pub(crate) fn validate(state: &super::context_persist::ContextState) -> Result<(), String> {
    let mut checked = std::collections::HashMap::<&str, &PrefixSegment>::new();
    for prefix in state.request_prefixes.values() {
        if !state
            .policy
            .epoch_cache()
            .records()
            .iter()
            .any(|r| r.epoch == prefix.epoch)
        {
            return Err("context request prefix names an unknown epoch".into());
        }
        if prefix.segments.is_empty() && prefix.base.is_none() {
            return Err(
                StoreError::Corrupt("context request prefix length mismatch".into()).to_string(),
            );
        }
    }
    for branch in state.request_prefixes.keys() {
        for segment in
            resolved_segments(&state.request_prefixes, branch).map_err(|error| error.to_string())?
        {
            if check_shared_descriptor(&mut checked, segment)? {
                let bytes = open_segment(state, segment).map_err(|e| e.to_string())?;
                let requests: Vec<ModelRequest> = serde_json::from_slice(&bytes)
                    .map_err(|error| format!("context request prefix corrupt: {error}"))?;
                if requests.len() != segment.requests {
                    return Err("context request prefix length mismatch".into());
                }
            }
        }
    }
    Ok(())
}

/// Whether `requests` begins with the prior prefix. Each segment's slice of
/// `requests` is re-encoded and compared by digest with what was sealed, which
/// is the same test as comparing the full encodings: the JSON array encoding
/// is element-wise, so two lists encode equally exactly when every slice does.
/// Equality of serialized projections excludes non-wire metadata skipped by
/// serde (e.g. provider continuation metadata). Object PartialEq does not.
fn is_append(
    prefixes: &RequestPrefixes,
    digest_key: &[u8],
    branch: &str,
    requests: &[ModelRequest],
) -> Result<bool, StoreError> {
    let Some(prior) = prefixes.get(branch) else {
        return Ok(true);
    };
    if requests.len() < prior.requests {
        return Ok(false);
    }
    let mut start = 0usize;
    for segment in resolved_segments(prefixes, branch)? {
        let end = start + segment.requests;
        if !super::keyed_digest::constant_time_eq(
            keyed_encoded_digest(digest_key, &segment.handle, &requests[start..end])?.as_bytes(),
            segment.digest.as_bytes(),
        ) {
            return Ok(false);
        }
        start = end;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serdes_ai::core::{ModelRequestPart, ToolReturnPart, UserPromptPart};

    fn segment(handle: &str) -> PrefixSegment {
        PrefixSegment {
            handle: handle.into(),
            digest: String::new(),
            requests: 1,
        }
    }

    #[test]
    fn missing_base_is_corrupt() {
        let prefixes = [(
            "child".into(),
            RequestPrefix {
                epoch: 1,
                base: Some(("missing".into(), 1)),
                segments: vec![],
                requests: 1,
            },
        )]
        .into();
        assert!(resolved_segments(&prefixes, "child").is_err());
    }

    #[test]
    fn cyclic_base_is_corrupt() {
        let prefixes = [
            (
                "a".into(),
                RequestPrefix {
                    epoch: 1,
                    base: Some(("b".into(), 1)),
                    segments: vec![],
                    requests: 1,
                },
            ),
            (
                "b".into(),
                RequestPrefix {
                    epoch: 1,
                    base: Some(("a".into(), 1)),
                    segments: vec![],
                    requests: 1,
                },
            ),
        ]
        .into();
        assert!(resolved_segments(&prefixes, "a").is_err());
    }

    #[test]
    fn oversized_base_count_is_corrupt() {
        let prefixes = [
            (
                "parent".into(),
                RequestPrefix {
                    epoch: 1,
                    base: None,
                    segments: vec![segment("s")],
                    requests: 1,
                },
            ),
            (
                "child".into(),
                RequestPrefix {
                    epoch: 1,
                    base: Some(("parent".into(), 2)),
                    segments: vec![],
                    requests: 2,
                },
            ),
        ]
        .into();
        assert!(resolved_segments(&prefixes, "child").is_err());
    }

    #[test]
    fn conflicting_descriptors_for_a_shared_handle_are_corrupt() {
        let first = segment("shared");
        let second = PrefixSegment {
            digest: "different digest".into(),
            ..first.clone()
        };
        let mut checked = std::collections::HashMap::new();
        assert!(check_shared_descriptor(&mut checked, &first).unwrap());
        let error = check_shared_descriptor(&mut checked, &second).unwrap_err();
        assert!(error.contains("conflicting descriptors"));
    }

    #[test]
    fn recovered_counts_are_checked_and_ancestry_is_bounded() {
        let overflow = [(
            "root".into(),
            RequestPrefix {
                epoch: 1,
                base: None,
                segments: vec![
                    PrefixSegment {
                        requests: usize::MAX,
                        ..segment("a")
                    },
                    segment("b"),
                ],
                requests: 0,
            },
        )]
        .into();
        assert!(resolved_segments(&overflow, "root").is_err());

        let mut deep = RequestPrefixes::new();
        deep.insert(
            "root".into(),
            RequestPrefix {
                epoch: 1,
                base: None,
                segments: vec![segment("root")],
                requests: 1,
            },
        );
        for index in 1..=4096 {
            let branch = format!("branch-{index}");
            deep.insert(
                branch.clone(),
                RequestPrefix {
                    epoch: 1,
                    base: Some((
                        if index == 1 {
                            "root".into()
                        } else {
                            format!("branch-{}", index - 1)
                        },
                        1,
                    )),
                    segments: vec![],
                    requests: 1,
                },
            );
        }
        assert!(resolved_segments(&deep, "branch-4096").is_err());
    }

    #[test]
    fn retirement_resolves_every_root_before_erasing_and_keeps_shared_ancestors() {
        let mut state = super::super::context_persist::new_context_state([0; 32].into());
        let handle = state.store.vault_put(b"prefix", "request-prefix").unwrap();
        let old_segment = segment(&handle);
        let old = RequestPrefix {
            epoch: 1,
            base: None,
            segments: vec![old_segment.clone()],
            requests: 1,
        };
        let next = RequestPrefix {
            epoch: 1,
            base: None,
            segments: Vec::new(),
            requests: 0,
        };
        state.request_prefixes.insert(
            "broken".into(),
            RequestPrefix {
                epoch: 1,
                base: Some(("missing".into(), 1)),
                segments: Vec::new(),
                requests: 1,
            },
        );
        let error = retire(&mut state, "target", Some(&old), &next).unwrap_err();
        assert!(error.to_string().contains("base is missing"));
        assert_eq!(state.store.vault_get(&handle).unwrap(), b"prefix");

        state.request_prefixes.clear();
        state.request_prefixes.insert(
            "ancestor".into(),
            RequestPrefix {
                epoch: 1,
                base: None,
                segments: vec![old_segment],
                requests: 1,
            },
        );
        retire(&mut state, "target", Some(&old), &next).unwrap();
        assert_eq!(state.store.vault_get(&handle).unwrap(), b"prefix");
    }

    #[test]
    fn stored_segments_grow_linearly_across_a_branch_chain() {
        let count = 80;
        let mut prefixes = RequestPrefixes::new();
        for index in 0..count {
            let branch = format!("branch-{index}");
            let base = (index > 0).then(|| (format!("branch-{}", index - 1), index));
            prefixes.insert(
                branch.clone(),
                RequestPrefix {
                    epoch: 1,
                    base,
                    segments: vec![segment(&format!("segment-{index}"))],
                    requests: index + 1,
                },
            );
        }
        assert_eq!(
            prefixes
                .values()
                .map(|prefix| prefix.segments.len())
                .sum::<usize>(),
            count
        );
        assert_eq!(
            resolved_segments(&prefixes, "branch-79").unwrap().len(),
            count
        );
    }

    #[test]
    fn streaming_request_digest_matches_vec_encoding() {
        let requests = [
            Vec::new(),
            vec![ModelRequest::with_parts(vec![
                ModelRequestPart::UserPrompt(UserPromptPart::new("plain request")),
            ])],
            vec![
                ModelRequest::with_parts(vec![ModelRequestPart::UserPrompt(UserPromptPart::new(
                    "こんにちは, café 🌱",
                ))]),
                ModelRequest::with_parts(vec![ModelRequestPart::ToolReturn(
                    ToolReturnPart::success("read_file", "résumé contents")
                        .with_tool_call_id("call-1"),
                )]),
            ],
        ];

        for requests in &requests {
            let bytes = serde_json::to_vec(requests).unwrap();
            let (streamed_digest, streamed_len) = encoded_digest(requests).unwrap();
            assert_eq!(streamed_digest, digest(&bytes));
            assert_eq!(streamed_len, bytes.len());
        }
    }

    #[test]
    fn prefix_metadata_has_no_unkeyed_suffix_fingerprint() {
        let request = |text: &str| {
            ModelRequest::with_parts(vec![ModelRequestPart::UserPrompt(UserPromptPart::new(
                text,
            ))])
        };
        let mut state = super::super::context_persist::new_context_state([7; 32].into());
        let suffix = vec![request("shared short suffix")];
        let plain = digest(&encode(&suffix).unwrap());
        let first = seal(&mut state, &suffix).unwrap();
        let second = seal(&mut state, &suffix).unwrap();
        assert_ne!(first.digest, plain);
        assert_ne!(second.digest, plain);
        assert_ne!(
            first.digest, second.digest,
            "equal content must not share a digest"
        );
        for (branch, head, sealed) in [("a", "head a", &first), ("b", "head b", &second)] {
            let head = seal(&mut state, &[request(head)]).unwrap();
            state.request_prefixes.insert(
                branch.into(),
                RequestPrefix {
                    epoch: 1,
                    base: None,
                    segments: vec![head, sealed.clone()],
                    requests: 2,
                },
            );
        }
        let metadata = serde_json::to_string(&state.request_prefixes).unwrap();
        assert!(
            !metadata.contains(&plain),
            "plain suffix digest leaked: {metadata}"
        );
        // The keyed digests still authenticate loads and append matching.
        assert_eq!(load(&state, "a").unwrap()[1], suffix[0]);
        let mut extended = load(&state, "b").unwrap();
        assert!(is_append(
            &state.request_prefixes,
            &state.prefix_digest_key,
            "b",
            &extended
        )
        .unwrap());
        extended[1] = request("different suffix");
        assert!(!is_append(
            &state.request_prefixes,
            &state.prefix_digest_key,
            "b",
            &extended
        )
        .unwrap());
    }

    #[test]
    fn tampered_or_unkeyed_segment_digest_is_refused() {
        let mut state = super::super::context_persist::new_context_state([7; 32].into());
        let requests = vec![ModelRequest::with_parts(vec![
            ModelRequestPart::UserPrompt(UserPromptPart::new("sealed")),
        ])];
        let mut sealed = seal(&mut state, &requests).unwrap();
        assert!(open_segment(&state, &sealed).is_ok());
        sealed.digest = digest(&encode(&requests).unwrap());
        assert!(matches!(
            open_segment(&state, &sealed),
            Err(StoreError::Corrupt(_))
        ));
    }
}
