// The change-detail sheet (ADR-0011 R7; the bridge's V2 `_zcode/rewind/*`):
// one finished turn's file changes — per file what was done, how often, and
// the recorded hunks — and, from there, restoring those files: a preview of
// what a restore can and cannot undo, then the apply. The restore itself
// runs as a turn of its own and streams into the conversation.
import { useState } from "react";
import { ChevronDown } from "lucide-react";
import { useTranslation } from "react-i18next";
import { useAppStore, type ChangeFile } from "../store/appStore";
import { Sheet } from "../ui";
import { haptic } from "../lib/haptic";
import { DiffBlock } from "../chat/DiffBlock";
import { hunksToDiffs } from "../chat/diffView";
import { CollapseFooter } from "./CollapseFooter";
import { Spinner } from "./Spinner";

// The `changes.*` count keys read `{{n}}` in the shared catalogs (desktop
// fills `n` itself), while i18next picks the `_one`/`_other` form by `count`
// — so each of those calls passes the same number as both.

function FileRow({ file }: { file: ChangeFile }) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const diffs = open ? hunksToDiffs(file.path, file.patches) : [];
  return (
    <div className="overflow-hidden rounded-xl bg-raised ring-1 ring-inset ring-hairline">
      <button
        type="button"
        onClick={() => setOpen((o) => !o)}
        className="flex w-full min-w-0 cursor-pointer select-none items-center gap-2 px-3 py-2 text-left"
      >
        <ChevronDown
          className={`size-3.5 shrink-0 text-faint transition-transform duration-200 ${
            open ? "rotate-180" : ""
          }`}
        />
        <span className="min-w-0 flex-1 truncate font-mono text-xs text-ink" dir="auto">
          {file.path}
        </span>
        <span className="shrink-0 font-mono text-2xs tabular-nums">
          <span className="text-success">+{file.additions}</span>{" "}
          <span className="text-danger">−{file.deletions}</span>
        </span>
      </button>
      {open && (
        <>
          <div className="px-3 pb-2">
            <p className="text-2xs text-faint">
              {t("changes.writes", { count: file.writeCount, n: file.writeCount })}
              {file.toolNames.length > 0 ? ` · ${file.toolNames.join(", ")}` : ""}
            </p>
            {/* The recorded hunks as the same diff blocks the tool cards show,
                without the file header this row already carries. The
                full-file entry is dropped: the file browser opens underneath
                the sheet. */}
            {diffs.length === 0 ? (
              <p className="mt-1 text-faint">{t("changes.noPatches")}</p>
            ) : (
              diffs.map((diff, i) => (
                <DiffBlock
                  key={i}
                  diff={diff}
                  showHeader={false}
                  fullFileEntry={false}
                />
              ))
            )}
          </div>
          <CollapseFooter onCollapse={() => setOpen(false)} />
        </>
      )}
    </div>
  );
}

