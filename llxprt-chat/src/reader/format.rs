//! Replaceable block formatters. A formatter turns one source line into
//! typed spans that keep their source offsets. Text stays untrusted
//! until the grid paints it.

use super::links::Link;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tone {
    #[default]
    Text,
    Heading,
    Strong,
    Emphasis,
    Code,
    Quote,
    Link,
    Dim,
    Header,
    /// Decoration before quoted text; painted, never copied.
    Gutter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// Byte offset in the source line of the first shown byte.
    pub offset: usize,
    pub text: String,
    pub tone: Tone,
    pub link: Option<Link>,
}

impl Span {
    pub fn new(offset: usize, text: impl Into<String>, tone: Tone) -> Self {
        Self {
            offset,
            text: text.into(),
            tone,
            link: None,
        }
    }
}

/// Parser state carried between adjacent lines and chunks of one field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Checkpoint {
    pub in_fence: bool,
}

impl Checkpoint {
    /// Advance over one line without formatting it.
    pub fn advance(&mut self, line: &str) {
        if is_fence(line) {
            self.in_fence = !self.in_fence;
        }
    }
}

pub fn is_fence(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

#[derive(Debug, thiserror::Error)]
pub enum FormatError {
    #[error("output over budget")]
    OutputLimit,
    #[error("invalid source offset")]
    Offset,
}

/// Charge both the span descriptors and their payload to this source line.
pub struct Spans {
    spans: Vec<Span>,
    remaining: usize,
}

impl Spans {
    pub fn push(&mut self, span: Span) -> Result<(), FormatError> {
        let cost = size_of::<Span>()
            + span.text.capacity()
            + span.link.as_ref().map_or(0, |l| l.as_str().len());
        self.remaining = self
            .remaining
            .checked_sub(cost)
            .ok_or(FormatError::OutputLimit)?;
        self.spans.push(span);
        Ok(())
    }
}

pub trait Formatter: Send + Sync {
    fn format(
        &self,
        slice: &str,
        checkpoint: &mut Checkpoint,
        out: &mut Spans,
    ) -> Result<(), FormatError>;

    /// Advance across a non-visible line without building its spans.
    fn advance(&self, _line: &str, _checkpoint: &mut Checkpoint) {}
}

#[derive(Clone)]
pub struct RegisteredFormat {
    pub id: String,
    pub contributor: String,
    pub formatter: Arc<dyn Formatter>,
}

impl std::fmt::Debug for RegisteredFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RegisteredFormat").field(&self.id).finish()
    }
}

impl RegisteredFormat {
    pub fn line(&self, line: &str, checkpoint: &mut Checkpoint) -> Vec<Span> {
        let mut out = Spans {
            spans: Vec::new(),
            remaining: 256 + line.len() * 48,
        };
        let result = self
            .formatter
            .format(line, checkpoint, &mut out)
            .and_then(|()| {
                if out.spans.iter().all(|s| line.is_char_boundary(s.offset)) {
                    Ok(out.spans)
                } else {
                    Err(FormatError::Offset)
                }
            });
        result.unwrap_or_else(|error| {
            vec![Span::new(
                0,
                format!("[formatter {}: {error}]", self.id),
                Tone::Header,
            )]
        })
    }
}

/// Source exactly as stored; bare web links remain activatable.
pub struct Plain;

impl Formatter for Plain {
    fn format(&self, line: &str, _: &mut Checkpoint, out: &mut Spans) -> Result<(), FormatError> {
        bare_links(line, 0, Tone::Text)
            .into_iter()
            .try_for_each(|span| out.push(span))
    }
}

/// Split `text` around valid bare web links.
pub fn bare_links(text: &str, base: usize, tone: Tone) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut done = 0;
    let mut from = 0;
    while let Some(found) = text[from..].find("http") {
        let start = from + found;
        let end = text[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`' | ')' | ']'))
            .map_or(text.len(), |n| start + n);
        let candidate = text[start..end].trim_end_matches(['.', ',', ';', ':', '!']);
        from = end.max(start + 4);
        let Ok(link) = Link::parse(candidate) else {
            continue;
        };
        if start > done {
            spans.push(Span::new(base + done, &text[done..start], tone));
        }
        done = start + candidate.len();
        spans.push(Span {
            offset: base + start,
            text: candidate.to_string(),
            tone: Tone::Link,
            link: Some(link),
        });
    }
    if done < text.len() {
        spans.push(Span::new(base + done, &text[done..], tone));
    }
    spans
}
