//! Calibration in the existing request-budget path, separate from host byte admission.
use crate::telemetry::bounds::{BoundTerms, RequestBound, RequestContract};
use sha2::{Digest, Sha256};
mod contract;

/// Code/data identity is mandatory; no model tokenizer substitution is allowed.
pub trait Tokenizer {
    fn identity(&self) -> (&str, &str);
    fn count(&self, wire: &[u8]) -> Result<u64, CalibrationError>;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CalibrationError {
    #[error("request calibration arithmetic overflow")]
    Overflow,
    #[error("held-out request exceeds calibrated margin")]
    Underbound,
    #[error("request tokenizer contract mismatch")]
    TokenizerMismatch,
    #[error("request wire projection is not valid JSON")]
    Projection,
    #[error("request calibration capability is unavailable")]
    Unavailable,
}

/// Only complete observations from the identical contract contribute. Cached/reasoning
/// counters are not added: input is normalized at the provider boundary.
pub fn margin(contract: &RequestContract, observations: &[RequestBound]) -> Option<u64> {
    observations
        .iter()
        .filter(|b| &b.contract == contract)
        .filter_map(|b| b.estimated_input.zip(b.observed_input))
        .map(|(estimate, observed)| observed.saturating_sub(estimate))
        .max()
}

pub fn check_held_out(bound: &RequestBound) -> Result<(), CalibrationError> {
    let (Some(input), Some(observed)) = (bound.bounded_input, bound.observed_input) else {
        return Err(CalibrationError::Unavailable);
    };
    if observed > input {
        Err(CalibrationError::Underbound)
    } else {
        Ok(())
    }
}

/// Measure the selected projection, not abstract history. The tokenizer-unavailable
/// policy retains the existing explicitly labelled byte heuristic, never a tokenizer claim.
pub fn measure(
    contract: RequestContract,
    wire: &[u8],
    tokenizer: Option<&dyn Tokenizer>,
    context_limit: Option<u64>,
    observations: &[RequestBound],
) -> Result<RequestBound, CalibrationError> {
    verify_tokenizer(&contract, tokenizer)?;
    let contract = contract::selected(contract, wire)?;
    let terms = terms(wire, tokenizer)?;
    let estimated_input = Some(count(wire, tokenizer)?);
    let margin = margin(&contract, observations);
    let bounded_input = estimated_input
        .zip(margin)
        .and_then(|(input, margin)| input.checked_add(margin));
    let capability = if margin.is_some() && bounded_input.is_none() {
        "calibration_overflow_unavailable"
    } else if tokenizer.is_some() {
        "tokenizer_available"
    } else {
        "tokenizer_unavailable_byte_heuristic"
    };
    Ok(RequestBound {
        contract,
        wire_digest: format!("{:x}", Sha256::digest(wire)),
        wire_bytes: wire.len() as u64,
        terms,
        estimated_input,
        observed_input: None,
        margin,
        bounded_input,
        context_limit,
        host_memory_cap_bytes: super::materialization_budget(context_limit) as u64,
        capability: capability.into(),
    })
}

fn verify_tokenizer(
    contract: &RequestContract,
    tokenizer: Option<&dyn Tokenizer>,
) -> Result<(), CalibrationError> {
    let identity = tokenizer.map(Tokenizer::identity);
    if contract.tokenizer.as_deref() != identity.map(|(name, _)| name)
        || contract.tokenizer_version.as_deref() != identity.map(|(_, version)| version)
    {
        return Err(CalibrationError::TokenizerMismatch);
    }
    Ok(())
}

fn count(wire: &[u8], tokenizer: Option<&dyn Tokenizer>) -> Result<u64, CalibrationError> {
    match tokenizer {
        Some(tokenizer) => tokenizer.count(wire),
        None => Ok((wire.len() as u64).div_ceil(3)),
    }
}

fn count_value(
    value: &impl serde::Serialize,
    tokenizer: Option<&dyn Tokenizer>,
) -> Result<u64, CalibrationError> {
    match tokenizer {
        Some(tokenizer) => {
            let bytes = serde_json::to_vec(value).map_err(|_| CalibrationError::Projection)?;
            tokenizer.count(&bytes)
        }
        None => {
            let mut counter = super::ByteCounter(0);
            serde_json::to_writer(&mut counter, value).map_err(|_| CalibrationError::Projection)?;
            Ok((counter.0 as u64).div_ceil(3))
        }
    }
}

struct Framing<'a>(&'a serde_json::Map<String, serde_json::Value>);

impl serde::Serialize for Framing<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        for (key, value) in self.0 {
            if !["tools", "system", "instructions", "messages", "input"].contains(&key.as_str()) {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

fn terms(wire: &[u8], tokenizer: Option<&dyn Tokenizer>) -> Result<BoundTerms, CalibrationError> {
    let root: serde_json::Value =
        serde_json::from_slice(wire).map_err(|_| CalibrationError::Projection)?;
    let value = root.get("response").unwrap_or(&root);
    let null = serde_json::Value::Null;
    let tools = value.get("tools").unwrap_or(&null);
    let mut system = Vec::new();
    for key in ["system", "instructions"] {
        if let Some(head) = value.get(key) {
            system.push(head);
        }
    }
    let source_body = value.get("messages").or_else(|| value.get("input"));
    let mut body_messages = Vec::new();
    let body_count = if let Some(messages) = source_body.and_then(serde_json::Value::as_array) {
        for message in messages {
            if matches!(
                message.get("role").and_then(serde_json::Value::as_str),
                Some("system" | "developer")
            ) {
                system.push(message);
            } else {
                body_messages.push(message);
            }
        }
        count_value(&body_messages, tokenizer)?
    } else {
        count_value(source_body.unwrap_or(&null), tokenizer)?
    };
    let output_reserve = ["max_output_tokens", "max_completion_tokens", "max_tokens"]
        .iter()
        .find_map(|key| value.get(key).and_then(serde_json::Value::as_u64));
    let framing = match value.as_object() {
        Some(object) => count_value(&Framing(object), tokenizer)?,
        None => count_value(value, tokenizer)?,
    };
    Ok(BoundTerms {
        system: Some(count_value(&system, tokenizer)?),
        tools: Some(count_value(tools, tokenizer)?),
        body: Some(body_count),
        framing: Some(framing),
        output_reserve,
        terminal_reserve: 0,
    })
}

#[cfg(test)]
mod tests;
