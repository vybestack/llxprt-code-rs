//! Version-scoped render publication and identity. Tools are supplied as complete
//! serialized declarations, not a caller-invented size; management bypasses this path.
use crate::request_source::{RequestSource, SliceSource};
use serde::{Deserialize, Serialize};
use serdes_ai::core::{
    ModelRequest, ModelRequestPart, ModelResponse, ModelResponsePart, ToolReturnPart,
};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capability {
    pub version: u64,
    pub serializer_version: u64,
    pub tokenizer_version: Option<String>,
    pub margin_version: u64,
    pub placeholders: bool,
    pub provider_instructions_hash: String,
    pub profile_hash: String,
    pub max_output_tokens: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenderPublication {
    pub capability: Capability,
    pub tools_hash: String,
    pub contract_hash: String,
}
pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

struct HashWriter<'a>(&'a mut Sha256);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl RenderPublication {
    pub fn new(capability: Capability, tools: &[u8]) -> Result<Self, super::GatewayError> {
        if capability.version == 0
            || capability.serializer_version == 0
            || capability.margin_version == 0
        {
            return Err(super::GatewayError::Identity);
        }
        let tools_hash = digest(tools);
        let bytes = serde_json::to_vec(&(&capability, &tools_hash))
            .map_err(|_| super::GatewayError::Identity)?;
        Ok(Self {
            capability,
            tools_hash,
            contract_hash: digest(&bytes),
        })
    }
    /// Hash commits to contract, full request parts, declarations and context version.
    /// Erased payloads cannot be substituted at this boundary; a new contract/checkpoint
    /// must be published before their replacement can acquire a different hash.
    pub fn validate(&self) -> Result<(), super::GatewayError> {
        let bytes = serde_json::to_vec(&(&self.capability, &self.tools_hash))
            .map_err(|_| super::GatewayError::Identity)?;
        if !super::protocol::hash_valid(&self.tools_hash)
            || digest(&bytes) != self.contract_hash
            || self.capability.version == 0
            || self.capability.serializer_version == 0
            || self.capability.margin_version == 0
        {
            return Err(super::GatewayError::Identity);
        }
        Ok(())
    }
    pub fn request_hash(
        &self,
        requests: &[ModelRequest],
        version: u64,
    ) -> Result<String, super::GatewayError> {
        request_hash(&self.contract_hash, requests, version)
    }
    /// [`Self::request_hash`] over a fallible source, one request at a time.
    pub fn request_hash_from(
        &self,
        requests: &mut (impl RequestSource + ?Sized),
        version: u64,
    ) -> Result<String, super::GatewayError> {
        request_hash_from(&self.contract_hash, requests, version)
    }
}

/// [`RenderPublication::request_hash`] for a contract known only by its hash, as the
/// provider ledger records it.
pub fn request_hash(
    contract_hash: &str,
    requests: &[ModelRequest],
    version: u64,
) -> Result<String, super::GatewayError> {
    request_hash_from(contract_hash, &mut SliceSource::new(requests), version)
}

/// Writes exactly the JSON of `("context-request", contract_hash, version, requests)` to
/// the hash, encoding the request array one element at a time.
pub fn request_hash_from(
    contract_hash: &str,
    requests: &mut (impl RequestSource + ?Sized),
    version: u64,
) -> Result<String, super::GatewayError> {
    let mut hash = RequestHash::new(contract_hash, version)?;
    while let Some(request) = requests
        .next_request()
        .map_err(|error| super::GatewayError::Source(error.to_string()))?
    {
        hash.push(request)?;
    }
    Ok(hash.digest())
}

/// The state of [`request_hash_from`] between records, so a pass that already reads the
/// requests for another check can hash them too.
#[derive(Clone)]
pub(crate) struct RequestHash {
    hasher: Sha256,
    empty: bool,
}

impl RequestHash {
    pub(crate) fn new(contract_hash: &str, version: u64) -> Result<Self, super::GatewayError> {
        let mut hasher = Sha256::new();
        hasher.update(b"[\"context-request\",");
        serde_json::to_writer(HashWriter(&mut hasher), contract_hash)
            .map_err(|_| super::GatewayError::Identity)?;
        hasher.update(b",");
        serde_json::to_writer(HashWriter(&mut hasher), &version)
            .map_err(|_| super::GatewayError::Identity)?;
        hasher.update(b",[");
        Ok(Self {
            hasher,
            empty: true,
        })
    }

