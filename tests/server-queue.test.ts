// @vitest-environment node
// The server prompt queue (ADR-0011 R6; server ADR-0039 B11): while
// connected, upstream's queue is the only source of what is queued. The
// store hands prompts straight to the server, keeps a local outbox only for
// what cannot go yet, forwards the queue commands, and runs upstream's
// composer edit mode and held-queue choice.
import { afterAll, beforeAll, expect, test, vi } from "vitest";
import { parseQueueView, reorderTarget, routingOf } from "../src/store/serverQueue";
import type { ServerQueueItem, ServerQueueView, SessionUpdate } from "../src/lib/types";

const SID = "sess_1";
const IMAGE = { mimeType: "image/png", data: "aGk=" };

function item(id: string, text = id, extra: Record<string, unknown> = {}): ServerQueueItem {
  return { queueItemId: id, kind: "sendText", text, dispatch: { state: "queued" }, ...extra };
}
function view(items: ServerQueueItem[], extra: Record<string, unknown> = {}): ServerQueueView {
  return { queue: { items, autoDrain: true }, ...extra };
}
/** Upstream's held state: a paused queue with items in it. */
function paused(items: ServerQueueItem[]): ServerQueueView {
  return {
    queue: { items, autoDrain: false, pauseReason: "manual" },
    inputRouting: { mode: "choice", reasonCode: "heldQueueInputRequiresChoice" },
  };
}
const rejected = (reasonCode: string) => ({
  code: -32603,
  message: reasonCode,
  data: { type: "zcode_command_rejected", reasonCode },
});

// ---------- the pure reads ----------

test("the view parser normalizes both wire shapes and keeps only what the client decides with", () => {
  const raw = {
    queue: {
      items: [item("q1", "one"), { text: "no id" }, null],
      autoDrain: false,
      pauseReason: "manual",
    },
    inputRouting: { mode: "choice", reasonCode: "heldQueueInputRequiresChoice" },
    followupMode: "guide",
    availability: { sendQueuedNow: { allowed: false, reasonCode: "guard.x" } },
    control: { phase: "running" },
    revision: 9,
    logEpoch: "e1",
  };
  const direct = parseQueueView(raw);
  expect(direct).toEqual(parseQueueView({ view: raw }));
  expect(direct.queue.items.map((i) => i.queueItemId)).toEqual(["q1"]);
  expect(direct.queue).toMatchObject({ autoDrain: false, pauseReason: "manual" });
  expect(routingOf(direct)).toBe("choice");
  expect(direct.followupMode).toBe("guide");
  // The compare-and-set watermark and the control block are the bridge's.
  expect(direct.revision).toBeUndefined();
  expect(direct.control).toBeUndefined();

  // Absent or unreadable pieces read as a free session.
  expect(parseQueueView(null)).toEqual(view([]));
  expect(parseQueueView({ queue: { items: [], autoDrain: true }, inputRouting: { mode: "bogus" } }).inputRouting).toBeUndefined();
  expect(parseQueueView({ queue: { items: [], autoDrain: true, pauseReason: "later" } }).queue.pauseReason).toBeUndefined();
  expect(routingOf(undefined)).toBe("startNow");
  // A push that only moved the control block says the same thing.
  expect(parseQueueView({ queue: { items: [item("q1")], autoDrain: true }, control: { phase: "running" } })).toEqual(
    parseQueueView({ queue: { items: [item("q1")], autoDrain: true }, control: { phase: "idle" } }),
  );
});

test("a reorder names the item to go before, the tail as null, and nothing at the edges", () => {
  const items = [item("q1"), item("q2"), item("q3")];
  expect(reorderTarget(items, "q2", -1)).toEqual({ beforeQueueItemId: "q1" });
  expect(reorderTarget(items, "q1", 1)).toEqual({ beforeQueueItemId: "q3" });
  expect(reorderTarget(items, "q2", 1)).toEqual({ beforeQueueItemId: null });
  expect(reorderTarget(items, "q1", -1)).toBeNull();
  expect(reorderTarget(items, "q3", 1)).toBeNull();
  expect(reorderTarget(items, "q9", 1)).toBeNull();
});

