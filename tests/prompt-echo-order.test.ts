// @vitest-environment node
// The V2 `session/prompt` answer and the bridge's `user_message` echo race
// (ADR-0011): the bridge announces the inserted message at the turn's start,
// under the backend's id, and answers the prompt with that same id. Whichever
// lands first, the sender sees ONE bubble under that id.
import { afterAll, beforeAll, expect, test, vi } from "vitest";
import type { SessionUpdate } from "../src/lib/types";

interface Frame {
  jsonrpc: "2.0";
  id?: number;
  method?: string;
  params?: Record<string, unknown>;
}

// Answers the V2 handshake and a bare attach; records every request WITH its
// id so a test can answer `session/prompt` whenever it chooses.
class FakeWebSocket {
  static OPEN = 1;
  static current: FakeWebSocket | null = null;
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  requests: { id: number; method: string; params: Record<string, unknown> }[] = [];

  constructor(_url: string) {
    FakeWebSocket.current = this;
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    if (!frame.method || frame.id == null) return;
    this.requests.push({ id: frame.id, method: frame.method, params: frame.params ?? {} });
    if (frame.method === "initialize") this.reply(frame.id, { protocolVersion: 2, capabilities: {} });
    else if (frame.method === "session/resume") this.reply(frame.id, {});
  }

  reply(id: number, result: unknown): void {
    this.onmessage?.({ data: JSON.stringify({ jsonrpc: "2.0", id, result }) });
  }

  update(sessionId: string, update: SessionUpdate): void {
    this.onmessage?.({
      data: JSON.stringify({ jsonrpc: "2.0", method: "session/update", params: { sessionId, update } }),
    });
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
  useAppStore.getState().connectToHub({ hubUrl: "http://hub/", token: "t" });
  useAppStore.setState({
    instances: [{ id: "inst1", workspace: "/w", sessions: [{ sessionId: "sess_1", updatedAt: 1 }] }],
  });
  void useAppStore.getState().connectInstance("inst1");
  await vi.waitFor(() => expect(useAppStore.getState().connState).toBe("open"));
  await vi.waitFor(() => expect(useAppStore.getState().activeSessionId).toBe("sess_1"));
  return useAppStore;
}

const ECHO: SessionUpdate = {
  sessionUpdate: "user_message",
  messageId: "msg_u9",
  content: [{ type: "text", text: "hello" }],
};
const ANSWER = { messageId: "msg_u9", _meta: { zcode: { delivery: "started" } } };
const userBubbles = (store: Awaited<ReturnType<typeof connectedStore>>) =>
  store.getState().messages.filter((m) => m.role === "user");

test("the echo flushing before the prompt answer leaves one bubble under the backend's id", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  void store.getState().sendPrompt("hello");
  await vi.waitFor(() => expect(ws.requests.some((r) => r.method === "session/prompt")).toBe(true));
  const prompt = ws.requests.find((r) => r.method === "session/prompt")!;

  // The bridge announces the message at the turn's start; the coalescing
  // batch flushes it BEFORE the answer lands — on its own it opens a bubble.
  ws.update("sess_1", ECHO);
  await vi.waitFor(() => expect(userBubbles(store)).toHaveLength(2));

  ws.reply(prompt.id, ANSWER);
  await vi.waitFor(() => expect(userBubbles(store)).toHaveLength(1));
  expect(userBubbles(store)[0]).toMatchObject({ id: "msg_u9", mid: "msg_u9", parts: [{ type: "text", text: "hello" }] });

  // The answer's own echo (if the bridge sends it after) changes nothing.
  ws.update("sess_1", ECHO);
  await new Promise((r) => setTimeout(r, 200));
  expect(userBubbles(store)).toHaveLength(1);
});

test("the answer landing first adopts the id, and the echo that follows merges into it", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  void store.getState().sendPrompt("hello");
  await vi.waitFor(() => expect(ws.requests.some((r) => r.method === "session/prompt")).toBe(true));
  const prompt = ws.requests.find((r) => r.method === "session/prompt")!;
  ws.reply(prompt.id, ANSWER);
  await vi.waitFor(() =>
    expect(userBubbles(store).at(-1)).toMatchObject({ id: "msg_u9", mid: "msg_u9" }),
  );
  ws.update("sess_1", ECHO);
  await new Promise((r) => setTimeout(r, 200));
  expect(userBubbles(store)).toHaveLength(1);
});
