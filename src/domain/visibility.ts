import type { VisibilityCategory, VisibilitySettings } from "../types.ts";

/**
 * CONTEXT.md: Visibility Mode — display control per output category
 * (toolCall / userOutput / thought): Hidden, Rolling (fold past max lines,
 * expandable, full text saved to disk), Full (show everything).
 */

/** What the UI should render for one category's output. */
export interface VisibilityProjection {
  visible: boolean;
  text: string;
  folded: boolean;
  foldCount: number;
}

/**
 * Computes the display projection for one output category.
 *
 * IMPORTANT: this function NEVER destroys data — it returns a display
 * projection only. Persist the original `text` to disk regardless of the
 * result: Rolling mode keeps the full text on disk, and Hidden/Full modes
 * are pure display policy.
 */
export function applyVisibility(
  category: VisibilityCategory,
  text: string,
  settings: VisibilitySettings,
): VisibilityProjection {
  const mode = settings[category];

  if (mode === "hidden") {
    return { visible: false, text: "", folded: false, foldCount: 0 };
  }

  if (mode === "full") {
    return { visible: true, text, folded: false, foldCount: 0 };
  }

  // rolling: fold once the line count exceeds rollingMaxLines.
  // Empty text has no lines and therefore never folds; a non-positive
  // max folds everything (clamped to 0); non-finite max behaves as 0.
  const finiteMax = Number.isFinite(settings.rollingMaxLines)
    ? settings.rollingMaxLines
    : 0;
  const max = Math.max(0, Math.floor(finiteMax));
  // \r?\n: CRLF input must not leave stray \r on the kept lines.
  const lines = text === "" ? [] : text.split(/\r?\n/);
  if (lines.length <= max) {
    return { visible: true, text, folded: false, foldCount: 0 };
  }
  return {
    visible: true,
    text: lines.slice(0, max).join("\n"),
    folded: true,
    foldCount: lines.length - max,
  };
}
