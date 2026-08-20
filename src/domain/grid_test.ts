import { assert, assertEquals } from "@std/assert";
import type { GridBlock } from "../types.ts";
import { validateGrid, validateGridBlock } from "./grid.ts";

function block(overrides: Partial<GridBlock> = {}): GridBlock {
  return {
    row: 0,
    col: 0,
    colSpan: 1,
    rowSpan: 1,
    contentType: "text",
    content: "hello",
    ...overrides,
  };
}

Deno.test("validateGridBlock: valid block has no errors", () => {
  assertEquals(validateGridBlock(block()), []);
  assertEquals(
    validateGridBlock(
      block({
        row: 3,
        col: 2,
        colSpan: 4,
        rowSpan: 2,
        contentType: "markdown",
        content: "# hi",
      }),
    ),
    [],
  );
  assertEquals(
    validateGridBlock(block({ contentType: "html", content: "<b>x</b>" })),
    [],
  );
  assertEquals(
    validateGridBlock(
      block({ contentType: "image", content: "https://x/y.png" }),
    ),
    [],
  );
});

Deno.test("validateGridBlock: negative row/col are errors", () => {
  assertEquals(validateGridBlock(block({ row: -1 })).length, 1);
  assertEquals(validateGridBlock(block({ col: -1 })).length, 1);
});

Deno.test("validateGridBlock: fractional coordinates are errors", () => {
  assertEquals(validateGridBlock(block({ row: 1.5 })).length, 1);
  assertEquals(validateGridBlock(block({ col: 0.5 })).length, 1);
});

Deno.test("validateGridBlock: zero/negative/fractional spans are errors", () => {
  assertEquals(validateGridBlock(block({ colSpan: 0 })).length, 1);
  assertEquals(validateGridBlock(block({ rowSpan: 0 })).length, 1);
  assertEquals(validateGridBlock(block({ colSpan: -2 })).length, 1);
  assertEquals(validateGridBlock(block({ rowSpan: 0.5 })).length, 1);
});

Deno.test("validateGridBlock: unknown contentType is an error", () => {
  const bad = block({ contentType: "video" as GridBlock["contentType"] });
  assertEquals(validateGridBlock(bad).length, 1);
});

Deno.test("validateGridBlock: empty or whitespace content is an error", () => {
  assertEquals(validateGridBlock(block({ content: "" })).length, 1);
  assertEquals(validateGridBlock(block({ content: "   " })).length, 1);
});

Deno.test("validateGridBlock: reports every problem at once", () => {
  const bad = block({
    row: -1,
    col: -1,
    colSpan: 0,
    rowSpan: 0,
    contentType: "bogus" as GridBlock["contentType"],
    content: "",
  });
  assertEquals(validateGridBlock(bad).length, 6);
});

Deno.test("validateGrid: prefixes per-block errors with the block index", () => {
  const errors = validateGrid([block({ row: -1 }), block()]);
  assertEquals(errors.length, 1);
  assert(errors[0].startsWith("block 0: "));
});

Deno.test("validateGrid: detects overlapping blocks", () => {
  const errors = validateGrid([
    block({ row: 0, col: 0, colSpan: 2, rowSpan: 2 }),
    block({ row: 1, col: 1 }),
  ]);
  assertEquals(errors, ["blocks 0 and 1 overlap"]);
});

Deno.test("validateGrid: adjacent (non-overlapping) blocks pass", () => {
  const errors = validateGrid([
    block({ row: 0, col: 0, colSpan: 2 }),
    block({ row: 0, col: 2 }),
    block({ row: 1, col: 0 }),
  ]);
  assertEquals(errors, []);
});
