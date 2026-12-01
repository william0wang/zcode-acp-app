// @vitest-environment node
// Cache hit rate: a turn's usage rides the idle `state_update` snapshot (ACP
// V2 answers `session/prompt` at insertion — ADR-0011), so it reaches the
// sender and attach-only clients alike. The store computes cachedRead /
// (input + cachedRead + cachedWrite) — inputTokens is cache-exclusive by
// bridge convention — shows it next to the context bar, and keeps it when
// the session is reloaded.
import { afterAll, beforeAll, expect, test, vi } from "vitest";

interface Frame {
  jsonrpc: "2.0";
  method?: string;
  id?: number;
  params?: Record<string, unknown>;
  result?: unknown;
}

// Idle-snapshot fixture: full cache numbers.
const USAGE_CACHED = {
  totalTokens: 10500,
  inputTokens: 1000,
  outputTokens: 500,
  cachedReadTokens: 8000,
  cachedWriteTokens: 1000,
};

/** What an idle snapshot carries for a finished turn. */
interface TurnEnd {
  usage?: Record<string, number>;
  turnMs?: number;
  llmMs?: number;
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
      // right away; the turn runs on the state snapshots, the idle one
      // carrying the usage and the clocks.
      this.turnState("sess_1", true);
      this.reply(frame.id, { messageId: `m_${++this.promptSeq}` });
      this.turnState("sess_1", false, FakeWebSocket.promptTurn ?? DEFAULT_TURN_END);
    }
  }

  /** A `state_update` snapshot like the bridge's. */
  turnState(sessionId: string, running: boolean, end: TurnEnd = {}): void {
    const zcode = {
      ...(end.turnMs != null ? { turnMs: end.turnMs } : {}),
      ...(end.llmMs != null ? { llmMs: end.llmMs } : {}),
    };
    this.server({
      jsonrpc: "2.0",
      method: "session/update",
      params: {
        sessionId,
        update: {
          sessionUpdate: "state_update",
          state: running ? "running" : "idle",
          ...(end.usage ? { usage: end.usage } : {}),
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

test("an idle snapshot with cache numbers sets cacheHit (8000/10000)", async () => {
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
  // 8000 cached read / (1000 input + 8000 read + 1000 write) = 80%.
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
    tokens: { input: 1000, cacheRead: 8000, cacheWrite: 1000 },
  });

  // Switching sessions keeps the readout (snapshot restore, like cacheHit).
  await store.getState().loadSession("sess_1");
  expect(store.getState().turnStats?.outputTokens).toBe(500);
});

test("a foreign turn's idle snapshot (usage + turnMs) feeds the readouts", async () => {
  const { useAppStore } = await import("../src/store/appStore");
  const store = useAppStore;
  const ws = FakeWebSocket.current!;

  // A turn driven from ANOTHER client: the app only sees the state
  // snapshots, never a prompt response of its own.
  ws.turnState("sess_1", true);
  expect(store.getState().isRunning).toBe(true);
  ws.turnState("sess_1", false, {
    usage: {
      totalTokens: 10500,
      inputTokens: 1000,
      outputTokens: 200,
      cachedReadTokens: 8000,
      cachedWriteTokens: 1000,
    },
    turnMs: 4000,
  });
  // 8000 / (1000 + 8000 + 1000) = 80%; 200 tokens over 4s = 50 tok/s.
  expect(store.getState().cacheHit).toBe(80);
  expect(store.getState().turnStats).toEqual({
    tps: 50,
    outputTokens: 200,
    seconds: 4,
    // The V2 usage block's token detail rides along (ADR-0011 R8): only
    // the counters the snapshot reported, thought left out.
    tokens: { input: 1000, cacheRead: 8000, cacheWrite: 1000 },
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
  ws.turnState("sess_1", false, {
    usage: { totalTokens: 1200, inputTokens: 1000, outputTokens: 200 },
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
  ws.turnState("sess_1", false, {
    usage: { totalTokens: 1200, inputTokens: 1000, outputTokens: 200 },
    turnMs: 4000,
  });
  expect(store.getState().turnStats?.tps).toBe(50);
});
