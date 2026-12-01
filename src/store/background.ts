/**
 * Background work of a session on the V2 wire (ADR-0011 R5; server ADR-0039
 * B6): background shells (terminals), subagents (child sessions) and
 * workflow runs (tool calls). Pure functions over one session's task list —
 * the store owns the per-session maps and the child → parent index.
 */

import type {
  BackgroundItem,
  BackgroundState,
  BackgroundTask,
  SessionUpdate,
  SubagentTask,
  TerminalTask,
  WorkflowTask,
} from "../lib/types";

// Output kept per terminal: the tail is what a running shell's card previews
// and what a finished one shows (the bridge itself keeps 8 KiB).
const OUTPUT_TAIL_CHARS = 16_384;

// Update kinds that can change a session's background view — the store's
// pre-filter on the update path.
export const BACKGROUND_KINDS = new Set([
  "state_update",
  "terminal_update",
  "terminal_output_chunk",
  "subagent_update",
  "tool_call_update",
]);

export const EMPTY_BACKGROUND: BackgroundState = { tasks: [], listed: null };

const str = (v: unknown): string | undefined => (typeof v === "string" ? v : undefined);
const obj = (v: unknown): Record<string, unknown> | undefined =>
  typeof v === "object" && v !== null ? (v as Record<string, unknown>) : undefined;

/** `capabilities: {cancel: {}}` — the bridge's marker of cancellable work. */
function hasCancel(capabilities: unknown): boolean {
  return obj(obj(capabilities)?.cancel) !== undefined;
}

/** A terminal's `output.data` / chunk `data` (base64 on the wire) as text. */
export function decodeTerminalData(data: unknown): string | null {
  if (typeof data !== "string") return null;
  if (data === "") return "";
  try {
    const bytes = Uint8Array.from(atob(data), (c) => c.charCodeAt(0));
    return new TextDecoder().decode(bytes);
  } catch {
    return null;
  }
}

export function parseBackgroundItems(raw: unknown[]): BackgroundItem[] {
  const out: BackgroundItem[] = [];
  for (const r of raw) {
    const o = obj(r);
    if (!o) continue;
    if (o.type === "terminal" && typeof o.terminalId === "string") {
      out.push({ type: "terminal", terminalId: o.terminalId });
    } else if (o.type === "subagent" && typeof o.sessionId === "string") {
      out.push({ type: "subagent", sessionId: o.sessionId });
    } else if (o.type === "tool_call" && typeof o.toolCallId === "string") {
      out.push({ type: "tool_call", toolCallId: o.toolCallId });
    }
  }
  return out;
}

/** Stable identity of a task (React key, dismissal, cancel). */
export function taskItemId(task: BackgroundTask): string {
  return task.type === "terminal"
    ? `terminal:${task.terminalId}`
    : task.type === "subagent"
      ? `subagent:${task.sessionId}`
      : `tool_call:${task.toolCallId}`;
}

/** Still in flight as far as this client knows. */
export function isTaskLive(task: BackgroundTask): boolean {
  switch (task.type) {
    case "terminal":
      return task.status === "running";
    case "subagent":
      return task.stopReason === undefined;
    default:
      return task.status !== "completed" && task.status !== "failed" && task.status !== "cancelled";
  }
}

function sameWork(item: BackgroundItem, task: BackgroundTask): boolean {
  switch (item.type) {
    case "terminal":
      return task.type === "terminal" && task.terminalId === item.terminalId;
    case "subagent":
      return task.type === "subagent" && task.sessionId === item.sessionId;
    case "tool_call":
      return task.type === "tool_call" && task.toolCallId === item.toolCallId;
  }
}

// A list item carries the same type + id fields as the task it names.
function sameList(a: BackgroundItem[], b: BackgroundItem[] | null): boolean {
  if (!b || a.length !== b.length) return false;
  return a.every((x, i) => sameWork(x, b[i] as unknown as BackgroundTask));
}

function replaceAt(tasks: BackgroundTask[], at: number, next: BackgroundTask): BackgroundTask[] {
  return tasks.slice(0, at).concat(next, tasks.slice(at + 1));
}

function exitStatusOf(
  reported: string | undefined,
  exitCode: number | undefined,
): TerminalTask["status"] {
  if (reported === "completed" || reported === "failed" || reported === "cancelled") return reported;
  return exitCode !== undefined && exitCode !== 0 ? "failed" : "completed";
}

/**
 * Fold one V2 update into a session's background view. Returns the SAME
 * object when the update changes nothing (the caller skips the store write).
 */
