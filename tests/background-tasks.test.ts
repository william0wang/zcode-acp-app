// @vitest-environment node
// Background work on the V2 wire (ADR-0011 R5; server ADR-0039 B6): the
// session-level reducer behind the task bar (shells, subagents, workflow
// runs), and the store/transport path — a subagent's transcript routes to the
// child session, never to the parent's transcript, activity or unread badge.
import { afterAll, beforeAll, expect, test, vi } from "vitest";
import {
  applyBackgroundUpdate,
  decodeTerminalData,
  EMPTY_BACKGROUND,
  isTaskLive,
} from "../src/store/background";
import type { BackgroundItem, BackgroundTask, SessionUpdate } from "../src/lib/types";

const b64 = (s: string) => Buffer.from(s, "utf8").toString("base64");

// ---------- the reducer ----------

test("a shell registers, streams its output, and retires with its exit code — lingering until dismissed", () => {
  let s = EMPTY_BACKGROUND;
  s = applyBackgroundUpdate(s, {
    sessionUpdate: "terminal_update",
    terminalId: "call_b",
    output: { data: "" },
    capabilities: { cancel: {} },
    _meta: { zcode: { taskId: "exec_1", title: "npm test" } },
  });
  expect(s.tasks).toEqual([
    { type: "terminal", terminalId: "call_b", title: "npm test", output: "", status: "running", cancellable: true },
  ]);

  s = applyBackgroundUpdate(s, { sessionUpdate: "terminal_output_chunk", terminalId: "call_b", data: b64("line 1\n") });
  s = applyBackgroundUpdate(s, { sessionUpdate: "terminal_output_chunk", terminalId: "call_b", data: b64("中文输出\n") });
  // A chunk for an unknown terminal, or undecodable data, changes nothing.
  expect(applyBackgroundUpdate(s, { sessionUpdate: "terminal_output_chunk", terminalId: "nope", data: b64("x") })).toBe(s);
  expect(applyBackgroundUpdate(s, { sessionUpdate: "terminal_output_chunk", terminalId: "call_b", data: "%%%" })).toBe(s);
  expect((s.tasks[0] as { output: string }).output).toBe("line 1\n中文输出\n");

  // Unrelated kinds return the SAME object (the store skips the write).
  expect(applyBackgroundUpdate(s, { sessionUpdate: "agent_message_chunk" })).toBe(s);

  s = applyBackgroundUpdate(s, {
    sessionUpdate: "terminal_update",
    terminalId: "call_b",
    exitStatus: { exitCode: 0 },
    capabilities: null,
    _meta: { zcode: { taskId: "exec_1", status: "completed" } },
  });
  expect(s.tasks[0]).toMatchObject({ status: "completed", exitCode: 0, cancellable: false });
  expect(isTaskLive(s.tasks[0])).toBe(false);

  // The snapshot that drops it from the list leaves the finished card alone.
  s = applyBackgroundUpdate(s, { sessionUpdate: "state_update", state: "idle", background: [] });
  expect(s.tasks).toHaveLength(1);
  expect(s.listed).toEqual([]);
  expect(decodeTerminalData("not base64 !!")).toBeNull();
  expect(decodeTerminalData(42)).toBeNull();
});

test("a shell's failure and cancellation spell out of the final update when the exit code is missing", () => {
  let s = EMPTY_BACKGROUND;
  s = applyBackgroundUpdate(s, { sessionUpdate: "terminal_update", terminalId: "t1", output: { data: "" } });
  s = applyBackgroundUpdate(s, { sessionUpdate: "terminal_update", terminalId: "t2", output: { data: "" } });
  s = applyBackgroundUpdate(s, { sessionUpdate: "terminal_update", terminalId: "t1", exitStatus: {}, _meta: { zcode: { status: "failed" } } });
  s = applyBackgroundUpdate(s, { sessionUpdate: "terminal_update", terminalId: "t2", exitStatus: { exitCode: 137 }, _meta: { zcode: { status: "cancelled" } } });
  expect(s.tasks[0]).toMatchObject({ status: "failed" });
  // A cancellation keeps its status even with a non-zero code.
  expect(s.tasks[1]).toMatchObject({ status: "cancelled", exitCode: 137 });
  // A final for a terminal this client never saw start creates nothing.
  const before = s;
  s = applyBackgroundUpdate(s, { sessionUpdate: "terminal_update", terminalId: "t9", exitStatus: { exitCode: 0 } });
  expect(s).toBe(before);
});

