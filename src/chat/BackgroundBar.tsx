// Background task bar (ADR-0011 R5; server ADR-0039 B6). On the V2 wire the
// foreground turn ending leaves a session idle while its background work —
// shells, subagents, workflow runs — stays listed on the session, each with
// its own stop. The bar shows that work under the header: a running item
// carries its stop control, a finished one lingers with its result until
// dismissed (a shell's output lives here alone — its tool card holds only a
// reference to the terminal).

import { useEffect, useRef, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { Bot, Copy, Square, Terminal, Workflow, X } from "lucide-react";
import { useAppStore } from "../store/appStore";
import { isTaskLive, taskItemId } from "../store/background";
import { Sheet } from "../ui";
import { haptic } from "../lib/haptic";
import { Spinner } from "../components/Spinner";
import { oneLine } from "./toolRun";
import type { BackgroundTask, TerminalTask } from "../lib/types";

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
  const preview = tail || `${t("chat.activityRunning")}…`;
  return (
    <>
      {icon}
      <span className="flex min-w-0 flex-col">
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
  const final = verdict(task, t);
  return (
    <Sheet
      open={open}
      onClose={onClose}
      title={task.title || t("chat.backgroundShell")}
      className="flex max-h-[80vh] w-full flex-col overflow-hidden"
    >
      <div className="mb-2 flex items-center justify-between gap-2 text-xs text-dim">
        <span className={final ? final.tone : "text-faint"}>
          {final ? final.text : `${t("chat.activityRunning")}…`}
        </span>
        <button
          onClick={() => {
            if (!task.output) return;
            void navigator.clipboard
              .writeText(task.output)
              .then(() => notify(t("chat.copied")))
              .catch(() => notify(t("chat.copyFailed")));
          }}
          className="flex shrink-0 items-center gap-1 rounded-full px-2 py-0.5 text-2xs text-faint hover:bg-hover active:bg-active"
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
    </Sheet>
  );
}

function TaskCard({ task }: { task: BackgroundTask }) {
  const { t } = useTranslation();
  const cancelBackground = useAppStore((s) => s.cancelBackground);
  const dismissBackground = useAppStore((s) => s.dismissBackground);
  const openSubagent = useAppStore((s) => s.openSubagent);
  const [outputOpen, setOutputOpen] = useState(false);
  const workflowTitle = useWorkflowTitle(
    task.type === "tool_call" ? task.toolCallId : null,
  );
  const live = isTaskLive(task);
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
  // Tap targets: a subagent opens its transcript, a shell its output.
  const tap =
    task.type === "subagent"
      ? () => openSubagent(task.sessionId)
      : task.type === "terminal"
        ? () => setOutputOpen(true)
        : undefined;
  const control = "flex size-8 shrink-0 items-center justify-center rounded-full active:bg-active";
  return (
    <>
      <div className="flex w-56 shrink-0 items-center gap-1 rounded-xl bg-raised py-1.5 pl-2.5 pr-1.5 ring-1 ring-inset ring-hairline">
        {tap ? (
          <button
            onClick={() => {
              haptic();
              tap();
            }}
            className="flex min-w-0 flex-1 items-center gap-2 text-left active:opacity-70"
          >
            <TaskCardBody task={task} title={title} icon={icon} />
          </button>
        ) : (
          <div className="flex min-w-0 flex-1 items-center gap-2">
            <TaskCardBody task={task} title={title} icon={icon} />
          </div>
        )}
        {live ? (
          task.cancellable ? (
            <button
              onClick={() => {
                haptic();
                void cancelBackground(task);
              }}
              aria-label={t("chat.backgroundStop")}
              className={`${control} text-dim hover:bg-hover`}
            >
              <Square className="size-3.5" />
            </button>
          ) : (
            // Stop handed over — the final update is on its way.
            <span className="mr-2 flex shrink-0">
              <Spinner className="size-3.5" />
            </span>
          )
        ) : (
          <button
            onClick={() => dismissBackground(task)}
            aria-label={t("common.dismiss")}
            className={`${control} text-faint hover:bg-hover`}
          >
            <X className="size-4" />
          </button>
        )}
      </div>
      {task.type === "terminal" && (
        <TerminalOutputSheet
          task={task}
          open={outputOpen}
          onClose={() => setOutputOpen(false)}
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
