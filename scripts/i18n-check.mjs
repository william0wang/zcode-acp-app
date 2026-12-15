// i18n catalog parity + call-site check (requirements 1.11 / 2.15): the two
// catalogs (`src/i18n/en.json`, `src/i18n/zh-CN.json`) are compiled into BOTH
// clients (TS i18next + the desktop's rust-i18n embed), so key drift surfaces
// as leaked keys or leaked English long after the edit that caused it. The
// same goes for a call site that breaks the catalogs' plural / placeholder
// contract: it renders a raw key or a literal `{{count}}`, but only at
// runtime.
//
// Rules:
//   1. identical flattened key sets across locales;
//   2. count keys pluralize ONLY through `_one`/`_other` pairs — a bare base
//      key next to suffixed siblings, or a `_one` without its `_other`
//      (either direction), is rejected;
//   3. every key interpolates the same `{{placeholder}}` set in both locales
//      (rust-i18n's `fill` and i18next both replace blindly, so a missing
//      placeholder renders literally);
//   4. web call sites (`t(key, options)` in `src/`): a plural base key needs
//      the `count` option — i18next picks the form by `count` alone and echoes
//      the bare key without it — and every placeholder the key reads must be
//      passed in the options;
//   5. desktop call sites (`t!` / `t_count` / `fill` in `src-gpui/`): a plural
//      base key needs `t_count` (a bare `t!` echoes the key), and a key with
//      placeholders must be passed through `fill(..)`, naming each of them;
//   6. the key a call site names exists in the catalog (a wrong prefix echoes
//      verbatim on both clients).
//
// Call sites are read by a small tokenizer (comments, strings, templates and
// regex literals are skipped), not a parser: a computed key
// (`t(`a.${b}`)`, `t!(key_var)`) or options held in a variable cannot be read
// and are skipped, as are desktop test modules (`#[cfg(test)]`).
//
// Run via `pnpm i18n:check` (no deps — plain node). The scan functions are
// unit-tested in tests/i18n-check.test.ts.

import { existsSync, readFileSync, readdirSync } from "node:fs";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const CATALOGS = ["en", "zh-CN"];
const root = fileURLToPath(new URL("../", import.meta.url));
const dir = new URL("../src/i18n/", import.meta.url);

/** Flattens nested objects to dotted i18next key paths. */
function flatten(obj, prefix = "") {
  const out = {};
  for (const [k, v] of Object.entries(obj)) {
    const key = prefix ? `${prefix}.${k}` : k;
    if (v && typeof v === "object") Object.assign(out, flatten(v, key));
    else out[key] = v;
  }
  return out;
}

function placeholders(value) {
  return [...String(value).matchAll(/\{\{\s*(\w+)\s*\}\}/g)].map((m) => m[1]).sort();
}

function loadCatalogs() {
  return Object.fromEntries(
    CATALOGS.map((locale) => {
      const raw = JSON.parse(readFileSync(new URL(`${locale}.json`, dir), "utf8"));
      return [locale, flatten(raw)];
    }),
  );
}

const has = (en, key) => Object.prototype.hasOwnProperty.call(en, key);

const PLURAL_FORMS = ["_zero", "_one", "_two", "_few", "_many", "_other"];

/** The suffixed forms a plural family has in the catalog. */
const pluralForms = (en, base) => PLURAL_FORMS.map((s) => base + s).filter((k) => has(en, k));

/** Base of the plural family `key` belongs to — as one of its forms, or as
 * the bare base (only a family when the base is not a key itself); undefined
 * for ordinary keys. */
function pluralBaseOf(en, key) {
  if (!has(en, key) && pluralForms(en, key).length > 0) return key;
  for (const suffix of PLURAL_FORMS) {
    if (key.endsWith(suffix) && pluralForms(en, key.slice(0, -suffix.length)).length > 0) {
      return key.slice(0, -suffix.length);
    }
  }
  return undefined;
}

/** Placeholders a call site must supply for `key`: its own, or every form's
 * (the locale picks the form, the caller cannot). */