// ---------- the store over a fake socket ----------

interface Frame {
  jsonrpc: "2.0";
  id?: number;
  method?: string;
  params?: Record<string, unknown>;
}
type QueueReply =
  | { ack?: { status?: string; reasonCode?: string }; view?: unknown }
  | { error: { code: number; message: string; data?: Record<string, unknown> } };
type PromptReply =
  | { result: unknown }
  | { error: { code: number; message: string; data?: Record<string, unknown> } };

// Answers the V2 handshake and a bare attach; records every request and
// notification; `onPrompt` answers session/prompt call by call (held
// otherwise); `commands` answer _zcode/queue/* by method; `pushQueue`
// pushes a queue view the way the bridge does.
class FakeWebSocket {
  static OPEN = 1;
  static current: FakeWebSocket | null = null;
  /** Views `_zcode/queue/get` answers with, in order (then null). Set before connecting. */
  static getViews: unknown[] = [];
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  requests: { method: string; params: Record<string, unknown> }[] = [];
  notifications: { method: string; params: Record<string, unknown> }[] = [];
  onPrompt: ((params: Record<string, unknown>) => PromptReply | "hold") | null = null;
  commands: Record<string, (params: Record<string, unknown>) => QueueReply | "hold"> = {};
  private gets: unknown[];
  private heldCommands: number[] = [];
  private heldPrompts: number[] = [];

  constructor(_url: string) {
    FakeWebSocket.current = this;
    this.gets = FakeWebSocket.getViews;
    FakeWebSocket.getViews = [];
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    if (frame.method && frame.id == null) {
      this.notifications.push({ method: frame.method, params: frame.params ?? {} });
      return;
    }
    if (!frame.method) return;
    const params = frame.params ?? {};
    this.requests.push({ method: frame.method, params });
    if (frame.method === "initialize") {
      this.reply(frame.id, { protocolVersion: 2, capabilities: {} });
    } else if (frame.method === "session/resume") {
      this.reply(frame.id, {});
    } else if (frame.method === "session/prompt") {
      const reply = this.onPrompt?.(params) ?? "hold";
      if (reply === "hold") this.heldPrompts.push(frame.id);
      else this.settle(frame.id, reply);
    } else if (frame.method === "_zcode/queue/get") {
      this.reply(frame.id, { view: this.gets.length > 0 ? this.gets.shift() : null });
    } else if (frame.method.startsWith("_zcode/queue/")) {
      const reply = this.commands[frame.method]?.(params) ?? { ack: { status: "accepted" }, view: null };
      if (reply === "hold") this.heldCommands.push(frame.id);
      else if ("error" in reply) this.settle(frame.id, reply);
      else this.settle(frame.id, { result: reply });
    }
  }

  /** A `session/update` notification addressed to `sessionId`. */
  update(sessionId: string, update: SessionUpdate): void {
    this.onmessage?.({
      data: JSON.stringify({ jsonrpc: "2.0", method: "session/update", params: { sessionId, update } }),
    });
  }
  /** The bridge's `_zcode/queue_changed`: the view, with the session id. */
  pushQueue(sessionId: string, v: unknown): void {
    this.onmessage?.({
      data: JSON.stringify({ jsonrpc: "2.0", method: "_zcode/queue_changed", params: { sessionId, ...v } }),
    });
  }
  /** Answer the prompt held longest, the way the bridge answers at insertion. */
  answerPrompt(reply: PromptReply): void {
    const id = this.heldPrompts.shift();
    if (id !== undefined) this.settle(id, reply);
  }
  /** Answer the queue commands still open with a plain acceptance. */
  settleCommands(): void {
    for (const id of this.heldCommands.splice(0)) {
      this.reply(id, { ack: { status: "accepted" }, view: null });
    }
  }
  sent(method: string): { method: string; params: Record<string, unknown> }[] {
    return [...this.requests, ...this.notifications].filter((f) => f.method === method);
  }
  last(method: string): Record<string, unknown> {
    return this.sent(method).at(-1)!.params;
  }