test("a resume's replay restores a live shell with the tail it kept so far", () => {
  let s = EMPTY_BACKGROUND;
  s = applyBackgroundUpdate(s, { sessionUpdate: "terminal_update", terminalId: "t1", output: { data: b64("old life") } });
  s = applyBackgroundUpdate(s, {
    sessionUpdate: "terminal_update",
    terminalId: "t1",
    output: { data: b64("line 1\nline 2\n") },
    capabilities: { cancel: {} },
    _meta: { zcode: { taskId: "exec_1", title: "npm test", replayed: true } },
  });
  expect(s.tasks).toEqual([
    { type: "terminal", terminalId: "t1", title: "npm test", output: "line 1\nline 2\n", status: "running", cancellable: true },
  ]);
});

test("a subagent mirrors its child's phase, is finished once, and ignores later phase flips", () => {
  let s = EMPTY_BACKGROUND;
  s = applyBackgroundUpdate(s, {
    sessionUpdate: "subagent_update",
    sessionId: "child_1",
    title: "research the parser",
    capabilities: { cancel: {} },
    state: { state: "running" },
  });
  expect(s.tasks[0]).toEqual({
    type: "subagent", sessionId: "child_1", title: "research the parser", state: "running", cancellable: true,
  });
  // idle without a stop reason is a lull between the child's own turns.
  s = applyBackgroundUpdate(s, { sessionUpdate: "subagent_update", sessionId: "child_1", state: { state: "idle" } });
  expect(s.tasks[0]).toMatchObject({ state: "idle", cancellable: true });
  expect(isTaskLive(s.tasks[0])).toBe(true);

  s = applyBackgroundUpdate(s, { sessionUpdate: "subagent_update", sessionId: "child_1", state: { state: "idle", stopReason: "error", error: { message: "boom" } } });
  expect(s.tasks[0]).toMatchObject({ stopReason: "error", error: "boom", cancellable: false });
  const done = s;
  s = applyBackgroundUpdate(s, { sessionUpdate: "subagent_update", sessionId: "child_1", state: { state: "running" } });
  expect(s).toBe(done);
});

test("a workflow run is told from ordinary tool cards by the bridge's cancel marker, and only the bridge ends it", () => {
  let s = EMPTY_BACKGROUND;
  // The stream's ordinary updates — the model's launch call included — are
  // not background work.
  s = applyBackgroundUpdate(s, { sessionUpdate: "tool_call_update", toolCallId: "call_wf", title: "Workflow", status: "in_progress" });
  s = applyBackgroundUpdate(s, { sessionUpdate: "tool_call_update", toolCallId: "call_wf", status: "completed" });
  expect(s.tasks).toEqual([]);

  s = applyBackgroundUpdate(s, { sessionUpdate: "tool_call_update", toolCallId: "call_wf", status: "in_progress", capabilities: { cancel: {} } });
  expect(s.tasks).toEqual([{ type: "tool_call", toolCallId: "call_wf", status: "in_progress", cancellable: true }]);
  // The launch call completing is not the run ending.
  const live = s;
  s = applyBackgroundUpdate(s, { sessionUpdate: "tool_call_update", toolCallId: "call_wf", status: "completed" });
  expect(s).toBe(live);

  s = applyBackgroundUpdate(s, { sessionUpdate: "tool_call_update", toolCallId: "call_wf", status: "failed", capabilities: null });
  expect(s.tasks[0]).toEqual({ type: "tool_call", toolCallId: "call_wf", status: "failed", cancellable: false });
});

