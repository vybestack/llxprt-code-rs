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
    pub(super) fn verbatim(text: String) -> Self {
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

fn terminal(telemetry: &Telemetry) -> Result<log_file::records::Telemetry, StoreError> {
    serde_json::to_value(telemetry)
        .map(log_file::records::Telemetry)
        .map_err(|e| StoreError::Invalid(e.to_string()))
}
impl SessionStore {
    pub(crate) fn rounds(&self, r: &ReservedRequest) -> Result<Vec<RoundRecord>, StoreError> {
        Ok(self.log()?.rounds(&r.request)?)
    }
    pub fn complete_provider_tool(
        &self,
        r: &ReservedRequest,
        call: &ToolCallRecord,
        admission: Option<log_file::records::Admission>,
    ) -> Result<(), StoreError> {
        self.complete_tool_message(r, call, admission).map(drop)
    }
    pub(crate) fn complete_tool_message(
        &self,
        r: &ReservedRequest,
        call: &ToolCallRecord,
        admission: Option<log_file::records::Admission>,
    ) -> Result<log_file::records::Message, StoreError> {
        Ok(self
            .log()?
            .complete_admitted_tool(&r.request, call, admission)?)
    }
    pub fn finalize(
        &self,
        r: &ReservedRequest,
        summary: &str,
        telemetry: &Telemetry,
    ) -> Result<(), StoreError> {
        self.close_ingress(r, true)?;
        Ok(self
            .log()?
            .finalize(&r.request, summary, Some(terminal(telemetry)?))?)
    }
    pub fn fail(
        &self,
        r: &ReservedRequest,
        error: &str,
        telemetry: &Telemetry,
    ) -> Result<(), StoreError> {
        self.close_ingress(r, false)?;
        Ok(self
            .log()?
            .fail(&r.request, error, Some(terminal(telemetry)?))?)
    }
}

impl SessionStore {
    pub(crate) fn recover_provider_turns(
        &self,
        r: &ReservedRequest,
    ) -> Result<log_file::Recovery, StoreError> {
        Ok(self.log()?.recovery(&r.request)?)
    }
    pub fn record_stream_retry(
        &self,
        r: &ReservedRequest,
        record: StreamRetryRecord,
    ) -> Result<(), StoreError> {
        Ok(self.log()?.record_stream_retry(&r.request, record)?)
    }
    pub(crate) fn observe_epoch_usage(
        &self,
        r: &ReservedRequest,
        epoch: u64,
        input: Option<u64>,
        cached: Option<u64>,
        armed: bool,
    ) -> Result<(), StoreError> {
        Ok(self
            .log()?
            .observe_epoch_usage(&r.request, epoch, input, cached, armed)?)
    }
    pub(crate) fn record_command_answer(
        &self,
        r: &ReservedRequest,
        summary: &str,
    ) -> Result<(), StoreError> {
        let message = crate::session::conversation::assistant_request(
            &crate::session::conversation::LlmResult {
                continuation: None,
                thinking: String::new(),
                text: summary.to_owned(),
                calls: vec![],
                finish_reason: None,
                usage: Default::default(),
            },
        );
        self.follow_up(r, &message)
    }
    pub(crate) fn follow_up(
        &self,
        r: &ReservedRequest,
        message: &log_file::records::Message,
    ) -> Result<(), StoreError> {
        Ok(self.log()?.follow_up(&r.request, message)?)
    }
}
