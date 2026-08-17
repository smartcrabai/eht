import { assertEquals } from "@std/assert";
import { applyVisibility } from "./visibility.ts";
import type { VisibilitySettings } from "../types.ts";

function settings(
  overrides: Partial<VisibilitySettings> = {},
): VisibilitySettings {
  return {
    toolCall: "full",
    userOutput: "full",
    thought: "hidden",
    rollingMaxLines: 5,
    ...overrides,
  };
}

Deno.test("hidden mode: invisible, empty projection", () => {
  const s = settings({ thought: "hidden" });
  const r = applyVisibility("thought", "secret thinking\nline two", s);
  assertEquals(r, { visible: false, text: "", folded: false, foldCount: 0 });
});

Deno.test("full mode: passes text through untouched", () => {
  const r = applyVisibility(
    "toolCall",
    "a\nb\nc",
    settings({ toolCall: "full" }),
  );
  assertEquals(r, {
    visible: true,
    text: "a\nb\nc",
    folded: false,
    foldCount: 0,
  });
});

Deno.test("full mode with empty text", () => {
  const r = applyVisibility("userOutput", "", settings({ userOutput: "full" }));
  assertEquals(r, { visible: true, text: "", folded: false, foldCount: 0 });
});

Deno.test("rolling mode: short output stays unfolded", () => {
  const s = settings({ userOutput: "rolling", rollingMaxLines: 5 });
  const r = applyVisibility("userOutput", "one\ntwo\nthree", s);
  assertEquals(r, {
    visible: true,
    text: "one\ntwo\nthree",
    folded: false,
    foldCount: 0,
  });
});

Deno.test("rolling mode: at exactly max lines stays unfolded", () => {
  const s = settings({ userOutput: "rolling", rollingMaxLines: 2 });
  const r = applyVisibility("userOutput", "a\nb", s);
  assertEquals(r, { visible: true, text: "a\nb", folded: false, foldCount: 0 });
});

Deno.test("rolling mode: folds output past max lines", () => {
  const s = settings({ userOutput: "rolling", rollingMaxLines: 2 });
  const r = applyVisibility("userOutput", "a\nb\nc\nd", s);
  assertEquals(r, { visible: true, text: "a\nb", folded: true, foldCount: 2 });
});

Deno.test("rolling mode: fold count includes trailing newline line", () => {
  const s = settings({ userOutput: "rolling", rollingMaxLines: 1 });
  const r = applyVisibility("userOutput", "a\nb\n", s);
  assertEquals(r, { visible: true, text: "a", folded: true, foldCount: 2 });
});

Deno.test("rolling mode: empty text never folds", () => {
  const s = settings({ userOutput: "rolling", rollingMaxLines: 0 });
  const r = applyVisibility("userOutput", "", s);
  assertEquals(r, { visible: true, text: "", folded: false, foldCount: 0 });
});

Deno.test("rolling mode: max 0 folds everything non-empty", () => {
  const s = settings({ userOutput: "rolling", rollingMaxLines: 0 });
  const r = applyVisibility("userOutput", "a\nb", s);
  assertEquals(r, { visible: true, text: "", folded: true, foldCount: 2 });
});

Deno.test("rolling mode: negative max clamps to 0", () => {
  const s = settings({ userOutput: "rolling", rollingMaxLines: -1 });
  const r = applyVisibility("userOutput", "a", s);
  assertEquals(r, { visible: true, text: "", folded: true, foldCount: 1 });
});

Deno.test("rolling mode folds CRLF text without stray carriage returns", () => {
  const result = applyVisibility(
    "toolCall",
    "a\r\nb\r\nc",
    settings({ toolCall: "rolling", rollingMaxLines: 1 }),
  );
  assertEquals(result.folded, true);
  assertEquals(result.text, "a");
  assertEquals(result.text.includes("\r"), false);
});

Deno.test("rolling mode floors fractional max and treats NaN as 0", () => {
  const fractional = applyVisibility(
    "toolCall",
    "a\nb\nc",
    settings({ toolCall: "rolling", rollingMaxLines: 2.5 }),
  );
  assertEquals(fractional.text, "a\nb");
  assertEquals(fractional.foldCount, 1);
  const nan = applyVisibility(
    "toolCall",
    "a\nb",
    settings({ toolCall: "rolling", rollingMaxLines: NaN }),
  );
  assertEquals(nan.folded, true);
  assertEquals(nan.text, "");
  assertEquals(nan.foldCount, 2);
});