test("the session's background list is the authority on what is still live", () => {
  let s = EMPTY_BACKGROUND;
  // Before the bridge ever listed work the field is absent: nothing changes.
  const empty = s;
  s = applyBackgroundUpdate(s, { sessionUpdate: "state_update", state: "idle" });
  expect(s).toBe(empty);
  expect(s.listed).toBeNull();

  s = applyBackgroundUpdate(s, { sessionUpdate: "terminal_update", terminalId: "t1", output: { data: "" } });
  s = applyBackgroundUpdate(s, { sessionUpdate: "terminal_update", terminalId: "t2", output: { data: "" } });
  s = applyBackgroundUpdate(s, {
    sessionUpdate: "tool_call_update",
    toolCallId: "call_wf",
    status: "in_progress",
    capabilities: { cancel: {} },
  });
  const listed: BackgroundItem[] = [{ type: "tool_call", toolCallId: "call_wf" }, { type: "terminal", terminalId: "t2" }, { type: "nope" } as unknown as BackgroundItem];
  s = applyBackgroundUpdate(s, { sessionUpdate: "state_update", state: "idle", background: listed });
  // t1 ended while its final update was missed: gone. The others stay.
  expect(s.tasks.map((t) => (t.type === "terminal" ? t.terminalId : t.toolCallId))).toEqual(["t2", "call_wf"]);
  expect(s.listed).toEqual([{ type: "tool_call", toolCallId: "call_wf" }, { type: "terminal", terminalId: "t2" }]);
  // The same snapshot again is a no-op.
  const same = s;
  s = applyBackgroundUpdate(s, { sessionUpdate: "state_update", state: "idle", background: [...listed] });
  expect(s).toBe(same);

  // A finished item is not listed either, and lingers.
  s = applyBackgroundUpdate(s, { sessionUpdate: "terminal_update", terminalId: "t2", exitStatus: { exitCode: 0 }, capabilities: null });
  s = applyBackgroundUpdate(s, { sessionUpdate: "state_update", state: "idle", background: [{ type: "tool_call", toolCallId: "call_wf" }] });
  expect(s.tasks.map((t) => (t.type === "terminal" ? t.status : t.status))).toEqual(["completed", "in_progress"]);
});

// ---------- the store over a fake socket ----------

interface Frame {
  jsonrpc: "2.0";
  id?: number;
  method?: string;
  params?: Record<string, unknown>;
}

// Answers the V2 handshake and a bare attach; records every request and
// notification; `update` pushes a session/update like the bridge does.
class FakeWebSocket {
  static OPEN = 1;
  static current: FakeWebSocket | null = null;
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  requests: { method: string; params: Record<string, unknown> }[] = [];
  notifications: { method: string; params: Record<string, unknown> }[] = [];
  cancelError: { code: number; message: string } | null = null;

  constructor(_url: string) {
    FakeWebSocket.current = this;
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    if (frame.method && frame.id == null) {
      this.notifications.push({ method: frame.method, params: frame.params ?? {} });
      return;
    }
    if (!frame.method) return;
    this.requests.push({ method: frame.method, params: frame.params ?? {} });
    if (frame.method === "initialize") {
      this.reply(frame.id, { protocolVersion: 2, capabilities: {} });
    } else if (frame.method === "session/resume") {
      this.reply(frame.id, {});
    } else if (frame.method === "terminal/cancel" || frame.method === "tool_call/cancel") {
      if (this.cancelError) {
        const err = this.cancelError;
        this.cancelError = null;
        this.onmessage?.({
          data: JSON.stringify({ jsonrpc: "2.0", id: frame.id, error: err }),
        });
      } else {
        this.reply(frame.id, {});
      }
    }
  }

  /** A `session/update` notification addressed to `sessionId` (parent or child). */
  update(sessionId: string, update: SessionUpdate): void {
    this.onmessage?.({
      data: JSON.stringify({ jsonrpc: "2.0", method: "session/update", params: { sessionId, update } }),
    });
  }

  sent(method: string): { method: string; params: Record<string, unknown> }[] {
    return [...this.requests, ...this.notifications].filter((f) => f.method === method);
  }

  private reply(id: number | undefined, result: unknown): void {
    this.onmessage?.({ data: JSON.stringify({ jsonrpc: "2.0", id, result }) });
  }

  close(): void {
    this.readyState = 3;
  }
}

beforeAll(() => {
  const backing = new Map<string, string>();
  (globalThis as Record<string, unknown>).localStorage = {
    getItem: (k: string) => backing.get(k) ?? null,
    setItem: (k: string, v: string) => void backing.set(k, String(v)),
    removeItem: (k: string) => void backing.delete(k),
    clear: () => void backing.clear(),
  };
  (globalThis as Record<string, unknown>).WebSocket = FakeWebSocket;
  (globalThis as Record<string, unknown>).fetch = async (input: unknown) => {
    const url = String(input);
    const body = url.includes("/api/instances")
      ? JSON.stringify([{ id: "inst1", workspace: "/w", sessions: [{ sessionId: "sess_1", updatedAt: 1 }] }])
      : url.includes("/api/quota")
        ? JSON.stringify({ glm: { kind: "unavailable" }, opencode: { kind: "not_configured" } })
        : "{}";
    return new Response(body, { status: 200, headers: { "Content-Type": "application/json" } });
  };
});

