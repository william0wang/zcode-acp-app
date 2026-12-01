// @vitest-environment node
// The outbox (ADR-0011 R6): while connected, a prompt goes straight to the
// server — upstream's own queue lists what is waiting
// (tests/server-queue.test.ts). The local pendingPrompts hold only what
// cannot be handed over yet: the socket is down (phone slept mid-session),
// history is still replaying, or the draft carries images while the server
// would not start a turn with them (the queued path is text-only). The
// composer is cleared before sendPrompt runs, so parking — never dropping —
// is what keeps such a draft.
import { afterAll, beforeAll, beforeEach, expect, test, vi } from "vitest";

const IMAGE = { mimeType: "image/png", data: "aGk=" };

interface Frame {
  jsonrpc: "2.0";
  method?: string;
  id?: number;
  params?: Record<string, unknown>;
  result?: unknown;
}

// Minimal WS double: OPEN from birth, answers initialize/session/resume,
// records session/prompt payloads for assertions, HOLDS prompt responses
// until settleAll() (the fake bridge replies only when told to).
class FakeWebSocket {
  static OPEN = 1;
  static current: FakeWebSocket | null = null;
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  prompts: unknown[][] = [];
  notifications: string[] = [];
  private promptIds: number[] = [];
  private failNext: string | null = null;

  constructor(_url: string) {
    FakeWebSocket.current = this;
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    if (frame.id == null && frame.method) {
      this.notifications.push(frame.method);
    }
    if (frame.method === "initialize") {
      this.reply(frame.id, { protocolVersion: 2, capabilities: {} });
    } else if (frame.method === "session/resume") {
      this.reply(frame.id, {});
    } else if (frame.method === "session/prompt") {
      this.promptIds.push(frame.id as number);
      this.prompts.push(frame.params?.prompt ?? []);
      if (this.failNext) {
        const message = this.failNext;
        this.failNext = null;
        this.onmessage?.({
          data: JSON.stringify({
            jsonrpc: "2.0",
            id: frame.id,
            error: { code: -32000, message },
          }),
        });
      }
    }
  }

  failNextPrompt(message: string): void {
    this.failNext = message;
  }

    /** Push a `state_update` snapshot like the bridge would (ADR-0011). */
    turnState(sessionId: string, running: boolean): void {
      this.onmessage?.({
        data: JSON.stringify({
          jsonrpc: "2.0",
          method: "session/update",
          params: {
            sessionId,
            update: { sessionUpdate: "state_update", state: running ? "running" : "idle" },
          },
        }),
      });
    }

    /**
     * End every held turn the way the bridge does (V2, ADR-0011): answer
     * `session/prompt` with the inserted message's id, then the idle snapshot
     * — which is what settles the turn for the sender.
     */
    settleAll(): void {
      for (const id of this.promptIds.splice(0)) {
        this.reply(id, { messageId: `m_${id}` });
        this.turnState("sess_1", false);
      }
    }

  private reply(id: number | undefined, result: unknown): void {
    this.onmessage?.({ data: JSON.stringify({ jsonrpc: "2.0", id, result }) });
  }

  close(): void {
    this.readyState = 3;
  }
}

async function connectedStore() {
  const { useAppStore } = await import("../src/store/appStore");
  useAppStore.getState().connectToHub({ hubUrl: "http://hub/", token: "t" });
  // Skip the discovery wait: a re-connect in the same module reuses the
  // running poll timer, so its next tick can be seconds out — seed the row
  // directly instead (the fs-revive suite does the same). pendingPrompts
  // resets too: a previous test's leftover queue would flush into this
  // connection's session and steal the first prompt slot.
  useAppStore.setState({
    instances: [
      {
        id: "inst1",
        workspace: "/w",
        sessions: [{ sessionId: "sess_1", updatedAt: 1 }],
      },
    ],
    pendingPrompts: {},
  });
  void useAppStore.getState().connectInstance("inst1");
  await vi.waitFor(() => expect(useAppStore.getState().connState).toBe("open"));
  await vi.waitFor(() =>
    expect(useAppStore.getState().activeSessionId).toBe("sess_1"),
  );
  return useAppStore;
}