  private settle(id: number, reply: { result: unknown } | { error: { code: number; message: string; data?: unknown } }): void {
    this.onmessage?.({ data: JSON.stringify({ jsonrpc: "2.0", id, ...reply }) });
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
      ? JSON.stringify([{ id: "inst1", workspace: "/w", sessions: [{ sessionId: SID, updatedAt: 1 }] }])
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
  useAppStore.getState().connectToHub({ hubUrl: "http://hub/", token: "t" });
  useAppStore.setState({
    instances: [{ id: "inst1", workspace: "/w", sessions: [{ sessionId: SID, updatedAt: 1 }] }],
    pendingPrompts: {},
    sendingPrompts: {},
  });
  void useAppStore.getState().connectInstance("inst1");
  await vi.waitFor(() => expect(useAppStore.getState().connState).toBe("open"));
  await vi.waitFor(() => expect(useAppStore.getState().activeSessionId).toBe(SID));
  // The attach's queue read lands with the load.
  await vi.waitFor(() => expect(FakeWebSocket.current!.sent("_zcode/queue/get")).toHaveLength(1));
  return useAppStore;
}

type Store = Awaited<ReturnType<typeof connectedStore>>;
const viewOf = (store: Store) => store.getState().serverQueues[SID];
const itemsOf = (store: Store) => viewOf(store)?.queue.items ?? [];
const userBubbles = (store: Store) => store.getState().messages.filter((m) => m.role === "user");
const sendingTexts = (store: Store) =>
  (store.getState().sendingPrompts[SID] ?? []).map((p) => p.draft.text);
/** The bridge's answers at insertion: the input started a turn / joined the queue. */
const STARTED = (id: string): PromptReply => ({
  result: { messageId: id, _meta: { zcode: { delivery: "started" } } },
});
const QUEUED = (id: string, queueItemId: string): PromptReply => ({
  result: { messageId: id, _meta: { zcode: { delivery: "queued", queueItemId } } },
});

/** Freeze q1 for this editor and load it (upstream's composer edit mode). */
async function startEdit(store: Store, ws: FakeWebSocket, id = "q1", text = "draft one") {
  ws.pushQueue(SID, view([item(id, text), item("q2", "two")]));
  ws.commands["_zcode/queue/lockEdit"] = (p) => ({
    ack: { status: "accepted" },
    view: view([
      item(id, text, { editLock: { editorId: p.editorId, clientId: "zcode-acp-server" } }),
      item("q2", "two"),
    ]),
  });
  await store.getState().startQueueEdit(SID, id);
  return ws.last("_zcode/queue/lockEdit").editorId as string;
}

test("an attach reads the queue; a push that says the same thing keeps the stored view", async () => {
  const v = view([item("q1", "one")], { followupMode: "guide" });
  FakeWebSocket.getViews.push(v);
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  expect(ws.last("_zcode/queue/get")).toEqual({ sessionId: SID });
  expect(viewOf(store)).toEqual(parseQueueView(v));

  ws.pushQueue(SID, paused([item("q1", "one")]));
  expect(viewOf(store)).toEqual(parseQueueView(paused([item("q1", "one")])));
  const stored = viewOf(store);
  // Upstream re-sends the whole view on every control patch during a turn.
  ws.pushQueue(SID, { ...paused([item("q1", "one")]), control: { phase: "running" }, revision: 40 });
  expect(viewOf(store)).toBe(stored);
});

test("text sent during a running turn goes to the server and is listed by its queue", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  let calls = 0;
  ws.onPrompt = () => {
    calls += 1;
    return calls === 1
      ? "hold"
      : { result: { messageId: "uprompt_c2", _meta: { zcode: { delivery: "queued", queueItemId: "queue_c2" } } } };
  };
  void store.getState().sendPrompt("A");
  await vi.waitFor(() => expect(store.getState().isRunning).toBe(true));
  await store.getState().sendPrompt("B");
  const prompts = ws.sent("session/prompt");
  expect(prompts).toHaveLength(2);
  // No delivery hint: the session's follow-up mode decides upstream.
  expect(prompts[1]!.params).toEqual({ sessionId: SID, prompt: [{ type: "text", text: "B" }] });
  expect(store.getState().pendingPrompts[SID]).toBeUndefined();
  // The bridge lists it; the optimistic bubble gave way to the queue item.
  ws.pushQueue(SID, view([item("queue_c2", "B")], { inputRouting: { mode: "enqueue" } }));
  expect(itemsOf(store).map((i) => i.text)).toEqual(["B"]);
  expect(userBubbles(store)).toHaveLength(1);
});