function placeholdersOf(catalogs, key) {
  const forms = pluralForms(catalogs.en, key);
  const out = new Set();
  for (const k of forms.length > 0 ? forms : [key]) {
    for (const locale of CATALOGS) {
      const value = catalogs[locale][k];
      if (value !== undefined) for (const p of placeholders(value)) out.add(p);
    }
  }
  return [...out].sort();
}

/** Rules 1–3 over the loaded catalogs. */
function catalogProblems(catalogs) {
  const problems = [];

  // 1. Key parity.
  const keySets = CATALOGS.map((l) => new Set(Object.keys(catalogs[l])));
  for (const [locale, keys] of keySets.entries()) {
    for (const other of keySets.keys()) {
      if (other === locale) continue;
      const missing = [...keys].filter((k) => !keySets[other].has(k));
      for (const key of missing) {
        problems.push(`${CATALOGS[other]}: missing key "${key}" (present in ${CATALOGS[locale]})`);
      }
    }
  }

  // 2. Plural family shape, per locale.
  for (const locale of CATALOGS) {
    for (const key of Object.keys(catalogs[locale])) {
      const base = key.replace(/_(one|other)$/, "");
      if (base === key) {
        // A bare key that has suffixed siblings breaks the all-suffixed
        // convention (i18next zh would answer the bare key while en answers
        // the suffixed one — the exact 1.11 drift).
        if (
          Object.prototype.hasOwnProperty.call(catalogs[locale], `${base}_one`) ||
          Object.prototype.hasOwnProperty.call(catalogs[locale], `${base}_other`)
        ) {
          problems.push(`${locale}: "${key}" carries _one/_other siblings — fold it into the pair`);
        }
        continue;
      }
      if (key.endsWith("_one") && !Object.hasOwn(catalogs[locale], `${base}_other`)) {
        problems.push(`${locale}: "${key}" has no "${base}_other" sibling`);
      }
      if (key.endsWith("_other") && !Object.hasOwn(catalogs[locale], `${base}_one`)) {
        problems.push(`${locale}: "${key}" has no "${base}_one" sibling`);
      }
    }
  }

  // 3. Placeholder parity.
  for (const key of keySets[0]) {
    const sets = CATALOGS.map((l) =>
      Object.hasOwn(catalogs[l], key) ? placeholders(catalogs[l][key]) : null,
    );
    if (sets.some((s) => s && JSON.stringify(s) !== JSON.stringify(sets[0]))) {
      problems.push(`placeholders differ for "${key}": ${CATALOGS.map((l, i) => `${l}=[${sets[i]}]`).join(" ")}`);
    }
  }

  return problems;
}

// --- tokenizer -------------------------------------------------------------------

// A `/` is a regex literal rather than division once a keyword that cannot
// end an expression.
const REGEX_KEYWORDS = new Set([
  "return", "typeof", "instanceof", "in", "of", "case", "delete", "void", "new", "do", "else",
  "yield", "await", "throw",
]);

function skipQuoted(text, i) {
  const quote = text[i];
  for (i += 1; i < text.length; i += 1) {
    if (text[i] === "\\") i += 1;
    else if (text[i] === quote) return i + 1;
  }
  return text.length;
}

/** A JS string ends on its own line: a quote with no closing quote before
 * the newline is JSX text (an apostrophe), not a literal. */
function jsStringEnd(text, i) {
  const end = skipQuoted(text, i);
  return text.indexOf("\n", i) !== -1 && text.indexOf("\n", i) < end ? -1 : end;
}

/** Whether the `/` at `text[i]` opens a regex literal: the previous
 * significant character does not end an expression. */
function opensRegex(text, i) {
  let k = i - 1;
  while (k >= 0 && /\s/.test(text[k])) k -= 1;
  const prev = text[k];
  if (prev === undefined) return true;
  if (/[)\]}"'`]/.test(prev)) return false;
  if (/[\w$]/.test(prev)) {
    let start = k;
    while (start > 0 && /[\w$]/.test(text[start - 1])) start -= 1;
    return REGEX_KEYWORDS.has(text.slice(start, k + 1));
  }
  return true;
}

