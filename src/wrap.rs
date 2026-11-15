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
    /// horizontal scrolling.
    NoBreak,
    /// Wrap after the last space or break character that fits; a word
    /// without a break character that is longer than the width is
    /// hard-cut so no content is hidden.
    #[default]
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
mod tests;