// A prompt behind a running turn is placed by the bridge, not by us: painted
// on send it showed in the transcript AND in the queue until the answer
// retracted the bubble. It waits as a sending row instead.

test("a prompt behind a running turn stays out of the transcript until its answer places it", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  // A turn this client did not start is running.
  store.setState({ isRunning: true });
  ws.onPrompt = () => "hold";
  void store.getState().sendPrompt("later");
  await vi.waitFor(() => expect(sendingTexts(store)).toEqual(["later"]));
  expect(userBubbles(store)).toHaveLength(0);

  // The relay lists the input BEFORE it answers (its queue push precedes the
  // prompt response) — still no bubble: the queue row shows it.
  ws.pushQueue(SID, view([item("queue_l", "later")], { inputRouting: { mode: "enqueue" } }));
  expect(userBubbles(store)).toHaveLength(0);

  // Answered `queued`: the queue owns it now.
  ws.answerPrompt(QUEUED("uprompt_l", "queue_l"));
  await vi.waitFor(() => expect(store.getState().sendingPrompts[SID]).toBeUndefined());
  expect(userBubbles(store)).toHaveLength(0);
  expect(itemsOf(store).map((i) => i.text)).toEqual(["later"]);

  // The routing alone decides it too: the view says new input is queued.
  void store.getState().sendPrompt("routed");
  await vi.waitFor(() => expect(sendingTexts(store)).toEqual(["routed"]));
  expect(userBubbles(store)).toHaveLength(0);
  ws.answerPrompt({
    result: { messageId: "uprompt_r", _meta: { zcode: { delivery: "guided" } } },
  });
  await vi.waitFor(() => expect(store.getState().sendingPrompts[SID]).toBeUndefined());
  expect(userBubbles(store)).toHaveLength(0);
});

test("a prompt behind a running turn paints under the backend's id once its answer says it started", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  store.setState({ isRunning: true });
  ws.onPrompt = () => "hold";
  void store.getState().sendPrompt("now");
  await vi.waitFor(() => expect(sendingTexts(store)).toEqual(["now"]));
  ws.answerPrompt(STARTED("uprompt_p"));
  await vi.waitFor(() => expect(userBubbles(store)).toHaveLength(1));
  expect(userBubbles(store)[0]).toMatchObject({
    id: "uprompt_p",
    mid: "uprompt_p",
    parts: [{ type: "text", text: "now" }],
  });
  expect(store.getState().sendingPrompts[SID]).toBeUndefined();
});

test("an echo that opens the message before the answer leaves one bubble", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  store.setState({ isRunning: true });
  ws.onPrompt = () => "hold";
  void store.getState().sendPrompt("now");
  await vi.waitFor(() => expect(sendingTexts(store)).toEqual(["now"]));
  // The turn starts and the bridge announces the message; its answer is
  // still out.
  ws.update(SID, {
    sessionUpdate: "user_message",
    messageId: "uprompt_p",
    content: [{ type: "text", text: "now" }],
  });
  await vi.waitFor(() => expect(userBubbles(store)).toHaveLength(1));
  ws.answerPrompt(STARTED("uprompt_p"));
  await vi.waitFor(() => expect(store.getState().sendingPrompts[SID]).toBeUndefined());
  await new Promise((r) => setTimeout(r, 200));
  expect(userBubbles(store)).toHaveLength(1);
});

