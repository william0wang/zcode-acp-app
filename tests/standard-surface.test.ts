// @vitest-environment node
// The ACP 2.16.0 standard surface over the V2 connection: quota/status pools,
// session/set_title, foreground terminal frames, per-turn token summing and
// the cumulativeUsage snapshot. Each case drives the real store through a
// minimal fake bridge and asserts on the store state.
import { afterAll, beforeAll, beforeEach, expect, test, vi } from "vitest";
import type { SessionUpdate } from "../src/lib/types";

interface Frame {
  jsonrpc: "2.0";
  method?: string;
  id?: number;
  params?: Record<string, unknown>;
  result?: unknown;
  error?: { code: number; message: string };
}

const SID = "sess_1";
const b64 = (s: string) => Buffer.from(s, "utf8").toString("base64");

class FakeWebSocket {
  static OPEN = 1;
  static current: FakeWebSocket | null = null;
  static capabilities: Record<string, unknown> = {};
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  requests: Array<{ id?: number; method?: string; params?: Record<string, unknown> }> = [];
  private handlers = new Map<string, (frame: Frame) => unknown>();

  constructor(_url: string) {
    FakeWebSocket.current = this;
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    this.requests.push(frame);
    if (frame.method === "initialize") {
      this.reply(frame.id, {
        protocolVersion: 2,
        capabilities: FakeWebSocket.capabilities,
      });
      return;
    }
    if (frame.method === "session/resume") {
      this.reply(frame.id, {});
      return;
    }
    const handler = frame.method ? this.handlers.get(frame.method) : undefined;
    if (handler) {
      const out = handler(frame) as { result?: unknown; error?: Frame["error"] } | undefined;
      if (out?.error) {
        this.onmessage?.({
          data: JSON.stringify({ jsonrpc: "2.0", id: frame.id, error: out.error }),
        });
      } else if (out) {
        this.reply(frame.id, out.result ?? {});
      }
    }
  }

  /** Script one request method's answer. */
  on(method: string, handler: (frame: Frame) => { result?: unknown; error?: Frame["error"] }): void {
    this.handlers.set(method, handler);
  }

  update(sessionId: string, update: SessionUpdate): void {
    this.onmessage?.({
      data: JSON.stringify({
        jsonrpc: "2.0",
        method: "session/update",
        params: { sessionId, update },
      }),
    });
  }

  last(method: string): Frame | undefined {
    return [...this.requests].reverse().find((f) => f.method === method);
  }

  private reply(id: number | undefined, result: unknown): void {
    this.onmessage?.({ data: JSON.stringify({ jsonrpc: "2.0", id, result }) });
  }

  close(): void {
    this.readyState = 3;
  }
}

let fetches: string[] = [];

beforeAll(() => {
  (globalThis as Record<string, unknown>).WebSocket = FakeWebSocket;
});

beforeEach(() => {
  fetches = [];
  FakeWebSocket.current = null;
  FakeWebSocket.capabilities = {};
  const backing = new Map<string, string>();
  (globalThis as Record<string, unknown>).localStorage = {
    getItem: (k: string) => backing.get(k) ?? null,
    setItem: (k: string, v: string) => void backing.set(k, String(v)),
    removeItem: (k: string) => void backing.delete(k),
    clear: () => void backing.clear(),
  };
  (globalThis as Record<string, unknown>).fetch = async (input: unknown) => {
    const url = String(input);
    fetches.push(url);
    const body = url.includes("/api/instances")
      ? JSON.stringify([
          {
            id: "inst1",
            workspace: "/w",
            sessions: [{ sessionId: SID, updatedAt: 1 }],
          },
        ])
      : "{}";
    return new Response(body, {
      status: 200,
      headers: { "Content-Type": "application/json" },
    });
  };
});

afterAll(() => {
  void import("../src/store/appStore").then((m) =>
    m.useAppStore.getState().disconnectHub(),
  );
});

