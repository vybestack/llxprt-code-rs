//! The one policy for turning untrusted text into terminal cells:
//! control neutralization, cluster segmentation and display width.
//!
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Largest grapheme cluster painted as-is; longer ones are replaced.
pub const CLUSTER_CAP: usize = 32;
/// Columns between tab stops.
pub const TAB_STOP: u16 = 4;
/// Where a terminal's own tab stops are, for text written unwrapped.
const TERMINAL_TAB: u16 = 8;

/// Characters a terminal would act on, or that reorder what the user
/// reads. They are never written to the terminal.
fn hostile(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

fn replacement(ch: char) -> &'static str {
    match ch {
        '\u{1b}' => "\u{241b}",
        '\r' => "\u{240d}",
        '\n' => "\u{2424}",
        '\t' => " ",
        _ => "\u{fffd}",
    }
}

/// One paintable cell group: the text to emit and its column width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glyph<'a> {
    /// Byte offset in the source string.
    pub offset: usize,
    pub source: &'a str,
    pub shown: &'a str,
    pub width: u16,
}

fn glyph(offset: usize, source: &str) -> Glyph<'_> {
    let shown = match source.chars().find(|c| hostile(*c)) {
        Some(c) => replacement(c),
        None if source.len() > CLUSTER_CAP => "\u{fffd}",
        None => source,
    };
    Glyph {
        offset,
        source,
        shown,
        width: shown.width() as u16,
    }
}

/// Clusters of `text` in source order, made safe to paint.
pub fn glyphs(text: &str) -> impl Iterator<Item = Glyph<'_>> {
    text.grapheme_indices(true)
        .map(|(offset, source)| glyph(offset, source))
}

pub fn text_width(text: &str) -> u16 {
    glyphs(text).fold(0u16, |total, g| total.saturating_add(g.width))
}

/// `text` for a clipboard or a selectable view: line breaks and tabs
/// stay, other characters a terminal would act on are removed.
pub fn plain_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .filter(|c| matches!(c, '\n' | '\t') || !hostile(*c))
        .collect()
}

/// Byte ranges of the rows a terminal of `width` columns shows for
/// `text`, breaking only at line ends and the right margin.
pub fn terminal_rows(text: &str, width: u16) -> Vec<std::ops::Range<usize>> {
    let mut rows = Vec::new();
    let (mut start, mut used) = (0, 0u16);
    for (offset, source) in text.grapheme_indices(true) {
        if source.ends_with('\n') {
            rows.push(start..offset);
            (start, used) = (offset + source.len(), 0);
            continue;
        }
        if source == "\t" {
            // A terminal stops at the margin; a tab never wraps.
            if used < width {
                used = ((used / TERMINAL_TAB + 1) * TERMINAL_TAB).min(width.saturating_sub(1));
            }
            continue;
        }
        let width_here = glyph(offset, source).width;
        if used + width_here > width && used > 0 {
            rows.push(start..offset);
            (start, used) = (offset, 0);
        }
        used += width_here;
    }
    rows.push(start..text.len());
    rows
}

/// Split into rows of at most `width` columns, breaking after a space
/// when the row has one.
pub fn wrap(text: &str, width: u16) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    for glyph in glyphs(text) {
        if used + glyph.width > width && !row.is_empty() {
            let at = row.rfind(' ').map_or(row.len(), |i| i + 1);
            let rest = row.split_off(at);
            used = text_width(&rest);
            rows.push(std::mem::replace(&mut row, rest).trim_end().to_string());
        }
        row.push_str(glyph.shown);
        used += glyph.width;
    }
    rows.push(row);
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_and_overrides_never_survive() {
        let shown: String = glyphs("a\u{1b}]52;\u{7}\u{202e}\r\u{9b}z")
            .map(|g| g.shown)
            .collect();
        assert!(shown.chars().all(|c| !hostile(c)), "{shown:?}");
    }

    #[test]
    fn clusters_keep_their_width() {
        assert_eq!(text_width("e\u{301}"), 1);
        assert_eq!(text_width("\u{6f22}\u{5b57}"), 4);
        assert_eq!(text_width("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}"), 2);
        assert_eq!(text_width("\u{1f1fa}\u{1f1f8}x"), 3);
    }
}
