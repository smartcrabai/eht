/**
 * CONTEXT.md: Magic Words — provider prompt keywords (e.g. "ultracode",
 * "ultrathink", "orchestrate", "workflowz") highlighted visually at input
 * time. The list is hardcoded and cannot be added to or changed in settings.
 */

/** Hardcoded Magic Words; NOT configurable (CONTEXT.md). */
export const MAGIC_WORDS: readonly string[] = [
  "ultracode",
  "ultrathink",
  "orchestrate",
  "workflowz",
] as const;

/** One match span inside the input, for UI highlighting. */
export interface MagicWordMatch {
  /** The canonical (lowercase) magic word from MAGIC_WORDS. */
  word: string;
  /** Inclusive start index in the input. */
  start: number;
  /** Exclusive end index in the input. */
  end: number;
}

const WORD_CHAR = /[A-Za-z0-9_]/;

/**
 * Finds every Magic Word in `input`, case-insensitively, matching only
 * whole words (adjacent letters/digits/underscores disqualify a hit).
 * Returns matches in order of appearance.
 */
export function findMagicWords(input: string): MagicWordMatch[] {
  const lower = input.toLowerCase();
  const matches: MagicWordMatch[] = [];
  for (const word of MAGIC_WORDS) {
    const needle = word.toLowerCase();
    let from = 0;
    while (true) {
      const start = lower.indexOf(needle, from);
      if (start === -1) break;
      const end = start + needle.length;
      const beforeOk = start === 0 || !WORD_CHAR.test(lower[start - 1]);
      const afterOk = end >= lower.length || !WORD_CHAR.test(lower[end]);
      if (beforeOk && afterOk) {
        matches.push({ word, start, end });
      }
      from = end;
    }
  }
  matches.sort((a, b) => a.start - b.start || a.end - b.end);
  return matches;
}
