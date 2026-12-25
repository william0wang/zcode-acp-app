// @vitest-environment node
// Cache hit rate: each completed backend turn sends `token_usage` before its
// idle `state_update` snapshot (ACP 2.16.0; V2 answers `session/prompt` at
// insertion). The store sums a turn's `token_usage` updates and computes
// cachedRead / inputTokens — inputTokens INCLUDES the cache tokens — shows it
// next to the context bar, and keeps it when the session is reloaded.
import { afterAll, beforeAll, expect, test, vi } from "vitest";

interface Frame {
  jsonrpc: "2.0";
  method?: string;
  id?: number;
  params?: Record<string, unknown>;
  result?: unknown;
}

// Turn fixture: full cache numbers (inputTokens includes read + write).
const USAGE_CACHED = {
  totalTokens: 10500,
  inputTokens: 10000,
  outputTokens: 500,
  cachedReadTokens: 8000,
  cachedWriteTokens: 1000,
};

/** What a turn reports: its `token_usage` block and the idle snapshot clocks. */
interface TurnEnd {
  usage?: Record<string, number>;
  turnMs?: number;
  llmMs?: number;
  tps?: number;
}

// The fake bridge's default turn: 2s wall, 1s of it model time.
const DEFAULT_TURN_END: TurnEnd = { usage: USAGE_CACHED, turnMs: 2000, llmMs: 1000 };

class FakeWebSocket {
  static OPEN = 1;
  static current: FakeWebSocket | null = null;
  // Test override for the turn a session/prompt request starts.
  static promptTurn: Partial<TurnEnd> | null = null;
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  private promptSeq = 0;

  constructor(_url: string) {
    FakeWebSocket.current = this;
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    if (frame.method === "initialize") {
      this.reply(frame.id, { protocolVersion: 2, capabilities: {} });
    } else if (frame.method === "session/resume") {
      this.reply(frame.id, { sessionId: frame.params?.sessionId });
    } else if (frame.method === "session/prompt") {
      // V2 (ADR-0011): the request answers with the inserted message's id
      // right away; the turn runs on the state snapshots. Standard usage is
      // a `token_usage` update before the idle snapshot (ACP 2.16.0).
      const end = FakeWebSocket.promptTurn ?? DEFAULT_TURN_END;
      this.turnState("sess_1", true);
      this.reply(frame.id, { messageId: `m_${++this.promptSeq}` });
      if (end.usage) this.tokenUsage("sess_1", end.usage);
      this.turnState("sess_1", false, end);
    }
  }

  /** A `token_usage` update like the bridge's (standard ACP 2.16.0). */
  tokenUsage(sessionId: string, usage: Record<string, number>): void {
    this.server({
      jsonrpc: "2.0",
      method: "session/update",
      params: {
        sessionId,
        update: { sessionUpdate: "token_usage", usage },
      },
    });
  }

  /** A `state_update` snapshot like the bridge's. */
  turnState(sessionId: string, running: boolean, end: TurnEnd = {}): void {
    const zcode = {
      ...(end.turnMs != null ? { turnMs: end.turnMs } : {}),
      ...(end.llmMs != null ? { llmMs: end.llmMs } : {}),
      ...(end.tps != null ? { tps: end.tps } : {}),
    };
    this.server({
      jsonrpc: "2.0",
      method: "session/update",
      params: {
        sessionId,
        update: {
          sessionUpdate: "state_update",
          state: running ? "running" : "idle",
          ...(Object.keys(zcode).length > 0 ? { _meta: { zcode } } : {}),
        },
      },
    });
  }

  server(frame: Frame): void {
    this.onmessage?.({ data: JSON.stringify(frame) });
  }

  die(): void {
    this.readyState = 3;
    this.onclose?.();
  }

  close(): void {
    this.readyState = 3;
  }

  private reply(id: number | undefined, result: unknown): void {
    if (id === undefined) return;
    this.server({ jsonrpc: "2.0", id, result });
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
          {
            id: "inst1",
            workspace: "/w",
            sessions: [{ sessionId: "sess_1", updatedAt: 1 }],
          },
        ])
      : url.includes("/api/quota")
        ? JSON.stringify({
            glm: { kind: "unavailable" },
            opencode: { kind: "not_configured" },
          })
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

