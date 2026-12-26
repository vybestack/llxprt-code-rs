//! Default readable thinking and optional text/call/result live transcript.
mod lookback;
#[cfg(test)]
mod tests;
use clap::ValueEnum;
pub use lookback::{Command, Options};
use serde_json::json;
use std::io::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Emit {
    Thinking,
    Text,
    Calls,
    Results,
    All,
}

#[derive(Default)]
pub(crate) struct Emitter {
    categories: Vec<Emit>,
    assistant_bytes: usize,
    args_bytes: usize,
    output_bytes: usize,
}

impl Emitter {
    pub(crate) fn new(categories: Vec<Emit>) -> Self {
        Self {
            categories,
            ..Self::default()
        }
    }

    pub(crate) fn reset(&mut self) {
        self.assistant_bytes = 0;
        self.args_bytes = 0;
        self.output_bytes = 0;
    }

    fn enabled(&self, category: Emit) -> bool {
        category == Emit::Thinking
            || self.categories.contains(&Emit::All)
            || self.categories.contains(&category)
    }

    fn write(value: serde_json::Value) -> std::io::Result<()> {
        let mut stderr = std::io::stderr().lock();
        serde_json::to_writer(&mut stderr, &value)?;
        stderr.write_all(b"\n")?;
        stderr.flush()
    }

    pub(crate) fn stream_retry(
        &self,
        turn: u32,
        record: &crate::session::StreamRetryRecord,
    ) -> std::io::Result<()> {
        if let Some(event) = self.stream_retry_event(turn, record) {
            Self::write(event)?;
        }
        Ok(())
    }

    fn stream_retry_event(
        &self,
        turn: u32,
        record: &crate::session::StreamRetryRecord,
    ) -> Option<serde_json::Value> {
        self.enabled(Emit::All).then(|| {
            json!({"type":"model_retry","turn":turn,
            "round":record.round,"retry":record.retry,"delay_ms":record.delay_ms,
            "events":record.events,"reason":"sse_transport_interrupted"})
        })
    }

    /// Provisional preview: emitted only while a round streams, never
    /// persisted. Text requires `Emit::Text` (or `All`); thinking is
    /// always enabled, matching the authoritative response path. The
    /// frame is bounded so a long delta cannot overflow the wire cap.
    pub(crate) fn preview(
        &self,
        turn: u32,
        round: usize,
        event: &crate::preview::PreviewEvent,
        secrets: &[String],
    ) -> std::io::Result<()> {
        let (enabled, kind) = match event.field {
            crate::preview::PreviewField::Text => (self.enabled(Emit::Text), "preview_text"),
            crate::preview::PreviewField::Thinking => (true, "preview_thinking"),
        };
        if !enabled {
            return Ok(());
        }
        let text = crate::redact::scrub_secrets(&event.text, secrets);
        Self::write(json!({"type":kind,"turn":turn,"round":round,"text":text,
            "start_byte":event.start_byte,"end_byte":event.end_byte,"provisional":true}))?;
        Ok(())
    }

    /// Retract all provisional previews for a failed/interrupted try.
    pub(crate) fn preview_reset(&self, turn: u32, round: usize) -> std::io::Result<()> {
        Self::write(json!({"type":"preview_reset","turn":turn,"round":round}))?;
        Ok(())
    }

    /// The authoritative response replaces provisional previews exactly once.
    pub(crate) fn preview_commit(&self, turn: u32, round: usize) -> std::io::Result<()> {
        Self::write(json!({"type":"preview_commit","turn":turn,"round":round}))?;
        Ok(())
    }

    pub(crate) fn response(
        &mut self,
        turn: u32,
        round: usize,
        reply: &crate::adapter::LlmResult,
        secrets: &[String],
    ) -> std::io::Result<()> {
        for (category, kind, text) in [
            (Emit::Thinking, "thinking", &reply.thinking),
            (Emit::Text, "assistant_text", &reply.text),
        ] {
            if self.enabled(category) && !text.is_empty() {
                let text = bounded(
                    text,
                    secrets,
                    &mut self.assistant_bytes,
                    crate::limits::MAX_TURN_ASSISTANT_BYTES,
                );
                Self::write(json!({"type":kind,"turn":turn,"round":round,"text":text}))?;
            }
        }
        if self.enabled(Emit::Calls) {
            for (index, call) in reply.calls.iter().enumerate() {
                let args = bounded(
                    &call.args_json,
                    secrets,
                    &mut self.args_bytes,
                    crate::limits::MAX_TURN_ARGS_BYTES,
                );
                Self::write(
                    json!({"type":"tool_call","turn":turn,"round":round,"id":call.id,"name":call.name,"args":args,"index":index,"of":reply.calls.len()}),
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn result(
        &mut self,
        turn: u32,
        round: usize,
        call: &crate::session::ToolCallRecord,
        error_prefix: &str,
        cap: usize,
    ) -> std::io::Result<()> {
        if let Some(event) = self.result_event(turn, round, call, error_prefix, cap)? {
            Self::write(event)?;
        }
        Ok(())
    }

    fn result_event(
        &mut self,
        turn: u32,
        round: usize,
        call: &crate::session::ToolCallRecord,
        error_prefix: &str,
        cap: usize,
    ) -> std::io::Result<Option<serde_json::Value>> {
        if !self.enabled(Emit::Results) {
            return Ok(None);
        }
        let result = if call.ok {
            call.result_live.clone()
        } else {
            format!("{error_prefix}{}", call.result_live)
        };
        // Only admitted live content enters emission. Even an empty live result
        // must not fall back to the durable digest or stored refusal summary.
        let charged = self
            .output_bytes
            .checked_add(result.len())
            .ok_or_else(|| std::io::Error::other("transcript output size overflow"))?;
        if charged > cap {
            return Err(std::io::Error::other("transcript output exceeds turn cap"));
        }
        self.output_bytes = charged;
        Ok(Some(
            json!({"type":"tool_result","turn":turn,"round":round,"id":call.id,
            "ok":call.ok,"refused":call.refused,"result":result}),
        ))
    }
}

fn bounded(text: &str, secrets: &[String], used: &mut usize, cap: usize) -> String {
    let text = crate::redact::scrub_secrets(text, secrets);
    let text = crate::redact::truncate_utf8(text, cap.saturating_sub(*used));
    *used += text.len();
    text
}
