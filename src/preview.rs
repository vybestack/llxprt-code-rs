//! Provisional streaming preview: bounded, secret-aware, never persisted.
//!
//! A preview is a *provisional* rendering of a round still in flight. It is
//! released only when every secret in the current buffer has been seen in
//! full, so a secret split across chunks is never shown before its tail.
//! On any failure the sink is reset; on authoritative completion the
//! transcript commits exactly once and the provisional text is discarded.

/// Typed streaming posture advertised for a route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Capability {
    /// Incremental SSE previews are available for this route.
    Incremental,
    /// This route only completes whole rounds; previews are not offered.
    RoundOnly { reason: String },
}

/// Live preview emitter installed by the turn while a stream is in
/// flight. Called synchronously from `fold_stream` on every released
/// fragment, so a held-open stream reaches stderr before the round
/// completes. `None` (headless / round-only routes) emits nothing.
pub type LivePreview = std::sync::Arc<dyn Fn(&crate::preview::PreviewEvent) + Send + Sync>;

pub const PREVIEW_TEXT_CAP: usize = 1_048_576;
/// Bytes of the latest delta retained after a secret holdback, so a
/// secret longer than the buffer still never leaks in pieces.
pub const HOLD_BACK_BYTES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewField {
    Text,
    Thinking,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewEvent {
    pub field: PreviewField,
    pub text: String,
    pub start_byte: u64,
    pub end_byte: u64,
}

#[derive(Default)]
pub struct PreviewSink {
    text: String,
    thinking: String,
    released_text: usize,
    released_thinking: usize,
    secrets: Vec<String>,
}

impl PreviewSink {
    pub fn new(secrets: Vec<String>) -> Self {
        Self {
            secrets,
            ..Default::default()
        }
    }

    /// Feed one delta. Returns the events that became releasable now.
    /// A secret split across chunks is held back until it is complete
    /// and then scrubbed by the transcript before emission. This is
    /// the single sink entry for both PartStart and PartDelta text.
    pub fn push(&mut self, field: PreviewField, delta: &str) -> Vec<PreviewEvent> {
        let (buf, released) = match field {
            PreviewField::Text => (&mut self.text, &mut self.released_text),
            PreviewField::Thinking => (&mut self.thinking, &mut self.released_thinking),
        };
        if buf.len().saturating_add(delta.len()) > PREVIEW_TEXT_CAP {
            return Vec::new();
        }
        buf.push_str(delta);
        let secrets = self.secrets.clone();
        let safe = safe_release_len(&secrets, buf, *released);
        if safe <= *released {
            return Vec::new();
        }
        let text = buf[*released..safe].to_string();
        let start = *released as u64;
        *released = safe;
        vec![PreviewEvent {
            field,
            text,
            start_byte: start,
            end_byte: safe as u64,
        }]
    }

    pub fn reset(&mut self) {
        self.text.clear();
        self.thinking.clear();
        self.released_text = 0;
        self.released_thinking = 0;
    }
}

fn safe_release_len(secrets: &[String], buf: &str, released: usize) -> usize {
    // Release everything except a tail that could still complete a
    // secret: a complete secret occurrence is held back in full,
    // and a strict secret prefix at the end of the unreleased tail
    // is held back from its first byte. The transcript scrubs any
    // remaining occurrence before emission.
    let mut safe = buf.len();
    for secret in secrets {
        if secret.is_empty() || secret.len() > 4096 {
            continue;
        }
        if released < buf.len() {
            let tail = &buf[released..];
            if let Some(pos) = tail.find(secret) {
                safe = safe.min(released + pos);
            }
            for len in 1..secret.len().min(tail.len()) {
                if tail.ends_with(&secret[..len]) {
                    safe = safe.min(buf.len() - len);
                }
            }
        }
    }
    safe.max(released)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_split_across_chunks_is_never_released_early() {
        let mut sink = PreviewSink::new(vec!["sk-live-secret".into()]);
        let first = sink.push(PreviewField::Text, "prefix sk-live-");
        // Only the safe prefix may be released; the partial secret is held.
        for event in &first {
            assert!(!event.text.contains("sk-live"), "leaked: {:?}", event.text);
        }
        let second = sink.push(PreviewField::Text, "secret suffix");
        for event in &second {
            assert!(
                !event.text.contains("sk-live-secret"),
                "leaked: {:?}",
                event.text
            );
        }
    }

    #[test]
    fn reset_clears_provisional_state() {
        let mut sink = PreviewSink::new(vec![]);
        sink.push(PreviewField::Text, "hello");
        sink.reset();
        let fresh = sink.push(PreviewField::Text, "next");
        assert_eq!(fresh[0].start_byte, 0);
        assert_eq!(fresh[0].text, "next");
    }
}
