// Text preparation, language detection, and viewer styling for diff blocks.
// Pure constants and helpers (no React) so the rules are unit-tested without
// a DOM.
import type {
  HighlightTheme,
  ReactDiffViewerStylesOverride,
  ReactDiffViewerStylesVariables,
} from "react-diff-viewer-continued";
import type { AcpDiffContent } from "../lib/types";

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

/**
 * Recorded hunks (their `lines` keep the " " / "-" / "+" prefix) as the
 * blocks the tool cards render. This is the split the bridge makes for them
 * (`buildDiffContent`): one block per hunk, context on both sides, and no old
 * side for a plain addition.
 */
export function hunksToDiffs(
  path: string,
  hunks: { lines: string[] }[],
): AcpDiffContent[] {
  return hunks.flatMap((hunk) => {
    const oldLines: string[] = [];
    const newLines: string[] = [];
    for (const line of hunk.lines) {
      // A `@@` header or a "\ No newline at end of file" marker is not a row.
      if (line.startsWith("@@") || line.startsWith("\\")) continue;
      if (line.startsWith("-")) oldLines.push(line.slice(1));
      else if (line.startsWith("+")) newLines.push(line.slice(1));
      else {
        // A context line starts with a space, or with nothing at all.
        const context = line.startsWith(" ") ? line.slice(1) : line;
        oldLines.push(context);
        newLines.push(context);
      }
    }
    if (oldLines.length === 0 && newLines.length === 0) return [];
    return [
      {
        type: "diff",
        path,
        oldText: oldLines.length > 0 ? oldLines.join("\n") : null,
        newText: newLines.join("\n"),
      },
    ];
  });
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

// Column widths. The viewer's defaults (50px per line-number column, 28px for
// the +/- marker) spend 128px of a ~312px phone card on chrome. Hunks are
// numbered from 1 and capped at MAX_DIFF_LINES rows, so a gutter never shows
// more than three digits.
const DIFF_GUTTER_WIDTH = 32;
const DIFF_MARKER_WIDTH = 22;

// The viewer's fixed table layout takes its column widths from <col>, so they
// are pinned per mode. Unified columns: numbers, numbers, marker, code. Split:
// numbers, marker, code, numbers, marker, code.
const DIFF_COLUMNS_UNIFIED = {
  "colgroup col:nth-child(-n + 2)": { width: DIFF_GUTTER_WIDTH },
  "colgroup col:nth-child(3)": { width: DIFF_MARKER_WIDTH },
};
const DIFF_COLUMNS_SPLIT = {
  "colgroup col:nth-child(3n + 1)": { width: DIFF_GUTTER_WIDTH },
  "colgroup col:nth-child(3n + 2)": { width: DIFF_MARKER_WIDTH },
};

const DIFF_BASE_STYLES: ReactDiffViewerStylesOverride = {
  variables: { dark: DIFF_DARK_VARIABLES },
  // The viewer halves the line numbers' opacity on top of their colour, which
  // would push the faint/success/danger tokens below legibility.
  gutter: {
    width: DIFF_GUTTER_WIDTH,
    minWidth: DIFF_GUTTER_WIDTH,
    padding: "0 4px",
    pre: { opacity: 1 },
  },
  marker: { width: DIFF_MARKER_WIDTH, paddingLeft: 6, paddingRight: 6 },
  contentText: {
    fontSize: "11px",
    lineHeight: "1.5",
    fontFamily: "var(--font-mono, ui-monospace, monospace)",
  },
};

// The viewer floors the table at 1000px on everything wider than a phone and
// expects the page to scroll it sideways. The block clips overflow instead, so
// that floor would cut every long line off on tablets.
const DIFF_TABLE = { minWidth: 0 };

// Module constants: the viewer memoizes its compiled styles on the identity of
// this object, so an inline literal would rebuild them on every render.
export const DIFF_STYLES_UNIFIED: ReactDiffViewerStylesOverride = {
  ...DIFF_BASE_STYLES,
  diffContainer: { ...DIFF_TABLE, ...DIFF_COLUMNS_UNIFIED },
};

export const DIFF_STYLES_SPLIT: ReactDiffViewerStylesOverride = {
  ...DIFF_BASE_STYLES,
  diffContainer: { ...DIFF_TABLE, ...DIFF_COLUMNS_SPLIT },
};

// File extension → viewer language. Limited to the grammars the viewer can
// load lazily; files in any other language (toml, docker, ...) stay
// unhighlighted.
const DIFF_LANGUAGES = new Map<string, string>([
  ["js", "javascript"],
  ["mjs", "javascript"],
  ["cjs", "javascript"],
  ["jsx", "javascript"],
  ["ts", "typescript"],
  ["mts", "typescript"],
  ["cts", "typescript"],
  ["tsx", "typescript"],
  ["json", "json"],
  ["jsonc", "json"],
  ["json5", "json"],
  ["css", "css"],
  ["scss", "scss"],
  ["less", "less"],
  ["sass", "sass"],
  ["html", "markup"],
  ["htm", "markup"],
  ["xml", "markup"],
  ["svg", "markup"],
  ["vue", "markup"],
  ["md", "markdown"],
  ["mdx", "markdown"],
  ["py", "python"],
  ["rb", "ruby"],
  ["go", "go"],
  ["rs", "rust"],
  ["java", "java"],
  ["kt", "kotlin"],
  ["kts", "kotlin"],
  ["swift", "swift"],
  ["c", "c"],
  ["h", "c"],
  ["cpp", "cpp"],
  ["cc", "cpp"],
  ["cxx", "cpp"],
  ["hpp", "cpp"],
  ["cs", "csharp"],
  ["m", "objectivec"],
  ["php", "php"],
  ["sh", "bash"],
  ["zsh", "bash"],
  ["sql", "sql"],
  ["lua", "lua"],
  ["pl", "perl"],
  ["r", "r"],
  ["vb", "vbnet"],
  ["yaml", "yaml"],
  ["yml", "yaml"],
  ["ini", "ini"],
  ["cfg", "ini"],
  ["conf", "ini"],
  ["properties", "ini"],
  ["mk", "makefile"],
  ["mak", "makefile"],
  ["patch", "diff"],
]);

/**
 * The viewer language for a file path, or undefined when nothing about the
 * name says (unknown extension, dotfile, extension-less).
 */
export function diffLanguageOf(path: string): string | undefined {
  const basename = path
    .slice(Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\")) + 1)
    .toLowerCase();
  // Makefiles carry no extension.
  if (basename === "makefile" || basename === "gnumakefile") return "makefile";
  // A dot at the start (".gitignore") names a dotfile, not an extension.
  const dot = basename.lastIndexOf(".");
  return dot > 0 ? DIFF_LANGUAGES.get(basename.slice(dot + 1)) : undefined;
}

// Syntax colouring re-renders every row with token spans, and that pass grows
// with the row count: ~90 ms at 150 rows and ~210 ms at 400 under a 4x CPU
// throttle. Past this size it is a visible stall for a diff that gets skimmed,
// not read token by token.
export const MAX_HIGHLIGHT_LINES = 200;

/**
 * Rows a diff side renders as. A trailing newline closes the last line
 * instead of opening another.
 */
export function countDiffLines(text: string): number {
  if (!text) return 0;
  const lines = text.split("\n");
  return lines[lines.length - 1] === "" ? lines.length - 1 : lines.length;
}

// Syntax colours follow the GitHub-dark palette of the chat code blocks
// (highlight.js `github-dark.css`), keyed by Prism token type. The viewer
// merges this over its own Dracula-like palette, so the token types it colours
// but GitHub-dark leaves plain are pinned to the ink token.
export const DIFF_HIGHLIGHT_THEME: HighlightTheme = {
  default: "var(--color-ink)",
  punctuation: "var(--color-ink)",
  operator: "var(--color-ink)",
  entity: "var(--color-ink)",
  important: "var(--color-ink)",
  inserted: "var(--color-success)",
  deleted: "var(--color-danger)",
  comment: "#8b949e",
  prolog: "#8b949e",
  cdata: "#8b949e",
  string: "#a5d6ff",
  char: "#a5d6ff",
  regex: "#a5d6ff",
  // Prism tags regex parts with nested names only, so the base key misses them.
  "regex-source": "#a5d6ff",
  "regex-delimiter": "#a5d6ff",
  "regex-flags": "#a5d6ff",
  url: "#a5d6ff",
  "attr-value": "#a5d6ff",
  keyword: "#ff7b72",
  atrule: "#ff7b72",
  doctype: "#ff7b72",
  number: "#79c0ff",
  boolean: "#79c0ff",
  null: "#79c0ff",
  constant: "#79c0ff",
  variable: "#79c0ff",
  property: "#79c0ff",
  "attr-name": "#79c0ff",
  key: "#79c0ff",
  "directive-hash": "#79c0ff",
  decorator: "#79c0ff",
  function: "#d2a8ff",
  "class-name": "#d2a8ff",
  builtin: "#ffa657",
  symbol: "#ffa657",
  macro: "#ffa657",
  tag: "#7ee787",
  selector: "#7ee787",
};
