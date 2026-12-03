// Background task bar (ADR-0011 R5; server ADR-0039 B6). On the V2 wire the
// foreground turn ending leaves a session idle while its background work —
// shells, subagents, workflow runs — stays listed on the session, each with
// its own stop. The bar lists each task as a tap target into its detail sheet
// (shell output, subagent transcript, or workflow run details), where stop and
// dismiss controls live to prevent accidental dismissal from the compact bar.

import { useEffect, useRef, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import {
  Bot,
  ChevronRight,
  Copy,
  ExternalLink,
  Square,
  Terminal,
  Workflow,
  X,
} from "lucide-react";
import { useAppStore } from "../store/appStore";
import { isTaskLive, taskItemId } from "../store/background";
import { Sheet } from "../ui";
import { haptic } from "../lib/haptic";
import { Spinner } from "../components/Spinner";
import { oneLine } from "./toolRun";
import type { BackgroundTask, TerminalTask, WorkflowTask } from "../lib/types";

const NO_TASKS: BackgroundTask[] = [];

// The newest line of a shell's output is the useful one-line preview.
function lastLine(text: string): string {
  const lines = text.split("\n");
  for (let i = lines.length - 1; i >= 0; i--) {
    const line = lines[i].trim();
    if (line) return line;
  }
  return "";
}

// A finished item's verdict, and the colour it reads in.
function verdict(
  task: BackgroundTask,
  t: TFunction,
): { text: string; tone: string } | null {
  if (isTaskLive(task)) return null;
  const stopped = { text: t("chat.backgroundStopped"), tone: "text-warning" };
  const failed = { text: t("chat.backgroundFailed"), tone: "text-danger" };
  const done = { text: t("chat.backgroundDone"), tone: "text-success" };
  if (task.type === "terminal") {
    if (task.status === "cancelled") return stopped;
    // A shell reports through its exit code.
    if (task.exitCode !== undefined) {
      return {
        text: t("chat.backgroundExit", { code: task.exitCode }),
        tone: task.status === "failed" ? "text-danger" : "text-dim",
      };
    }
    return task.status === "failed" ? failed : done;
  }
  if (task.type === "subagent") {
    if (task.stopReason === "cancelled") return stopped;
    if (task.stopReason === "error") return failed;
    return done;
  }
  if (task.status === "cancelled") return stopped;
  if (task.status === "failed") return failed;
  return done;
}

// The workflow's name lives on its tool card in the transcript.
function useWorkflowTitle(toolCallId: string | null): string | null {
  return useAppStore((s) => {
    if (toolCallId == null) return null;
    for (let i = s.messages.length - 1; i >= 0; i--) {
      const m = s.messages[i];
      if (m.role !== "assistant") continue;
      const p = m.parts.find(
        (x) => x.type === "tool-call" && x.toolCallId === toolCallId,
      );
      if (p && p.type === "tool-call") return oneLine(p.toolName);
    }
    return null;
  });
}

function TaskCardBody({
  task,
  title,
  icon,
}: {
  task: BackgroundTask;
  title: string;
  icon: ReactNode;
}) {
  const { t } = useTranslation();
  const live = isTaskLive(task);
  const final = verdict(task, t);
  const tail = live && task.type === "terminal" ? lastLine(task.output) : "";
  const liveLabel = !task.cancellable
    ? t("chat.backgroundStopping")
    : task.type === "subagent" && task.state === "idle"
      ? t("chat.subagentIdle")
      : `${t("chat.activityRunning")}…`;
  const preview = tail || liveLabel;
  return (
    <>
      {icon}
      <span className="flex min-w-0 flex-1 flex-col">
        <span className="truncate text-xs font-medium text-ink">{title}</span>
        <span
          className={`flex items-center gap-1 text-2xs ${final ? final.tone : "text-faint"}`}
        >
          {live && <Spinner className="size-3 shrink-0" />}
          <span className="truncate">{final ? final.text : preview}</span>
        </span>
      </span>
    </>
  );
}

// Shared Stop / Stopping / Dismiss footer control rendered inside background
// detail sheets so every task type exposes the same lifecycle action affordance.
function TaskLifecycleButton({
  task,
  onDismissed,
}: {
  task: BackgroundTask;
  onDismissed?: () => void;
}) {
  const { t } = useTranslation();
  const cancelBackground = useAppStore((s) => s.cancelBackground);
  const dismissBackground = useAppStore((s) => s.dismissBackground);
  const live = isTaskLive(task);

  if (live) {
    if (task.cancellable) {
      return (
        <button
          onClick={() => {
            haptic();
            void cancelBackground(task);
          }}
          className="flex items-center justify-center gap-1.5 rounded-xl bg-raised px-3.5 py-2 text-xs font-medium text-danger ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active"
        >
          <Square className="size-3" />
          {t("chat.backgroundStop")}
        </button>
      );
    }
    return (
      <span className="flex items-center gap-1.5 px-2 py-2 text-xs text-faint">
        <Spinner className="size-3.5 shrink-0" />
        {t("chat.backgroundStopping")}
      </span>
    );
  }

  return (
    <button
      onClick={() => {
        haptic();
        dismissBackground(task);
        onDismissed?.();
      }}
      className="flex items-center justify-center gap-1.5 rounded-xl bg-raised px-3.5 py-2 text-xs font-medium text-ink ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active"
    >
      <X className="size-3.5" />
      {t("chat.backgroundDismiss")}
    </button>
  );
}

// A finished shell's output, or a running one's tail. Sticks to the bottom
// while output streams unless the user scrolled up.
function TerminalOutputSheet({
  task,
  open,
  onClose,
}: {
  task: TerminalTask;
  open: boolean;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const notify = useAppStore((s) => s.notify);
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const stick = useRef(true);
  useEffect(() => {
    const el = scrollRef.current;
    if (open && el && stick.current) el.scrollTop = el.scrollHeight;
  }, [task.output, open]);
  const live = isTaskLive(task);
  const final = verdict(task, t);
  const statusText = final
    ? final.text
    : !task.cancellable
      ? t("chat.backgroundStopping")
      : `${t("chat.activityRunning")}…`;
  return (
    <Sheet
      open={open}
      onClose={onClose}
      title={task.title || t("chat.backgroundShell")}
      className="flex max-h-[80vh] w-full flex-col overflow-hidden"
    >
      <div className="mb-2 flex items-center justify-between gap-2 text-xs text-dim">
        <span className={`flex min-w-0 items-center gap-1.5 ${final ? final.tone : "text-faint"}`}>
          {live && <Spinner className="size-3 shrink-0" />}
          <span className="truncate">{statusText}</span>
        </span>
        <button
          disabled={!task.output}
          onClick={() => {
            if (!task.output) return;
            void navigator.clipboard
              .writeText(task.output)
              .then(() => notify(t("chat.copied")))
              .catch(() => notify(t("chat.copyFailed")));
          }}
          className="flex shrink-0 items-center gap-1 rounded-full px-2 py-0.5 text-2xs text-faint hover:bg-hover active:bg-active disabled:opacity-40"
        >
          <Copy className="size-3" />
          {t("chat.copyOutput")}
        </button>
      </div>
      <div
        ref={scrollRef}
        onScroll={(e) => {
          const el = e.currentTarget;
          stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 48;
        }}
        className="-mx-4 min-h-0 flex-1 overflow-y-auto px-4 pb-2"
      >
        {task.output ? (
          <pre className="whitespace-pre-wrap break-words rounded-xl bg-canvas p-3 text-xs leading-relaxed text-ink">
            {task.output}
          </pre>
        ) : (
          <p className="py-8 text-center text-xs text-faint">
            {t("chat.backgroundNoOutput")}
          </p>
        )}
      </div>
      <div className="mt-3 flex items-center justify-end gap-2 border-t border-hairline pt-3">
        <TaskLifecycleButton task={task} onDismissed={onClose} />
      </div>
    </Sheet>
  );
}

// Background workflow run detail sheet: displays status + identifiers, offers
// deep-linking into the Workflows run inspector when the run id is known, and
// hosts the stop / dismiss controls off the bar card.
function WorkflowTaskSheet({
  task,
  title,
  open,
  onClose,
}: {
  task: WorkflowTask;
  title: string;
  open: boolean;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const activeSessionId = useAppStore((s) => s.activeSessionId);
  const instanceId = useAppStore((s) => s.instanceId);
  const openWorkflowRun = useAppStore((s) => s.openWorkflowRun);
  const live = isTaskLive(task);
  const final = verdict(task, t);
  const statusText = final
    ? final.text
    : !task.cancellable
      ? t("chat.backgroundStopping")
      : `${t("chat.activityRunning")}…`;
  const canOpenRun = Boolean(task.taskId && activeSessionId && instanceId);

  return (
    <Sheet
      open={open}
      onClose={onClose}
      title={title}
      className="flex max-h-[80vh] w-full flex-col overflow-hidden"
    >
      <div className="mb-3 flex items-center gap-1.5 text-xs">
        {live && <Spinner className="size-3 shrink-0" />}
        <span className={final ? final.tone : "text-faint"}>{statusText}</span>
      </div>
      <div className="flex flex-col gap-2 rounded-xl bg-canvas p-3 text-xs">
        {task.taskId && (
          <div className="flex items-baseline justify-between gap-3">
            <span className="shrink-0 text-faint">{t("chat.backgroundRunId")}</span>
            <span className="truncate font-mono text-ink select-all">{task.taskId}</span>
          </div>
        )}
        <div className="flex items-baseline justify-between gap-3">
          <span className="shrink-0 text-faint">{t("chat.backgroundToolCallId")}</span>
          <span className="truncate font-mono text-ink select-all">{task.toolCallId}</span>
        </div>
      </div>
      <div className="mt-4 flex flex-wrap items-center justify-end gap-2 border-t border-hairline pt-3">
        {canOpenRun && (
          <button
            onClick={() => {
              haptic();
              onClose();
              openWorkflowRun({
                sessionId: activeSessionId!,
                runId: task.taskId!,
                name: title,
                instanceId: instanceId!,
              });
            }}
            className="flex items-center justify-center gap-1.5 rounded-xl bg-raised px-3.5 py-2 text-xs font-medium text-ink ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active"
          >
            <ExternalLink className="size-3.5" />
            {t("chat.backgroundOpenWorkflow")}
          </button>
        )}
        <TaskLifecycleButton task={task} onDismissed={onClose} />
      </div>
    </Sheet>
  );
}

function TaskCard({ task }: { task: BackgroundTask }) {
  const { t } = useTranslation();
  const openSubagent = useAppStore((s) => s.openSubagent);
  const [detailOpen, setDetailOpen] = useState(false);
  const workflowTitle = useWorkflowTitle(
    task.type === "tool_call" ? task.toolCallId : null,
  );
  const icon =
    task.type === "terminal" ? (
      <Terminal className="size-4 shrink-0 text-warning" />
    ) : task.type === "subagent" ? (
      <Bot className="size-4 shrink-0 text-info" />
    ) : (
      <Workflow className="size-4 shrink-0 text-chart-6" />
    );
  const title =
    task.type === "terminal"
      ? task.title || t("chat.backgroundShell")
      : task.type === "subagent"
        ? task.title || t("chat.backgroundSubagent")
        : workflowTitle || t("chat.backgroundWorkflow");
  // Every task opens its detail sheet on tap (subagent transcript, shell
  // output, or workflow run details); stop and dismiss live inside the sheet.
  const openDetail = () => {
    haptic();
    if (task.type === "subagent") {
      openSubagent(task.sessionId);
    } else {
      setDetailOpen(true);
    }
  };
  return (
    <>
      <button
        onClick={openDetail}
        className="flex w-52 shrink-0 items-center gap-2 rounded-xl bg-raised py-1.5 pl-2.5 pr-2 text-left ring-1 ring-inset ring-hairline hover:bg-hover active:opacity-70"
      >
        <TaskCardBody task={task} title={title} icon={icon} />
        <ChevronRight className="size-3.5 shrink-0 text-faint" />
      </button>
      {task.type === "terminal" && (
        <TerminalOutputSheet
          task={task}
          open={detailOpen}
          onClose={() => setDetailOpen(false)}
        />
      )}
      {task.type === "tool_call" && (
        <WorkflowTaskSheet
          task={task}
          title={title}
          open={detailOpen}
          onClose={() => setDetailOpen(false)}
        />
      )}
    </>
  );
}

export function BackgroundBar() {
  const activeSessionId = useAppStore((s) => s.activeSessionId);
  const tasks = useAppStore(
    (s) => (activeSessionId ? s.background[activeSessionId]?.tasks : undefined) ?? NO_TASKS,
  );
  if (tasks.length === 0) return null;
  return (
    <div className="flex shrink-0 gap-2 overflow-x-auto border-b border-hairline bg-surface/60 px-3 py-1.5">
      {tasks.map((task) => (
        <TaskCard key={taskItemId(task)} task={task} />
      ))}
    </div>
  );
}
