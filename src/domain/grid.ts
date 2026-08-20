import type { GridBlock } from "../types.ts";

/**
 * CONTEXT.md: Grid Block — one content region for the HTML tool:
 * start coordinate (0-indexed, top-left origin), col/row span,
 * content type, and content.
 */

const CONTENT_TYPES = new Set<GridBlock["contentType"]>([
  "html",
  "markdown",
  "text",
  "image",
]);

function isNonNegativeInteger(n: number): boolean {
  return Number.isInteger(n) && n >= 0;
}

/**
 * Validates a Grid Block. Returns a list of validation errors;
 * an empty list means the block is valid.
 */
export function validateGridBlock(block: GridBlock): string[] {
  const errors: string[] = [];
  if (!isNonNegativeInteger(block.row)) {
    errors.push(
      "row must be a non-negative integer (0-indexed, top-left origin)",
    );
  }
  if (!isNonNegativeInteger(block.col)) {
    errors.push(
      "col must be a non-negative integer (0-indexed, top-left origin)",
    );
  }
  if (!Number.isInteger(block.rowSpan) || block.rowSpan < 1) {
    errors.push("rowSpan must be an integer >= 1");
  }
  if (!Number.isInteger(block.colSpan) || block.colSpan < 1) {
    errors.push("colSpan must be an integer >= 1");
  }
  if (!CONTENT_TYPES.has(block.contentType)) {
    errors.push("contentType must be one of: html, markdown, text, image");
  }
  if (typeof block.content !== "string" || block.content.trim() === "") {
    errors.push("content must be non-empty");
  }
  return errors;
}

/**
 * Validate a whole grid: every block (errors prefixed with its index) plus
 * pairwise overlap — two blocks overlap when their row/col ranges intersect.
 */
export function validateGrid(blocks: GridBlock[]): string[] {
  const errors: string[] = [];
  blocks.forEach((b, i) => {
    for (const e of validateGridBlock(b)) errors.push(`block ${i}: ${e}`);
  });
  // ponytail: O(n²) pairwise scan — fine for the block counts a model emits.
  for (let i = 0; i < blocks.length; i++) {
    for (let j = i + 1; j < blocks.length; j++) {
      const a = blocks[i];
      const b = blocks[j];
      const rowsOverlap = a.row < b.row + b.rowSpan &&
        b.row < a.row + a.rowSpan;
      const colsOverlap = a.col < b.col + b.colSpan &&
        b.col < a.col + a.colSpan;
      if (rowsOverlap && colsOverlap) {
        errors.push(`blocks ${i} and ${j} overlap`);
      }
    }
  }
  return errors;
}