test("a prompt behind a running turn that the server rejects goes back to the outbox", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  store.setState({ isRunning: true });
  ws.onPrompt = () => ({ error: rejected("guard.promptWhileCompacting") });
  await store.getState().sendPrompt("keep me");
  expect(store.getState().pendingPrompts[SID]?.map((d) => d.text)).toEqual(["keep me"]);
  expect(store.getState().sendingPrompts[SID]).toBeUndefined();
  expect(userBubbles(store)).toHaveLength(0);
});

test("leaving the session drops its sending rows, and a late answer paints nothing", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  store.setState({ isRunning: true });
  ws.onPrompt = () => "hold";
  void store.getState().sendPrompt("gone");
  await vi.waitFor(() => expect(sendingTexts(store)).toEqual(["gone"]));
  store.getState().closeSession();
  expect(store.getState().sendingPrompts[SID]).toBeUndefined();
  ws.answerPrompt(STARTED("uprompt_g"));
  await new Promise((r) => setTimeout(r, 50));
  expect(store.getState().messages).toHaveLength(0);
});

test("an image draft waits in the outbox while the turn runs and goes out once the session is free", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  // A turn this client did not start is running.
  store.setState({ isRunning: true });
  ws.onPrompt = () => ({ result: { messageId: "uprompt_1", _meta: { zcode: { delivery: "queued" } } } });
  await store.getState().sendPrompt("look", [IMAGE]);
  void store.getState().sendPrompt("and this");
  await vi.waitFor(() => expect(ws.sent("session/prompt")).toHaveLength(1));
  expect(store.getState().pendingPrompts[SID]?.map((d) => d.text)).toEqual(["look"]);
  expect(JSON.stringify(ws.sent("session/prompt")[0]!.params.prompt)).toContain("and this");

  // The turn ends on the idle snapshot: the image draft follows on the
  // path that can carry it.
  ws.onPrompt = () => "hold";
  ws.update(SID, { sessionUpdate: "state_update", state: "idle" });
  await vi.waitFor(() => expect(ws.sent("session/prompt")).toHaveLength(2));
  expect(ws.sent("session/prompt")[1]!.params.prompt).toEqual([
    { type: "text", text: "look" },
    { type: "image", data: IMAGE.data, mimeType: IMAGE.mimeType },
  ]);
  expect(store.getState().pendingPrompts[SID]).toBeUndefined();
});

test("a draft the busy path cannot carry waits in the outbox, without an error", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  ws.onPrompt = () => ({
    error: {
      code: -32603,
      message: "attachments cannot be queued or preempt",
      data: { type: "zcode_prompt_failed", reasonCode: "attachmentsNotQueued" },
    },
  });
  await store.getState().sendPrompt("look", [IMAGE]);
  expect(store.getState().pendingPrompts[SID]).toEqual([{ text: "look", images: [IMAGE] }]);
  expect(store.getState().notice).toBeNull();
  expect(store.getState().isRunning).toBe(false);
  expect(store.getState().messages).toHaveLength(0);
});

test("force-send of a waiting text draft preempts through the server instead of cancelling by hand", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  // The draft parks while history is still replaying.
  store.setState({ loadingSession: true });
  await store.getState().sendPrompt("now");
  store.setState({ loadingSession: false, isRunning: true });
  store.getState().forceSendPending(0);
  await vi.waitFor(() => expect(ws.sent("session/prompt")).toHaveLength(1));
  expect(ws.sent("session/prompt")[0]!.params).toEqual({
    sessionId: SID,
    prompt: [{ type: "text", text: "now" }],
    _meta: { zcode: { requestedDelivery: "startNow" } },
  });
  expect(ws.notifications.map((n) => n.method)).not.toContain("session/cancel");
  expect(store.getState().pendingPrompts[SID]).toBeUndefined();
});

test("with nothing of ours waiting, send-now promotes the server queue's first free item", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  ws.pushQueue(
    SID,
    view([
      item("q0", "frozen", { editLock: { editorId: "other", clientId: "c" } }),
      item("q1", "first"),
      item("q2", "second"),
    ]),
  );
  store.getState().forceSendPending();
  expect(ws.sent("_zcode/queue/sendNow").map((r) => r.params)).toEqual([
    { sessionId: SID, queueItemId: "q1" },
  ]);
});

