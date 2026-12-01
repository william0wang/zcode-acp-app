// @vitest-environment node
// ADR-0011: the clients are V2-only and the backend ships first — a bridge
// that answers a pre-V2 handshake gets the "update the backend" prompt, not
// a reconnect loop that cannot change the answer.
import { afterAll, beforeAll, expect, test, vi } from "vitest";

interface Frame {
  jsonrpc: "2.0";
  method?: string;
  id?: number;
  params?: Record<string, unknown>;
  result?: unknown;
}

class FakeWebSocket {
  static OPEN = 1;
  static current: FakeWebSocket | null = null;
  // The bridge generation: 1 answers the V2 handshake with its V1 result.
  static protocolVersion = 1;
  // Handshakes across every socket this fake built.
  static handshakes = 0;
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;

  constructor(_url: string) {
    FakeWebSocket.current = this;
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    if (frame.method === "initialize") {
      FakeWebSocket.handshakes += 1;
      this.reply(
        frame.id,
        FakeWebSocket.protocolVersion === 1
          ? { protocolVersion: 1, agentCapabilities: {} }
          : { protocolVersion: 2, capabilities: {} },
      );
    } else if (frame.method === "session/resume") {
      this.reply(frame.id, { sessionId: frame.params?.sessionId });
    }
  }

  close(): void {
    this.readyState = 3;
  }

  private reply(id: number | undefined, result: unknown): void {
    if (id === undefined) return;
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

test("a pre-V2 bridge lands on the update prompt and stays there — no reconnect loop", async () => {
  const { useAppStore } = await import("../src/store/appStore");
  const store = useAppStore;

  store.getState().connectToHub({ hubUrl: "http://hub", token: "t" });
  await vi.waitFor(() => expect(store.getState().instances.length).toBe(1));
  void store.getState().connectInstance("inst1");
  await vi.waitFor(() => expect(store.getState().connState).toBe("unsupported"));
  expect(FakeWebSocket.handshakes).toBe(1);

  // Past the first backoff step (1s): still one handshake, still the prompt.
  await new Promise((r) => setTimeout(r, 1300));
  expect(FakeWebSocket.handshakes).toBe(1);
  expect(store.getState().connState).toBe("unsupported");
});

test("retry handshakes again: an updated bridge connects, a still-old one returns to the prompt", async () => {
  const { useAppStore } = await import("../src/store/appStore");
  const store = useAppStore;
  expect(store.getState().connState).toBe("unsupported"); // from the test above

  store.getState().retryConnection();
  expect(store.getState().connState).toBe("connecting");
  await vi.waitFor(() => expect(store.getState().connState).toBe("unsupported"));
  expect(FakeWebSocket.handshakes).toBe(2);

  // The backend on that machine is updated.
  FakeWebSocket.protocolVersion = 2;
  store.getState().retryConnection();
  await vi.waitFor(() => expect(store.getState().connState).toBe("open"));
  expect(FakeWebSocket.handshakes).toBe(3);

  // The retry belongs to the prompt alone: an open connection ignores it.
  store.getState().retryConnection();
  expect(FakeWebSocket.handshakes).toBe(3);
  expect(store.getState().connState).toBe("open");
});
