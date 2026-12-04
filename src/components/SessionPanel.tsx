import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  ChevronRight,
  FolderOpen,
  ListChecks,
  ListOrdered,
  SquareTerminal,
  Workflow,
} from "lucide-react";
import { useBackHandler } from "../lib/backNav";
import { useTerminalLive } from "../lib/terminalSession";
import { bareModelIdFromConfigValue, currentChoice } from "../lib/modelValue";
import { useAppStore } from "../store/appStore";
import { queueAllows } from "../store/serverQueue";
import { ConfigSheet } from "./ConfigSheet";
import { PanelShell } from "./SidePanel";
import { QuotaSection, SectionLabel } from "./QuotaSection";
import { ConfigToggle } from "./config/ConfigFormSheet";

// The panel's density unit: a flat full-width entry row at the compact 36px
// (py-2) — tight enough that a session's tools, config and queue entry share
// one screen, still a comfortable touch target at full panel width.
const ROW =
  "flex w-full items-center justify-between gap-3 px-4 py-2 text-left hover:bg-hover active:bg-active";

// Bottom sheet holding the session's prompt-queue settings (ADR-0011 R6):
// upstream's own settings, read from the queue view and changed through it —
// whether a queued follow-up goes out by itself, and how one sent during a
// turn is delivered. Rarely touched, so the panel spends one row on the
// entry and the pair lives here.
function QueueSheet({
  sessionId,
  onClose,
}: {
  sessionId: string;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const queueView = useAppStore((s) => s.serverQueues[sessionId]);
  const queueSetAutoDrain = useAppStore((s) => s.queueSetAutoDrain);
  const queueSetFollowupMode = useAppStore((s) => s.queueSetFollowupMode);

  useBackHandler(() => {
    onClose();
    return true;
  });

  if (!queueView) return null;
  const mode = queueView.followupMode ?? "queue";

  return (
    <div
      className="fixed inset-0 z-50 flex items-end bg-black/50"
      onClick={onClose}
    >
      <div
        className="max-h-[65%] w-full overflow-y-auto rounded-t-2xl border-t border-hairline bg-surface px-2 pb-[max(var(--safe-bottom),1rem)] pt-3"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="px-3 pb-2 text-sm font-medium text-ink">
          {t("panel.queue")}
        </div>
        <div className="flex items-center gap-3 px-3 py-2">
          <span className="flex-1 text-sm text-dim">{t("panel.queueAutoDrain")}</span>
          <ConfigToggle
            checked={queueView.queue.autoDrain}
            label={t("panel.queueAutoDrain")}
            onChange={(next) => void queueSetAutoDrain(sessionId, next)}
          />
        </div>
        <div className="px-3 pb-1 pt-1.5">
          <div className="flex items-center gap-3">
            <span className="flex-1 text-sm text-dim">{t("panel.followupMode")}</span>
            <div
              role="radiogroup"
              aria-label={t("panel.followupMode")}
              className="flex shrink-0 rounded-full bg-active p-0.5"
            >
              {(["queue", "guide"] as const).map((m) => (
                <button
                  key={m}
                  type="button"
                  role="radio"
                  aria-checked={mode === m}
                  disabled={!queueAllows(queueView, "setFollowupMode")}
                  onClick={() => void queueSetFollowupMode(sessionId, m)}
                  className={`rounded-full px-3 py-1 text-xs transition disabled:opacity-40 ${
                    mode === m
                      ? "bg-raised text-ink shadow-sm"
                      : "text-faint active:text-ink"
                  }`}
                >
                  {t(m === "queue" ? "panel.followupQueue" : "panel.followupGuide")}
                </button>
              ))}
            </div>
          </div>
          <p className="mt-1 text-xs text-faint">{t("panel.followupHint")}</p>
        </div>
      </div>
    </div>
  );
}

// Session-scoped right panel shown in chat: the session's tools (terminal,
// files, workflows, background tasks), config options (model / mode /
// thought), the shared account quota card, and — last, behind a single row —
// the prompt-queue settings. Global settings live in SettingsPanel.
export function SessionPanel({
  onClose,
  onOpenFiles,
  onOpenBackground,
}: {
  onClose: () => void;
  onOpenFiles: () => void;
  onOpenBackground: () => void;
}) {
  const { t } = useTranslation();
  const activeSessionId = useAppStore((s) => s.activeSessionId);
  const fsCapable = useAppStore((s) => s.fsCapable);
  const openTerminal = useAppStore((s) => s.openTerminal);
  const terminalLive = useTerminalLive();
  // How much the background list holds — the finished tasks included: they
  // are the history the strip above the transcript cannot show.
  const backgroundCount = useAppStore(
    (s) =>
      (activeSessionId ? s.background[activeSessionId]?.tasks.length : undefined) ?? 0,
  );
  const configOptions = useAppStore((s) => s.configOptions);
  const usageStats = useAppStore((s) => s.usageStats);
  const quotaUnavailable = useAppStore((s) => s.quotaUnavailable);
  const workflowGate = useAppStore((s) => s.configWorkflowGate);
  const loadWorkflowGate = useAppStore((s) => s.loadWorkflowGate);
  const openConfig = useAppStore((s) => s.openConfig);
  // The prompt queue as upstream keeps it for this session (ADR-0011 R6).
  const queueView = useAppStore((s) =>
    s.activeSessionId != null ? s.serverQueues[s.activeSessionId] : undefined,
  );
  const [configOpen, setConfigOpen] = useState<string | null>(null);
  const [queueOpen, setQueueOpen] = useState(false);

  // The workflows entry's visibility rides the per-instance gate verdict (the
  // same fail-closed rule the config screen applies), so the panel probes it
  // while it is still unknown.
  useEffect(() => {
    if (workflowGate === null) void loadWorkflowGate();
  }, [workflowGate, loadWorkflowGate]);

  const workflowEnabled = workflowGate?.enabled === true;

  return (
    <PanelShell title={t("panel.session")} onClose={onClose}>
      {/* The header keeps a single button, so the session's tools enter from
          here. All open full-screen overlays above the chat, hence the panel
          closes first. */}
      {(activeSessionId != null || fsCapable) && (
        <>
          <SectionLabel title={t("panel.tools")} />
          {/* Remote Terminal (ADR-0011 + mirror) is list-first: this opens
              the desktop pane mirror; the session's own terminal sits behind
              the list's session affordance. The dot still reports THIS
              session's background terminal — amber pulse while a turn runs,
              blue while its socket is up. */}
          {activeSessionId != null && (
            <button
              onClick={() => {
                onClose();
                openTerminal();
              }}
              className={ROW}
            >
              <span className="flex items-center gap-2 text-sm text-dim">
                <SquareTerminal className="size-3.5 shrink-0 text-faint" />
                {t("remoteTerminal.openAction")}
              </span>
              <span className="flex shrink-0 items-center gap-2">
                {terminalLive?.sessionId === activeSessionId &&
                  (terminalLive.terminal?.turn?.state === "running" ? (
                    <span className="size-1.5 animate-pulse rounded-full bg-warning" />
                  ) : terminalLive.conn === "open" &&
                      terminalLive.terminal?.state !== "gone" ? (
                    <span className="size-1.5 rounded-full bg-info/70" />
                  ) : null)}
                <ChevronRight className="size-4 shrink-0 text-faint" />
              </span>
            </button>
          )}
          {fsCapable && (
            <button
              onClick={() => {
                onClose();
                onOpenFiles();
              }}
              className={ROW}
            >
              <span className="flex items-center gap-2 text-sm text-dim">
                <FolderOpen className="size-3.5 shrink-0 text-faint" />
                {t("files.title")}
              </span>
              <ChevronRight className="size-4 shrink-0 text-faint" />
            </button>
          )}
          {/* The single workflow entry: launching, live runs, history and
              cleanup all live INSIDE the management page — the panel keeps
              nothing workflow-specific of its own, so it rides the tool rows
              instead of a one-row section. Its visibility rides the
              per-instance gate verdict (the same fail-closed rule the config
              screen applies). */}
          {workflowEnabled && activeSessionId != null && (
            <button onClick={() => openConfig("workflows")} className={ROW}>
              <span className="flex items-center gap-2 text-sm text-dim">
                <Workflow className="size-3.5 shrink-0 text-faint" />
              {t("panel.workflowManage")}
            </span>
            <ChevronRight className="size-4 shrink-0 text-faint" />
          </button>
          )}
          {/* The session's background work as one list. The strip above the
              transcript scrolls sideways through cards; the finished tasks —
              the history — are read here. */}
          {activeSessionId != null && (
            <button
              onClick={() => {
                onClose();
                onOpenBackground();
              }}
              className={ROW}
            >
              <span className="flex items-center gap-2 text-sm text-dim">
                <ListChecks className="size-3.5 shrink-0 text-faint" />
                {t("panel.background")}
              </span>
              <span className="flex shrink-0 items-center gap-2">
                {backgroundCount > 0 && (
                  <span className="text-xs text-faint tabular-nums">
                    {backgroundCount}
                  </span>
                )}
                <ChevronRight className="size-4 shrink-0 text-faint" />
              </span>
            </button>
          )}
        </>
      )}

      {/* Session-scoped config — meaningless until a session is attached. */}
      {activeSessionId != null && configOptions.length > 0 && (
        <>
          <SectionLabel title={t("config.title")} />
          {configOptions.map((opt) => {
            // Exact, else provider-normalized (the runtime's mid-turn pushes
            // spell the provider `account:` while the option list says
            // `builtin:`) — the choice's name must survive the dialect swap.
            const current = currentChoice(opt);
            return (
              <button
                key={opt.id}
                onClick={() => setConfigOpen(opt.id)}
                className={ROW}
              >
                <span className="shrink-0 text-sm text-dim">
                  {t(`config.${opt.id}`, { defaultValue: opt.name ?? opt.id })}
                </span>
                <span className="truncate text-xs text-faint">
                  {current?.name ??
                    (opt.currentValue
                      ? bareModelIdFromConfigValue(opt.currentValue)
                      : "—")}
                </span>
              </button>
            );
          })}
        </>
      )}

      <QuotaSection />

      {/* Rarely touched, so the prompt-queue settings sit last and cost one
          row; the sheet behind it holds both controls and their hint. */}
      {activeSessionId != null && queueView && (
        <>
          <div className="mt-1 border-t border-hairline" />
          <button onClick={() => setQueueOpen(true)} className={ROW}>
            <span className="flex items-center gap-2 text-sm text-dim">
              <ListOrdered className="size-3.5 shrink-0 text-faint" />
              {t("panel.queue")}
            </span>
            <ChevronRight className="size-4 shrink-0 text-faint" />
          </button>
        </>
      )}

      {activeSessionId == null && !usageStats && !quotaUnavailable && (
        <p className="px-4 py-2 text-xs text-faint">{t("chat.noSession")}</p>
      )}

      {configOpen && (
        <ConfigSheet
          optionId={configOpen}
          onClose={() => setConfigOpen(null)}
        />
      )}

      {queueOpen && activeSessionId != null && (
        <QueueSheet
          sessionId={activeSessionId}
          onClose={() => setQueueOpen(false)}
        />
      )}
    </PanelShell>
  );
}
