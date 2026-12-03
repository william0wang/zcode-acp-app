// Subagent drill-down (ADR-0011 R5; server ADR-0039 B6). A subagent runs as
// its own child session; the bridge mirrors its transcript to the parent's
// V2 holders as read-only updates addressed to the child id. This sheet shows
// that transcript and hosts the stop / dismiss controls for the subagent.

import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Brain, ChevronDown, Square, X } from "lucide-react";
import { useAppStore } from "../store/appStore";
import { isTaskLive } from "../store/background";
import { Sheet } from "../ui";
import { haptic } from "../lib/haptic";
import { CollapseFooter } from "../components/CollapseFooter";
import { MarkdownText } from "../components/Markdown";
import { Spinner } from "../components/Spinner";
import { ToolCard, toolCardArgs } from "../chat/ChatView";
import type { ChatMessage, SubagentTask } from "../lib/types";
const NO_MESSAGES: ChatMessage[] = [];

function ChildThoughtCard({ text }: { text: string }) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  return (
    <div className="overflow-hidden rounded-xl bg-hover text-xs">
      <button
        type="button"
        onClick={() => setOpen((o) => !o)}
        className="flex w-full cursor-pointer items-center gap-1.5 px-3 py-1.5 text-left text-dim"
      >
        <Brain className="size-3.5 shrink-0 text-faint" />
        {t("chat.thought")}
        <ChevronDown
          className={`ml-auto size-3.5 shrink-0 text-faint transition-transform duration-200 ${
            open ? "rotate-180" : ""
          }`}
        />
      </button>
      {open && (
        <>
          <p className="whitespace-pre-wrap px-3 pb-2 text-faint">{text}</p>
          <CollapseFooter onCollapse={() => setOpen(false)} />
        </>
      )}
    </div>
  );
}

// One turn of the child's transcript: user text as a bubble, the assistant
// side as markdown, collapsible thought and tool cards — read-only, so no
// copy bars or rewind actions.
function ChildRow({ message }: { message: ChatMessage }) {
  if (message.role === "user") {
    const text = message.parts
      .flatMap((p) => (p.type === "text" ? [p.text] : []))
      .join("\n");
    if (!text) return null;
    return (
      <div className="flex justify-end">
        <div className="max-w-[85%] rounded-[18px] rounded-br-md bg-raised px-3.5 py-2 text-sm break-words whitespace-pre-wrap text-ink">
          {text}
        </div>
      </div>
    );
  }
  return (
    <div className="flex flex-col gap-1.5 text-base leading-relaxed text-ink">
      {message.parts.map((p, i) => {
        if (p.type === "text") {
          return p.text ? <MarkdownText key={i} text={p.text} /> : null;
        }
        if (p.type === "thought") {
          return p.text ? <ChildThoughtCard key={i} text={p.text} /> : null;
        }
        if (p.type === "tool-call") {
          return (
            <ToolCard
              key={i}
              part={{ toolName: p.toolName, args: toolCardArgs(p) }}
            />
          );
        }
        return null;
      })}
    </div>
  );
}

export function SubagentSheet() {
  const { t } = useTranslation();
  const childId = useAppStore((s) => s.subagentSheet);
  const task = useAppStore((s) => {
    if (childId == null) return undefined;
    const tasks = s.activeSessionId ? s.background[s.activeSessionId]?.tasks : undefined;
    return tasks?.find(
      (t): t is SubagentTask => t.type === "subagent" && t.sessionId === childId,
    );
  });
  const messages = useAppStore(
    (s) => (childId ? s.childTranscripts[childId] : undefined) ?? NO_MESSAGES,
  );
  const cancelBackground = useAppStore((s) => s.cancelBackground);
  const dismissBackground = useAppStore((s) => s.dismissBackground);
  // Stick to the bottom while the child streams, unless the user scrolled up.
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const stick = useRef(true);
  useEffect(() => {
    const el = scrollRef.current;
    if (el && stick.current) el.scrollTop = el.scrollHeight;
  }, [messages]);

  const running = task ? isTaskLive(task) : true;
  let stateLabel = t("chat.activityRunning");
  let stateTone = "text-dim";
  if (task) {
    if (!running) {
      if (task.stopReason === "cancelled") {
        stateLabel = t("chat.backgroundStopped");
        stateTone = "text-warning";
      } else if (task.stopReason === "error") {
        stateLabel = t("chat.backgroundFailed");
        stateTone = "text-danger";
      } else {
        stateLabel = t("chat.backgroundDone");
        stateTone = "text-success";
      }
    } else if (!task.cancellable) {
      stateLabel = t("chat.backgroundStopping");
    } else if (task.state === "idle") {
      stateLabel = t("chat.subagentIdle");
    }
  }
  return (
    <Sheet
      open={childId != null}
      onClose={() => useAppStore.getState().openSubagent(null)}
      title={task?.title || t("chat.backgroundSubagent")}
      className="flex max-h-[82vh] w-full flex-col overflow-hidden"
    >
      <div className="mb-2 flex items-center justify-between gap-2 text-xs">
        <span className={`flex min-w-0 items-center gap-1.5 ${stateTone}`}>
          {running && <Spinner className="size-3 shrink-0" />}
          <span className="truncate">{stateLabel}</span>
        </span>
      </div>
      {task?.error && (
        <div className="mb-2 rounded-xl bg-danger/10 px-3 py-2 text-xs text-danger ring-1 ring-inset ring-danger/20">
          {task.error}
        </div>
      )}
      <div
        ref={scrollRef}
        onScroll={(e) => {
          const el = e.currentTarget;
          stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 48;
        }}
        className="-mx-4 min-h-0 flex-1 overflow-y-auto px-4 pb-2"
      >
        {messages.length === 0 ? (
          <p className="py-8 text-center text-xs text-faint">
            {t("chat.subagentEmpty")}
          </p>
        ) : (
          <div className="flex flex-col gap-3">
            {messages.map((m) => (
              <ChildRow key={m.id} message={m} />
            ))}
          </div>
        )}
      </div>
      {task && (
        <div className="mt-3 flex items-center justify-end gap-2 border-t border-hairline pt-3">
          {running ? (
            task.cancellable ? (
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
            ) : (
              <span className="flex items-center gap-1.5 px-2 py-2 text-xs text-faint">
                <Spinner className="size-3.5 shrink-0" />
                {t("chat.backgroundStopping")}
              </span>
            )
          ) : (
            <button
              onClick={() => {
                haptic();
                dismissBackground(task);
              }}
              className="flex items-center justify-center gap-1.5 rounded-xl bg-raised px-3.5 py-2 text-xs font-medium text-ink ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active"
            >
              <X className="size-3.5" />
              {t("chat.backgroundDismiss")}
            </button>
          )}
        </div>
      )}
    </Sheet>
  );
}
