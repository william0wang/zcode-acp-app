// One file's diff inside a tool card: the path header with its
// unified/split toggle, the truncation seam, and the diff viewer.
import { useState } from "react";
import ReactDiffViewer from "react-diff-viewer-continued";
import { Columns2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import { useAppStore } from "../store/appStore";
import type { AcpDiffContent } from "../lib/types";

// jsdiff (inside ReactDiffViewer) on whole-file old/new texts can freeze the
// WebView for seconds or kill it on memory — cap what we hand it and say so.
const MAX_DIFF_CHARS = 20000;

export function DiffBlock({ diff }: { diff: AcpDiffContent }) {
  const { t } = useTranslation();
  const [split, setSplit] = useState(false);
  const truncOld = (diff.oldText ?? "").length > MAX_DIFF_CHARS;
  const truncNew = diff.newText.length > MAX_DIFF_CHARS;
  const truncated = truncOld || truncNew;
  return (
    <div className="mt-2 overflow-hidden rounded-lg ring-1 ring-hairline">
      <div className="flex items-center gap-1 border-b border-hairline bg-hover pl-2 pr-1">
        <span className="min-w-0 flex-1 truncate py-1 font-mono text-2xs text-dim">
          {diff.path}
        </span>
        {/* Split/unified toggle (requirements 1.4). */}
        <button
          onClick={() => setSplit((s) => !s)}
          aria-label={t("chat.splitView")}
          aria-pressed={split}
          className="flex size-6 shrink-0 items-center justify-center rounded-md text-faint hover:bg-hover active:bg-active"
        >
          <Columns2 className="size-3.5" />
        </button>
      </div>
      {truncated && (
        <div className="flex items-center justify-between gap-2 border-b border-hairline bg-warning-wash px-2 py-1 text-2xs text-warning">
          <span className="min-w-0 truncate">{t("chat.diffTruncated")}</span>
          {/* Truncation seam (requirements 1.5): the full file is one tap
              away in the session file browser (fs-capable bridges). */}
          {diff.path && (
            <button
              onClick={() =>
                useAppStore.getState().openFileAt(diff.path as string)
              }
              className="shrink-0 rounded-full px-2 py-0.5 font-medium text-warning hover:bg-hover active:bg-active"
            >
              {t("chat.viewFullFile")}
            </button>
          )}
        </div>
      )}
      <ReactDiffViewer
        oldValue={
          truncOld
            ? diff.oldText!.slice(0, MAX_DIFF_CHARS)
            : (diff.oldText ?? "")
        }
        newValue={
          truncNew ? diff.newText.slice(0, MAX_DIFF_CHARS) : diff.newText
        }
        splitView={split}
        useDarkTheme
        showDiffOnly={false}
        styles={{
          contentText: {
            fontSize: "11px",
            lineHeight: "1.5",
            fontFamily: "var(--font-mono, ui-monospace, monospace)",
          },
        }}
      />
    </div>
  );
}
