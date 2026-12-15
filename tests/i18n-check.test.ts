// i18n call-site rules (scripts/i18n-check.mjs): the call sites are read by
// a tokenizer rather than a parser, so both the rules and the tokenizer's
// coverage — what it must skip, what it must still find — are pinned here.
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, test } from "vitest";

import {
  callSiteChecks,
  rsCallProblems,
  scanRsCalls,
  scanTsCalls,
  webCallProblems,
} from "../scripts/i18n-check.mjs";

const entries = {
  "plain.done": "Done",
  "plain.hello": "Hello {{name}}",
  "chat.run_one": "{{count}} run",
  "chat.run_other": "{{count}} runs",
  "changes.safe_one": "{{n}} file is safe",
  "changes.safe_other": "{{n}} files are safe",
};
const catalogs = { en: entries, "zh-CN": { ...entries } };

const NEEDS_COUNT =
  "needs a `count` option (i18next picks the form by `count` and echoes the bare key without it)";
const NO_FILL =
  "but its text does not go through fill(..) (the placeholders render literally)";

const web = (source: string) =>
  scanTsCalls(source).map((call) => webCallProblems(catalogs, call));
const rs = (source: string) =>
  scanRsCalls(source).map((call) => rsCallProblems(catalogs, call));

test("web: a plural base key needs count and every placeholder must be passed", () => {
  expect(web("t('changes.safe', { n })")).toEqual([[`plural key "changes.safe" ${NEEDS_COUNT}`]]);
  expect(web("t('changes.safe', { count })")).toEqual([
    [`"changes.safe" reads {n} but the options do not pass it`],
  ]);
  expect(web("t('changes.safe', { count, n })")).toEqual([[]]);
  // The count the form is picked by is what `{{count}}` reads.
  expect(web("t('chat.run', { count })")).toEqual([[]]);
  // A suffixed form is a plain key of its own.
  expect(web("t('chat.run_other', { count: 2 })")).toEqual([[]]);
  expect(web('t("plain.hello")')).toEqual([[`"plain.hello" reads {name} but the options do not pass it`]]);
  expect(web('t("plain.hello", { name: user, other: 1 })')).toEqual([[]]);
});

test("web: an unreadable call site is skipped, not guessed", () => {
  expect(web("t(`changes.${kind}`)")).toEqual([[]]);
  expect(web("t(key, { count })")).toEqual([[]]);
  expect(web("t('changes.safe', options)")).toEqual([[]]);
  expect(web("t('changes.safe', { ...options })")).toEqual([[]]);
  expect(web("t('changes.safe', cond ? { count: 1 } : {})")).toEqual([[]]);
  expect(web('t("plain.hello" + suffix)')).toEqual([[]]);
});

test("web: a key that is not in the catalog is reported", () => {
  expect(web('t("settings.noSuchKey")')).toEqual([[`unknown key "settings.noSuchKey"`]]);
  expect(web('t("chat.runnings", { count: 1 })')).toEqual([[`unknown key "chat.runnings"`]]);
});

test("web scanner: comments, strings and regex literals hide calls, nested calls stay visible", () => {
  const source = [
    '// t("plain.missing")',
    '/* t("plain.missing") */ const s = "t(\'plain.missing\')";',
    String.raw`const re = /t\("([^"]+)"\)/g;`,
    "const q = x.replace(/\"/g, ''); t('plain.done');",
    "const tpl = `a ${t('plain.done')} ${`b ${t('plain.hello', { name: 'x' })}`} c`;",
    "i18n.t('plain.hello');",
    "other.t('plain.missing');",
    "label(t('plain.done', { defaultValue: t('plain.hello') }));",
    'export const A = () => <p>it\'s fine — {t("plain.done")}</p>;',
    "const obj = { t: 1, count: t };",
  ].join("\n");
  const found = scanTsCalls(source).map((call) => [call.key, call.options]);
  expect(found).toEqual([
    ["plain.done", []],
    ["plain.done", []],
    ["plain.hello", ["name"]],
    ["plain.hello", []],
    ["plain.done", ["defaultValue"]],
    ["plain.hello", []],
    ["plain.done", []],
  ]);
  expect(web(source).filter((problems) => problems.length > 0)).toEqual([
    [`"plain.hello" reads {name} but the options do not pass it`],
    [`"plain.hello" reads {name} but the options do not pass it`],
  ]);
});

