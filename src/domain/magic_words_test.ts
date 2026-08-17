import { assertEquals } from "@std/assert";
import { findMagicWords, MAGIC_WORDS } from "./magic_words.ts";

Deno.test("MAGIC_WORDS is the hardcoded list from CONTEXT.md", () => {
  assertEquals(
    [...MAGIC_WORDS],
    ["ultracode", "ultrathink", "orchestrate", "workflowz"],
  );
});

Deno.test("findMagicWords returns [] for empty and non-matching input", () => {
  assertEquals(findMagicWords(""), []);
  assertEquals(findMagicWords("hello world"), []);
});

Deno.test("findMagicWords matches case-insensitively", () => {
  assertEquals(findMagicWords("UltraCode"), [
    { word: "ultracode", start: 0, end: 9 },
  ]);
  assertEquals(findMagicWords("ORCHESTRATE here"), [
    { word: "orchestrate", start: 0, end: 11 },
  ]);
});

Deno.test("findMagicWords only matches whole words", () => {
  assertEquals(findMagicWords("superultracode"), []);
  assertEquals(findMagicWords("ultracodex"), []);
  assertEquals(findMagicWords("ultracode_extra"), []);
  assertEquals(findMagicWords("ultracode!"), [
    { word: "ultracode", start: 0, end: 9 },
  ]);
  assertEquals(findMagicWords("(workflowz)"), [
    { word: "workflowz", start: 1, end: 10 },
  ]);
});

Deno.test("findMagicWords reports exact spans within surrounding text", () => {
  assertEquals(findMagicWords("say ultracode now"), [
    { word: "ultracode", start: 4, end: 13 },
  ]);
});

Deno.test("findMagicWords returns all matches in input order", () => {
  assertEquals(findMagicWords("ultracode orchestrate ULTRACODE"), [
    { word: "ultracode", start: 0, end: 9 },
    { word: "orchestrate", start: 10, end: 21 },
    { word: "ultracode", start: 22, end: 31 },
  ]);
});

Deno.test("findMagicWords matches each magic word in a single token", () => {
  assertEquals(findMagicWords("ultrathink"), [
    { word: "ultrathink", start: 0, end: 10 },
  ]);
});

Deno.test("findMagicWords sorts matches by position, not scan order", () => {
  // "ultracode" precedes "ultrathink" in MAGIC_WORDS but appears later here.
  const matches = findMagicWords("ultrathink ultracode");
  assertEquals(matches.map((m) => m.word), ["ultrathink", "ultracode"]);
  assertEquals(matches[0].start, 0);
  assertEquals(matches[1].start, 11);
});
