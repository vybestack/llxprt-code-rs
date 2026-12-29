//! What the reducer needs from a stored reply, read without keeping its text.
use crate::{
    reasoning::Continuation,
    session::conversation::{LlmResult, LlmUsage, ToolCall},
};
use serde::{de::Visitor, Deserialize, Deserializer, Serialize};
use serdes_ai::core::messages::FinishReason;
use sha2::{Digest, Sha256};

/// Reads the same JSON as `LlmResult` and refuses what it would refuse.
#[derive(Deserialize)]
pub(super) struct ReplyFacts {
    continuation: Option<Continuation>,
    thinking: TextFacts,
    pub text: TextFacts,
    pub calls: Vec<ToolCall>,
    pub finish_reason: Option<FinishReason>,
    pub usage: LlmUsage,
}
/// `LlmResult` with its long texts left out.
#[derive(Serialize)]
struct Outline<'a> {
    continuation: &'a Option<Continuation>,
    thinking: &'a str,
    text: &'a str,
    calls: &'a [ToolCall],
    finish_reason: &'a Option<FinishReason>,
    usage: &'a LlmUsage,
}
impl ReplyFacts {
    /// The facts of a reply that is about to be stored. Everything but the plain texts goes
    /// through JSON, so a reply that could not be read back is refused here too.
    pub fn of(reply: &LlmResult) -> serde_json::Result<Self> {
        let outline = serde_json::to_string(&Outline {
            continuation: &reply.continuation,
            thinking: "",
            text: "",
            calls: &reply.calls,
            finish_reason: &reply.finish_reason,
            usage: &reply.usage,
        })?;
        Ok(Self {
            thinking: TextFacts::of(&reply.thinking),
            text: TextFacts::of(&reply.text),
            ..serde_json::from_str(&outline)?
        })
    }
    /// Matches `LlmResult::has_round_content`.
    pub fn has_round_content(&self) -> bool {
        !self.calls.is_empty()
            || !self.text.blank
            || self.thinking.len > 0
            || self.continuation.is_some()
    }
    /// Matches `LlmResult::assistant_bytes`.
    pub fn assistant_bytes(&self) -> usize {
        self.text
            .len
            .saturating_add(self.thinking.len)
            .saturating_add(self.continuation.as_ref().map_or(0, |s| s.bytes()))
    }
}

pub(super) struct TextFacts {
    len: usize,
    pub blank: bool,
    pub hash: [u8; 32],
}
impl TextFacts {
    fn of(text: &str) -> Self {
        Self {
            len: text.len(),
            blank: text.trim().is_empty(),
            hash: Sha256::digest(text).into(),
        }
    }
}
impl<'de> Deserialize<'de> for TextFacts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Facts;
        impl Visitor<'_> for Facts {
            type Value = TextFacts;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string")
            }
            fn visit_str<E>(self, text: &str) -> Result<TextFacts, E> {
                Ok(TextFacts::of(text))
            }
        }
        deserializer.deserialize_str(Facts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_match_the_whole_reply() {
        for (text, thinking) in [
            ("", ""),
            (" \n\t", ""),
            ("", "why"),
            ("line one\nline \"two\" \u{e9}\u{1f600}", "a\\b"),
        ] {
            let whole = LlmResult {
                continuation: None,
                thinking: thinking.into(),
                text: text.into(),
                calls: Vec::new(),
                finish_reason: Some(FinishReason::Stop),
                usage: Default::default(),
            };
            let json = serde_json::to_string(&whole).unwrap();
            let read: ReplyFacts = serde_json::from_str(&json).unwrap();
            for facts in [read, ReplyFacts::of(&whole).unwrap()] {
                assert_eq!(facts.has_round_content(), whole.has_round_content());
                assert_eq!(facts.assistant_bytes(), whole.assistant_bytes());
                assert_eq!(facts.text.blank, text.trim().is_empty());
                assert_eq!(facts.text.hash, <[u8; 32]>::from(Sha256::digest(text)));
                assert_eq!(facts.finish_reason, whole.finish_reason);
                assert!(facts.usage == whole.usage);
            }
        }
    }

    #[test]
    fn facts_refuse_what_the_whole_reply_refuses() {
        let whole = LlmResult {
            continuation: None,
            thinking: String::new(),
            text: "text".into(),
            calls: Vec::new(),
            finish_reason: None,
            usage: Default::default(),
        };
        let good = serde_json::to_value(&whole).unwrap();
        for field in ["thinking", "text", "calls", "usage"] {
            let mut missing = good.clone();
            missing.as_object_mut().unwrap().remove(field);
            let mut mistyped = good.clone();
            mistyped[field] = 7.into();
            for bad in [missing, mistyped] {
                let bad = bad.to_string();
                assert!(serde_json::from_str::<LlmResult>(&bad).is_err(), "{field}");
                assert!(serde_json::from_str::<ReplyFacts>(&bad).is_err(), "{field}");
            }
        }
    }
}