async function connectedStore(capabilities: Record<string, unknown> = {}) {
  FakeWebSocket.capabilities = capabilities;
  const { useAppStore } = await import("../src/store/appStore");
  useAppStore.getState().disconnectHub();
  useAppStore.getState().connectToHub({ hubUrl: "http://hub/", token: "t" });
  useAppStore.setState({
    instances: [
      { id: "inst1", workspace: "/w", sessions: [{ sessionId: SID, updatedAt: 1 }] },
    ],
  });
  void useAppStore.getState().connectInstance("inst1");
  await vi.waitFor(() => expect(useAppStore.getState().connState).toBe("open"));
  await vi.waitFor(() => expect(useAppStore.getState().activeSessionId).toBe(SID));
  return useAppStore;
}

test("quota/status pools fill the store on a quota-capable V2 connection without the REST route", async () => {
  const store = await connectedStore({ quota: {} });
  const ws = FakeWebSocket.current!;
  ws.on("quota/status", () => ({
    result: {
      pools: [
        {
          poolId: "glm",
          label: "GLM Coding Plan",
          description: "pro",
          state: "available",
          meters: [
            {
              meterId: "token_5h",
              label: "5h",
              usedPercent: 12.5,
              used: 125,
              limit: 1000,
              unit: "tokens",
              window: "PT5H",
              resetsAt: "2026-12-24T10:00:00.000Z",
              status: "ok",
            },
          ],
        },
        {
          poolId: "opencode",
          label: "Opencode Go",
          state: "unavailable",
          description: "sign in required",
          meters: [],
        },
      ],
      _meta: { zcode: { usageStats: { glm: { kind: "success", level: "pro", items: [] }, opencode: { kind: "unavailable" } } } },
    },
  }));

  fetches = [];
  await store.getState().refreshUsageStats();

  expect(ws.last("quota/status")?.params).toEqual({});
  const state = store.getState();
  expect(state.quotaPools).toHaveLength(2);
  expect(state.quotaPools?.[0]).toMatchObject({
    poolId: "glm",
    label: "GLM Coding Plan",
    description: "pro",
    state: "available",
    meters: [
      {
        meterId: "token_5h",
        label: "5h",
        usedPercent: 12.5,
        used: 125,
        limit: 1000,
        unit: "tokens",
        window: "PT5H",
        resetsAt: "2026-12-24T10:00:00.000Z",
        status: "ok",
      },
    ],
  });
  expect(state.quotaPools?.[1]).toMatchObject({
    poolId: "opencode",
    state: "unavailable",
    description: "sign in required",
    meters: [],
  });
  // `_meta.zcode.usageStats` is the private form of values the standard
  // carries: the standard lane does not read it.
  expect(state.usageStats).toBeNull();
  expect(state.quotaUnavailable).toBe(false);
  expect(
    fetches.some((u) => /\/api\/quota(?:\?|$)/.test(u)),
  ).toBe(false);
});

test("the quota/status snapshot is read alone: no pools array reads as none and _meta is never consulted", async () => {
  const store = await connectedStore({ quota: {} });
  const ws = FakeWebSocket.current!;
  ws.on("quota/status", () => ({
    result: {
      _meta: {
        zcode: {
          usageStats: { glm: { kind: "success", level: "pro", items: [] } },
        },
      },
    },
  }));

  await store.getState().refreshUsageStats();

  const state = store.getState();
  // Not the legacy sections off `_meta`, and not a failed read either.
  expect(state.quotaPools).toEqual([]);
  expect(state.usageStats).toBeNull();
  expect(state.quotaUnavailable).toBe(false);
});

