//! CONTEXT.md: Magic Words — provider prompt keywords ("ultracode",
//! "ultrathink", "orchestrate", "workflowz") highlighted visually at input
//! time. The list is hardcoded and cannot be added to or changed in settings.

use serde::{Deserialize, Serialize};

/// Hardcoded Magic Words; NOT configurable (CONTEXT.md).
pub const MAGIC_WORDS: [&str; 4] = ["ultracode", "ultrathink", "orchestrate", "workflowz"];

/// One match span inside the input, for UI highlighting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MagicWordMatch {
    /// The canonical (lowercase) magic word from [`MAGIC_WORDS`].
    pub word: String,
    /// Inclusive **byte** offset of the match start in the input.
    pub start: usize,
    /// Exclusive **byte** offset of the match end in the input.
    ///
    /// Byte offsets, not char counts: the webview slices the original string
    /// and Rust string indexing is byte-based. Magic Words are ASCII, so a
    /// match never straddles a multi-byte boundary.
    pub end: usize,
}

/// A word character: an adjacent one disqualifies a whole-word hit.
fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Finds every Magic Word in `input`, case-insensitively, matching only whole
/// words (adjacent letters/digits/underscores disqualify a hit).
///
/// Matches are sorted by `start`, then by `end`.
#[must_use]
pub fn find_magic_words(input: &str) -> Vec<MagicWordMatch> {
    // One pass over the chars, reused for every candidate word. No regex crate
    // is available, and scanning chars (not bytes) keeps multi-byte input safe.
    let chars: Vec<(usize, char)> = input.char_indices().collect();
    let mut matches = Vec::new();

    for (i, &(byte_start, _)) in chars.iter().enumerate() {
        // A word may only start where the previous char is not a word char.
        if i > 0 && is_word_char(chars[i - 1].1) {
            continue;
        }
        for word in MAGIC_WORDS {
            let len = word.chars().count();
            if chars.len() - i < len {
                continue;
            }
            let hit = word
                .chars()
                .zip(chars[i..i + len].iter())
                .all(|(w, &(_, c))| c.to_ascii_lowercase() == w);
            if !hit {
                continue;
            }
            // Trailing boundary: end of input, or a non-word char follows.
            match chars.get(i + len) {
                Some(&(_, c)) if is_word_char(c) => {}
                Some(&(byte_end, _)) => matches.push(MagicWordMatch {
                    word: word.to_owned(),
                    start: byte_start,
                    end: byte_end,
                }),
                None => matches.push(MagicWordMatch {
                    word: word.to_owned(),
                    start: byte_start,
                    end: input.len(),
                }),
            }
        }
    }

    matches.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
    matches
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{MAGIC_WORDS, find_magic_words};

    fn spans(input: &str) -> Vec<(String, usize, usize)> {
        find_magic_words(input)
            .into_iter()
            .map(|m| (m.word, m.start, m.end))
            .collect()
    }

    #[test]
    fn list_is_the_hardcoded_context_md_set() {
        assert_eq!(
            MAGIC_WORDS,
            ["ultracode", "ultrathink", "orchestrate", "workflowz"]
        );
    }

    #[test]
    fn empty_and_non_matching_input_yield_nothing() {
        assert_eq!(spans(""), Vec::<(String, usize, usize)>::new());
        assert_eq!(spans("hello world"), Vec::<(String, usize, usize)>::new());
    }

    #[test]
    fn matching_is_case_insensitive_and_canonicalized() {
        assert_eq!(spans("UltraCode"), vec![("ultracode".to_owned(), 0, 9)]);
        assert_eq!(
            spans("ORCHESTRATE here"),
            vec![("orchestrate".to_owned(), 0, 11)]
        );
    }

    #[test]
    fn only_whole_words_match() {
        assert_eq!(
            spans("superultracode"),
            Vec::<(String, usize, usize)>::new()
        );
        assert_eq!(spans("ultracoded"), Vec::<(String, usize, usize)>::new());
        assert_eq!(spans("ultracodex"), Vec::<(String, usize, usize)>::new());
        assert_eq!(
            spans("ultracode_extra"),
            Vec::<(String, usize, usize)>::new()
        );
        assert_eq!(spans("x_ultracode"), Vec::<(String, usize, usize)>::new());
        assert_eq!(spans("1ultracode"), Vec::<(String, usize, usize)>::new());
        assert_eq!(spans("ultracode!"), vec![("ultracode".to_owned(), 0, 9)]);
        assert_eq!(spans("(workflowz)"), vec![("workflowz".to_owned(), 1, 10)]);
    }

    #[test]
    fn spans_are_exact_within_surrounding_text() {
        assert_eq!(
            spans("say ultracode now"),
            vec![("ultracode".to_owned(), 4, 13)]
        );
    }

    #[test]
    fn matches_are_sorted_by_position_not_scan_order() {
        // "ultracode" precedes "ultrathink" in MAGIC_WORDS but appears later.
        assert_eq!(
            spans("ultrathink ultracode"),
            vec![
                ("ultrathink".to_owned(), 0, 10),
                ("ultracode".to_owned(), 11, 20),
            ]
        );
    }

    #[test]
    fn every_occurrence_is_reported() {
        assert_eq!(
            spans("ultracode orchestrate ULTRACODE"),
            vec![
                ("ultracode".to_owned(), 0, 9),
                ("orchestrate".to_owned(), 10, 21),
                ("ultracode".to_owned(), 22, 31),
            ]
        );
    }

    #[test]
    fn offsets_are_byte_based_after_multibyte_text() {
        // "日本語 " is 10 bytes (3x3 + space).
        let matches = spans("日本語 ultracode");
        assert_eq!(matches, vec![("ultracode".to_owned(), 10, 19)]);
        assert_eq!(&"日本語 ultracode"[10..19], "ultracode");
    }

    #[test]
    fn multibyte_neighbours_do_not_break_word_boundaries() {
        // Non-ASCII chars are not word chars, so they delimit a match.
        let quoted = "「workflowz」";
        assert_eq!(spans(quoted), vec![("workflowz".to_owned(), 3, 12)]);
        assert_eq!(&quoted[3..12], "workflowz");
        assert_eq!(spans("絵ultracode絵").len(), 1);
    }
}