export function ChangeDetailSheet() {
  const { t } = useTranslation();
  const activeSessionId = useAppStore((s) => s.activeSessionId);
  const detail = useAppStore((s) => s.changeDetail);
  const close = useAppStore((s) => s.closeChangeDetail);
  const previewFileRewind = useAppStore((s) => s.previewFileRewind);
  const applyFileRewind = useAppStore((s) => s.applyFileRewind);
  if (!detail || detail.sessionId !== activeSessionId) return null;

  const { summary, files, preview } = detail;
  const canApply = preview?.canApply === true && preview.safeFiles.length > 0;
  const safeCount = preview?.safeFiles.length ?? 0;
  const unsafeCount = preview?.unsafeFiles.length ?? 0;
  const ignoredCount = preview?.ignoredFiles.length ?? 0;
  const reason = (code: string) =>
    t(`changes.reason.${code}`, { defaultValue: t("changes.reasonUnknown") });
  const section = "text-2xs uppercase tracking-wide text-faint";
  const mutedButton =
    "rounded-xl bg-raised px-4 py-3 text-sm font-medium text-ink ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active";

  return (
    <Sheet
      open
      blocking
      onClose={() => {
        if (!detail.applying) close();
      }}
      className="flex max-h-[80vh] w-full flex-col overflow-hidden"
    >
      <div className="-mx-4 min-h-0 flex-1 overflow-y-auto px-4">
        <h2 className="text-sm font-semibold text-ink">{t("changes.title")}</h2>
        {detail.status === "loading" && (
          <div className="flex items-center gap-2 py-6 text-xs text-faint">
            <Spinner className="size-4" />
            {t("changes.loading")}
          </div>
        )}
        {detail.status === "error" && (
          <p className="mt-2 rounded-lg bg-warning-wash px-3 py-2 text-xs text-warning ring-1 ring-warning/30">
            {t("changes.failed")}
            {detail.error ? ` · ${detail.error}` : ""}
          </p>
        )}
        {detail.status === "ready" && summary && (
          <>
            <p className="mt-1 flex items-center gap-2 text-xs text-dim">
              <span>
                {t("changes.summary", {
                  count: summary.files,
                  n: summary.files,
                  additions: summary.additions,
                  deletions: summary.deletions,
                })}
              </span>
              {summary.state === "reverted" && (
                <span className="rounded-full bg-info-wash px-2 py-0.5 text-2xs text-info">
                  {t("changes.reverted")}
                </span>
              )}
            </p>
            <div className="mt-3 flex flex-col gap-1.5">
              {files.map((file) => (
                <FileRow key={file.path} file={file} />
              ))}
            </div>
          </>
        )}
        {/* The restore preview: what can be undone, what cannot (and why),
            and what was never tracked (shell commands' own writes). */}
        {detail.previewLoading && (
          <div className="flex items-center gap-2 py-4 text-xs text-faint">
            <Spinner className="size-4" />
            {t("changes.previewLoading")}
          </div>
        )}
        {preview === null && !detail.previewLoading && (
          <p className="mt-3 rounded-lg bg-warning-wash px-3 py-2 text-xs text-warning ring-1 ring-warning/30">
            {t("changes.previewFailed")}
          </p>
        )}
        {preview && (
          <div className="mt-4 flex flex-col gap-2 border-t border-hairline pt-3">
            <p className={section}>
              {t("changes.safe", { count: safeCount, n: safeCount })}
            </p>
            {preview.safeFiles.map((f) => (
              <div key={f.path} className="flex min-w-0 items-center gap-2 text-xs">
                <span className="min-w-0 flex-1 truncate font-mono text-dim" dir="auto">
                  {f.path}
                </span>
                <span className="shrink-0 text-faint">
                  {f.action === "delete" ? t("changes.actionDelete") : t("changes.actionRestore")}
                </span>
              </div>
            ))}
            {preview.unsafeFiles.length > 0 && (
              <>
                <p className={`${section} mt-1 text-warning`}>
                  {t("changes.unsafe", { count: unsafeCount, n: unsafeCount })}
                </p>
                {preview.unsafeFiles.map((f) => (
                  <div key={f.path} className="flex min-w-0 flex-col text-xs">
                    <span className="truncate font-mono text-dim" dir="auto">
                      {f.path}
                    </span>
                    <span className="text-faint">
                      {reason(f.reason)}
                      {f.message ? ` · ${f.message}` : ""}
                    </span>
                  </div>
                ))}
              </>
            )}
            {preview.ignoredFiles.length > 0 && (
              <>
                <p className={`${section} mt-1`}>
                  {t("changes.ignored", {
                    count: ignoredCount,
                    n: ignoredCount,
                  })}
                </p>
                {preview.ignoredFiles.map((f) => (
                  <div key={f.path} className="truncate font-mono text-xs text-faint" dir="auto">
                    {f.path}
                  </div>
                ))}
              </>
            )}
          </div>
        )}
      </div>
      <div className="flex flex-col gap-2 px-0 pb-1 pt-3">
        {detail.status === "ready" && detail.preview === undefined && !detail.previewLoading && (
          <button
            onClick={() => {
              haptic();
              void previewFileRewind();
            }}
            className={mutedButton}
          >
            {t("changes.restore")}
          </button>
        )}
        {preview === null && !detail.previewLoading && (
          <button
            onClick={() => void previewFileRewind()}
            className={mutedButton}
          >
            {t("common.retry")}
          </button>
        )}
        {preview && (
          <button
            onClick={() => {
              haptic();
              void applyFileRewind();
            }}
            disabled={!canApply || detail.applying}
            className="flex items-center justify-center gap-2 rounded-xl bg-danger-wash px-4 py-3 text-sm font-medium text-danger ring-1 ring-inset ring-danger/40 active:brightness-125 disabled:opacity-50"
          >
            {detail.applying && <Spinner className="size-4" />}
            {canApply
              ? detail.applying
                ? t("changes.applying")
                : t("changes.apply", { count: safeCount, n: safeCount })
              : t("changes.nothingToRestore")}
          </button>
        )}
        <button onClick={close} disabled={detail.applying} className={mutedButton}>
          {t("common.close")}
        </button>
      </div>
    </Sheet>
  );
}
