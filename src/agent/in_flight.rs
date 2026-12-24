//! The synced reply batch already contains ToolStart for every admitted call.
use super::*;

impl Turn<'_> {
    pub(super) fn dispatch_recorded(
        &self,
        config: &crate::tools::ToolConfig,
        call: &ToolCall,
        parsed: JsonValue,
        body_budget: usize,
    ) -> Result<(bool, String), ToolCallFailure> {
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
            read_hint: None,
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
        let executor = crate::tools::DirectExecutor::new(config);
        Ok(match crate::tools::Executor::execute(&executor, admitted) {
            Ok(outcome) => (outcome.ok, outcome.text),
            Err(error) => (
                false,
                crate::redact::truncate_utf8(format!("error: execution lost: {error}"), cap),
            ),
        })
    }
}

#[cfg(test)]
mod tests;
