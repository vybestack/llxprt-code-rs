use super::*;
use crate::telemetry::Telemetry;

pub struct ToolResultProjection {
    /// Sanitized admitted content sent to the provider (the drop stub when the
    /// filter verdict is DropBulk, which stays a stub on both projections).
    pub live: String,
    /// Existing filter representation/digest recorded into the round.
    pub persisted: String,
}

impl ToolResultProjection {
    /// Below-threshold behavior: one string, both projections identical.
    fn verbatim(text: String) -> Self {
        Self {
            live: text.clone(),
            persisted: text,
        }
    }
}

/// Content-free by design: the live projection is exactly the payload the
/// persisted representation exists to keep out of logs and panics, so `Debug`
/// reports only the two lengths (#66).
impl std::fmt::Debug for ToolResultProjection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolResultProjection")
            .field("live", &self.live.len())
            .field("persisted", &self.persisted.len())
            .finish()
    }
}

fn terminal(telemetry: &Telemetry) -> Result<session_log::records::Telemetry, StoreError> {
    serde_json::to_value(telemetry)
        .map(session_log::records::Telemetry)
        .map_err(|e| StoreError::Invalid(e.to_string()))
}
impl SessionStore {
    pub(crate) fn rounds(&self, r: &ReservedRequest) -> Result<Vec<RoundRecord>, StoreError> {
        Ok(self.log()?.rounds(&r.request)?)
    }
    pub(crate) fn complete_provider_tool(
        &self,
        r: &ReservedRequest,
        call: &ToolCallRecord,
    ) -> Result<(), StoreError> {
        Ok(self.log()?.complete_tool(&r.request, call)?)
    }
    pub(crate) fn finalize(
        &self,
        r: &ReservedRequest,
        summary: &str,
        telemetry: &Telemetry,
    ) -> Result<(), StoreError> {
        Ok(self
            .log()?
            .finalize(&r.request, summary, Some(terminal(telemetry)?))?)
    }
    pub(crate) fn fail(
        &self,
        r: &ReservedRequest,
        error: &str,
        telemetry: &Telemetry,
    ) -> Result<(), StoreError> {
        Ok(self
            .log()?
            .fail(&r.request, error, Some(terminal(telemetry)?))?)
    }
}