afterAll(() => {
  void import("../src/store/appStore").then((m) => m.useAppStore.getState().disconnectHub());
});

async function connectedStore() {
  const { useAppStore } = await import("../src/store/appStore");
  // A reconnect keeps the finished tasks (the history), so a test starts from
  // an empty record by leaving the hub outright.
  useAppStore.getState().disconnectHub();
  useAppStore.getState().connectToHub({ hubUrl: "http://hub/", token: "t" });
  useAppStore.setState({
    instances: [{ id: "inst1", workspace: "/w", sessions: [{ sessionId: "sess_1", updatedAt: 1 }] }],
  });
  void useAppStore.getState().connectInstance("inst1");
  await vi.waitFor(() => expect(useAppStore.getState().connState).toBe("open"));
  await vi.waitFor(() => expect(useAppStore.getState().activeSessionId).toBe("sess_1"));
  return useAppStore;
}

type Store = Awaited<ReturnType<typeof connectedStore>>;

function tasks(store: Store): BackgroundTask[] {
  return store.getState().background.sess_1?.tasks ?? [];
}
function task<T extends BackgroundTask["type"]>(store: Store, type: T, id: string) {
  return tasks(store).find(
    (t): t is Extract<BackgroundTask, { type: T }> => t.type === type && taskKey(t) === id,
  );
}
function taskKey(t: BackgroundTask): string {
  return t.type === "terminal" ? t.terminalId : t.type === "subagent" ? t.sessionId : t.toolCallId;
}

/** Announce a live subagent on the session the way the bridge does. */
function registerSubagent(ws: FakeWebSocket, childId = "child_1"): void {
  ws.update("sess_1", {
    sessionUpdate: "subagent_update",
    sessionId: childId,
    title: "research the parser",
    capabilities: { cancel: {} },
    state: { state: "running" },
  });
}

test("a subagent's transcript routes to the child session — never to the parent's transcript, activity or unread badge", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  const before = store.getState().messages.length;

  registerSubagent(ws);
  ws.update("child_1", { sessionUpdate: "user_message", messageId: "msg_u1", content: [{ type: "text", text: "check the file" }] });
  ws.update("child_1", { sessionUpdate: "state_update", state: "idle" });
  ws.update("child_1", { sessionUpdate: "agent_message", messageId: "msg_a1", content: [] });
  ws.update("child_1", { sessionUpdate: "agent_message_chunk", messageId: "msg_a1", content: { type: "text", text: "looking" } });
  ws.update("child_1", {
    sessionUpdate: "tool_call_update",
    toolCallId: "ct_1",
    name: "Read",
    title: "Read: a.ts",
    status: "completed",
    rawInput: { path: "a.ts" },
    rawOutput: "ok",
    content: [{ type: "content", content: { type: "text", text: "ok" } }],
  });
  await vi.waitFor(() => expect(store.getState().childTranscripts.child_1).toHaveLength(3));

  const [user, text, cards] = store.getState().childTranscripts.child_1!;
  expect(user).toMatchObject({ id: "msg_u1", role: "user", parts: [{ type: "text", text: "check the file" }] });
  expect(text).toMatchObject({ id: "msg_a1", role: "assistant", parts: [{ type: "text", text: "looking" }] });
  // A tool call carries no message id: its card gets a message of its own
  // (the same rule as the parent transcript).
  expect(cards.role).toBe("assistant");
  expect(cards.parts[0]).toMatchObject({ type: "tool-call", toolCallId: "ct_1", status: "completed", detail: "ok" });
  // The parent saw none of it.
  expect(store.getState().messages).toHaveLength(before);
  expect(store.getState().sessionStates.child_1).toBeUndefined();
  expect(store.getState().unreadBySession.child_1).toBeUndefined();
  expect(store.getState().background.child_1).toBeUndefined();

  // The child's phase mirrors onto its card on the parent; idle without a
  // stop reason keeps it live.
  ws.update("sess_1", { sessionUpdate: "subagent_update", sessionId: "child_1", state: { state: "idle" } });
  expect(task(store, "subagent", "child_1")).toEqual({
    type: "subagent",
    sessionId: "child_1",
    title: "research the parser",
    state: "idle",
    cancellable: true,
  });
});

