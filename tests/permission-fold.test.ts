// @vitest-environment node
// A V2 permission request is self-contained: `subject.toolCall` is the call
// being approved. The store folds it into the transcript BEFORE opening the
// sheet, so the card and the sheet describe the same call even when the live
// tool_call_update is still in the 120ms batch or never reached this client.
import { afterAll, beforeAll, expect, test, vi } from "vitest";
import type { ToolCallPart } from "../src/lib/types";

const SID = "sess_1";

interface Frame {
  jsonrpc: "2.0";
  id?: number;
  method?: string;
  params?: Record<string, unknown>;
  result?: unknown;
}

// Minimal WS double: OPEN from birth, answers initialize/session/resume,
// records what the client sends, pushes server frames on demand.
class FakeWebSocket {
  static OPEN = 1;
  static current: FakeWebSocket | null = null;
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  sent: Frame[] = [];

  constructor(_url: string) {
    FakeWebSocket.current = this;
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    this.sent.push(frame);
    if (frame.method === "initialize") {
      this.reply(frame.id, { protocolVersion: 2, capabilities: {} });
    } else if (frame.method === "session/resume") {
      this.reply(frame.id, {});
    }
  }

  server(frame: Frame): void {
    this.onmessage?.({ data: JSON.stringify(frame) });
  }

  /** A `session/update` notification for the session. */
  update(update: Record<string, unknown>): void {
    this.server({ jsonrpc: "2.0", method: "session/update", params: { sessionId: SID, update } });
  }

  /** The bridge's permission ask about `toolCall`, with its options. */
  ask(
    id: number,
    toolCall: Record<string, unknown> | null,
    extra: Record<string, unknown> = {},
  ): void {
    this.server({
      jsonrpc: "2.0",
      id,
      method: "session/request_permission",
      params: {
        sessionId: SID,
        title: "Permission required",
        ...(toolCall ? { subject: { type: "tool_call", toolCall } } : {}),
        options: [
          { optionId: "allow_once", name: "Allow once", kind: "allow_once" },
          { optionId: "reject", name: "Reject", kind: "reject_once" },
        ],
        ...extra,
      },
    });
  }

  close(): void {
    this.readyState = 3;
  }

  private reply(id: number | undefined, result: unknown): void {
    this.onmessage?.({ data: JSON.stringify({ jsonrpc: "2.0", id, result }) });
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
      ? JSON.stringify([
          { id: "inst1", workspace: "/w", sessions: [{ sessionId: SID, updatedAt: 1 }] },
        ])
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
  // Skip the discovery wait: seed the row (the fs-revive suite does the same).
  useAppStore.setState({
    instances: [{ id: "inst1", workspace: "/w", sessions: [{ sessionId: SID, updatedAt: 1 }] }],
    pendingPrompts: {},
  });
  void useAppStore.getState().connectInstance("inst1");
  await vi.waitFor(() => expect(useAppStore.getState().connState).toBe("open"));
  await vi.waitFor(() => expect(useAppStore.getState().activeSessionId).toBe(SID));
  // The attach's resume settles its replay before the transcript is live.
  await vi.waitFor(() => expect(useAppStore.getState().loadingSession).toBe(false));
  return useAppStore;
}

type Store = Awaited<ReturnType<typeof connectedStore>>;

function cards(store: Store): ToolCallPart[] {
  return store
    .getState()
    .messages.flatMap((m) => m.parts)
    .filter((p): p is ToolCallPart => p.type === "tool-call");
}

test("the request's tool call is the card at once; the live update then refines that same card", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;

  // The ask arrives first — the bridge's own tool_call_update is still in
  // its batch (or was missed on the way here).
  ws.ask(7, {
    toolCallId: "call_1",
    title: "Bash: npm test",
    rawInput: { command: "npm test" },
    content: [{ type: "content", content: { type: "text", text: "npm test" } }],
  });
  // Synchronous, before any timer: no batch has run.
  expect(cards(store)).toMatchObject([
    {
      toolCallId: "call_1",
      toolName: "Bash: npm test",
      status: "pending",
      detail: "npm test",
      rawInput: '{\n  "command": "npm test"\n}',
    },
  ]);
  // The sheet asks about that card, not about a nameless input.
  expect(store.getState().permissions[SID]?.context).toMatchObject({
    toolCallId: "call_1",
    toolName: "Bash: npm test",
    detail: "npm test",
  });

  // The live card lands with the batch: the SAME card, now with its identity.
  ws.update({
    sessionUpdate: "tool_call_update",
    toolCallId: "call_1",
    title: "Tool permission: Bash",
    name: "Bash",
    kind: "execute",
    status: "pending",
  });
  await vi.waitFor(() => expect(cards(store)[0]?.rawName).toBe("Bash"));
  expect(cards(store)).toHaveLength(1);
  expect(cards(store)[0]).toMatchObject({ kind: "execute", status: "pending", detail: "npm test" });

  // Answering selects the option on the wire.
  store.getState().answerPermission(7, "allow_once");
  expect(ws.sent.at(-1)).toMatchObject({
    id: 7,
    result: { outcome: { outcome: "selected", optionId: "allow_once" } },
  });
  expect(store.getState().permissions[SID]).toBeUndefined();
});