test("a turn's token_usage before the idle snapshot sets cacheHit (8000/10000)", async () => {
  const { useAppStore } = await import("../src/store/appStore");
  const store = useAppStore;

  store.getState().connectToHub({ hubUrl: "http://hub", token: "t" });
  await vi.waitFor(() => expect(store.getState().instances.length).toBe(1));
  void store.getState().connectInstance("inst1");
  await vi.waitFor(() => expect(store.getState().connState).toBe("open"));
  await vi.waitFor(() =>
    expect(store.getState().loadingSession).toBe(false),
  );
  expect(store.getState().cacheHit).toBeNull();

  await store.getState().sendPrompt("hi");
  // 8000 cached read / 10000 inputTokens (inclusive) = 80%.
  expect(store.getState().cacheHit).toBe(80);
  expect(store.getState().isRunning).toBe(false);

  // Reloading the session (switch away and back) keeps the readout: the
  // turn-end snapshot carries cacheHit, so the title bar does not blank
  // until the next locally-run turn.
  await store.getState().loadSession("sess_1");
  expect(store.getState().cacheHit).toBe(80);
});

test("the same snapshot feeds the turn speed readout (turnStats)", async () => {
  const { useAppStore } = await import("../src/store/appStore");
  const store = useAppStore;

  await store.getState().sendPrompt("again");
  // The clocks are the bridge's: 500 tokens over the 1s LLM clock (the tps
  // denominator), `seconds` the 2s wall duration.
  expect(store.getState().turnStats).toEqual({
    tps: 500,
    outputTokens: 500,
    seconds: 2,
    tokens: { input: 10000, cacheRead: 8000, cacheWrite: 1000 },
  });

  // Switching sessions keeps the readout (snapshot restore, like cacheHit).
  await store.getState().loadSession("sess_1");
  expect(store.getState().turnStats?.outputTokens).toBe(500);
});

test("a foreign turn's token_usage + idle snapshot (turnMs) feeds the readouts", async () => {
  const { useAppStore } = await import("../src/store/appStore");
  const store = useAppStore;
  const ws = FakeWebSocket.current!;

  // A turn driven from ANOTHER client: the app only sees the state
  // snapshots, never a prompt response of its own.
  ws.turnState("sess_1", true);
  expect(store.getState().isRunning).toBe(true);
  ws.tokenUsage("sess_1", {
    totalTokens: 10200,
    inputTokens: 10000,
    outputTokens: 200,
    cachedReadTokens: 8000,
    cachedWriteTokens: 1000,
  });
  ws.turnState("sess_1", false, { turnMs: 4000 });
  // 8000 / 10000 = 80%; 200 tokens over 4s = 50 tok/s.
  expect(store.getState().cacheHit).toBe(80);
  expect(store.getState().turnStats).toEqual({
    tps: 50,
    outputTokens: 200,
    seconds: 4,
    // The summed token_usage's token detail rides along: only the counters
    // reported, thought left out.
    tokens: { input: 10000, cacheRead: 8000, cacheWrite: 1000 },
  });
  expect(store.getState().isRunning).toBe(false);
});