test("with nothing of ours waiting, a send-now upstream refuses says so instead of staying silent", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  // The relay's queue never preempts a running turn.
  ws.pushQueue(
    SID,
    view([item("q1", "first")], {
      availability: { sendQueuedNow: { allowed: false, reasonCode: "guard.queuePromotionBusy" } },
    }),
  );
  store.getState().forceSendPending();
  expect(ws.sent("_zcode/queue/sendNow")).toHaveLength(0);
  expect(store.getState().notice).toBe("notice.queuePromotionBusy");
});

test("a paused queue asks before sending, and the choice is made against the queue it showed", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  ws.onPrompt = () => "hold";
  ws.pushQueue(SID, paused([item("q1", "one"), item("q2", "two")]));
  await store.getState().sendPrompt("urgent");
  expect(ws.sent("session/prompt")).toHaveLength(0);
  expect(store.getState().heldChoice).toEqual({
    sessionId: SID,
    draft: { text: "urgent", images: [] },
    queueItemIds: ["q1", "q2"],
  });
  // Cancel drops the draft; the queue is untouched.
  await store.getState().answerHeldChoice("cancel");
  expect(store.getState().heldChoice).toBeNull();
  expect(ws.sent("session/prompt")).toHaveLength(0);
  expect(ws.sent("_zcode/queue/delete")).toHaveLength(0);

  // Asked again, kept: the disposition rides with the queue the choice showed.
  await store.getState().sendPrompt("urgent");
  void store.getState().answerHeldChoice("keepQueueAndSend");
  expect(ws.sent("session/prompt")[0]!.params._meta).toEqual({
    zcode: { heldQueueDisposition: "keepQueueAndSend", expectedHeldQueueItemIds: ["q1", "q2"] },
  });
  expect(store.getState().heldChoice).toBeNull();
});

test("a choice the queue outlived is asked again, against what is queued now", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  ws.pushQueue(SID, paused([item("q1", "one")]));
  ws.onPrompt = () => ({ error: rejected("guard.heldQueueConfirmationStale") });
  await store.getState().sendPrompt("urgent");
  // Another device queued one while the question was open.
  ws.pushQueue(SID, paused([item("q1", "one"), item("q2", "two")]));
  await store.getState().answerHeldChoice("keepQueueAndSend");
  expect(store.getState().notice).toBe("notice.heldQueueChanged");
  expect(store.getState().heldChoice).toEqual({
    sessionId: SID,
    draft: { text: "urgent", images: [] },
    queueItemIds: ["q1", "q2"],
  });
});

test("the queue actions speak upstream's commands and adopt the view each answer carries", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  ws.pushQueue(SID, view([item("q1"), item("q2"), item("q3")]));

  ws.commands["_zcode/queue/delete"] = () => ({ ack: { status: "accepted" }, view: view([item("q2"), item("q3")]) });
  await store.getState().queueDelete(SID, "q1");
  expect(ws.last("_zcode/queue/delete")).toEqual({ sessionId: SID, queueItemId: "q1" });
  expect(itemsOf(store).map((i) => i.queueItemId)).toEqual(["q2", "q3"]);

  // A command still open shows its item busy.
  ws.commands["_zcode/queue/sendNow"] = () => "hold";
  const inflight = store.getState().queueSendNow(SID, "q3");
  expect(ws.last("_zcode/queue/sendNow")).toEqual({ sessionId: SID, queueItemId: "q3" });
  expect(store.getState().queueBusy).toEqual({ q3: true });
  ws.settleCommands();
  await inflight;
  expect(store.getState().queueBusy).toEqual({});

  ws.commands["_zcode/queue/reorder"] = () => ({ ack: { status: "accepted" }, view: null });
  await store.getState().queueReorder(SID, "q3", -1);
  expect(ws.last("_zcode/queue/reorder")).toEqual({ sessionId: SID, queueItemId: "q3", beforeQueueItemId: "q2" });
  await store.getState().queueReorder(SID, "q2", 1);
  expect(ws.last("_zcode/queue/reorder")).toEqual({ sessionId: SID, queueItemId: "q2", beforeQueueItemId: null });
  // Nothing to send for an item already at an edge, or not in the queue.
  const reorders = ws.sent("_zcode/queue/reorder").length;
  await store.getState().queueReorder(SID, "q2", -1);
  await store.getState().queueReorder(SID, "q9", 1);
  expect(ws.sent("_zcode/queue/reorder")).toHaveLength(reorders);

  await store.getState().queueSetAutoDrain(SID, false);
  expect(ws.last("_zcode/queue/setAutoDrain")).toEqual({ sessionId: SID, autoDrain: false });
  await store.getState().queueSetFollowupMode(SID, "guide");
  expect(ws.last("_zcode/queue/setMode")).toEqual({ sessionId: SID, mode: "guide" });
});

