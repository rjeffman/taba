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
