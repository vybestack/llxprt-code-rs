//! The synced reply batch already contains ToolStart for every admitted call.
use super::*;

impl Turn<'_> {
    pub(super) fn dispatch_recorded(
        &self,
        config: &crate::tools::ToolConfig,
        call: &ToolCall,
        parsed: JsonValue,
        body_budget: usize,
    ) -> (bool, String) {
        if known_tool(&call.name, self.allow_shell) {
            crate::tools::execute_tool_with_limit(
                &self.cwd,
                &call.name,
                parsed,
                config,
                body_budget,
            )
        } else {
            (
                false,
                crate::redact::truncate_utf8(
                    helpers::naming_failure(self.allow_shell, &call.name),
                    config.max_output_bytes.min(body_budget),
                ),
            )
        }
    }
}

#[cfg(test)]
mod tests;
