//! Soft line breaks for the code panes.
//!
//! The code panes render one [`AlignedRow`](crate::AlignedRow) per
//! logical line, one rendered line each. When a wrap mode is active,
//! long rows are split into width-bounded segments and every segment
//! that continues on the next rendered line ends with a return glyph
//! (`↵`) so soft breaks are distinguishable from real line ends.
//!
//! Both panes share one vertical scroll, so a row's rendered height is
//! the larger of its two sides' segment counts; the shorter side is
//! padded with blank continuation lines by the caller. [`CodeLayout`]
//! records the resulting row-to-rendered-line mapping, which the
//! scroll and mouse-selection math uses instead of assuming one line
//! per row.

use ratatui::style::Color;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{AlignedRow, CodeToken};

/// How the code panes lay out long lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum WrapMode {
    /// One rendered line per row; overflow is reachable through
    /// horizontal scrolling (the original behavior).
    #[default]
    NoBreak,
    /// Wrap after the last space or break character that fits; a word
    /// without a break character that is longer than the width is
    /// hard-cut so no content is hidden.
    BreakWord,
}

impl WrapMode {
    /// The next mode in the `w` cycle.
    pub(crate) fn next(self) -> Self {
        match self {
            WrapMode::NoBreak => WrapMode::BreakWord,
            WrapMode::BreakWord => WrapMode::NoBreak,
        }
    }

    /// Whether the mode wraps rows into multiple rendered lines.
    pub(crate) fn breaks(self) -> bool {
        !matches!(self, WrapMode::NoBreak)
    }

    /// Status-line label for the mode.
    pub(crate) fn label(self) -> &'static str {
        match self {
            WrapMode::NoBreak => "no-break",
            WrapMode::BreakWord => "break on space",
        }
    }
}

/// Columns used by the line-number gutter (`{n:>5} │ `).
pub(crate) const GUTTER_WIDTH: usize = 8;

/// Soft-wrap indicator appended to segments that continue after a
/// break character.
const WRAP_GLYPH: &str = " ↵";

/// Soft-wrap indicator for mid-word cuts: the extra room keeps the
/// marker apart from the code it truncates.
const HARD_WRAP_GLYPH: &str = "  ↵";

/// Characters after which [`WrapMode::BreakWord`] may wrap.
fn is_break_char(character: char) -> bool {
    character.is_whitespace()
        || matches!(
            character,
            ',' | '.'
                | ';'
                | ':'
                | '!'
                | '?'
                | ')'
                | ']'
                | '}'
                | '>'
                | '"'
                | '\''
                | '`'
                | '/'
                | '\\'
                | '|'
                | '&'
                | '+'
                | '-'
                | '*'
                | '='
                | '%'
                | '^'
                | '~'
                | '·'
                | '»'
        )
}

/// Tokens one row side renders: the highlighted tokens, or the plain
/// text as a single white token when highlighting produced nothing.
pub(crate) fn row_content(tokens: &[CodeToken], text: &str) -> Vec<CodeToken> {
    if tokens.is_empty() && !text.is_empty() {
        vec![CodeToken {
            text: text.to_owned(),
            color: Color::White,
        }]
    } else {
        tokens.to_vec()
    }
}

/// One grapheme cluster of a row side, carrying its token color.
struct Atom<'a> {
    grapheme: &'a str,
    color: Color,
    width: usize,
}

/// Whether a break may follow the grapheme in [`WrapMode::BreakWord`].
fn breaks_after(grapheme: &str) -> bool {
    grapheme.chars().next_back().is_some_and(is_break_char)
}