beforeAll(() => {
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

beforeEach(() => {
  const backing = new Map<string, string>();
  (globalThis as Record<string, unknown>).localStorage = {
    getItem: (k: string) => backing.get(k) ?? null,
    setItem: (k: string, v: string) => void backing.set(k, String(v)),
    removeItem: (k: string) => void backing.delete(k),
    clear: () => void backing.clear(),
  };
});

afterAll(() => {
  // Stop the discovery poll so the worker can exit.
  void import("../src/store/appStore").then((m) =>
    m.useAppStore.getState().disconnectHub(),
  );
});

test("a prompt sent while disconnected parks in the queue and flushes after reconnect", async () => {
  const store = await connectedStore();

  // The phone-slept state: the socket is gone but the session selection
  // survives for the respawn.
  store.setState({ connState: "disconnected" });
  await store.getState().sendPrompt("typed while asleep");
  expect(store.getState().pendingPrompts["sess_1"]?.map((d) => d.text)).toEqual([
    "typed while asleep",
  ]);

  // Force-send while disconnected must NOT dequeue (runPrompt would swallow
  // the draft silently).
  store.getState().forceSendPending();
  expect(store.getState().pendingPrompts["sess_1"]).toHaveLength(1);

  // Reconnect path: connectInstance -> attach -> loadSession -> flush.
  void store.getState().connectInstance("inst1");
  await vi.waitFor(() => expect(store.getState().connState).toBe("open"));
  await vi.waitFor(() =>
    expect(FakeWebSocket.current?.prompts).toContainEqual([
      { type: "text", text: "typed while asleep" },
    ]),
  );
  expect(store.getState().pendingPrompts["sess_1"]).toBeUndefined();
});

test("editPending returns an outbox draft to the composer and keeps order", async () => {
  const store = await connectedStore();

  // Offline: both park.
  store.setState({ connState: "disconnected" });
  await store.getState().sendPrompt("first", [IMAGE]);
  await store.getState().sendPrompt("second");

  store.getState().editPending(0);
  expect(store.getState().pendingPrompts["sess_1"]?.map((d) => d.text)).toEqual([
    "second",
  ]);
  const prefill = store.getState().composerPrefill;
  expect(prefill?.text).toBe("first");
  expect(prefill?.images).toEqual([IMAGE]);
});

test("forceSendPending(index) sends THAT outbox draft, not the head", async () => {
  const store = await connectedStore();

  // The outbox fills while history replays.
  store.setState({ loadingSession: true });
  await store.getState().sendPrompt("A");
  await store.getState().sendPrompt("B");
  await store.getState().sendPrompt("C");
  store.setState({ loadingSession: false });

  // Target the THIRD draft: it goes out now, the rest keep their order.
  store.getState().forceSendPending(2);
  expect(FakeWebSocket.current!.prompts).toHaveLength(1);
  expect(JSON.stringify(FakeWebSocket.current!.prompts[0])).toContain("C");
  expect(store.getState().pendingPrompts["sess_1"]?.map((d) => d.text)).toEqual([
    "A",
    "B",
  ]);
});

test("force-send of an image draft under a foreign turn cancels, then sends at once", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;

  // A restored/attached turn runs on ANOTHER connection: running flag up,
  // but no prompt of ours is in flight — its settle (the prompt response or
  // a turn-end broadcast) never comes back to this client.
  store.setState({ isRunning: true });
  await store.getState().sendPrompt("shot", [IMAGE]);

  // Force-send: the foreign turn cancels AND the draft goes out immediately —
  // waiting for a settle-flush that cannot arrive here dead-ended the outbox.
  store.getState().forceSendPending(0);
  expect(ws.notifications).toContain("session/cancel");
  expect(ws.prompts).toHaveLength(1);
  expect(JSON.stringify(ws.prompts[0])).toContain("shot");
  expect(JSON.stringify(ws.prompts[0])).toContain(IMAGE.data);
  // The draft's own turn is in flight now.
  expect(store.getState().isRunning).toBe(true);
  expect(store.getState().pendingPrompts["sess_1"]).toBeUndefined();
  ws.settleAll();
});

test("a server-rejected prompt requeues the draft instead of dropping it", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;

  // The bridge's compaction busy window answers the prompt with a server
  // error — the turn never ran (a transport drop, by contrast, keeps the
  // drop-and-replay behavior).
  ws.failNextPrompt("auto-compact busy");
  void store.getState().sendPrompt("keep me");
  await vi.waitFor(() => expect(store.getState().isRunning).toBe(false));
  await vi.waitFor(() =>
    expect(store.getState().pendingPrompts["sess_1"]?.[0]?.text).toBe("keep me"),
  );

  // The optimistic bubble retracted, draft at the head, nothing re-sent —
  // a still-rejecting bridge must not be hammered.
  expect(
    store.getState().messages.some(
      (m) => m.role === "user" && JSON.stringify(m.parts).includes("keep me"),
    ),
  ).toBe(false);
  expect(ws.prompts).toHaveLength(1);

  // The compaction settles (turn-end broadcast) — the flush sends the head.
  ws.turnState("sess_1", false);
  await vi.waitFor(() => expect(ws.prompts).toHaveLength(2));
  expect(JSON.stringify(ws.prompts[1])).toContain("keep me");
  expect(store.getState().pendingPrompts["sess_1"]).toBeUndefined();
});

test("back-to-back prompts stay separate bubbles even with no assistant turn between", async () => {
  const store = await connectedStore();

  // A goes out; B waits in the outbox while A's turn is held open by the
  // fake bridge (an image draft — a text follow-up would be the server's).
  void store.getState().sendPrompt("A");
  await vi.waitFor(() => expect(store.getState().isRunning).toBe(true));
  await store.getState().sendPrompt("B", [IMAGE]);
  expect(store.getState().pendingPrompts["sess_1"]).toHaveLength(1);

  // A settles with ZERO assistant output (response racing the trailing
  // chunks, or a failed turn): the flush must still open a NEW user bubble
  // for B — not append B onto A's bubble.
  FakeWebSocket.current!.settleAll();
  await vi.waitFor(() =>
    expect(FakeWebSocket.current?.prompts).toHaveLength(2),
  );
  // Let B's own settle land, then read the painted transcript.
  FakeWebSocket.current!.settleAll();
  await new Promise((r) => setTimeout(r, 50));

  const users = store.getState().messages.filter((m) => m.role === "user");
  expect(users).toHaveLength(2);
  expect(JSON.stringify(users[0].parts)).toContain("A");
  expect(JSON.stringify(users[1].parts)).toContain("B");
  expect(users[0].id).not.toBe(users[1].id);
});