test("a shell streams its output, keeps it after exit, and stops through terminal/cancel", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  const before = store.getState().messages.length;
  registerSubagent(ws);

  ws.update("sess_1", {
    sessionUpdate: "terminal_update",
    terminalId: "call_b",
    output: { data: "" },
    capabilities: { cancel: {} },
    _meta: { zcode: { taskId: "exec_1", title: "npm test" } },
  });
  ws.update("sess_1", {
    sessionUpdate: "state_update",
    state: "idle",
    background: [{ type: "terminal", terminalId: "call_b" }, { type: "subagent", sessionId: "child_1" }],
  });
  ws.update("sess_1", { sessionUpdate: "terminal_output_chunk", terminalId: "call_b", data: b64("line 1\n") });
  ws.update("sess_1", { sessionUpdate: "terminal_output_chunk", terminalId: "call_b", data: b64("中文输出\n") });
  await vi.waitFor(() =>
    expect(task(store, "terminal", "call_b")?.output).toBe("line 1\n中文输出\n"),
  );
  // Background frames are not transcript.
  expect(store.getState().messages).toHaveLength(before);
  expect(store.getState().background.sess_1?.listed).toEqual([
    { type: "terminal", terminalId: "call_b" },
    { type: "subagent", sessionId: "child_1" },
  ]);

  await store.getState().cancelBackground(task(store, "terminal", "call_b")!);
  expect(ws.sent("terminal/cancel")).toEqual([
    { method: "terminal/cancel", params: { sessionId: "sess_1", terminalId: "call_b" } },
  ]);
  expect(task(store, "terminal", "call_b")).toMatchObject({ status: "running", cancellable: false });

  // The final update, then the item leaves the list — the card lingers with
  // its exit code and output until dismissed.
  ws.update("sess_1", {
    sessionUpdate: "terminal_update",
    terminalId: "call_b",
    exitStatus: { exitCode: 0 },
    capabilities: null,
    _meta: { zcode: { taskId: "exec_1", status: "completed" } },
  });
  ws.update("sess_1", { sessionUpdate: "state_update", state: "idle", background: [{ type: "subagent", sessionId: "child_1" }] });
  await vi.waitFor(() =>
    expect(task(store, "terminal", "call_b")?.status).toBe("completed"),
  );
  expect(task(store, "terminal", "call_b")).toMatchObject({ exitCode: 0, output: "line 1\n中文输出\n" });

  store.getState().dismissBackground(task(store, "terminal", "call_b")!);
  expect(task(store, "terminal", "call_b")).toBeUndefined();
  expect(task(store, "subagent", "child_1")).toBeDefined();
});

test("a workflow run is listed while it runs, and stops through tool_call/cancel", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;

  // The model's launch call: an ordinary card in the transcript.
  ws.update("sess_1", {
    sessionUpdate: "tool_call_update",
    toolCallId: "call_wf",
    title: "Workflow: nightly",
    status: "completed",
    content: [{ type: "content", content: { type: "text", text: "launched" } }],
  });
  expect(task(store, "tool_call", "call_wf")).toBeUndefined();

  ws.update("sess_1", { sessionUpdate: "tool_call_update", toolCallId: "call_wf", status: "in_progress", capabilities: { cancel: {} } });
  expect(task(store, "tool_call", "call_wf")).toMatchObject({ status: "in_progress", cancellable: true });

  await store.getState().cancelBackground(task(store, "tool_call", "call_wf")!);
  expect(ws.sent("tool_call/cancel")).toEqual([
    { method: "tool_call/cancel", params: { sessionId: "sess_1", toolCallId: "call_wf" } },
  ]);
  expect(task(store, "tool_call", "call_wf")?.cancellable).toBe(false);

  ws.update("sess_1", { sessionUpdate: "tool_call_update", toolCallId: "call_wf", status: "cancelled", capabilities: null });
  expect(task(store, "tool_call", "call_wf")).toEqual({ type: "tool_call", toolCallId: "call_wf", status: "cancelled", cancellable: false });
  // The transcript card follows the bridge's own status too.
  await vi.waitFor(() => {
    const part = store
      .getState()
      .messages.flatMap((m) => m.parts)
      .find((p) => p.type === "tool-call" && p.toolCallId === "call_wf");
    expect(part).toMatchObject({ status: "cancelled", toolName: "Workflow: nightly" });
  });
});