/// Split one row side into width-bounded segments in break-on-space
/// mode: cut after the last space or break character that fits, and
/// hard-cut only a word without any break character that is longer
/// than the width, so no content is hidden. Every segment that
/// continues on the next rendered line ends with a dark-gray `↵`
/// glyph — roomier when the cut falls inside a word, so the marker
/// reads apart from the code — and the final segment is the real end
/// of the logical line.
pub(crate) fn wrap_tokens(
    tokens: &[CodeToken],
    width: usize,
    mode: WrapMode,
) -> Vec<Vec<CodeToken>> {
    if !mode.breaks() || width == 0 || tokens.iter().all(|token| token.text.is_empty()) {
        return vec![tokens.to_vec()];
    }
    let atoms: Vec<Atom<'_>> = tokens
        .iter()
        .flat_map(|token| {
            token.text.graphemes(true).map(|grapheme| Atom {
                grapheme,
                color: token.color,
                width: grapheme.width(),
            })
        })
        .collect();

    // Continued segments must fit the roomier mid-word glyph.
    let glyph_width = WRAP_GLYPH.width().max(HARD_WRAP_GLYPH.width());
    let mut segments: Vec<Vec<CodeToken>> = Vec::new();
    let mut index = 0;
    while index < atoms.len() {
        let remaining: usize = atoms[index..].iter().map(|atom| atom.width).sum();
        // A segment that will be continued must leave room for the
        // glyph; whatever fits the full width is the final segment.
        let budget = if remaining <= width {
            width
        } else {
            width.saturating_sub(glyph_width).max(1)
        };
        let start = index;
        let mut segment_width = 0;
        let mut last_break: Option<usize> = None;
        while index < atoms.len() {
            let atom = &atoms[index];
            if segment_width + atom.width > budget && index > start {
                break;
            }
            segment_width += atom.width;
            if breaks_after(atom.grapheme) {
                last_break = Some(index + 1);
            }
            index += 1;
        }
        if index < atoms.len()
            && let Some(cut) = last_break
            && cut < index
        {
            // Prefer the last break opportunity that fits.
            index = cut;
        }
        segments.push(chunks(&atoms[start..index]));
    }
    if segments.is_empty() {
        segments.push(Vec::new());
    }
    let continued = segments.len() - 1;
    for segment in &mut segments[..continued] {
        // A cut inside a word gets extra room before the glyph so the
        // marker cannot be mistaken for code.
        let glyph = if ends_at_break_char(segment) {
            WRAP_GLYPH
        } else {
            HARD_WRAP_GLYPH
        };
        segment.push(CodeToken {
            text: glyph.to_owned(),
            color: Color::DarkGray,
        });
    }
    segments
}

/// Whether a segment ends at a break character, so its cut falls on a
/// word boundary rather than inside a word.
fn ends_at_break_char(segment: &[CodeToken]) -> bool {
    segment
        .iter()
        .rev()
        .find_map(|token| token.text.chars().next_back())
        .is_some_and(is_break_char)
}

