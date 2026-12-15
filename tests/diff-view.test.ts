// Diff text capping (src/chat/diffView.ts): a side is cut between lines so
// the cut never reads as a change of its own, and short lines get their own
// cap so one block cannot turn into thousands of table rows.
import { expect, test } from "vitest";

import { MAX_DIFF_CHARS, MAX_DIFF_LINES, capDiffText } from "../src/chat/diffView";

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
