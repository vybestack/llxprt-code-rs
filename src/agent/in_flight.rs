//! The synced reply batch already contains ToolStart for every admitted call.
use super::*;

impl Turn<'_> {
    pub(super) fn dispatch_recorded(
        &self,
        direct_executor: &crate::tools::DirectExecutor<'_>,
        config: &crate::tools::ToolConfig,
        call: &ToolCall,
        parsed: JsonValue,
        body_budget: usize,
        (round, ordinal): (usize, usize),
    ) -> Result<(bool, String), ToolCallFailure> {
        if crate::jsonl::host::enabled() {
            let reply = crate::jsonl::host::invoke(&call.name, &call.args_json, round, ordinal)
                .map_err(|()| ToolCallFailure::Interrupted("owner reply lost".into()))?;
            // Fail closed on protocol drift or redaction rather than let the
            // ordinary output renderer silently alter a critical receipt.
            if reply.1.len() > crate::jsonl::host::RECEIPT_BYTES.min(body_budget)
                || crate::redact::scrub_secrets(&reply.1, &self.secrets) != reply.1
            {
                return Err(ToolCallFailure::OutputCap);
            }
            return Ok(reply);
        }
        if super::isolated::selected() {
            return super::isolated::dispatch(&call.name, &parsed)
                .map_err(|e| ToolCallFailure::Interrupted(e.into()));
        }
        let admitted_here = match &self.container {
            Some(selection) => {
                super::container::admitted(&call.name, self.allow_shell, &selection.record.grants)
            }
            None => known_tool(&call.name, self.allow_shell),
        };
        let cap = config.max_output_bytes.min(body_budget);
        if !admitted_here {
            let notice = helpers::naming_failure(&self.advertised_tools(), &call.name);
            return Ok((false, crate::redact::truncate_utf8(notice, cap)));
        }
        let admitted = crate::tools::AdmittedCall {
            name: &call.name,
            args: parsed,
            result_cap: cap,
            shell_cap: Some(config.shell.max_shell_output),
            timeout_seconds: None,
            read_hint: (call.name == "read_file").then_some(cap),
        };
        if self.container.is_some() {
            // Dispatch through the single live attachment. Loss of evidence
            // ends the turn; never resend or fall back.
            let mut holder = self.container_attachment.borrow_mut();
            let attachment = holder.as_mut().ok_or_else(|| {
                ToolCallFailure::Interrupted("container turn has no live attachment".to_string())
            })?;
            let deadline = self.deadline.map(tokio::time::Instant::into_std);
            return attachment
                .execute(admitted, config, deadline)
                .map(|outcome| (outcome.ok, outcome.text))
                .map_err(|failure| match failure {
                    super::container::CallFailure::TurnTime => ToolCallFailure::TurnTime,
                    super::container::CallFailure::Lost(_) => ToolCallFailure::Interrupted(
                        "execution channel lost; effects are unknown".to_string(),
                    ),
                });
        }
        // Direct executor: the shared library in-process. No pipes, frames,
        // or runtime probes on this path.
        crate::tools::Executor::execute(direct_executor, admitted)
            .map(|outcome| (outcome.ok, outcome.text))
            .map_err(|error| ToolCallFailure::Interrupted(error.to_string()))
    }
}

#[cfg(test)]
mod tests;