/// Regroup atoms back into tokens, merging neighbors of one color.
fn chunks(atoms: &[Atom<'_>]) -> Vec<CodeToken> {
    let mut result: Vec<CodeToken> = Vec::new();
    for atom in atoms {
        match result.last_mut() {
            Some(last) if last.color == atom.color => {
                last.text.push_str(atom.grapheme);
            }
            _ => result.push(CodeToken {
                text: atom.grapheme.to_owned(),
                color: atom.color,
            }),
        }
    }
    result
}

/// Rendered-line layout of the code panes under a wrap mode.
#[derive(Debug, Clone, Default)]
pub(crate) struct CodeLayout {
    /// For each logical row, the rendered-line index of its first
    /// segment. Row heights are the running differences.
    pub(crate) row_starts: Vec<usize>,
    /// Total number of rendered lines (at least the row count).
    pub(crate) total_lines: usize,
}

impl CodeLayout {
    /// The logical row occupying a rendered line index.
    pub(crate) fn row_at(&self, line: usize) -> usize {
        match self.row_starts.binary_search(&line) {
            Ok(row) => row,
            Err(next) => next.saturating_sub(1),
        }
    }

    /// Rendered lines the row occupies (at least one).
    pub(crate) fn row_height(&self, row: usize) -> usize {
        let Some(&start) = self.row_starts.get(row) else {
            return 1;
        };
        let end = self
            .row_starts
            .get(row + 1)
            .copied()
            .unwrap_or(self.total_lines);
        end.saturating_sub(start).max(1)
    }
}

/// Compute the rendered-line layout for the aligned rows: each row's
/// height is the larger of its two sides' segment counts, keeping the
/// panes aligned under a shared vertical scroll. Modes that do not
/// break (or an unknown width) degenerate to one line per row.
pub(crate) fn layout_rows(rows: &[AlignedRow], width: usize, mode: WrapMode) -> CodeLayout {
    let mut row_starts = Vec::with_capacity(rows.len());
    let mut total_lines = 0;
    for row in rows {
        row_starts.push(total_lines);
        let original = wrap_tokens(
            &row_content(&row.original_tokens, &row.original_text),
            width,
            mode,
        )
        .len();
        let modified = wrap_tokens(
            &row_content(&row.modified_tokens, &row.modified_text),
            width,
            mode,
        )
        .len();
        total_lines += original.max(modified).max(1);
    }
    CodeLayout {
        row_starts,
        total_lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(text: &str) -> CodeToken {
        CodeToken {
            text: text.to_owned(),
            color: Color::White,
        }
    }

    fn texts(segments: &[Vec<CodeToken>]) -> Vec<String> {
        segments
            .iter()
            .map(|segment| {
                segment
                    .iter()
                    .map(|token| token.text.as_str())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn no_break_keeps_one_segment() {
        let tokens = vec![token("a very long line that would overflow")];
        let segments = wrap_tokens(&tokens, 10, WrapMode::NoBreak);
        assert_eq!(texts(&segments), ["a very long line that would overflow"]);
        assert_eq!(wrap_tokens(&tokens, 0, WrapMode::BreakWord).len(), 1);
    }

    #[test]
    fn break_word_prefers_break_characters() {
        let segments = wrap_tokens(&[token("alpha beta gamma")], 10, WrapMode::BreakWord);
        assert_eq!(texts(&segments), ["alpha  ↵", "beta gamma"]);

        let segments = wrap_tokens(&[token("foo,bar,baz")], 10, WrapMode::BreakWord);
        assert_eq!(texts(&segments), ["foo, ↵", "bar,baz"]);
    }

    #[test]
    fn break_word_hard_cuts_oversized_words() {
        let segments = wrap_tokens(&[token("aaaaaaaabbbb")], 10, WrapMode::BreakWord);
        assert_eq!(texts(&segments), ["aaaaaaa  ↵", "abbbb"]);
    }

    #[test]
    fn mid_word_cuts_get_extra_room_before_the_glyph() {
        // A word-boundary break keeps the tight glyph...
        let segments = wrap_tokens(&[token("aaa bbb ccc")], 10, WrapMode::BreakWord);
        assert_eq!(texts(&segments), ["aaa  ↵", "bbb ccc"]);
        // ...while a cut inside a word leaves more room before the
        // marker so it cannot be mistaken for code.
        let segments = wrap_tokens(&[token("aaabbbccccc")], 10, WrapMode::BreakWord);
        assert_eq!(texts(&segments), ["aaabbbc  ↵", "cccc"]);
    }

    #[test]
    fn wrapping_never_loses_content() {
        let source = "fn main() { let value = compute(alpha, beta); }";
        let segments = wrap_tokens(&[token(source)], 9, WrapMode::BreakWord);
        // Drop the trailing glyph token of each segment; the rest
        // must reassemble the source exactly.
        let joined: String = segments
            .iter()
            .map(|segment| {
                let mut tokens: Vec<&str> =
                    segment.iter().map(|token| token.text.as_str()).collect();
                if tokens
                    .last()
                    .is_some_and(|text| *text == WRAP_GLYPH || *text == HARD_WRAP_GLYPH)
                {
                    tokens.pop();
                }
                tokens.concat()
            })
            .collect();
        assert_eq!(joined, source);
        assert!(segments.len() > 1);
    }

    #[test]
    fn glyph_marks_every_segment_but_the_last() {
        let segments = wrap_tokens(
            &[token("one two three four five six")],
            10,
            WrapMode::BreakWord,
        );
        assert!(segments.len() > 2);
        for segment in &segments[..segments.len() - 1] {
            let text = segment
                .iter()
                .map(|token| token.text.as_str())
                .collect::<String>();
            assert!(text.ends_with('↵'));
        }
        let last = segments
            .last()
            .unwrap()
            .iter()
            .map(|token| token.text.as_str())
            .collect::<String>();
        assert!(!last.contains('↵'));
    }

    #[test]
    fn tokens_split_across_segments_keep_their_colors() {
        let tokens = vec![
            CodeToken {
                text: "red".to_owned(),
                color: Color::Red,
            },
            CodeToken {
                text: "greenblue".to_owned(),
                color: Color::Green,
            },
        ];
        let segments = wrap_tokens(&tokens, 8, WrapMode::BreakWord);
        // "red" + "gr" + glyph, then the rest of the green token.
        assert_eq!(segments[0][0].color, Color::Red);
        assert_eq!(segments[0][0].text, "red");
        assert_eq!(segments[0][1].color, Color::Green);
        assert_eq!(segments[0][1].text, "gr");
        assert_eq!(segments[1][0].color, Color::Green);
        assert_eq!(segments[1][0].text, "eenblue");
    }

    #[test]
    fn wide_characters_count_by_display_width() {
        // Each CJK grapheme is two columns wide.
        let segments = wrap_tokens(&[token("日本語テスト")], 7, WrapMode::BreakWord);
        assert_eq!(texts(&segments), ["日本  ↵", "語テ  ↵", "スト"]);
    }

    #[test]
    fn empty_input_still_yields_one_segment() {
        assert_eq!(texts(&wrap_tokens(&[], 10, WrapMode::BreakWord)), [""]);
        assert_eq!(
            texts(&wrap_tokens(&[token("")], 10, WrapMode::BreakWord)),
            [""]
        );
    }

    fn row(original: &str, modified: &str) -> AlignedRow {
        AlignedRow {
            original_number: (!original.is_empty()).then_some(1),
            original_text: original.to_owned(),
            original_changed: false,
            original_tokens: Vec::new(),
            original_has_comment: false,
            modified_number: (!modified.is_empty()).then_some(1),
            modified_text: modified.to_owned(),
            modified_changed: false,
            modified_tokens: Vec::new(),
            modified_has_comment: false,
        }
    }

    #[test]
    fn layout_heights_are_the_larger_side() {
        let rows = vec![
            row("0123456789x", "short"),
            row("tiny", "0123456789xy"),
            row("a", "b"),
        ];
        let layout = layout_rows(&rows, 10, WrapMode::BreakWord);
        assert_eq!(layout.row_starts, [0, 2, 4]);
        assert_eq!(layout.total_lines, 5);
        assert_eq!(layout.row_height(0), 2);
        assert_eq!(layout.row_height(1), 2);
        assert_eq!(layout.row_height(2), 1);
    }

    #[test]
    fn layout_maps_rendered_lines_back_to_rows() {
        let rows = vec![
            row("0123456789x", "short"),
            row("tiny", "0123456789xy"),
            row("a", "b"),
        ];
        let layout = layout_rows(&rows, 10, WrapMode::BreakWord);
        assert_eq!(layout.row_at(0), 0);
        assert_eq!(layout.row_at(1), 0);
        assert_eq!(layout.row_at(2), 1);
        assert_eq!(layout.row_at(3), 1);
        assert_eq!(layout.row_at(4), 2);
        assert_eq!(layout.row_at(999), 2);
    }

    #[test]
    fn no_break_layout_is_one_line_per_row() {
        let rows = vec![row("long line that would wrap", "x"), row("a", "b")];
        let layout = layout_rows(&rows, 10, WrapMode::NoBreak);
        assert_eq!(layout.row_starts, [0, 1]);
        assert_eq!(layout.total_lines, 2);
        assert_eq!(layout.row_height(0), 1);
    }
}
