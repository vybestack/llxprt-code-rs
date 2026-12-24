//! Line-oriented Markdown. No recursion, no HTML and no resource
//! fetching; unfinished markers stay literal.

use super::format::{bare_links, is_fence, Checkpoint, FormatError, Formatter, Span, Spans, Tone};
use super::links::Link;

pub struct Markdown;

impl Formatter for Markdown {
    fn format(
        &self,
        line: &str,
        checkpoint: &mut Checkpoint,
        out: &mut Spans,
    ) -> Result<(), FormatError> {
        self.line(line, checkpoint)
            .into_iter()
            .try_for_each(|span| out.push(span))
    }

    fn advance(&self, line: &str, checkpoint: &mut Checkpoint) {
        checkpoint.advance(line);
    }
}

impl Markdown {
    fn line(&self, line: &str, checkpoint: &mut Checkpoint) -> Vec<Span> {
        if is_fence(line) {
            checkpoint.advance(line);
            return vec![Span::new(0, line, Tone::Dim)];
        }
        if checkpoint.in_fence {
            return vec![Span::new(0, line, Tone::Code)];
        }
        let indent = line.len() - line.trim_start().len();
        let body = &line[indent..];
        let level = body.len() - body.trim_start_matches('#').len();
        if (1..=6).contains(&level) && body[level..].starts_with(' ') {
            return vec![Span::new(
                indent + level + 1,
                &body[level + 1..],
                Tone::Heading,
            )];
        }
        if let Some(quote) = body.strip_prefix('>') {
            let mut spans = vec![Span::new(indent, "\u{2502} ", Tone::Gutter)];
            let text = quote.strip_prefix(' ').unwrap_or(quote);
            spans.extend(inline(text, line.len() - text.len(), Tone::Quote));
            return spans;
        }
        let mut spans = Vec::new();
        if indent > 0 {
            spans.push(Span::new(0, &line[..indent], Tone::Text));
        }
        if let Some(item) = ["- ", "* ", "+ "]
            .iter()
            .find_map(|marker| body.strip_prefix(marker))
        {
            spans.push(Span::new(indent, "\u{2022} ", Tone::Text));
            spans.extend(inline(item, indent + 2, Tone::Text));
        } else {
            spans.extend(inline(body, indent, Tone::Text));
        }
        spans
    }
}

/// A recognised inline construct starting at the head of `rest`.
struct Token {
    used: usize,
    spans: Vec<Span>,
}

fn delimited(rest: &str, base: usize, marker: &str, tone: Tone) -> Option<Token> {
    let inner = rest.strip_prefix(marker)?;
    let end = inner.find(marker).filter(|end| *end > 0)?;
    let content = &inner[..end];
    if tone != Tone::Code && (content.starts_with(' ') || content.ends_with(' ')) {
        return None;
    }
    Some(Token {
        used: end + marker.len() * 2,
        spans: vec![Span::new(base + marker.len(), content, tone)],
    })
}

/// `[label](url)`. A rejected destination is left entirely literal.
fn labelled_link(rest: &str, base: usize) -> Option<Token> {
    let inner = rest.strip_prefix('[')?;
    let split = inner.find("](")?;
    let label = &inner[..split];
    let after = &inner[split + 2..];
    let close = after.find(')')?;
    let used = split + close + 4;
    let Ok(link) = Link::parse(&after[..close]) else {
        return Some(Token {
            used,
            spans: vec![Span::new(base, &rest[..used], Tone::Text)],
        });
    };
    // The destination is always shown next to the label.
    let shown = [
        (base + 1, label.to_string()),
        (base + split + 3, format!(" <{}>", link.as_str())),
    ];
    let spans = shown
        .into_iter()
        .map(|(offset, text)| Span {
            offset,
            text,
            tone: Tone::Link,
            link: Some(link.clone()),
        })
        .collect();
    Some(Token { used, spans })
}

fn token(rest: &str, base: usize, after_word: bool) -> Option<Token> {
    delimited(rest, base, "`", Tone::Code)
        .or_else(|| delimited(rest, base, "**", Tone::Strong))
        .or_else(|| delimited(rest, base, "*", Tone::Emphasis))
        .or_else(|| {
            // Underscores inside identifiers are not emphasis.
            (!after_word)
                .then(|| delimited(rest, base, "_", Tone::Emphasis))
                .flatten()
        })
        .or_else(|| labelled_link(rest, base))
}

fn inline(text: &str, base: usize, tone: Tone) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut plain = 0;
    let mut at = 0;
    let mut after_word = false;
    while let Some(ch) = text[at..].chars().next() {
        let found = matches!(ch, '`' | '*' | '_' | '[')
            .then(|| token(&text[at..], base + at, after_word))
            .flatten();
        after_word = ch.is_alphanumeric();
        match found {
            Some(found) => {
                spans.extend(bare_links(&text[plain..at], base + plain, tone));
                spans.extend(found.spans);
                at += found.used;
                plain = at;
            }
            None => at += ch.len_utf8(),
        }
    }
    spans.extend(bare_links(&text[plain..], base + plain, tone));
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(line: &str) -> String {
        Markdown
            .line(line, &mut Checkpoint::default())
            .into_iter()
            .map(|s| s.text)
            .collect()
    }

    #[test]
    fn markers_are_interpreted_and_rejected_links_stay_text() {
        assert_eq!(shown("## Title"), "Title");
        assert_eq!(shown("- **b** and `c`"), "\u{2022} b and c");
        assert_eq!(shown("[x](javascript:a(1))"), "[x](javascript:a(1))");
        assert_eq!(shown("[g](https://a.test/)"), "g <https://a.test/>");
        assert_eq!(shown("read_file and a * b"), "read_file and a * b");
        assert_eq!(shown("<b>inert</b>"), "<b>inert</b>");
    }

    #[test]
    fn fence_state_carries_across_lines() {
        let mut checkpoint = Checkpoint::default();
        Markdown.line("```rust", &mut checkpoint);
        let spans = Markdown.line("**raw**", &mut checkpoint);
        assert_eq!(spans, vec![Span::new(0, "**raw**", Tone::Code)]);
    }
}