test("a rejected queue command re-reads the queue and names upstream's reason — a no-op names none", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  ws.pushQueue(SID, view([item("q1")]));
  ws.commands["_zcode/queue/delete"] = () => ({ error: rejected("guard.queueItemEditLocked") });
  await store.getState().queueDelete(SID, "q1");
  expect(store.getState().notice).toBe("notice.queueItemLocked");
  // The queue is re-read: another client may have moved it under the command.
  expect(ws.sent("_zcode/queue/get")).toHaveLength(2);
  expect(ws.last("_zcode/queue/get")).toEqual({ sessionId: SID });

  ws.commands["_zcode/queue/delete"] = () => ({ error: rejected("queue.itemMissing") });
  await store.getState().queueDelete(SID, "q1");
  // An item already gone is the state the command asked for.
  expect(store.getState().notice).toBe("notice.queueItemLocked");
});

test("upstream's availability has the final say on send-now and the follow-up mode", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  ws.pushQueue(
    SID,
    view([item("q1")], {
      availability: {
        sendQueuedNow: { allowed: false, reasonCode: "guard.x" },
        setFollowupMode: { allowed: false, reasonCode: "guard.y" },
      },
    }),
  );
  await store.getState().queueSendNow(SID, "q1");
  await store.getState().queueSetFollowupMode(SID, "guide");
  expect(ws.sent("_zcode/queue/sendNow")).toHaveLength(0);
  expect(ws.sent("_zcode/queue/setMode")).toHaveLength(0);
});

test("a queued item is rewritten in place: frozen, loaded into the composer, saved by the next send", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  const editorId = await startEdit(store, ws);
  expect(typeof editorId).toBe("string");
  expect(ws.last("_zcode/queue/lockEdit")).toEqual({ sessionId: SID, queueItemId: "q1", editorId });
  expect(store.getState().queueEditing).toEqual({
    sessionId: SID,
    queueItemId: "q1",
    phase: "editing",
    lockSeen: true,
  });
  expect(store.getState().composerPrefill?.text).toBe("draft one");

  ws.commands["_zcode/queue/edit"] = () => ({
    ack: { status: "accepted" },
    view: view([item("q1", "rewritten"), item("q2", "two")]),
  });
  await store.getState().sendPrompt("rewritten");
  // An edit, not a prompt.
  expect(ws.sent("session/prompt")).toHaveLength(0);
  expect(ws.last("_zcode/queue/edit")).toEqual({
    sessionId: SID,
    queueItemId: "q1",
    newText: "rewritten",
    editorId,
  });
  expect(store.getState().queueEditing).toBeNull();
  expect(itemsOf(store).map((i) => i.text)).toEqual(["rewritten", "two"]);
});

test("cancelling the edit hands the item back unfrozen", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  await startEdit(store, ws);
  store.getState().cancelQueueEdit();
  expect(store.getState().queueEditing).toBeNull();
  expect(ws.last("_zcode/queue/releaseEdit")).toEqual({ sessionId: SID, queueItemId: "q1" });
});