// ADR-0037 (bridge): llmMs — the LLM-only clock (wall time minus the union
// of tool-execution windows) — replaces the wall clock as the tps
// denominator; `seconds` keeps showing the wall duration.
test("llmMs from the bridge is the tps denominator, seconds stays wall", async () => {
  const { useAppStore } = await import("../src/store/appStore");
  const store = useAppStore;
  const ws = FakeWebSocket.current!;

  // Attach-only spelling: llmMs alongside turnMs on the idle snapshot.
  ws.turnState("sess_1", true);
  ws.tokenUsage("sess_1", { totalTokens: 1200, inputTokens: 1000, outputTokens: 200 });
  ws.turnState("sess_1", false, {
    turnMs: 4000, // wall would read 50 tok/s…
    llmMs: 1000, // …but only 1s was model time → 200 tok/s
  });
  expect(store.getState().turnStats).toEqual({
    tps: 200,
    outputTokens: 200,
    seconds: 4,
    tokens: { input: 1000 },
  });

  // Our own turn: the same clocks on its idle snapshot.
  FakeWebSocket.promptTurn = { usage: USAGE_CACHED, llmMs: 2000 };
  try {
    await store.getState().sendPrompt("fast");
    const ts = store.getState().turnStats;
    expect(ts?.outputTokens).toBe(500);
    expect(ts?.tps).toBe(250); // 500 tokens / 2s LLM clock
    expect(ts?.seconds).toBeLessThan(4); // no wall clock on the snapshot
  } finally {
    FakeWebSocket.promptTurn = null;
  }

  // No llmMs anywhere: wall-clock fallback, exactly as before.
  ws.turnState("sess_1", true);
  ws.tokenUsage("sess_1", { totalTokens: 1200, inputTokens: 1000, outputTokens: 200 });
  ws.turnState("sess_1", false, { turnMs: 4000 });
  expect(store.getState().turnStats?.tps).toBe(50);
});

// Bridge ADR-0037 (2026-12-11): the bridge publishes the rate itself — the
// figure the turn ended with on its idle snapshot, an estimate of it every
// few seconds while it runs. The app only displays it (rounded, like its own
// division used to be) and divides for itself only on an older bridge.
test("the bridge's tps is shown as it comes, and a running snapshot's is the live rate", async () => {
  const { useAppStore } = await import("../src/store/appStore");
  const store = useAppStore;
  const ws = FakeWebSocket.current!;
  const before = store.getState().turnStats;

  // The first seconds of a turn carry no reading: nothing replaces the last
  // turn's rate.
  ws.turnState("sess_1", true);
  expect(store.getState().isRunning).toBe(true);
  expect(store.getState().liveTps).toBeNull();
  expect(store.getState().turnStats).toEqual(before);

  ws.turnState("sess_1", true, { tps: 87.3 });
  expect(store.getState().liveTps).toBe(87);
  // The last turn's readouts stay what they were until this turn ends.
  expect(store.getState().turnStats).toEqual(before);
  // A running snapshot with no rate of its own keeps the one shown.
  ws.turnState("sess_1", true);
  expect(store.getState().liveTps).toBe(87);

  // The idle snapshot's figure wins over the app's own division — here a
  // different number on purpose: 200 tokens over 1s would read 200.
  ws.tokenUsage("sess_1", { totalTokens: 1200, inputTokens: 1000, outputTokens: 200 });
  ws.turnState("sess_1", false, {
    turnMs: 4000,
    llmMs: 1000,
    tps: 150.4,
  });
  expect(store.getState().liveTps).toBeNull();
  expect(store.getState().turnStats).toMatchObject({ tps: 150, seconds: 4 });
});

test("a turn that ended takes the live rate with it; the next one opens on none", async () => {
  const { useAppStore } = await import("../src/store/appStore");
  const store = useAppStore;
  const ws = FakeWebSocket.current!;

  ws.turnState("sess_1", true, { tps: 61.2 });
  expect(store.getState().liveTps).toBe(61);
  // Ended without a figure of its own (a cancelled turn): no usage, no rate.
  ws.turnState("sess_1", false, {});
  expect(store.getState().liveTps).toBeNull();
  expect(store.getState().isRunning).toBe(false);

  ws.turnState("sess_1", true);
  expect(store.getState().liveTps).toBeNull();
});

test("leaving a running session takes its live rate along", async () => {
  const { useAppStore } = await import("../src/store/appStore");
  const store = useAppStore;
  const ws = FakeWebSocket.current!;

  ws.turnState("sess_1", true, { tps: 70.4 });
  expect(store.getState().liveTps).toBe(70);
  // A reload closes the running window (the switch-away reset) with no idle
  // snapshot of the turn that was left: its reading must not survive into
  // the next turn opened on this screen.
  await store.getState().loadSession("sess_1");
  expect(store.getState().isRunning).toBe(false);
  expect(store.getState().liveTps).toBeNull();

  ws.turnState("sess_1", true);
  expect(store.getState().liveTps).toBeNull();
});
