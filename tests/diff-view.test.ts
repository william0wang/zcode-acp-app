// Diff text capping (src/chat/diffView.ts): a side is cut between lines so
// the cut never reads as a change of its own, and short lines get their own
// cap so one block cannot turn into thousands of table rows.
import { expect, test } from "vitest";

import {
  MAX_DIFF_CHARS,
  MAX_DIFF_LINES,
  capDiffText,
  countDiffLines,
  diffLanguageOf,
  hunksToDiffs,
} from "../src/chat/diffView";

test("a side under both caps passes through untouched", () => {
  expect(capDiffText("a\nb\n", 10, 3)).toEqual({
    text: "a\nb\n",
    truncated: false,
  });
  expect(capDiffText("", 10, 3)).toEqual({ text: "", truncated: false });
  // No trailing newline and a lone line are both whole sides.
  expect(capDiffText("a", 10, 3).truncated).toBe(false);
});

test("the char cap cuts before the line that would cross it", () => {
  // "aaaa\n" ends at 5 and fits; "bb\n" would end at 8 > 7, so the cut lands
  // after the first line — never inside "bb".
  expect(capDiffText("aaaa\nbb\ncc\n", 7, 100)).toEqual({
    text: "aaaa\n",
    truncated: true,
  });
  // Landing exactly on the cap keeps that line.
  expect(capDiffText("aaaa\nbb\n", 8, 100)).toEqual({
    text: "aaaa\nbb\n",
    truncated: false,
  });
});

test("the line cap cuts after the last whole line it allows", () => {
  expect(capDiffText("1\n2\n3\n4\n", 100, 2)).toEqual({
    text: "1\n2\n",
    truncated: true,
  });
  // Exactly the allowed number of lines is not a truncation.
  expect(capDiffText("1\n2\n", 100, 2).truncated).toBe(false);
});

test("a first line past the char cap is cut inside the line", () => {
  const r = capDiffText("x".repeat(50), 10, 100);
  expect(r).toEqual({ text: "x".repeat(10), truncated: true });
  // A later mega-line still cuts between lines.
  expect(capDiffText("a\n" + "x".repeat(50), 10, 100)).toEqual({
    text: "a\n",
    truncated: true,
  });
});

test("the caps bound what one side can hand the viewer", () => {
  // Every line one character long: the char cap would allow all of them.
  const many = "x\n".repeat(1000);
  const r = capDiffText(many);
  expect(r.truncated).toBe(true);
  expect(r.text.split("\n").length - 1).toBe(MAX_DIFF_LINES);
  // A single mega-line stops at the char cap.
  expect(capDiffText("y".repeat(MAX_DIFF_CHARS + 5)).text).toHaveLength(
    MAX_DIFF_CHARS,
  );
});

test("a file's language comes from its extension", () => {
  expect(diffLanguageOf("src/chat/DiffBlock.tsx")).toBe("typescript");
  expect(diffLanguageOf("package.json")).toBe("json");
  expect(diffLanguageOf("styles.min.css")).toBe("css");
  // Absolute, home-relative, and Windows paths all resolve by basename.
  expect(diffLanguageOf("/opt/app/main.py")).toBe("python");
  expect(diffLanguageOf("~/notes/README.md")).toBe("markdown");
  expect(diffLanguageOf("C:\\work\\App.cs")).toBe("csharp");
  // Case never decides it.
  expect(diffLanguageOf("src/App.TS")).toBe("typescript");
});

test("files with no usable name hint stay unhighlighted", () => {
  expect(diffLanguageOf("Cargo.toml")).toBeUndefined();
  expect(diffLanguageOf("Dockerfile")).toBeUndefined();
  // A leading dot names a dotfile, not an extension.
  expect(diffLanguageOf(".gitignore")).toBeUndefined();
  expect(diffLanguageOf("src/.env")).toBeUndefined();
  // An extension that collides with an object prototype key is still unknown.
  expect(diffLanguageOf("x.constructor")).toBeUndefined();
});

test("makefiles are recognised without an extension", () => {
  expect(diffLanguageOf("Makefile")).toBe("makefile");
  expect(diffLanguageOf("build/GNUmakefile")).toBe("makefile");
  expect(diffLanguageOf("scripts/build.mk")).toBe("makefile");
  // Other extension-less files are not.
  expect(diffLanguageOf("LICENSE")).toBeUndefined();
});

test("a diff side's row count ignores a trailing newline", () => {
  expect(countDiffLines("")).toBe(0);
  expect(countDiffLines("a")).toBe(1);
  expect(countDiffLines("a\nb")).toBe(2);
  // The newline closes "b"; it does not open an empty third row.
  expect(countDiffLines("a\nb\n")).toBe(2);
  // Blank lines between code are rows of their own.
  expect(countDiffLines("a\n\nb\n")).toBe(3);
});

test("recorded hunks become one diff block each", () => {
  expect(
    hunksToDiffs("src/app.ts", [
      {
        lines: [" import a", "-const old = 1;", "+const fresh = 2;", " export a"],
      },
      { lines: ["+export const added = 1;"] },
    ]),
  ).toEqual([
    {
      type: "diff",
      path: "src/app.ts",
      oldText: "import a\nconst old = 1;\nexport a",
      newText: "import a\nconst fresh = 2;\nexport a",
    },
    // A hunk of pure additions has no old side at all.
    {
      type: "diff",
      path: "src/app.ts",
      oldText: null,
      newText: "export const added = 1;",
    },
  ]);
});

test("hunks without lines are dropped and an unprefixed line is context", () => {
  expect(hunksToDiffs("a.txt", [{ lines: ["bare context"] }, { lines: [] }])).toEqual([
    {
      type: "diff",
      path: "a.txt",
      oldText: "bare context",
      newText: "bare context",
    },
  ]);
});

test("a hunk header or newline marker is not a row", () => {
  expect(
    hunksToDiffs("a.txt", [
      { lines: ["@@ -1,2 +1,3 @@", "-old", "+new", "\\ No newline at end of file"] },
      { lines: ["@@ -9,1 +9,1 @@"] },
    ]),
  ).toEqual([{ type: "diff", path: "a.txt", oldText: "old", newText: "new" }]);
});