test("a card the stream already drew stays the stream's: the subject does not rewrite it", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;

  // ExitPlanMode: the card carries the plan as markdown, the request carries
  // the same plan wrapped in pretty-printed JSON — the card must keep its own.
  ws.update({
    sessionUpdate: "tool_call_update",
    toolCallId: "plan_1",
    title: "Plan ready",
    name: "ExitPlanMode",
    kind: "switch_mode",
    status: "pending",
    content: [{ type: "content", content: { type: "text", text: "## Plan\n- step one" } }],
  });
  await vi.waitFor(() => expect(cards(store)[0]?.detail).toContain("## Plan"));

  ws.ask(8, {
    toolCallId: "plan_1",
    title: "ExitPlanMode",
    rawInput: { plan: "## Plan\n- step one" },
    content: [{ type: "content", content: { type: "text", text: '{\n  "plan": "## Plan\\n- step one"\n}' } }],
  });
  expect(cards(store)).toHaveLength(1);
  expect(cards(store)[0]).toMatchObject({
    detail: "## Plan\n- step one",
    rawName: "ExitPlanMode",
    kind: "switch_mode",
  });
  // The sheet reads the plan off the card too.
  expect(store.getState().permissions[SID]?.context).toMatchObject({
    plan: "## Plan\n- step one",
    kind: "switch_mode",
  });

  ws.server({ jsonrpc: "2.0", method: "$/cancel_request", params: { requestId: 8 } });
  expect(store.getState().permissions[SID]).toBeUndefined();
});

test("another session's ask, or one during a replay, leaves this transcript alone", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;

  ws.ask(9, { toolCallId: "call_9" }, { sessionId: "sess_other" });
  expect(cards(store)).toHaveLength(0);
  // The ask is still parked for its own session, described by the wire alone.
  expect(store.getState().permissions["sess_other"]).toMatchObject({
    requestId: 9,
    context: { toolCallId: "call_9" },
  });

  // A replay rebuilds the transcript; its held updates build the card after.
  store.setState({ loadingSession: true });
  ws.ask(10, { toolCallId: "call_10", title: "Bash: ls" });
  expect(cards(store)).toHaveLength(0);
  expect(store.getState().permissions[SID]?.context).toMatchObject({ title: "Bash: ls" });
  store.setState({ loadingSession: false });
});

test("an ask with no tool-call subject opens with its options only", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;

  ws.ask(11, null);
  expect(cards(store)).toHaveLength(0);
  expect(store.getState().permissions[SID]).toMatchObject({ requestId: 11 });
  expect(store.getState().permissions[SID]?.context).toBeUndefined();
  expect(store.getState().permissions[SID]?.options).toHaveLength(2);

  // A subject of another type is not a tool call either.
  ws.ask(12, null, { subject: { type: "command", command: "make" } });
  expect(cards(store)).toHaveLength(0);
  expect(store.getState().permissions[SID]?.context).toBeUndefined();
});
