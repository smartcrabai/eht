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

/** HTML-escapes text/markdown content and image src attributes. */
function escapeHtml(value: string): string {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

/**
 * Renders blocks into one HTML `<div>` CSS grid. Blocks are sorted by
 * row then col; 0-indexed coordinates become 1-indexed CSS grid lines
 * (`grid-column`/`grid-row` + `span`). Markdown blocks get the class
 * "eht-md"; image blocks render `<img src>`; text/markdown content is
 * HTML-escaped. html contentType is model-supplied (prompt-injection
 * vector), so it renders inside a sandboxed iframe: `allow-scripts` keeps
 * generated HTML apps working, while the opaque origin (no
 * allow-same-origin) blocks access to the webview's bindings/cookies.
 */
export function renderGrid(blocks: GridBlock[], totalCols: number): string {
  const sorted = [...blocks].sort((a, b) => a.row - b.row || a.col - b.col);
  const out = [
    `<div style="display: grid; grid-template-columns: repeat(${totalCols}, 1fr);">`,
  ];
  for (const b of sorted) {
    const style = `grid-column: ${b.col + 1} / span ${b.colSpan}; ` +
      `grid-row: ${b.row + 1} / span ${b.rowSpan}`;
    const cls = b.contentType === "markdown" ? ` class="eht-md"` : "";
    let inner: string;
    switch (b.contentType) {
      case "image":
        inner = `<img src="${escapeHtml(b.content)}">`;
        break;
      case "html":
        // srcdoc is attribute-escaped; the sandboxed opaque origin isolates
        // the model-supplied markup from the host webview.
        inner = `<iframe sandbox="allow-scripts" srcdoc="${
          escapeHtml(b.content)
        }" style="border:0;width:100%;height:100%"></iframe>`;
        break;
      default: // text, markdown
        inner = escapeHtml(b.content);
    }
    out.push(`<div style="${style}"${cls}>${inner}</div>`);
  }
  out.push(`</div>`);
  return out.join("\n");
}
