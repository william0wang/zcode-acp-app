// One diff block: the path header with its unified/split toggle, the
// truncation seam, and the diff viewer. Sits in tool cards and, without its
// header, under a file row of the change-detail sheet.
import { useMemo, useState } from "react";
import ReactDiffViewer from "react-diff-viewer-continued";
import { Columns2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import { useAppStore } from "../store/appStore";
import type { AcpDiffContent } from "../lib/types";
import {
  DIFF_HIGHLIGHT_THEME,
  DIFF_STYLES_SPLIT,
  DIFF_STYLES_UNIFIED,
  MAX_HIGHLIGHT_LINES,
  capDiffText,
  countDiffLines,
  diffLanguageOf,
} from "./diffView";

interface DiffBlockProps {
  diff: AcpDiffContent;
  // Off where the surroundings already name the file.
  showHeader?: boolean;
  // Off where the session file browser cannot be reached: it opens inside the
  // chat screen, underneath a sheet.
  fullFileEntry?: boolean;
}

export function DiffBlock({
  diff,
  showHeader = true,
  fullFileEntry = true,
}: DiffBlockProps) {
  const { t } = useTranslation();
  const [split, setSplit] = useState(false);
  // Memoized: capping walks the text, and the block re-renders on every
  // store write while its card is open.
  const oldSide = useMemo(() => capDiffText(diff.oldText ?? ""), [diff.oldText]);
  const newSide = useMemo(() => capDiffText(diff.newText), [diff.newText]);
  const truncated = oldSide.truncated || newSide.truncated;
  const language = diffLanguageOf(diff.path);
  const highlight =
    language !== undefined &&
    Math.max(countDiffLines(oldSide.text), countDiffLines(newSide.text)) <=
      MAX_HIGHLIGHT_LINES;
  return (
    <div className="mt-2 overflow-hidden rounded-lg ring-1 ring-hairline">
      {showHeader && (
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
      )}
      {truncated && (
        <div className="flex items-center justify-between gap-2 border-b border-hairline bg-warning-wash px-2 py-1 text-2xs text-warning">
          <span className="min-w-0 truncate">{t("chat.diffTruncated")}</span>
          {/* Truncation seam (requirements 1.5): the full file is one tap
              away in the session file browser (fs-capable bridges). */}
          {fullFileEntry && diff.path && (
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
        oldValue={oldSide.text}
        newValue={newSide.text}
        splitView={split}
        useDarkTheme
        showDiffOnly={false}
        // The viewer's own summary bar carries a fold button that does
        // nothing while every line is shown, and repeats the path header.
        hideSummary
        styles={split ? DIFF_STYLES_SPLIT : DIFF_STYLES_UNIFIED}
        // Grammar chunks load on demand, one per language in view.
        highlightLanguage={highlight ? language : undefined}
        highlightTheme={DIFF_HIGHLIGHT_THEME}
      />
    </div>
  );
}