test("desktop: a key with placeholders must go through fill naming each of them", () => {
  expect(rs('let s = t!("plain.hello").into_owned();')).toEqual([[`"plain.hello" reads {name} ${NO_FILL}`]]);
  expect(rs('let s = fill(&t!("plain.hello"), &[("title", &t)]);')).toEqual([
    [`"plain.hello" reads {name} but fill(..) does not name it`],
  ]);
  expect(rs('let s = fill(&t!("plain.hello"), &[("name", &n)]);')).toEqual([[]]);
  // Names held in a variable cannot be read.
  expect(rs('let s = fill(&t!("plain.hello"), ARGS);')).toEqual([[]]);
  expect(rs('let s = fill(&format!("{} {}", t!("plain.done"), t!("plain.hello")), &[("name", "x")]);')).toEqual([
    [],
    [],
  ]);
});

test("desktop: a plural base key needs t_count, and the key must exist", () => {
  // One call site, two faults: the plural rule and the unfilled placeholder.
  expect(rs('let s = t!("chat.run").into_owned();')).toEqual([
    [
      `plural key "chat.run" needs t_count (a bare t! echoes the key)`,
      `"chat.run" reads {count} ${NO_FILL}`,
    ],
  ]);  expect(rs('let s = fill(&t_count("changes.safe", n), &[("n", &n_str)]);')).toEqual([[]]);
  expect(rs('let s = crate::i18n::fill(&crate::i18n::t_count_in(locale, "changes.safe", n), &[("n", &n)]);')).toEqual([
    [],
  ]);
  expect(rs('let s = crate::i18n::fill(&crate::i18n::t_count_in(locale, "changes.safe", n), &[]);')).toEqual([
    [`"changes.safe" reads {n} but fill(..) does not name it`],
  ]);
  expect(rs('let s = rust_i18n::t!("settings.noSuchKey").into_owned();')).toEqual([
    [`unknown key "settings.noSuchKey"`],
  ]);
  expect(rs("let s = t!(key_var).into_owned();")).toEqual([[]]);
});

test("desktop scanner: comments, strings, char literals and lifetimes are skipped", () => {
  const source = [
    '// t!("plain.missing")',
    '/* /* nested */ t!("plain.missing") */ let s = "t!(\\"plain.missing\\")";',
    'let raw = r#"t!("plain.missing")"#; let b = b"x t!(\\"plain.missing\\")";',
    `let c = '"'; let d = '"'; let e = '\\''; let lt: &'a str = "it's"; fn f<'a>(x: &'a str) {}`,
    "let v = vec![1; 4]; let sum = v.iter().sum::<u32>(); let half = v.len() / 2;",
    "let x = canvas.fill(theme.background);",
    'let y = fill(&t!("plain.hello"), &[("name", "x")]);',
    "use rust_i18n::t; use crate::i18n::{fill, t_count};",
    'let z = rust_i18n::t!("plain.done");',
  ].join("\n");
  expect(scanRsCalls(source).map((call) => [call.kind, call.key, call.filled])).toEqual([
    ["t", "plain.hello", ["name"]],
    ["t", "plain.done", undefined],
  ]);
  expect(rs(source)).toEqual([[], []]);
});

test("callSiteChecks walks both clients and skips desktop test modules", () => {
  const repo = mkdtempSync(join(tmpdir(), "i18n-check-"));
  try {
    mkdirSync(join(repo, "src", "chat"), { recursive: true });
    mkdirSync(join(repo, "src-gpui", "app", "src"), { recursive: true });
    mkdirSync(join(repo, "src-gpui", "target"), { recursive: true });
    writeFileSync(
      join(repo, "src", "chat", "A.tsx"),
      'export const a = () => <p>{t("changes.safe", { n })}</p>;\n',
    );
    writeFileSync(
      join(repo, "src", "chat", "B.ts"),
      'export const b = "not a call: t(\\"changes.safe\\")";\n',
    );
    writeFileSync(
      join(repo, "src-gpui", "app", "src", "a.rs"),
      [
        'fn a() { let s = t!("plain.hello").into_owned(); }',
        "#[cfg(test)]",
        'mod tests { #[test] fn t1() { let _ = t!("plain.missing"); } }',
        "",
      ].join("\n"),
    );
    writeFileSync(
      join(repo, "src-gpui", "target", "x.rs"),
      'fn x() { let _ = t!("plain.missing"); }\n',
    );
    expect(callSiteChecks(catalogs, repo)).toStrictEqual({
      problems: [
        `src/chat/A.tsx:1: plural key "changes.safe" ${NEEDS_COUNT}`,
        `src-gpui/app/src/a.rs:1: "plain.hello" reads {name} ${NO_FILL}`,
      ],
      counts: { web: 1, desktop: 1 },
    });
  } finally {
    rmSync(repo, { recursive: true, force: true });
  }
});