function skipRegex(text, i) {
  let inClass = false;
  for (let k = i + 1; k < text.length; k += 1) {
    const c = text[k];
    if (c === "\n") return -1;
    if (c === "\\") k += 1;
    else if (c === "[") inClass = true;
    else if (c === "]") inClass = false;
    else if (c === "/" && !inClass) {
      while (/[a-z]/i.test(text[k + 1] ?? "")) k += 1;
      return k + 1;
    }
  }
  return -1;
}

/** Index just past the bracket opened at `text[open]` (`(`, `[` or `{`), or
 * `text.length` when it never closes. */
function matchBracket(text, open, skipToken) {
  const closer = { "(": ")", "[": "]", "{": "}" }[text[open]];
  let depth = 0;
  for (let i = open; i < text.length; ) {
    const c = text[i];
    let next = i + 1;
    if (c === text[open]) depth += 1;
    else if (c === closer) {
      depth -= 1;
      if (depth === 0) return i + 1;
    } else next = skipToken(text, i);
    i = next === -1 ? i + 1 : next;
  }
  return text.length;
}

/** Splits an argument list on its top-level commas. Each part carries its
 * trimmed text and its span inside the list. */
function splitArgs(text, skipToken) {
  const parts = [];
  let depth = 0;
  let start = 0;
  const part = (from, to) => {
    const raw = text.slice(from, to);
    const body = raw.trim();
    const at = from + raw.indexOf(body);
    return { text: body, start: at, end: at + body.length };
  };
  for (let i = 0; i < text.length; ) {
    const c = text[i];
    let next = i + 1;
    if ("([{".includes(c)) depth += 1;
    else if (")]}".includes(c)) depth -= 1;
    else if (c === "," && depth === 0) {
      parts.push(part(start, i));
      start = i + 1;
    } else next = skipToken(text, i);
    i = next === -1 ? i + 1 : next;
  }
  parts.push(part(start, text.length));
  return parts.filter((p, ix) => !(ix === parts.length - 1 && p.text === ""));
}

const UNESCAPE = { n: "\n", t: "\t" };
const unquote = (text) => text.slice(1, -1).replace(/\\(.)/gs, (_, c) => UNESCAPE[c] ?? c);

/** Skips the comment, string, template literal or regex starting at
 * `text[i]`; -1 when `text[i]` starts none of them. */
function jsSkipToken(text, i) {
  const c = text[i];
  if (c === "/" && text[i + 1] === "/") {
    const end = text.indexOf("\n", i);
    return end === -1 ? text.length : end + 1;
  }
  if (c === "/" && text[i + 1] === "*") {
    const end = text.indexOf("*/", i + 2);
    return end === -1 ? text.length : end + 2;
  }
  if (c === '"' || c === "'") return jsStringEnd(text, i);
  if (c === "`") return skipTemplate(text, i).end;
  if (c === "/" && opensRegex(text, i)) return skipRegex(text, i);
  return -1;
}

/** Reads the template literal opening at `text[i]`: the index just past its
 * closing backtick, and the spans of the `${…}` code inside it (that code
 * can hold `t(..)` calls, so the scanner visits it). */
function skipTemplate(text, i) {
  const spans = [];
  for (i += 1; i < text.length; ) {
    if (text[i] === "\\") i += 2;
    else if (text[i] === "`") return { end: i + 1, spans };
    else if (text[i] === "$" && text[i + 1] === "{") {
      const close = matchBracket(text, i + 1, jsSkipToken);
      spans.push([i + 2, close - 1]);
      i = close;
    } else i += 1;
  }
  return { end: i, spans };
}

/** Skips the comment, string, raw string or character literal starting at
 * `text[i]`; -1 when `text[i]` starts none of them. A lone `'` (a lifetime)
 * starts none. */