test("quota/status keeps the Antigravity Gemini family alone, like the legacy section", async () => {
  const store = await connectedStore({ quota: {} });
  const ws = FakeWebSocket.current!;
  const meter = { meterId: "m1", label: "5h", usedPercent: 10 };
  const answer = (groups: string[]) => ({
    result: {
      pools: [
        { poolId: "glm", label: "GLM Coding Plan", meters: [] },
        ...groups.map((name) => ({
          poolId: `antigravity:${name}`,
          label: name,
          meters: [meter],
        })),
      ],
    },
  });

  ws.on("quota/status", () => answer(["Gemini Models", "Claude and GPT models"]));
  await store.getState().refreshUsageStats();
  expect(store.getState().quotaPools?.map((p) => p.poolId)).toEqual([
    "glm",
    "antigravity:Gemini Models",
  ]);

  // An upstream rename that matches nothing keeps every group.
  ws.on("quota/status", () => answer(["Claude and GPT models", "Other models"]));
  await store.getState().refreshUsageStats();
  expect(store.getState().quotaPools?.map((p) => p.poolId)).toEqual([
    "glm",
    "antigravity:Claude and GPT models",
    "antigravity:Other models",
  ]);
});

test("set_title answers the shown title from the bridge; -32002 falls back to the REST rename", async () => {
  const store = await connectedStore({ session: { title: {} } });
  const ws = FakeWebSocket.current!;
  ws.on("session/set_title", () => ({ result: { title: "Normalized title" } }));

  await store.getState().renameSession("inst1", SID, "  my title  ");
  expect(ws.last("session/set_title")?.params).toEqual({
    sessionId: SID,
    title: "my title",
  });
  const row = store
    .getState()
    .instances.find((i) => i.id === "inst1")
    ?.sessions?.find((s) => s.sessionId === SID);
  expect(row?.title).toBe("Normalized title");
  expect(fetches.some((u) => u.includes("/rename"))).toBe(false);

  // The bridge this connection speaks to does not know the session.
  ws.on("session/set_title", () => ({
    error: { code: -32002, message: "session not found" },
  }));
  fetches = [];
  await store.getState().renameSession("inst1", SID, "renamed on hub");
  expect(fetches.some((u) => u.includes(`/sessions/${SID}/rename`))).toBe(true);
  const row2 = store
    .getState()
    .instances.find((i) => i.id === "inst1")
    ?.sessions?.find((s) => s.sessionId === SID);
  expect(row2?.title).toBe("renamed on hub");
});

test("foreground terminal frames append to the tool card and carry the exit status", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;

  ws.update(SID, {
    sessionUpdate: "tool_call_update",
    toolCallId: "call_fg",
    title: "Bash",
    status: "in_progress",
    content: [{ type: "content", content: { type: "text", text: "" } }],
  });
  await vi.waitFor(() =>
    expect(
      store
        .getState()
        .messages.flatMap((m) => m.parts)
        .some((p) => p.type === "tool-call" && p.toolCallId === "call_fg"),
    ).toBe(true),
  );

  // Bare announce, then bytes, then the exit object: no exitStatus yet = a
  // foreground announcement, not a background registration.
  ws.update(SID, { sessionUpdate: "terminal_update", terminalId: "call_fg" });
  ws.update(SID, {
    sessionUpdate: "terminal_output_chunk",
    terminalId: "call_fg",
    data: b64("hello\n"),
  });
  await vi.waitFor(() => {
    const part = store
      .getState()
      .messages.flatMap((m) => m.parts)
      .find((p) => p.type === "tool-call" && p.toolCallId === "call_fg");
    expect(part).toMatchObject({ detail: "hello\n" });
  });

  ws.update(SID, {
    sessionUpdate: "terminal_update",
    terminalId: "call_fg",
    exitStatus: { exitCode: 1 },
  });
  await vi.waitFor(() => {
    const part = store
      .getState()
      .messages.flatMap((m) => m.parts)
      .find((p) => p.type === "tool-call" && p.toolCallId === "call_fg");
    expect(part).toMatchObject({ status: "failed" });
  });
  // A foreground shell is never a background task.
  expect(store.getState().background[SID]?.tasks ?? []).toHaveLength(0);
});