test("a subagent stops through its own session/cancel; an item the bridge no longer knows is dropped", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  registerSubagent(ws);

  await store.getState().cancelBackground(task(store, "subagent", "child_1")!);
  expect(ws.sent("session/cancel")).toEqual([
    { method: "session/cancel", params: { sessionId: "child_1" } },
  ]);
  expect(task(store, "subagent", "child_1")?.cancellable).toBe(false);
  ws.update("sess_1", {
    sessionUpdate: "subagent_update",
    sessionId: "child_1",
    state: { state: "idle", stopReason: "cancelled" },
  });
  expect(task(store, "subagent", "child_1")).toMatchObject({ stopReason: "cancelled", cancellable: false });

  // -32602 is the bridge's answer for unknown AND already finished: a card
  // still showing the item live missed its end.
  ws.update("sess_1", { sessionUpdate: "terminal_update", terminalId: "call_x", output: { data: "" } });
  expect(task(store, "terminal", "call_x")).toBeDefined();
  ws.cancelError = { code: -32602, message: "no such background work: unknown, or already finished" };
  await store.getState().cancelBackground(task(store, "terminal", "call_x")!);
  expect(task(store, "terminal", "call_x")).toBeUndefined();
  expect(store.getState().toast).toBeNull();

  // Any other failure is reported, and the card stays.
  ws.update("sess_1", { sessionUpdate: "terminal_update", terminalId: "call_y", output: { data: "" } });
  ws.cancelError = { code: -32603, message: "backend gone" };
  await store.getState().cancelBackground(task(store, "terminal", "call_y")!);
  expect(task(store, "terminal", "call_y")).toBeDefined();
  expect(store.getState().toast?.text).toBe("stop failed: backend gone");
  store.getState().dismissBackground(task(store, "terminal", "call_y")!);
});

test("a re-announced subagent gets its transcript rebuilt from the replay, not appended to", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  registerSubagent(ws);
  ws.update("child_1", { sessionUpdate: "agent_message", messageId: "msg_a1", content: [] });
  ws.update("child_1", { sessionUpdate: "agent_message_chunk", messageId: "msg_a1", content: { type: "text", text: "look" } });
  await vi.waitFor(() =>
    expect(store.getState().childTranscripts.child_1?.[0]?.parts[0]).toMatchObject({ text: "look" }),
  );

  // A resume replays to this connection alone: the announcement (with
  // capabilities) clears what the client held, then the rows follow whole.
  registerSubagent(ws);
  expect(store.getState().childTranscripts.child_1).toBeUndefined();
  // A live frame still queued behind the announcement is superseded too.
  ws.update("child_1", { sessionUpdate: "agent_message", messageId: "msg_u1", content: [{ type: "text", text: "check" }] });
  ws.update("child_1", { sessionUpdate: "agent_message", messageId: "msg_a1", content: [{ type: "text", text: "looking at" }] });
  await vi.waitFor(() => expect(store.getState().childTranscripts.child_1).toHaveLength(2));
  const [, reply] = store.getState().childTranscripts.child_1!;
  expect(reply.id).toBe("msg_a1");
  expect(reply.parts).toEqual([{ type: "text", text: "looking at" }]);

  // A mirror update (state only) is no announcement: the transcript stays.
  ws.update("sess_1", { sessionUpdate: "subagent_update", sessionId: "child_1", state: { state: "idle" } });
  expect(store.getState().childTranscripts.child_1).toHaveLength(2);
});

test("the drill-down sheet follows the child; leaving the session closes it", async () => {
  const store = await connectedStore();
  store.getState().openSubagent("child_1");
  expect(store.getState().subagentSheet).toBe("child_1");
  store.getState().openSubagent(null);
  expect(store.getState().subagentSheet).toBeNull();
  store.getState().openSubagent("child_1");
  store.getState().closeSession();
  expect(store.getState().subagentSheet).toBeNull();
});

