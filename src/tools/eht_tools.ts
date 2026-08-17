import type { GridBlock, ToolSpec } from "../types.ts";
import { validateGrid } from "../domain/grid.ts";

/** Question presented to the user by the eht_question tool. */
export interface Question {
  question: string;
  options?: string[];
}

const GRID_CONTENT_TYPES = ["html", "markdown", "text", "image"] as const;

/** Validate tool input and narrow it to GridBlock[]. Throws on malformed input. */
function asBlocks(input: unknown): GridBlock[] {
  if (
    typeof input !== "object" || input === null || Array.isArray(input) ||
    !("blocks" in input) || !Array.isArray(input.blocks)
  ) {
    throw new Error("eht_html: input must be an object with a `blocks` array");
  }
  const blocks: GridBlock[] = input.blocks.map((raw: unknown, i: number) => {
    if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
      throw new Error(`eht_html: blocks[${i}] must be an object`);
    }
    const fields = raw as Record<string, unknown>; // object confirmed above; fields validated next
    const { row, col, colSpan, rowSpan, contentType, content } = fields;
    if (
      typeof row !== "number" || typeof col !== "number" ||
      typeof colSpan !== "number" || typeof rowSpan !== "number" ||
      typeof contentType !== "string" || typeof content !== "string"
    ) {
      throw new Error(
        `eht_html: blocks[${i}] missing/invalid required fields`,
      );
    }
    const block: GridBlock = {
      row,
      col,
      colSpan,
      rowSpan,
      contentType: contentType as GridBlock["contentType"], // membership checked by validateGrid below
      content,
    };
    return block;
  });
  // Domain invariants (non-negative integer coords, spans >= 1, contentType
  // membership, no overlap) are validated once, in grid.ts — not here.
  const errors = validateGrid(blocks);
  if (errors.length > 0) {
    throw new Error(`eht_html: ${errors.join("; ")}`);
  }
  return blocks;
}

/** CONTEXT.md Grid Block: the eht_html tool renders a layout grid into EHT's preview. */
export function createHtmlTool(
  render: (blocks: GridBlock[]) => void,
): ToolSpec {
  return {
    name: "eht_html",
    description:
      "Render content blocks into the EHT preview as a grid layout. Input is a `blocks` " +
      "array; each block has 0-indexed row/col origin, colSpan, rowSpan, contentType " +
      "(html, markdown, text, image) and content.",
    inputSchema: {
      type: "object",
      properties: {
        blocks: {
          type: "array",
          items: {
            type: "object",
            required: [
              "row",
              "col",
              "colSpan",
              "rowSpan",
              "contentType",
              "content",
            ],
            properties: {
              row: { type: "number", description: "0-indexed top-left row" },
              col: { type: "number", description: "0-indexed top-left column" },
              colSpan: { type: "number", description: "columns spanned" },
              rowSpan: { type: "number", description: "rows spanned" },
              contentType: { type: "string", enum: [...GRID_CONTENT_TYPES] },
              content: { type: "string" },
            },
          },
        },
      },
      required: ["blocks"],
    },
    async execute(input: unknown): Promise<unknown> {
      const blocks = asBlocks(input);
      render(blocks);
      return { ok: true, rendered: blocks.length };
    },
  };
}

/** Validate tool input and narrow it to a Question. Throws on malformed input. */
function asQuestion(input: unknown): Question {
  if (
    typeof input !== "object" || input === null || Array.isArray(input) ||
    !("question" in input) || typeof input.question !== "string"
  ) {
    throw new Error(
      "eht_question: input must be an object with a string `question`",
    );
  }
  const question: Question = { question: input.question };
  if ("options" in input && input.options !== undefined) {
    if (
      !Array.isArray(input.options) ||
      input.options.some((o) => typeof o !== "string")
    ) {
      throw new Error("eht_question: `options` must be an array of strings");
    }
    question.options = input.options as string[]; // element check above
  }
  return question;
}

/**
 * The eht_question tool asks the user something and resolves with their answer.
 *
 * ADR-0007: this tool blocks until the user replies, which may take minutes.
 * Provider tool-execution timeout tolerance must be verified in Phase 0; when
 * delivering over MCP, wrap the spec with withProgressKeepalive so progress
 * notifications extend the tool-call lifetime.
 */
export function createQuestionTool(
  ask: (q: Question) => Promise<string>,
): ToolSpec {
  return {
    name: "eht_question",
    description:
      "Ask the user a question and return their answer. Blocks until the user replies, " +
      "which may take minutes.",
    inputSchema: {
      type: "object",
      properties: {
        question: { type: "string" },
        options: { type: "array", items: { type: "string" } },
      },
      required: ["question"],
    },
    async execute(input: unknown): Promise<unknown> {
      return ask(asQuestion(input));
    },
  };
}