test("a background terminal still owns its output and exit", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;

  ws.update(SID, {
    sessionUpdate: "terminal_update",
    terminalId: "call_bg",
    output: { data: "" },
    capabilities: { cancel: {} },
    _meta: { zcode: { taskId: "exec_1", title: "npm test" } },
  });
  ws.update(SID, {
    sessionUpdate: "state_update",
    state: "idle",
    background: [{ type: "terminal", terminalId: "call_bg" }],
  });
  await vi.waitFor(() =>
    expect(store.getState().background[SID]?.tasks).toHaveLength(1),
  );

  // A tool card exists for the same id; the background list still owns the
  // frames, so the card stays untouched.
  ws.update(SID, {
    sessionUpdate: "tool_call_update",
    toolCallId: "call_bg",
    title: "Bash",
    status: "in_progress",
  });
  await vi.waitFor(() =>
    expect(
      store
        .getState()
        .messages.flatMap((m) => m.parts)
        .some((p) => p.type === "tool-call" && p.toolCallId === "call_bg"),
    ).toBe(true),
  );
  ws.update(SID, {
    sessionUpdate: "terminal_output_chunk",
    terminalId: "call_bg",
    data: b64("bg line\n"),
  });
  await vi.waitFor(() => {
    const task = store.getState().background[SID]?.tasks?.[0];
    expect(task).toMatchObject({ type: "terminal", output: "bg line\n" });
  });
  ws.update(SID, {
    sessionUpdate: "terminal_update",
    terminalId: "call_bg",
    exitStatus: { exitCode: 0 },
    _meta: { zcode: { status: "completed" } },
  });
  await vi.waitFor(() =>
    expect(store.getState().background[SID]?.tasks?.[0]).toMatchObject({
      status: "completed",
      exitCode: 0,
    }),
  );
  const card = store
    .getState()
    .messages.flatMap((m) => m.parts)
    .find((p) => p.type === "tool-call" && p.toolCallId === "call_bg");
  expect(card).toMatchObject({ status: "in_progress" });
});

test("token_usage updates sum per turn and cumulativeUsage replaces wholesale", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;

  ws.update(SID, { sessionUpdate: "state_update", state: "running" });
  await vi.waitFor(() => expect(store.getState().isRunning).toBe(true));

  ws.update(SID, {
    sessionUpdate: "token_usage",
    usage: {
      totalTokens: 110,
      inputTokens: 100,
      outputTokens: 10,
      cachedReadTokens: 25,
    },
  });
  ws.update(SID, {
    sessionUpdate: "token_usage",
    usage: {
      totalTokens: 330,
      inputTokens: 300,
      outputTokens: 30,
      cachedReadTokens: 75,
    },
  });
  ws.update(SID, {
    sessionUpdate: "usage_update",
    cumulativeUsage: { totalTokens: 100, inputTokens: 90, outputTokens: 10 },
  });
  ws.update(SID, {
    sessionUpdate: "usage_update",
    cumulativeUsage: {
      totalTokens: 300,
      inputTokens: 250,
      outputTokens: 50,
      models: [{ model: "zai/glm-5.4", usage: { totalTokens: 300 } }],
    },
  });
  await vi.waitFor(() =>
    expect(store.getState().cumulativeUsage?.totalTokens).toBe(300),
  );
  expect(store.getState().cumulativeUsage?.models).toEqual([
    { model: "zai/glm-5.4", usage: { totalTokens: 300 } },
  ]);

  // The idle snapshot carries the clocks; the turn's usage is the sum above.
  ws.update(SID, {
    sessionUpdate: "state_update",
    state: "idle",
    _meta: { zcode: { turnMs: 1000 } },
  });
  await vi.waitFor(() => expect(store.getState().isRunning).toBe(false));
  expect(store.getState().cacheHit).toBe(25);
  expect(store.getState().turnStats).toMatchObject({
    outputTokens: 40,
    tokens: { input: 400, cacheRead: 100 },
  });

  // A null cumulativeUsage clears the session total.
  ws.update(SID, { sessionUpdate: "usage_update", cumulativeUsage: null });
  await vi.waitFor(() => expect(store.getState().cumulativeUsage).toBeNull());
});