test("the idle snapshot that closes an attach is not a finished turn — only a turn watched running counts", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  const activity = () => store.getState().sessionStates.sess_1;
  const loading: SessionUpdate = { sessionUpdate: "state_update", state: "running", _meta: { zcode: { loading: { stage: "resume" } } } };
  const running: SessionUpdate = { sessionUpdate: "state_update", state: "running" };
  const idle: SessionUpdate = { sessionUpdate: "state_update", state: "idle" };

  // Opening a session: loading, then idle. Nothing ran, so nothing "just
  // finished" (V1 sent no turn state on a load at all).
  ws.update("sess_1", loading);
  ws.update("sess_1", idle);
  await vi.waitFor(() => expect(activity()?.running).toBe(false));
  expect(activity()?.finishedAt).toBeUndefined();

  // A turn this client watched running reads as just finished when it ends.
  ws.update("sess_1", running);
  await vi.waitFor(() => expect(activity()?.running).toBe(true));
  ws.update("sess_1", idle);
  await vi.waitFor(() => expect(activity()?.finishedAt).toBeTypeOf("number"));

  // Resuming INTO a running turn: the load is forgotten at the first real
  // running snapshot, so the turn's end still counts.
  ws.update("sess_1", loading);
  ws.update("sess_1", running);
  store.setState((s) => ({ sessionStates: { ...s.sessionStates, sess_1: { ...s.sessionStates.sess_1!, finishedAt: undefined } } }));
  ws.update("sess_1", idle);
  await vi.waitFor(() => expect(activity()?.finishedAt).toBeTypeOf("number"));
});

test("a workflow page's Stop without an owning instance cancels the listed run's tool call, matched by task id", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  // The registration names the listener's task (a run's is its run id).
  ws.update("sess_1", {
    sessionUpdate: "tool_call_update",
    toolCallId: "call_wf",
    status: "in_progress",
    capabilities: { cancel: {} },
    _meta: { zcode: { taskId: "run_42", title: "nightly build" } },
  });
  await vi.waitFor(() => expect(task(store, "tool_call", "call_wf")).toBeDefined());
  expect(task(store, "tool_call", "call_wf")).toMatchObject({ taskId: "run_42", cancellable: true });

  const ok = await store.getState().stopWorkflowRun("run_42", "sess_1");
  await vi.waitFor(() => expect(ok).toBe(true));
  // V2 has no `session/cancelBackgroundTask`: the run goes through its tool call.
  expect(ws.sent("tool_call/cancel")).toEqual([{ method: "tool_call/cancel", params: { sessionId: "sess_1", toolCallId: "call_wf" } }]);
  expect(ws.sent("session/cancelBackgroundTask")).toEqual([]);
  expect(task(store, "tool_call", "call_wf")).toMatchObject({ cancellable: false });

  // A run this connection never listed cannot be reached without an instance.
  const unknown = await store.getState().stopWorkflowRun("run_other", "sess_1");
  expect(unknown).toBe(false);
  expect(store.getState().toast?.text).toContain("run not found");
});

test("dismissing a subagent clears its child transcript and closes its detail sheet", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  registerSubagent(ws, "child_a");
  registerSubagent(ws, "child_b");
  ws.update("child_a", {
    sessionUpdate: "agent_message",
    messageId: "m_a",
    content: [{ type: "text", text: "from a" }],
  });
  ws.update("child_b", {
    sessionUpdate: "agent_message",
    messageId: "m_b",
    content: [{ type: "text", text: "from b" }],
  });
  await vi.waitFor(() => {
    expect(store.getState().childTranscripts.child_a).toHaveLength(1);
    expect(store.getState().childTranscripts.child_b).toHaveLength(1);
  });

  ws.update("sess_1", {
    sessionUpdate: "subagent_update",
    sessionId: "child_a",
    capabilities: null,
    state: { state: "idle", stopReason: "end_turn" },
  });
  store.getState().openSubagent("child_a");
  expect(store.getState().subagentSheet).toBe("child_a");

  store.getState().dismissBackground(task(store, "subagent", "child_a")!);
  expect(task(store, "subagent", "child_a")).toBeUndefined();
  expect(store.getState().childTranscripts.child_a).toBeUndefined();
  expect(store.getState().subagentSheet).toBeNull();
  // Sibling subagent state stays intact.
  expect(task(store, "subagent", "child_b")).toBeDefined();
  expect(store.getState().childTranscripts.child_b).toHaveLength(1);
});