    pub(crate) fn push(&mut self, request: &ModelRequest) -> Result<(), super::GatewayError> {
        if !self.empty {
            self.hasher.update(b",");
        }
        self.empty = false;
        serde_json::to_writer(HashWriter(&mut self.hasher), request)
            .map_err(|_| super::GatewayError::Identity)
    }

    /// The hash of the requests pushed so far.
    pub(crate) fn digest(&self) -> String {
        format!("{:x}", self.hasher.clone().chain_update(b"]]").finalize())
    }
}
/// Structural call/result legality at the actual send boundary. The typed kernel
/// remains the region/lane legality authority; this checks provider pairing/order.
pub fn legal_requests(requests: &[ModelRequest]) -> Result<(), super::GatewayError> {
    legal_requests_from(&mut SliceSource::new(requests))
}

pub use crate::limits::LEGAL_IDS_MAX;

/// [`legal_requests`] over a fallible source. Pending calls and seen identities carry
/// across record boundaries; the tables hold at most [`LEGAL_IDS_MAX`] identities of at
/// most the existing identity and name lengths, so they stay under 32 MiB.
pub fn legal_requests_from(
    source: &mut (impl RequestSource + ?Sized),
) -> Result<(), super::GatewayError> {
    let mut calls = CallLedger::default();
    while let Some(request) = source
        .next_request()
        .map_err(|error| super::GatewayError::Source(error.to_string()))?
    {
        calls.push(request)?;
    }
    calls.finish()
}

/// Tool calls awaiting results and every identity seen so far.
#[derive(Clone, Default)]
pub(crate) struct CallLedger {
    pending: std::collections::BTreeMap<String, String>,
    seen: std::collections::BTreeSet<String>,
}

impl CallLedger {
    pub(crate) fn push(&mut self, request: &ModelRequest) -> Result<(), super::GatewayError> {
        for part in &request.parts {
            match part {
                ModelRequestPart::ModelResponse(response) => self.open(response)?,
                ModelRequestPart::ToolReturn(result) => self.close(result)?,
                _ if !self.pending.is_empty() => return Err(super::GatewayError::Transition),
                _ => {}
            }
        }
        Ok(())
    }

    /// Every call has its result once the last request is read.
    pub(crate) fn finish(&self) -> Result<(), super::GatewayError> {
        if self.pending.is_empty() {
            Ok(())
        } else {
            Err(super::GatewayError::Transition)
        }
    }

    /// A model reply: no earlier call may still wait, and each new call needs a fresh
    /// identity within the length and table limits.
    fn open(&mut self, response: &ModelResponse) -> Result<(), super::GatewayError> {
        if !self.pending.is_empty() {
            return Err(super::GatewayError::Transition);
        }
        for piece in &response.parts {
            let ModelResponsePart::ToolCall(call) = piece else {
                continue;
            };
            let id = call
                .tool_call_id
                .as_deref()
                .ok_or(super::GatewayError::Identity)?;
            if id.is_empty() || self.seen.contains(id) {
                return Err(super::GatewayError::Identity);
            }
            if id.len() > crate::limits::MAX_TOOL_CALL_ID_BYTES
                || call.tool_name.len() > crate::limits::MAX_TOOL_NAME_BYTES
                || self.seen.len() >= LEGAL_IDS_MAX
            {
                return Err(super::GatewayError::Limit);
            }
            self.seen.insert(id.to_string());
            self.pending.insert(id.to_string(), call.tool_name.clone());
        }
        Ok(())
    }

    /// A tool result answers exactly one waiting call, by identity and tool name.
    fn close(&mut self, result: &ToolReturnPart) -> Result<(), super::GatewayError> {
        let id = result
            .tool_call_id
            .as_deref()
            .ok_or(super::GatewayError::Identity)?;
        if self.pending.remove(id).as_deref() == Some(result.tool_name.as_str()) {
            Ok(())
        } else {
            Err(super::GatewayError::Transition)
        }
    }
}