export function applyBackgroundUpdate(
  state: BackgroundState,
  update: SessionUpdate,
): BackgroundState {
  const kind = update.sessionUpdate;
  const tasks = state.tasks;

  if (kind === "state_update") {
    // The field rides every snapshot once any work was ever listed.
    if (!Array.isArray(update.background)) return state;
    const listed = parseBackgroundItems(update.background);
    // The list is the authority on what is still live: a live item it no
    // longer names ended while its final update was missed. Finished items
    // are not listed either — they linger until dismissed.
    const kept = tasks.filter((t) => !isTaskLive(t) || listed.some((i) => sameWork(i, t)));
    if (kept.length === tasks.length && sameList(listed, state.listed)) return state;
    return { tasks: kept, listed };
  }

  if (kind === "terminal_update") {
    const terminalId = str(update.terminalId);
    if (!terminalId) return state;
    const meta = obj(obj(update._meta)?.zcode);
    const at = tasks.findIndex((t) => t.type === "terminal" && t.terminalId === terminalId);
    const exit = obj(update.exitStatus);
    if (exit) {
      // The end of a shell this client saw start (the final update comes
      // once, before the item leaves the list).
      if (at < 0) return state;
      const prev = tasks[at] as TerminalTask;
      const exitCode = typeof exit.exitCode === "number" ? exit.exitCode : prev.exitCode;
      const status = exitStatusOf(str(meta?.status), exitCode);
      if (prev.status === status && prev.exitCode === exitCode && !prev.cancellable) return state;
      return {
        ...state,
        tasks: replaceAt(tasks, at, { ...prev, status, exitCode, cancellable: false }),
      };
    }
    // Registration — live, or a resume's replay of a live one (its output is
    // the tail kept so far, replacing whatever an earlier connection showed).
    const prev = at >= 0 ? (tasks[at] as TerminalTask) : undefined;
    const output = obj(update.output);
    const data = output ? decodeTerminalData(output.data) : null;
    const title = str(meta?.title);
    return {
      ...state,
      tasks:
        at >= 0
          ? replaceAt(tasks, at, {
              ...prev!,
              title: title || prev!.title,
              output: data ?? prev!.output,
              status: "running",
              cancellable: hasCancel(update.capabilities),
            })
          : [
              ...tasks,
              {
                type: "terminal",
                terminalId,
                title: title ?? "",
                output: data ?? "",
                status: "running",
                cancellable: hasCancel(update.capabilities),
              },
            ],
    };
  }

  if (kind === "terminal_output_chunk") {
    const terminalId = str(update.terminalId);
    const data = decodeTerminalData(update.data);
    if (!terminalId || !data) return state;
    const at = tasks.findIndex((t) => t.type === "terminal" && t.terminalId === terminalId);
    if (at < 0) return state;
    const prev = tasks[at] as TerminalTask;
    return {
      ...state,
      tasks: replaceAt(tasks, at, { ...prev, output: (prev.output + data).slice(-OUTPUT_TAIL_CHARS) }),
    };
  }

  if (kind === "subagent_update") {
    const sessionId = str(update.sessionId);
    if (!sessionId) return state;
    const at = tasks.findIndex((t) => t.type === "subagent" && t.sessionId === sessionId);
    const prev = at >= 0 ? (tasks[at] as SubagentTask) : undefined;
    const st = obj(update.state);
    const stopReason = str(st?.stopReason);
    // Finished is final: the mirror stops a moment after the task's end and
    // a late phase flip must not read as the subagent working again.
    if (prev?.stopReason !== undefined && !stopReason) return state;
    const title = str(update.title) ?? prev?.title ?? "";
    const phase =
      st?.state === "idle" || st?.state === "running" ? st.state : prev?.state ?? "running";
    const error = str(obj(st?.error)?.message);
    const next: SubagentTask = {
      type: "subagent",
      sessionId,
      title,
      state: phase,
      ...(stopReason ? { stopReason } : {}),
      ...(error ? { error } : {}),
      // The end's update carries no capabilities field: a finished subagent
      // is not cancellable. Otherwise only a registration speaks about it; a
      // mirror update (the state alone) keeps what the card had.
      cancellable: stopReason
        ? false
        : update.capabilities !== undefined
          ? hasCancel(update.capabilities)
          : prev?.cancellable ?? false,
    };
    return { ...state, tasks: at >= 0 ? replaceAt(tasks, at, next) : [...tasks, next] };
  }

  if (kind === "tool_call_update") {
    const toolCallId = str(update.toolCallId);
    if (!toolCallId) return state;
    const at = tasks.findIndex((t) => t.type === "tool_call" && t.toolCallId === toolCallId);
    const status = str(update.status);
    if (at < 0) {
      // Only the bridge's background marker tells a workflow run from the
      // stream's ordinary tool cards: its registration carries cancel
      // capabilities, which no ordinary tool_call_update has.
      if (!hasCancel(update.capabilities)) return state;
      const taskId = str(obj(obj(update._meta)?.zcode)?.taskId);
      return {
        ...state,
        tasks: [
          ...tasks,
          {
            type: "tool_call",
            toolCallId,
            status: status ?? "in_progress",
            cancellable: true,
            ...(taskId ? { taskId } : {}),
          },
        ],
      };
    }
    // Likewise, only the bridge's own updates (they always carry the field —
    // `{cancel: {}}` while live, `null` at the end) drive a workflow's
    // status; the model's launch call completing is not the run ending.
    if (update.capabilities === undefined) return state;
    const prev = tasks[at] as WorkflowTask;
    const cancellable = hasCancel(update.capabilities);
    const nextStatus = status ?? prev.status;
    if (nextStatus === prev.status && cancellable === prev.cancellable) return state;
    return { ...state, tasks: replaceAt(tasks, at, { ...prev, status: nextStatus, cancellable }) };
  }

  return state;
}