function rsSkipToken(text, i) {
  const c = text[i];
  if (c === "/" && text[i + 1] === "/") {
    const end = text.indexOf("\n", i);
    return end === -1 ? text.length : end + 1;
  }
  if (c === "/" && text[i + 1] === "*") {
    let depth = 1;
    for (i += 2; i < text.length && depth > 0; ) {
      if (text.startsWith("/*", i)) {
        depth += 1;
        i += 2;
      } else if (text.startsWith("*/", i)) {
        depth -= 1;
        i += 2;
      } else i += 1;
    }
    return i;
  }
  if ((c === "r" || c === "b") && !/[\w"]/.test(text[i - 1] ?? "")) {
    // Raw strings `r"…"`, `r#"…"#` and the byte-string forms.
    const raw = /^b?r(#*)"/.exec(text.slice(i, i + 16));
    if (raw) {
      const close = `"${raw[1]}`;
      const end = text.indexOf(close, i + raw[0].length);
      return end === -1 ? text.length : end + close.length;
    }
    if (c === "b" && text[i + 1] === '"') return skipQuoted(text, i + 1);
  }
  if (c === '"') return skipQuoted(text, i);
  if (c === "'") {
    const literal = /^'(?:\\.[^']*|[^'\\])'/.exec(text.slice(i, i + 12));
    return literal ? i + literal[0].length : -1;
  }
  return -1;
}

// --- call-site readers -----------------------------------------------------------

/** The `t(...)` call sites of TS/JSX source: `key` is the first argument when * it is one string literal (null for a computed key), `options` the top-level
 * names of an options object literal ([] when the call has none, null when
 * the options are built elsewhere or spread in). */
export function scanTsCalls(text) {
  const calls = [];
  scanTsRange(text, 0, text.length, calls);
  return calls;
}

function scanTsRange(text, from, to, calls) {
  const re = /[A-Za-z_$][\w$]*|["'`/]/g;
  re.lastIndex = from;
  let m;
  while ((m = re.exec(text)) !== null && m.index < to) {
    const i = m.index;
    if (m[0] === "`") {
      const template = skipTemplate(text, i);
      for (const [start, end] of template.spans) scanTsRange(text, start, end, calls);
      re.lastIndex = template.end;
      continue;
    }
    if (m[0] !== "t") {
      if (m[0].length === 1) {
        const end = jsSkipToken(text, i);
        if (end > i) re.lastIndex = end;
      }
      continue;
    }
    const prev = text[i - 1];
    if (prev !== undefined && /[\w$]/.test(prev)) continue;
    // `i18n.t(..)` is the singleton form; any other `x.t(..)` is not i18n.
    if (prev === "." && !["i18n", "i18next"].includes(identifierEndingAt(text, i - 2))) {
      continue;
    }
    let open = i + 1;
    while (/\s/.test(text[open] ?? "")) open += 1;
    if (text[open] !== "(") continue;
    const end = matchBracket(text, open, jsSkipToken);
    const [first, second] = splitArgs(text.slice(open + 1, end - 1), jsSkipToken);
    calls.push({ pos: i, key: literalKey(first), options: optionNames(second) });
    // Scan on from the opening parenthesis so nested `t(..)` calls are read.
    re.lastIndex = open + 1;
  }
}

function identifierEndingAt(text, end) {
  if (end < 0 || !/[\w$]/.test(text[end])) return null;
  let start = end;
  while (start > 0 && /[\w$]/.test(text[start - 1])) start -= 1;
  return text.slice(start, end + 1);
}

function literalKey(arg) {
  if (arg === undefined) return null;
  if (arg.text[0] === '"' || arg.text[0] === "'") {
    const end = skipQuoted(arg.text, 0);
    return end === arg.text.length ? unquote(arg.text) : null;
  }
  if (arg.text[0] === "`" && arg.text.endsWith("`") && !arg.text.includes("${")) {
    return arg.text.slice(1, -1);
  }
  return null;
}

/** Top-level property names of an options object literal ([] when the call
 * has no options); null when the shape cannot be read (options held in a
 * variable, a spread, a computed key). */
function optionNames(arg) {
  if (arg === undefined) return [];
  if (!arg.text.startsWith("{")) return null;
  const text = arg.text;
  const names = [];
  let inValue = false;
  for (let i = 1; i < text.length - 1; ) {
    const c = text[i];
    let next = i + 1;
    if (c === "," && !inValue) {
      // Property separator.
    } else if (inValue) {
      if (c === ",") inValue = false;
      else if ("([{".includes(c)) next = matchBracket(text, i, jsSkipToken);
      else next = jsSkipToken(text, i);
    } else if (c === ":") {
      inValue = true;
    } else if (text.startsWith("...", i)) {
      return null;
    } else if ("([{".includes(c)) {
      // A computed key.
      return null;
    } else if (/[A-Za-z_$]/.test(c)) {
      const name = /^[A-Za-z_$][\w$]*/.exec(text.slice(i))[0];
      let k = i + name.length;
      while (/\s/.test(text[k] ?? "")) k += 1;
      if (text[k] === ":" || text[k] === "," || text[k] === "}") names.push(name);
      else if (text[k] !== "(") return null;
      // The `:` / `,` / `(` itself is read next, so a value is skipped.
      next = k;
    } else if (c === '"' || c === "'") {
      const end = jsStringEnd(text, i);
      if (end === -1) return null;
      let k = end;
      while (/\s/.test(text[k] ?? "")) k += 1;
      if (text[k] === ":") names.push(unquote(text.slice(i, end)));
      next = text[k] === ":" ? k : end;
    } else next = jsSkipToken(text, i);
    i = next === -1 ? i + 1 : next;
  }
  return names;
}

// Argument that carries the key: 0 for `t!` / `t_count`, 1 for
// `t_count_in(locale, key, count)`; `fill` is the wrapper, not a lookup.
const RS_LOOKUPS = new Map([
  ["t", 0],
  ["t_count", 0],
  ["t_count_in", 1],
]);

/** The `t!` / `t_count` / `t_count_in` call sites of Rust source (qualified
 * paths included). `key` is null for a computed key; `filled` is the names
 * of the `fill(..)` the lookup is passed through (undefined: none; null: a
 * `fill` whose names are not a literal). */
export function scanRsCalls(text) {
  const calls = [];
  const fills = [];
  const re = /[A-Za-z_]\w*|["'/']/g;
  let m;
  while ((m = re.exec(text)) !== null) {
    const i = m.index;
    const prev = text[i - 1];
    if (RS_LOOKUPS.has(m[0]) || m[0] === "fill") {
      // `x.fill(..)` is a method call, never the i18n helper.
      if ((prev !== undefined && /[\w"]/.test(prev)) || prev === ".") continue;
      let open = i + m[0].length;
      if (m[0] === "t") {
        if (text[open] !== "!") continue;
        open += 1;
      }
      while (/\s/.test(text[open] ?? "")) open += 1;
      if (text[open] !== "(") continue;
      const end = matchBracket(text, open, rsSkipToken);
      const shift = open + 1;
      const args = splitArgs(text.slice(shift, end - 1), rsSkipToken).map((p) => ({
        ...p,
        start: p.start + shift,
        end: p.end + shift,
      }));
      if (m[0] === "fill") fills.push(args);
      else calls.push({ pos: i, kind: m[0], key: stringLiteral(args[RS_LOOKUPS.get(m[0])]) });
      // Scan on from the opening parenthesis so nested lookups are read.
      re.lastIndex = shift;
    } else {
      const end = rsSkipToken(text, i);
      if (end > i) re.lastIndex = end;
    }
  }
  for (const call of calls) {
    call.filled = undefined;
    // The lookup sits in a `fill`'s text argument: that `fill`'s names apply.
    const fill = fills.find(([textArg]) => textArg && call.pos >= textArg.start && call.pos < textArg.end);
    if (fill) call.filled = fill[1] === undefined ? [] : fillNames(fill[1].text);
  }
  return calls;
}

function stringLiteral(arg) {
  if (arg === undefined || arg.text[0] !== '"') return null;
  return skipQuoted(arg.text, 0) === arg.text.length ? unquote(arg.text) : null;
}

/** Names of a `fill`'s `&[("name", value), ..]` argument; null when the
 * argument is not a literal. */
function fillNames(arg) {
  if (arg === undefined || !/^&?\[/.test(arg)) return null;
  return [...arg.matchAll(/\(\s*"(\w+)"\s*,/g)].map((m) => m[1]);
}

// --- rules 4–6 -------------------------------------------------------------------

/** Rule 6 first: an unknown key is reported once and nothing else about it
 * can be checked. */
function keyProblems(catalogs, key) {
  if (pluralBaseOf(catalogs.en, key) === undefined && !has(catalogs.en, key)) {
    return [`unknown key "${key}"`];
  }
  return [];
}

export function webCallProblems(catalogs, { key, options }) {
  if (key === null) return [];
  const problems = keyProblems(catalogs, key);
  if (problems.length > 0 || !Array.isArray(options)) return problems;
  if (pluralBaseOf(catalogs.en, key) === key && !options.includes("count")) {
    problems.push(`plural key "${key}" needs a \`count\` option (i18next picks the form by \`count\` and echoes the bare key without it)`);
  }
  const missing = placeholdersOf(catalogs, key).filter((p) => !options.includes(p));
  if (missing.length > 0) {
    problems.push(`"${key}" reads {${missing.join(", ")}} but the options do not pass ${missing.length === 1 ? "it" : "them"}`);
  }
  return problems;
}

export function rsCallProblems(catalogs, { key, kind, filled }) {
  if (key === null) return [];
  const problems = keyProblems(catalogs, key);
  if (problems.length > 0) return problems;
  if (pluralBaseOf(catalogs.en, key) !== undefined && kind === "t") {
    problems.push(`plural key "${key}" needs t_count (a bare t! echoes the key)`);
  }
  const missing = placeholdersOf(catalogs, key);
  if (missing.length === 0) return problems;
  if (filled === undefined) {
    problems.push(`"${key}" reads {${missing.join(", ")}} but its text does not go through fill(..) (the placeholders render literally)`);
  } else if (filled !== null) {
    const gaps = missing.filter((name) => !filled.includes(name));
    if (gaps.length > 0) {
      problems.push(`"${key}" reads {${gaps.join(", ")}} but fill(..) does not name ${gaps.length === 1 ? "it" : "them"}`);
    }
  }
  return problems;
}

const SKIP_DIRS = new Set(["node_modules", "target", "dist", ".git"]);

/** Source files under `dir` with one of `extensions`, skipping build output. */
function sources(dir, extensions, out = []) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) {
      if (!SKIP_DIRS.has(entry.name)) sources(path, extensions, out);
    } else if (extensions.some((ext) => entry.name.endsWith(ext))) {
      out.push(path);
    }
  }
  return out;
}

function lineOf(text, pos) {
  return text.slice(0, pos).split("\n").length;
}

/** Rules 4–6 over both clients' call sites, plus how many literal-key calls
 * were checked per client. */
export function callSiteChecks(catalogs, repoRoot = root) {
  const problems = [];
  const counts = { web: 0, desktop: 0 };
  const report = (file, text, call, found) => {
    for (const message of found) {
      problems.push(`${relative(repoRoot, file)}:${lineOf(text, call.pos)}: ${message}`);
    }
  };

  const web = join(repoRoot, "src");
  if (existsSync(web)) {
    for (const file of sources(web, [".ts", ".tsx"])) {
      const text = readFileSync(file, "utf8");
      for (const call of scanTsCalls(text)) {
        if (call.key === null) continue;
        counts.web += 1;
        report(file, text, call, webCallProblems(catalogs, call));
      }
    }
  }

  const desktop = join(repoRoot, "src-gpui");
  if (existsSync(desktop)) {
    for (const file of sources(desktop, [".rs"])) {
      const text = readFileSync(file, "utf8");
      const testAt = text.search(/^\s*#\[cfg\(test\)\]/m);
      for (const call of scanRsCalls(text)) {
        if (call.key === null || (testAt !== -1 && call.pos > testAt)) continue;
        counts.desktop += 1;
        report(file, text, call, rsCallProblems(catalogs, call));
      }
    }
  }

  return { problems, counts };
}

function main() {
  const catalogs = loadCatalogs();
  const { problems: callSites, counts } = callSiteChecks(catalogs);
  const problems = [...catalogProblems(catalogs), ...callSites];

  if (problems.length > 0) {
    console.error(`i18n:check failed (${problems.length} problem${problems.length === 1 ? "" : "s"}):`);
    for (const p of problems) console.error(`  - ${p}`);
    process.exit(1);
  }

  const total = Object.keys(catalogs.en).length;
  console.log(
    `i18n:check ok — ${total} keys in lockstep across ${CATALOGS.join(" + ")}; ` +
      `${counts.web} web + ${counts.desktop} desktop call sites checked`,
  );
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main();
