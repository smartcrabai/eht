import { assert, assertEquals } from "@std/assert";
import type { GridBlock } from "../types.ts";
import { renderGrid, validateGrid, validateGridBlock } from "./grid.ts";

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

Deno.test("renderGrid: empty grid renders container with totalCols", () => {
  const html = renderGrid([], 4);
  assertEquals(
    html,
    `<div style="display: grid; grid-template-columns: repeat(4, 1fr);">\n</div>`,
  );
});

Deno.test("renderGrid: single text block at origin", () => {
  const html = renderGrid([block()], 1);
  assertEquals(
    html,
    [
      `<div style="display: grid; grid-template-columns: repeat(1, 1fr);">`,
      `<div style="grid-column: 1 / span 1; grid-row: 1 / span 1">hello</div>`,
      `</div>`,
    ].join("\n"),
  );
});

Deno.test("renderGrid: grid-column/grid-row are 1-indexed with spans", () => {
  const html = renderGrid(
    [block({ row: 2, col: 3, colSpan: 2, rowSpan: 3 })],
    5,
  );
  assert(
    html.includes(
      `<div style="grid-column: 4 / span 2; grid-row: 3 / span 3">hello</div>`,
    ),
  );
});

Deno.test("renderGrid: blocks sorted by row then col", () => {
  const blocks = [
    block({ row: 1, col: 0, content: "b" }),
    block({ row: 0, col: 1, content: "a2" }),
    block({ row: 0, col: 0, content: "a1" }),
    block({ row: 1, col: 2, content: "c" }),
  ];
  const html = renderGrid(blocks, 3);
  const at = (s: string) => html.indexOf(`>${s}</div>`);
  assert(at("a1") < at("a2"));
  assert(at("a2") < at("b"));
  assert(at("b") < at("c"));
});

Deno.test("renderGrid: markdown blocks carry the eht-md class", () => {
  const html = renderGrid([
    block({ contentType: "markdown", content: "# Title" }),
  ], 1);
  assert(
    html.includes(
      `<div style="grid-column: 1 / span 1; grid-row: 1 / span 1" class="eht-md"># Title</div>`,
    ),
  );
});

Deno.test("renderGrid: non-markdown blocks have no eht-md class", () => {
  const html = renderGrid([
    block(),
    block({ contentType: "html", content: "<b>x</b>" }),
  ], 1);
  assertEquals(html.includes("eht-md"), false);
});

Deno.test("renderGrid: image block renders an img tag with escaped src", () => {
  const html = renderGrid([
    block({ contentType: "image", content: `a&b"c.png` }),
  ], 1);
  assertEquals(html.includes(`<img src="a&amp;b&quot;c.png">`), true);
});

Deno.test("renderGrid: text/markdown content is HTML-escaped", () => {
  const html = renderGrid([
    block({ content: `<script>alert("x")</script> & <b>` }),
    block({ contentType: "markdown", content: "a < b && c" }),
  ], 1);
  assert(
    html.includes(
      "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt; &amp; &lt;b&gt;",
    ),
  );
  assert(html.includes("a &lt; b &amp;&amp; c"));
});

Deno.test("renderGrid: html contentType renders inside a sandboxed iframe", () => {
  const html = renderGrid([
    block({ contentType: "html", content: `<div class="x"><b>raw</b></div>` }),
  ], 1);
  assert(html.includes(`<iframe sandbox="allow-scripts" srcdoc="`));
  // Content is attribute-escaped into srcdoc — no raw markup in the host DOM.
  assert(html.includes(`&lt;div class=&quot;x&quot;&gt;`));
  assertEquals(html.includes(`<div class="x">`), false);
});

Deno.test("renderGrid: html script payloads stay inside the escaped srcdoc", () => {
  const html = renderGrid([
    block({ contentType: "html", content: `<script>alert(1)</script>` }),
  ], 1);
  assertEquals(html.includes(`<script>`), false);
  assert(html.includes(`&lt;script&gt;`));
});

Deno.test("renderGrid: apostrophes are escaped in text and image src", () => {
  const html = renderGrid([
    block({ content: "it's" }),
    block({ contentType: "image", content: "a'b.png", col: 1 }),
  ], 2);
  assert(html.includes("it&#39;s"));
  assert(html.includes(`<img src="a&#39;b.png">`));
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
