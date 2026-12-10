import type { FsEntry } from "../lib/types";

export interface MentionOption {
  key: string;
  insert: string;
  name: string;
  desc: string;
  dir: boolean;
}

/**
 * Split an `@`-mention token (`@src/rea`, `@/src/rea`, `@.env`) into its
 * session-root-relative directory and trailing segment.
 */
export function parseMentionToken(token: string): { dir: string; seg: string } {
  const body = (token.startsWith("@") ? token.slice(1) : token).replace(/^\/+/, "");
  const ix = body.lastIndexOf("/");
  if (ix === -1) return { dir: "", seg: body };
  return { dir: body.slice(0, ix), seg: body.slice(ix + 1) };
}

/**
 * Filter and sort `/fs/list` entries for the `@`-mention popup.
 *
 * Includes hidden dotfiles (`.env`, `.gitignore`, `.zcode`, …) and ignored
 * directories returned by `/fs/list`:
 * - When `seg` starts with `.` (`@.`, `@.env`), matches dot entries directly.
 * - When `seg` is empty (`@`, `@dir/`), shows non-dot entries first and dot
 *   entries after them (dirs before files in each group).
 * - When `seg` is non-empty without a leading dot (`@env`), matches both
 *   direct prefixes and dot-prefixed entries (`seg` against `name.slice(1)`),
 *   keeping non-dot matches before dot matches.
 */
export function filterMentionEntries(
  entries: FsEntry[],
  dir: string,
  seg: string,
  limit = 100,
): MentionOption[] {
  const segLower = seg.toLowerCase();
  const slashDir = dir ? `${dir.replace(/\/+$/, "")}/` : "";
  const visible: MentionOption[] = [];
  const hidden: MentionOption[] = [];

  const sorted = [...entries].sort((a, b) =>
    a.kind === b.kind ? 0 : a.kind === "dir" ? -1 : 1,
  );

  for (const e of sorted) {
    const isDot = e.name.startsWith(".");
    const nameLower = e.name.toLowerCase();
    const matches =
      segLower.length === 0
        ? true
        : segLower.startsWith(".")
          ? nameLower.startsWith(segLower)
          : nameLower.startsWith(segLower) ||
            (isDot && nameLower.slice(1).startsWith(segLower));
    if (!matches) continue;

    const isDir = e.kind === "dir";
    const opt: MentionOption = {
      key: `${e.kind}:${e.name}`,
      insert: `@${slashDir}${e.name}${isDir ? "/" : " "}`,
      name: e.name,
      desc: "",
      dir: isDir,
    };
    if (isDot && !segLower.startsWith(".")) {
      hidden.push(opt);
    } else {
      visible.push(opt);
    }
  }

  return [...visible, ...hidden].slice(0, limit);
}

/**
 * Format a session-relative file or directory path for insertion into the
 * composer (`@path ` for normal paths, quoted `"path" ` when carrying spaces).
 */
export function formatSessionFileReference(path: string, isDir: boolean): string {
  const trimmed = path.replace(/^\/+/, "");
  const rel = isDir ? `${trimmed.replace(/\/+$/, "")}/` : trimmed;
  return /\s/.test(rel) ? `${JSON.stringify(rel)} ` : `@${rel} `;
}

/**
 * Insert a reference/snippet into `draft` at `caret`, adding a leading space
 * when needed so adjacent words never glue onto `@path`.
 */
export function insertTextAtCaret(
  draft: string,
  caret: number,
  insertion: string,
): { text: string; caret: number } {
  const pos = Math.max(0, Math.min(caret, draft.length));
  const before = draft.slice(0, pos);
  const after = draft.slice(pos);
  const needsLeadingSpace = before.length > 0 && !/\s$/.test(before);
  const prefix = needsLeadingSpace ? " " : "";
  const text = before + prefix + insertion + after;
  return { text, caret: pos + prefix.length + insertion.length };
}