test("leaving the session hands an item being rewritten back unfrozen", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  await startEdit(store, ws);
  store.getState().closeSession();
  expect(store.getState().queueEditing).toBeNull();
  expect(ws.last("_zcode/queue/releaseEdit")).toEqual({ sessionId: SID, queueItemId: "q1" });
  expect(store.getState().serverQueues[SID]).toBeUndefined();
});

test("a target that left the queue turns the send into a new message", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  await startEdit(store, ws);
  // It was sent from another device meanwhile.
  ws.pushQueue(SID, view([item("q2", "two")]));
  ws.onPrompt = () => "hold";
  void store.getState().sendPrompt("rewritten");
  await vi.waitFor(() => expect(ws.sent("session/prompt")).toHaveLength(1));
  expect(ws.sent("session/prompt")[0]!.params.prompt).toEqual([{ type: "text", text: "rewritten" }]);
  expect(ws.sent("_zcode/queue/edit")).toHaveLength(0);
  expect(store.getState().queueEditing).toBeNull();
});

test("an edit refused for a passing reason stays open with its text back in the composer", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  await startEdit(store, ws);
  ws.commands["_zcode/queue/edit"] = () => ({ error: rejected("proto.staleRevision") });
  await store.getState().sendPrompt("rewritten");
  expect(store.getState().queueEditing).toEqual({
    sessionId: SID,
    queueItemId: "q1",
    phase: "editing",
    lockSeen: true,
  });
  expect(store.getState().composerPrefill?.text).toBe("rewritten");
  expect(store.getState().notice).toBe("notice.queueStale");
  expect(ws.sent("session/prompt")).toHaveLength(0);
});

test("an edit whose lock another device released goes out as a new message", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  await startEdit(store, ws);
  ws.commands["_zcode/queue/edit"] = () => ({ error: rejected("guard.queueEditLockLost") });
  ws.onPrompt = () => "hold";
  void store.getState().sendPrompt("rewritten");
  await vi.waitFor(() => expect(ws.sent("session/prompt")).toHaveLength(1));
  expect(store.getState().queueEditing).toBeNull();
});

test("a lock this editor left behind is released once a view shows it — another editor's is not", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  const editorId = await startEdit(store, ws);
  store.getState().cancelQueueEdit();
  // The app died mid-edit in an earlier life; upstream kept the lock.
  const before = ws.sent("_zcode/queue/releaseEdit").length;
  ws.pushQueue(SID, view([item("q1", "one", { editLock: { editorId, clientId: "c" } })]));
  expect(ws.sent("_zcode/queue/releaseEdit").slice(before)).toHaveLength(1);
  expect(ws.last("_zcode/queue/releaseEdit")).toEqual({ sessionId: SID, queueItemId: "q1" });
  // The view after the release shows no lock of ours: nothing more to do.
  ws.pushQueue(SID, view([item("q1", "one")]));
  expect(ws.sent("_zcode/queue/releaseEdit")).toHaveLength(before + 1);
  // Someone else's lock is theirs.
  ws.pushQueue(SID, view([item("q1", "one", { editLock: { editorId: "other", clientId: "c" } })]));
  expect(ws.sent("_zcode/queue/releaseEdit")).toHaveLength(before + 1);
});

test("an item frozen by another device offers release, not an edit; nor does a queued /compact", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  ws.pushQueue(SID, view([item("q1", "one", { editLock: { editorId: "other", clientId: "c" } })]));
  await store.getState().startQueueEdit(SID, "q1");
  expect(ws.sent("_zcode/queue/lockEdit")).toHaveLength(0);
  await store.getState().queueReleaseEdit(SID, "q1");
  expect(ws.last("_zcode/queue/releaseEdit")).toEqual({ sessionId: SID, queueItemId: "q1" });

  ws.pushQueue(SID, view([item("q1", "/compact", { kind: "compact" })]));
  await store.getState().startQueueEdit(SID, "q1");
  expect(ws.sent("_zcode/queue/lockEdit")).toHaveLength(0);
});
