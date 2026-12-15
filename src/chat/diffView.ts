// Text preparation for diff blocks. Pure helpers (no React) so the
// truncation rules are unit-tested without a DOM.

// Per-side character cap (desktop `diff_view.rs` keeps the same number):
// jsdiff on unbounded text can freeze the WebView for seconds.
export const MAX_DIFF_CHARS = 20_000;
// Per-side line cap. A block arrives per hunk, but a new-file write is one
// hunk carrying the whole file — short lines stay under the char cap while
// still turning into thousands of table rows.
export const MAX_DIFF_LINES = 400;

export interface CappedDiffText {
  text: string;
  truncated: boolean;
}

/**
 * Caps one side of a diff at a line boundary, so the cut never leaves a half
 * line that would read as a change of its own. A single line longer than the
 * char cap (minified output) is the one case cut inside the line.
 */
export function capDiffText(
  text: string,
  maxChars = MAX_DIFF_CHARS,
  maxLines = MAX_DIFF_LINES,
): CappedDiffText {
  let end = 0;
  let lines = 0;
  while (end < text.length) {
    const newline = text.indexOf("\n", end);
    const lineEnd = newline === -1 ? text.length : newline + 1;
    if (lineEnd > maxChars) {
      return end === 0
        ? { text: text.slice(0, maxChars), truncated: true }
        : { text: text.slice(0, end), truncated: true };
    }
    if (lines >= maxLines) {
      return { text: text.slice(0, end), truncated: true };
    }
    end = lineEnd;
    lines += 1;
  }
  return { text, truncated: false };
}
