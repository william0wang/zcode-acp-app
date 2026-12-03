import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  ChevronRight,
  FolderOpen,
  SquareTerminal,
  Workflow,
} from "lucide-react";
import { useTerminalLive } from "../lib/terminalSession";
import { bareModelIdFromConfigValue, currentChoice } from "../lib/modelValue";
import { useAppStore } from "../store/appStore";
import { queueAllows } from "../store/serverQueue";
import { ConfigSheet } from "./ConfigSheet";
import { PanelShell } from "./SidePanel";
import { QuotaSection, SectionLabel } from "./QuotaSection";
import { ConfigToggle } from "./config/ConfigFormSheet";

// The panel's density unit: a flat full-width entry row at the compact 36px
// (py-2) — tight enough that a session's tools, config and queue share one
// screen, still a comfortable touch target at full panel width.
const ROW =
  "flex w-full items-center justify-between gap-3 px-4 py-2 text-left hover:bg-hover active:bg-active";

// Session-scoped right panel shown in chat: the session's tools (terminal,
// files, workflows), config options (model / mode / thought), the prompt
// queue, plus the shared account quota card. Global settings live in
// SettingsPanel.
export function SessionPanel({
  onClose,
  onOpenFiles,
}: {
  onClose: () => void;
  onOpenFiles: () => void;
}) {
  const { t } = useTranslation();
  const activeSessionId = useAppStore((s) => s.activeSessionId);
  const fsCapable = useAppStore((s) => s.fsCapable);
  const openTerminal = useAppStore((s) => s.openTerminal);
  const terminalLive = useTerminalLive();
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
  const queueSetAutoDrain = useAppStore((s) => s.queueSetAutoDrain);
  const queueSetFollowupMode = useAppStore((s) => s.queueSetFollowupMode);
  const [configOpen, setConfigOpen] = useState<string | null>(null);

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

      {/* The session's prompt queue (ADR-0011 R6) — upstream's own settings,
          read from the queue view and changed through it: whether a queued
          follow-up goes out by itself, and how one sent during a turn is
          delivered. */}
      {activeSessionId != null && queueView && (
        <>
          <SectionLabel title={t("panel.queue")} />
          {/* One block, not two padded rows: the second setting opens right
              under the first, and only the block's own foot pads the hint
              off the next section. */}
          <div className="flex items-center gap-3 px-4 py-2">
            <span className="flex-1 text-sm text-dim">{t("panel.queueAutoDrain")}</span>
            <ConfigToggle
              checked={queueView.queue.autoDrain}
              label={t("panel.queueAutoDrain")}
              onChange={(next) => void queueSetAutoDrain(activeSessionId, next)}
            />
          </div>
          <div className="px-4 pb-2 pt-1.5">
            <div className="flex items-center gap-3">
              <span className="flex-1 text-sm text-dim">{t("panel.followupMode")}</span>
              <div
                role="radiogroup"
                aria-label={t("panel.followupMode")}
                className="flex shrink-0 rounded-full bg-active p-0.5"
              >
                {(["queue", "guide"] as const).map((mode) => (
                  <button
                    key={mode}
                    type="button"
                    role="radio"
                    aria-checked={(queueView.followupMode ?? "queue") === mode}
                    disabled={!queueAllows(queueView, "setFollowupMode")}
                    onClick={() => void queueSetFollowupMode(activeSessionId, mode)}
                    className={`rounded-full px-3 py-1 text-xs transition disabled:opacity-40 ${
                      (queueView.followupMode ?? "queue") === mode
                        ? "bg-raised text-ink shadow-sm"
                        : "text-faint active:text-ink"
                    }`}
                  >
                    {t(mode === "queue" ? "panel.followupQueue" : "panel.followupGuide")}
                  </button>
                ))}
              </div>
            </div>
            <p className="mt-1 text-xs text-faint">{t("panel.followupHint")}</p>
          </div>
        </>
      )}

      <QuotaSection />

      {activeSessionId == null && !usageStats && !quotaUnavailable && (
        <p className="px-4 py-2 text-xs text-faint">{t("chat.noSession")}</p>
      )}

      {configOpen && (
        <ConfigSheet
          optionId={configOpen}
          onClose={() => setConfigOpen(null)}
        />
      )}
    </PanelShell>
  );
}
