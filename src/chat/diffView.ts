// Text preparation and viewer styling for diff blocks. Pure constants and
// helpers (no React) so the truncation rules are unit-tested without a DOM.
import type {
  ReactDiffViewerStylesOverride,
  ReactDiffViewerStylesVariables,
} from "react-diff-viewer-continued";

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

// The viewer ships a blue-grey palette of its own (#2e303c, pure white text);
// every surface it paints is remapped onto the quiet-dark tokens instead. Row
// tints reuse the wash pairs; word-level marks sit on top of a wash, so they
// need more alpha than a wash carries.
const DIFF_DARK_VARIABLES: ReactDiffViewerStylesVariables = {
  diffViewerBackground: "transparent",
  diffViewerColor: "var(--color-ink)",
  addedBackground: "var(--color-success-wash)",
  addedColor: "var(--color-ink)",
  removedBackground: "var(--color-danger-wash)",
  removedColor: "var(--color-ink)",
  wordAddedBackground: "rgb(52 211 153 / 35%)",
  wordRemovedBackground: "rgb(248 113 113 / 35%)",
  addedGutterBackground: "var(--color-success-wash)",
  removedGutterBackground: "var(--color-danger-wash)",
  gutterBackground: "transparent",
  gutterBackgroundDark: "var(--color-hover)",
  emptyLineBackground: "transparent",
  gutterColor: "var(--color-faint)",
  addedGutterColor: "var(--color-success)",
  removedGutterColor: "var(--color-danger)",
};

// Module constant: the viewer memoizes its compiled styles on the identity of
// this object, so an inline literal would rebuild them on every render.
export const DIFF_STYLES: ReactDiffViewerStylesOverride = {
  variables: { dark: DIFF_DARK_VARIABLES },
  // The viewer halves the line numbers' opacity on top of their colour, which
  // would push the faint/success/danger tokens below legibility.
  gutter: { pre: { opacity: 1 } },
  contentText: {
    fontSize: "11px",
    lineHeight: "1.5",
    fontFamily: "var(--font-mono, ui-monospace, monospace)",
  },
};
