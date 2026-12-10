// @vitest-environment node
import { expect, test } from "vitest";
import {
  filterMentionEntries,
  formatSessionFileReference,
  insertTextAtCaret,
  parseMentionToken,
} from "../src/chat/mention";
import type { FsEntry } from "../src/lib/types";

const entry = (name: string, kind: FsEntry["kind"]): FsEntry => ({
  name,
  kind,
  size: 10,
});

test("parseMentionToken handles root, leading slashes, hidden entries, and subdirectories", () => {
  expect(parseMentionToken("@")).toEqual({ dir: "", seg: "" });
  expect(parseMentionToken("@/")).toEqual({ dir: "", seg: "" });
  expect(parseMentionToken("@.env")).toEqual({ dir: "", seg: ".env" });
  expect(parseMentionToken("@src/rea")).toEqual({ dir: "src", seg: "rea" });
  expect(parseMentionToken("@/src/rea")).toEqual({ dir: "src", seg: "rea" });
  expect(parseMentionToken("@.zcode/docs/")).toEqual({ dir: ".zcode/docs", seg: "" });
});

test("filterMentionEntries exposes hidden dotfiles, symlinks, and ignored directories", () => {
  const entries: FsEntry[] = [
    entry(".zcode", "dir"),
    entry("node_modules", "dir"),
    entry("src", "dir"),
    entry(".env", "file"),
    entry(".gitignore", "file"),
    entry("README.md", "file"),
    entry("env.ts", "file"),
    entry("linked.txt", "symlink"),
  ];

  // Empty query keeps non-dot entries first and dot entries right after.
  expect(filterMentionEntries(entries, "", "").map((o) => o.name)).toEqual([
    "node_modules",
    "src",
    "README.md",
    "env.ts",
    "linked.txt",
    ".zcode",
    ".env",
    ".gitignore",
  ]);

  // Explicit `@.` shows dot entries with dirs first.
  expect(filterMentionEntries(entries, "", ".").map((o) => [o.name, o.insert, o.dir])).toEqual([
    [".zcode", "@.zcode/", true],
    [".env", "@.env ", false],
    [".gitignore", "@.gitignore ", false],
  ]);

  // `@env` matches both `env.ts` and `.env`.
  expect(filterMentionEntries(entries, "", "env").map((o) => o.name)).toEqual(["env.ts", ".env"]);

  // Subdirectory drill-down formats nested path inserts cleanly.
  expect(
    filterMentionEntries([entry("rules.md", "file")], ".zcode", "").map((o) => o.insert),
  ).toEqual(["@.zcode/rules.md "]);
});

test("formatSessionFileReference formats files, dirs, hidden files, and spaced paths", () => {
  expect(formatSessionFileReference("src/App.tsx", false)).toBe("@src/App.tsx ");
  expect(formatSessionFileReference(".env", false)).toBe("@.env ");
  expect(formatSessionFileReference(".zcode", true)).toBe("@.zcode/ ");
  expect(formatSessionFileReference("docs/my notes.md", false)).toBe("\"docs/my notes.md\" ");
});

test("insertTextAtCaret adds smart spacing around existing draft text", () => {
  expect(insertTextAtCaret("", 0, "@.env ")).toEqual({ text: "@.env ", caret: 6 });
  expect(insertTextAtCaret("check", 5, "@.env ")).toEqual({ text: "check @.env ", caret: 12 });
  expect(insertTextAtCaret("check ", 6, "@.env ")).toEqual({ text: "check @.env ", caret: 12 });
  expect(insertTextAtCaret("checkthis", 5, "@.env ")).toEqual({
    text: "check @.env this",
    caret: 12,
  });
});