test("openWorkflowRun sets workflowRunTarget and navigates to the workflows config section", async () => {
  const store = await connectedStore();
  store.getState().openWorkflowRun({
    sessionId: "sess_1",
    runId: "run_99",
    name: "Workflow: deploy",
    instanceId: "inst1",
  });
  expect(store.getState().workflowRunTarget).toEqual({
    sessionId: "sess_1",
    runId: "run_99",
    name: "Workflow: deploy",
    instanceId: "inst1",
  });
  expect(store.getState().configOpen).toBe(true);
  expect(store.getState().configSection).toBe("workflows");
  expect(store.getState().configDeepEntry).toBe(true);
  store.getState().clearWorkflowRunTarget();
  store.getState().closeConfig();
  expect(store.getState().workflowRunTarget).toBeNull();
});

test("a reconnect keeps the finished tasks — the history nothing replays — and drops the live ones the resume replays", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  registerSubagent(ws, "child_live");
  registerSubagent(ws, "child_done");
  ws.update("sess_1", { sessionUpdate: "terminal_update", terminalId: "t_live", output: { data: "" } });
  ws.update("sess_1", {
    sessionUpdate: "terminal_update",
    terminalId: "t_done",
    output: { data: b64("all good\n") },
    _meta: { zcode: { title: "npm test" } },
  });
  ws.update("child_live", { sessionUpdate: "agent_message", messageId: "m_live", content: [{ type: "text", text: "from live" }] });
  ws.update("child_done", { sessionUpdate: "agent_message", messageId: "m_done", content: [{ type: "text", text: "from done" }] });
  await vi.waitFor(() => {
    expect(store.getState().childTranscripts.child_live).toHaveLength(1);
    expect(store.getState().childTranscripts.child_done).toHaveLength(1);
  });
  // Two of the four finish.
  ws.update("sess_1", { sessionUpdate: "terminal_update", terminalId: "t_done", exitStatus: { exitCode: 0 }, capabilities: null, _meta: { zcode: { status: "completed" } } });
  ws.update("sess_1", { sessionUpdate: "subagent_update", sessionId: "child_done", state: { state: "idle", stopReason: "end_turn" } });
  ws.update("sess_1", {
    sessionUpdate: "state_update",
    state: "idle",
    background: [{ type: "terminal", terminalId: "t_live" }, { type: "subagent", sessionId: "child_live" }],
  });
  // The detail sheet is open on a live one: it goes with the dropped task.
  store.getState().openSubagent("child_live");

  // The socket drops; the reconnect ladder opens a new one and replays the
  // active session.
  ws.onclose?.();
  await vi.waitFor(() => expect(FakeWebSocket.current).not.toBe(ws), { timeout: 5000 });
  await vi.waitFor(() => expect(store.getState().connState).toBe("open"));

  const keys = () => tasks(store).map(taskKey);
  // The finished pair stayed — the shell with its output, the subagent with
  // its transcript — and the live pair went.
  expect(keys()).toEqual(["child_done", "t_done"]);
  expect(task(store, "terminal", "t_done")).toMatchObject({ status: "completed", output: "all good\n" });
  expect(store.getState().background.sess_1?.listed).toBeNull();
  expect(store.getState().childTranscripts.child_done).toHaveLength(1);
  expect(store.getState().childTranscripts.child_live).toBeUndefined();
  expect(store.getState().subagentSheet).toBeNull();

  // The resume replays what is still live, behind the history.
  const ws2 = FakeWebSocket.current!;
  registerSubagent(ws2, "child_live");
  ws2.update("sess_1", {
    sessionUpdate: "terminal_update",
    terminalId: "t_live",
    output: { data: b64("still running\n") },
    capabilities: { cancel: {} },
    _meta: { zcode: { title: "watch", replayed: true } },
  });
  expect(keys()).toEqual(["child_done", "t_done", "child_live", "t_live"]);
  expect(task(store, "terminal", "t_live")).toMatchObject({ title: "watch", output: "still running\n", cancellable: true });

  // A sheet open on a finished one survives the next reconnect.
  store.getState().openSubagent("child_done");
  ws2.onclose?.();
  await vi.waitFor(() => expect(FakeWebSocket.current).not.toBe(ws2), { timeout: 5000 });
  await vi.waitFor(() => expect(store.getState().connState).toBe("open"));
  expect(store.getState().subagentSheet).toBe("child_done");

  // Leaving the instance still drops everything: the history belongs to it.
  store.getState().disconnectHub();
  expect(store.getState().background).toEqual({});
  expect(store.getState().childTranscripts).toEqual({});
});

