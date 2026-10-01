//! CONTEXT.md: Grid Block — one content region for the HTML tool:
//! start coordinate (0-indexed, top-left origin), col/row span, content type,
//! and content.
//!
//! `types::GridBlock` already encodes what the old TypeScript validator had to
//! check by hand: `row`/`col`/`*_span` are `u32` (so non-negative integers by
//! construction) and `content_type` is an enum (so membership is guaranteed).
//! What remains are the invariants the type system cannot express.

use crate::types::GridBlock;

/// Validates one Grid Block. An empty vector means the block is valid.
#[must_use]
pub fn validate_grid_block(block: &GridBlock) -> Vec<String> {
    let mut errors = Vec::new();
    if block.row_span < 1 {
        errors.push("rowSpan must be an integer >= 1".to_owned());
    }
    if block.col_span < 1 {
        errors.push("colSpan must be an integer >= 1".to_owned());
    }
    if block.content.trim().is_empty() {
        errors.push("content must be non-empty".to_owned());
    }
    errors
}

/// Validates a whole grid: every block (errors prefixed with its index) plus
/// pairwise overlap — two blocks overlap when their half-open row ranges and
/// their half-open col ranges both intersect.
///
/// An empty vector means the grid is valid.
#[must_use]
pub fn validate_grid(blocks: &[GridBlock]) -> Vec<String> {
    let mut errors = Vec::new();
    for (i, block) in blocks.iter().enumerate() {
        for e in validate_grid_block(block) {
            errors.push(format!("block {i}: {e}"));
        }
    }
    // ponytail: O(n^2) pairwise scan — fine for the block counts a model emits.
    for i in 0..blocks.len() {
        for j in (i + 1)..blocks.len() {
            let a = &blocks[i];
            let b = &blocks[j];
            if overlaps(a, b) {
                errors.push(format!("blocks {i} and {j} overlap"));
            }
        }
    }
    errors
}

/// Half-open-interval intersection on both axes.
///
/// Arithmetic widens to `u64` so a model emitting `u32::MAX` spans reports an
/// overlap instead of panicking on overflow in debug builds.
fn overlaps(a: &GridBlock, b: &GridBlock) -> bool {
    let rows = u64::from(a.row) < u64::from(b.row) + u64::from(b.row_span)
        && u64::from(b.row) < u64::from(a.row) + u64::from(a.row_span);
    let cols = u64::from(a.col) < u64::from(b.col) + u64::from(b.col_span)
        && u64::from(b.col) < u64::from(a.col) + u64::from(a.col_span);
    rows && cols
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{validate_grid, validate_grid_block};
    use crate::types::{ContentType, GridBlock};

    fn block(row: u32, col: u32, row_span: u32, col_span: u32) -> GridBlock {
        GridBlock {
            row,
            col,
            row_span,
            col_span,
            content_type: ContentType::Text,
            content: "hello".to_owned(),
        }
    }

    #[test]
    fn valid_block_has_no_errors() {
        assert_eq!(
            validate_grid_block(&block(0, 0, 1, 1)),
            Vec::<String>::new()
        );
        assert_eq!(
            validate_grid_block(&block(7, 3, 2, 4)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn zero_spans_are_errors() {
        assert_eq!(
            validate_grid_block(&block(0, 0, 0, 0)),
            vec![
                "rowSpan must be an integer >= 1".to_owned(),
                "colSpan must be an integer >= 1".to_owned(),
            ]
        );
    }

    #[test]
    fn whitespace_only_content_is_an_error() {
        let mut b = block(0, 0, 1, 1);
        b.content = " \n\t ".to_owned();
        assert_eq!(
            validate_grid_block(&b),
            vec!["content must be non-empty".to_owned()]
        );
    }

    #[test]
    fn non_ascii_content_is_valid() {
        let mut b = block(0, 0, 1, 1);
        b.content = "こんにちは 🌸".to_owned();
        assert_eq!(validate_grid_block(&b), Vec::<String>::new());
    }

    #[test]
    fn reports_every_problem_at_once() {
        let mut b = block(0, 0, 0, 0);
        b.content = "   ".to_owned();
        assert_eq!(validate_grid_block(&b).len(), 3);
    }

    #[test]
    fn per_block_errors_are_prefixed_with_the_index() {
        let grid = vec![block(0, 0, 1, 1), block(1, 0, 0, 1)];
        assert_eq!(
            validate_grid(&grid),
            vec!["block 1: rowSpan must be an integer >= 1".to_owned()]
        );
    }

    #[test]
    fn adjacent_blocks_do_not_overlap() {
        // Touching edges on both axes: half-open intervals must not intersect.
        let grid = vec![block(0, 0, 2, 2), block(2, 0, 1, 2), block(0, 2, 2, 1)];
        assert_eq!(validate_grid(&grid), Vec::<String>::new());
    }

    #[test]
    fn nested_and_partial_overlaps_are_detected() {
        let nested = vec![block(0, 0, 4, 4), block(1, 1, 1, 1)];
        assert_eq!(
            validate_grid(&nested),
            vec!["blocks 0 and 1 overlap".to_owned()]
        );

        let partial = vec![block(0, 0, 2, 2), block(1, 1, 2, 2)];
        assert_eq!(
            validate_grid(&partial),
            vec!["blocks 0 and 1 overlap".to_owned()]
        );
    }

    #[test]
    fn overlap_needs_both_axes_to_intersect() {
        // Rows intersect, cols do not.
        let grid = vec![block(0, 0, 3, 1), block(1, 5, 3, 1)];
        assert_eq!(validate_grid(&grid), Vec::<String>::new());
    }

    #[test]
    fn every_overlapping_pair_is_reported() {
        let grid = vec![block(0, 0, 1, 1), block(0, 0, 1, 1), block(0, 0, 1, 1)];
        assert_eq!(
            validate_grid(&grid),
            vec![
                "blocks 0 and 1 overlap".to_owned(),
                "blocks 0 and 2 overlap".to_owned(),
                "blocks 1 and 2 overlap".to_owned(),
            ]
        );
    }

    #[test]
    fn extreme_spans_do_not_overflow() {
        let grid = vec![
            block(u32::MAX, u32::MAX, u32::MAX, u32::MAX),
            block(0, 0, 1, 1),
        ];
        // Widened arithmetic: block 0 covers the far corner, block 1 the origin.
        assert_eq!(validate_grid(&grid), Vec::<String>::new());
    }

    #[test]
    fn empty_grid_is_valid() {
        assert_eq!(validate_grid(&[]), Vec::<String>::new());
    }
}
