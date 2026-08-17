import { assertEquals, assertRejects } from "@std/assert";
import type { GridBlock } from "../types.ts";
import { createHtmlTool, createQuestionTool } from "./eht_tools.ts";

const block = (over: Partial<GridBlock> = {}): GridBlock => ({
  row: 0,
  col: 0,
  colSpan: 1,
  rowSpan: 1,
  contentType: "html",
  content: "<p>hi</p>",
  ...over,
});

Deno.test("createHtmlTool returns the eht_html ToolSpec", () => {
  const tool = createHtmlTool(() => {});
  assertEquals(tool.name, "eht_html");
  assertEquals(typeof tool.description, "string");
  assertEquals(tool.description.length > 0, true);
});

Deno.test("createHtmlTool execute validates blocks then calls render", async () => {
  const blocks: GridBlock[] = [
    block({
      row: 1,
      col: 2,
      colSpan: 3,
      rowSpan: 4,
      contentType: "markdown",
      content: "# t",
    }),
    block({ contentType: "image", content: "data:image/png;base64,AA==" }),
  ];
  let rendered: GridBlock[] | undefined;
  const tool = createHtmlTool((b) => {
    rendered = b;
  });
  const result = await tool.execute({ blocks });
  assertEquals(rendered, blocks);
  assertEquals(result, { ok: true, rendered: blocks.length });
});

Deno.test("createHtmlTool execute rejects input without a blocks array", async () => {
  const tool = createHtmlTool(() => {});
  await assertRejects(() => tool.execute({}));
  await assertRejects(() => tool.execute({ blocks: "nope" }));
  await assertRejects(() => tool.execute(undefined));
});

Deno.test("createHtmlTool execute rejects a block missing required fields", async () => {
  const tool = createHtmlTool(() => {});
  // missing row
  await assertRejects(() =>
    tool.execute({
      blocks: [{
        col: 0,
        colSpan: 1,
        rowSpan: 1,
        contentType: "html",
        content: "",
      }],
    })
  );
  // missing content
  await assertRejects(() =>
    tool.execute({
      blocks: [{ row: 0, col: 0, colSpan: 1, rowSpan: 1, contentType: "html" }],
    })
  );
  // invalid contentType
  await assertRejects(() =>
    tool.execute({
      blocks: [{
        row: 0,
        col: 0,
        colSpan: 1,
        rowSpan: 1,
        contentType: "bogus",
        content: "",
      }],
    })
  );
  // non-object block
  await assertRejects(() => tool.execute({ blocks: [42] }));
});

Deno.test("createQuestionTool returns the eht_question ToolSpec", () => {
  const tool = createQuestionTool(async () => "a");
  assertEquals(tool.name, "eht_question");
  assertEquals(typeof tool.description, "string");
  assertEquals(tool.description.length > 0, true);
});

const sleep = (ms: number): Promise<void> => {
  const { promise, resolve } = Promise.withResolvers<void>();
  setTimeout(resolve, ms);
  return promise;
};

Deno.test("createQuestionTool execute blocks until ask resolves, then returns the answer", async () => {
  const gate = Promise.withResolvers<string>();
  const seen: unknown[] = [];
  const tool = createQuestionTool(async (q) => {
    seen.push(q);
    return gate.promise;
  });
  const pending = tool.execute({ question: "continue?" });
  let settled = false;
  pending.then(() => {
    settled = true;
  });
  await sleep(10);
  assertEquals(settled, false, "execute must stay blocked until ask resolves");
  gate.resolve("yes");
  assertEquals(await pending, "yes");
  assertEquals(seen, [{ question: "continue?" }]);
});

Deno.test("createQuestionTool passes options through and makes options optional", async () => {
  const seen: unknown[] = [];
  const tool = createQuestionTool(async (q) => {
    seen.push(q);
    return "b";
  });
  await tool.execute({ question: "pick", options: ["a", "b"] });
  await tool.execute({ question: "just text" });
  assertEquals(seen, [{ question: "pick", options: ["a", "b"] }, {
    question: "just text",
  }]);
});

Deno.test("createQuestionTool execute rejects malformed input", async () => {
  const tool = createQuestionTool(async () => "a");
  await assertRejects(() => tool.execute({}));
  await assertRejects(() => tool.execute({ question: 42 }));
  await assertRejects(() => tool.execute({ question: "x", options: "a" }));
  await assertRejects(() =>
    tool.execute({ question: "x", options: ["ok", 7] })
  );
});

Deno.test("createHtmlTool rejects fractional coords, zero spans and overlaps", async () => {
  const tool = createHtmlTool(() => {});
  const base = {
    row: 0,
    col: 0,
    colSpan: 1,
    rowSpan: 1,
    contentType: "text",
    content: "x",
  };
  await assertRejects(
    () => tool.execute({ blocks: [{ ...base, row: 0.5 }] }),
    Error,
    "non-negative integer",
  );
  await assertRejects(
    () => tool.execute({ blocks: [{ ...base, colSpan: 0 }] }),
    Error,
    "integer >= 1",
  );
  await assertRejects(
    () =>
      tool.execute({
        blocks: [
          { ...base, colSpan: 2, rowSpan: 2 },
          { ...base, row: 1, col: 1 },
        ],
      }),
    Error,
    "overlap",
  );
});
