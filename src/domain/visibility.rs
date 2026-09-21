//! CONTEXT.md: Visibility Mode — display control per output category
//! (toolCall / userOutput / thought): Hidden, Rolling (fold past max lines,
//! expandable, full text saved to disk), Full (show everything).

use serde::{Deserialize, Serialize};

use crate::types::{VisibilityCategory, VisibilityMode, VisibilitySettings};

/// What the UI should render for one category's output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisibilityProjection {
    /// Whether the UI shows this output at all.
    pub visible: bool,
    /// The text to render — possibly truncated for Rolling mode.
    pub text: String,
    /// Whether text was withheld behind a fold.
    pub folded: bool,
    /// How many lines the fold hides.
    pub fold_count: usize,
}

/// Computes the display projection for one output category.
///
/// IMPORTANT: this function NEVER destroys data — it returns a display
/// projection only. Persist the original `text` regardless of the result:
/// Rolling mode keeps the full text on disk, and Hidden/Full are pure display
/// policy.
#[must_use]
pub fn apply_visibility(
    category: VisibilityCategory,
    text: &str,
    settings: &VisibilitySettings,
) -> VisibilityProjection {
    match settings.mode(category) {
        VisibilityMode::Hidden => VisibilityProjection {
            visible: false,
            text: String::new(),
            folded: false,
            fold_count: 0,
        },
        VisibilityMode::Full => VisibilityProjection {
            visible: true,
            text: text.to_owned(),
            folded: false,
            fold_count: 0,
        },
        // 16-bit targets would truncate; saturating keeps "fold nothing".
        VisibilityMode::Rolling => rolling(
            text,
            usize::try_from(settings.rolling_max_lines).unwrap_or(usize::MAX),
        ),
    }
}

/// Rolling mode: fold once the line count exceeds `max`.
///
/// Empty text has no lines and therefore never folds; `max == 0` folds
/// everything non-empty.
fn rolling(text: &str, max: usize) -> VisibilityProjection {
    // Splitting on \r?\n: CRLF input must not leave stray \r on kept lines.
    let lines: Vec<&str> = if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect()
    };
    if lines.len() <= max {
        return VisibilityProjection {
            visible: true,
            text: text.to_owned(),
            folded: false,
            fold_count: 0,
        };
    }
    VisibilityProjection {
        visible: true,
        text: lines[..max].join("\n"),
        folded: true,
        fold_count: lines.len() - max,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::apply_visibility;
    use crate::types::{VisibilityCategory, VisibilityMode, VisibilitySettings};

    fn settings(mode: VisibilityMode, rolling_max_lines: u32) -> VisibilitySettings {
        VisibilitySettings {
            tool_call: mode,
            user_output: mode,
            thought: mode,
            rolling_max_lines,
        }
    }

    #[test]
    fn hidden_yields_an_invisible_empty_projection() {
        let p = apply_visibility(
            VisibilityCategory::Thought,
            "secret thinking\nline two",
            &settings(VisibilityMode::Hidden, 50),
        );
        assert!(!p.visible);
        assert_eq!(p.text, "");
        assert!(!p.folded);
        assert_eq!(p.fold_count, 0);
    }

    #[test]
    fn full_passes_text_through_untouched() {
        let p = apply_visibility(
            VisibilityCategory::ToolCall,
            "a\nb\nc",
            &settings(VisibilityMode::Full, 1),
        );
        assert!(p.visible);
        assert_eq!(p.text, "a\nb\nc");
        assert!(!p.folded);
        assert_eq!(p.fold_count, 0);
    }

    #[test]
    fn rolling_at_exactly_max_lines_stays_unfolded() {
        let p = apply_visibility(
            VisibilityCategory::UserOutput,
            "a\nb\nc",
            &settings(VisibilityMode::Rolling, 3),
        );
        assert_eq!(p.text, "a\nb\nc");
        assert!(!p.folded);
        assert_eq!(p.fold_count, 0);
    }

    #[test]
    fn rolling_folds_one_line_past_max() {
        let p = apply_visibility(
            VisibilityCategory::UserOutput,
            "a\nb\nc\nd",
            &settings(VisibilityMode::Rolling, 3),
        );
        assert_eq!(p.text, "a\nb\nc");
        assert!(p.folded);
        assert_eq!(p.fold_count, 1);
    }

    #[test]
    fn rolling_counts_the_empty_line_after_a_trailing_newline() {
        let p = apply_visibility(
            VisibilityCategory::UserOutput,
            "a\nb\n",
            &settings(VisibilityMode::Rolling, 1),
        );
        assert_eq!(p.text, "a");
        assert!(p.folded);
        // "a", "b", "" — three lines, one kept.
        assert_eq!(p.fold_count, 2);
    }

    #[test]
    fn rolling_never_folds_empty_text() {
        let p = apply_visibility(
            VisibilityCategory::UserOutput,
            "",
            &settings(VisibilityMode::Rolling, 0),
        );
        assert!(p.visible);
        assert_eq!(p.text, "");
        assert!(!p.folded);
        assert_eq!(p.fold_count, 0);
    }

    #[test]
    fn rolling_max_zero_folds_everything_non_empty() {
        let p = apply_visibility(
            VisibilityCategory::UserOutput,
            "only line",
            &settings(VisibilityMode::Rolling, 0),
        );
        assert!(p.visible);
        assert_eq!(p.text, "");
        assert!(p.folded);
        assert_eq!(p.fold_count, 1);
    }

    #[test]
    fn rolling_strips_carriage_returns_from_kept_lines() {
        let p = apply_visibility(
            VisibilityCategory::UserOutput,
            "a\r\nb\r\nc\r\nd",
            &settings(VisibilityMode::Rolling, 2),
        );
        assert_eq!(p.text, "a\nb");
        assert!(p.folded);
        assert_eq!(p.fold_count, 2);
    }

    #[test]
    fn rolling_folds_multibyte_text_on_char_boundaries() {
        let p = apply_visibility(
            VisibilityCategory::UserOutput,
            "日本語\n🌸絵文字\nthird",
            &settings(VisibilityMode::Rolling, 2),
        );
        assert_eq!(p.text, "日本語\n🌸絵文字");
        assert!(p.folded);
        assert_eq!(p.fold_count, 1);
    }

    #[test]
    fn each_category_uses_its_own_mode() {
        let s = VisibilitySettings {
            tool_call: VisibilityMode::Hidden,
            user_output: VisibilityMode::Full,
            thought: VisibilityMode::Rolling,
            rolling_max_lines: 1,
        };
        assert!(!apply_visibility(VisibilityCategory::ToolCall, "x\ny", &s).visible);
        assert_eq!(
            apply_visibility(VisibilityCategory::UserOutput, "x\ny", &s).text,
            "x\ny"
        );
        assert!(apply_visibility(VisibilityCategory::Thought, "x\ny", &s).folded);
    }
}
