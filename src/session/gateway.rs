use super::*;
use crate::context_gateway::{ExecutionIntent, RenderPublication};
use log_file::{records::SendIntent, AdmittedCall, CalibrationPair, InheritedPrefix, SendPermit};

impl SessionStore {
    /// Low-level append boundaries for callers supplying their own send identity.
    pub fn send_intent(
        &self,
        r: &ReservedRequest,
        intent: SendIntent,
    ) -> Result<SendPermit, StoreError> {
        Ok(self.log()?.send_intent(&r.request, intent)?)
    }
    pub fn admit_reply(
        &self,
        r: &ReservedRequest,
        identity: &str,
        reply: &mut crate::session::conversation::LlmResult,
        executions: Vec<ExecutionIntent>,
    ) -> Result<(), StoreError> {
        Ok(self
            .log()?
            .admit_reply(&r.request, identity, reply, executions)?)
    }
    pub(crate) fn publish_render_contract(
        &self,
        r: &ReservedRequest,
        publication: RenderPublication,
    ) -> Result<bool, StoreError> {
        publication
            .validate()
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        Ok(self
            .log()?
            .publish_render_contract(&r.request, &publication)?)
    }
    pub(crate) fn provider_intent(
        &self,
        r: &ReservedRequest,
        intent: SendIntent,
    ) -> Result<SendPermit, StoreError> {
        Ok(self.log()?.conversation_send(&r.request, intent)?)
    }
    pub(crate) fn reject_send(
        &self,
        r: &ReservedRequest,
        identity: &str,
        retryable: bool,
    ) -> Result<(), StoreError> {
        Ok(self.log()?.reject_send(&r.request, identity, retryable)?)
    }
    pub(crate) fn admit_provider_response(
        &self,
        r: &ReservedRequest,
        identity: &str,
        reply: &mut crate::session::conversation::LlmResult,
        executions: Vec<ExecutionIntent>,
        input: Option<u64>,
        projection: (
            crate::session::conversation::Project<'_>,
            Option<crate::session::buckets::ServingBucket>,
        ),
    ) -> Result<(), StoreError> {
        Ok(self
            .log()?
            .admit_projected_reply(&r.request, identity, reply, executions, input, projection)?)
    }
    pub(crate) fn calibration_pairs(&self) -> Result<Vec<CalibrationPair>, StoreError> {
        Ok(self.log()?.calibration_pairs()?)
    }
    pub(crate) fn inherited_prefix(
        &self,
        branch: &str,
        parent: &str,
    ) -> Result<Option<InheritedPrefix>, StoreError> {
        Ok(self.log()?.inherited_prefix(branch, parent)?)
    }
    pub(crate) fn last_admitted_call(
        &self,
        branch: &str,
    ) -> Result<Option<AdmittedCall>, StoreError> {
        Ok(self.log()?.last_admitted_call(branch)?)
    }
}
