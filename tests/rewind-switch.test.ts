// @vitest-environment node
// The rewind actions' switch-away guard: the session/rewind request pends on
// the wire while the user can still back out and open another session. When
// the ack then lands in the background, the reload must NOT run — it would
// drag activeSessionId back to the rewound session and poison the on-screen
// session's pagination state (loadSession's tail set wrote unguarded).
import { afterAll, beforeAll, beforeEach, expect, test, vi } from "vitest";
import type { SessionUpdate } from "../src/lib/types";

interface Frame {
  jsonrpc: "2.0";
  method?: string;
  id?: number;
  params?: Record<string, unknown>;
}

const SID = "sess_1";

// Minimal WS double: OPEN from birth, answers initialize/session/resume and
// session/prompt, and HOLDS session/rewind responses until settleRewind()
// (the fake bridge replies only when told to).
class FakeWebSocket {
  static OPEN = 1;
  static current: FakeWebSocket | null = null;
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  loads: string[] = [];
  loadFrames: Frame[] = [];
  /** What `session/resume` answers (the metadata of the attach). */
  resumeResult: unknown = {};
  /** Runs before the resume answer — where the bridge's attach frames go. */
  onResume: ((frame: Frame) => void) | null = null;
  rewinds: Array<Record<string, unknown> | undefined> = [];
  prompts: Array<Record<string, unknown> | undefined> = [];
  private rewindIds: number[] = [];

  constructor(_url: string) {
    FakeWebSocket.current = this;
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    if (frame.method === "initialize") {
      this.reply(frame.id, { protocolVersion: 2, capabilities: {} });
    } else if (frame.method === "session/resume") {
      this.loads.push(String(frame.params?.sessionId));
      this.loadFrames.push(frame);
      this.onResume?.(frame);
      this.reply(frame.id, this.resumeResult);
    } else if (frame.method === "session/rewind") {
      this.rewinds.push(frame.params);
      this.rewindIds.push(frame.id as number);
    } else if (frame.method === "session/prompt") {
      this.prompts.push(frame.params);
      this.reply(frame.id, { messageId: "m_reply" });
    }
  }

  /** Push a standard `session/update` notification. */
  update(sessionId: string, update: SessionUpdate): void {
    this.onmessage?.({
      data: JSON.stringify({
        jsonrpc: "2.0",
        method: "session/update",
        params: { sessionId, update },
      }),
    });
  }

  /** Release every held rewind ack. */
  settleRewind(): void {
    for (const id of this.rewindIds.splice(0)) this.reply(id, {});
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
  useAppStore.setState({
    instances: [
      {
        id: "inst1",
        workspace: "/w",
        sessions: [
          { sessionId: "sess_1", updatedAt: 2 },
          { sessionId: "sess_2", updatedAt: 1 },
        ],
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

/** Announce the latest user message and its rewindable standard cursor. */
async function armRewind(
  ws: FakeWebSocket,
  store: { getState: () => { messages: Array<{ id: string }> } },
  messageId: string,
  cursorId: string,
  text: string,
) {
  ws.update(SID, {
    sessionUpdate: "user_message",
    messageId,
    content: [{ type: "text", text }],
  });
  await vi.waitFor(() =>
    expect(store.getState().messages.map((m) => m.id)).toContain(messageId),
  );
  ws.update(SID, {
    sessionUpdate: "cursor_update",
    cursorId,
    anchor: { type: "user_message", messageId, position: "before" },
    capabilities: { rewind: {} },
  });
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
            sessions: [
              { sessionId: "sess_1", updatedAt: 2 },
              { sessionId: "sess_2", updatedAt: 1 },
            ],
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
    setItem: (k: string, v: string) => backing.set(k, String(v)),
    removeItem: (k: string) => backing.delete(k),
    clear: () => backing.clear(),
  };
});

afterAll(() => {
  void import("../src/store/appStore").then((m) =>
    m.useAppStore.getState().disconnectHub(),
  );
});

test("an edit ack landing after a session switch does not hijack the view", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  const loadsBefore = ws.loads.length;
  await armRewind(ws, store, "msg_1", "before:msg_1", "hello");

  expect(store.getState().rewindCursor).toEqual({ cursorId: "before:msg_1", messageId: "msg_1" });
  const pending = store.getState().editUserMessage("before:msg_1", "edited");
  // The user backs out and opens the other session while the rewind pends.
  await store.getState().openSession("inst1", "sess_2");
  expect(store.getState().activeSessionId).toBe("sess_2");

  ws.settleRewind();
  await pending;

  // Standard request, then nothing of the rewound session is reloaded or
  // prompted in the background.
  expect(ws.rewinds).toEqual([{ sessionId: "sess_1", cursorId: "before:msg_1" }]);
  expect(store.getState().activeSessionId).toBe("sess_2");
  expect(store.getState().rewindMark).toBeNull();
  expect(ws.loads.slice(loadsBefore)).not.toContain("sess_1");
  expect(ws.prompts).toEqual([]);
});

test("a retry ack landing after a session switch does not hijack the view", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  const loadsBefore = ws.loads.length;
  await armRewind(ws, store, "msg_1", "before:msg_1", "original text");

  expect(store.getState().rewindCursor).toEqual({ cursorId: "before:msg_1", messageId: "msg_1" });
  const pending = store.getState().retryTurn("before:msg_1");
  await store.getState().openSession("inst1", "sess_2");
  expect(store.getState().activeSessionId).toBe("sess_2");

  ws.settleRewind();
  await pending;

  expect(ws.rewinds).toEqual([{ sessionId: "sess_1", cursorId: "before:msg_1" }]);
  expect(store.getState().activeSessionId).toBe("sess_2");
  expect(store.getState().rewindMark).toBeNull();
  expect(ws.loads.slice(loadsBefore)).not.toContain("sess_1");
  expect(ws.prompts).toEqual([]);
});

test("session_rewound truncates only the transcript and keeps background work", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  await armRewind(ws, store, "msg_1", "before:msg_1", "hello");
  await vi.waitFor(() => expect(store.getState().rewindCursor).not.toBeNull());

  // A background shell and a child transcript live beside the transcript.
  store.setState((s) => ({
    background: {
      ...s.background,
      sess_1: {
        tasks: [
          {
            type: "terminal",
            terminalId: "call_bg",
            title: "npm test",
            output: "",
            status: "running",
            cancellable: true,
          },
        ],
        listed: null,
      },
    },
    childTranscripts: {
      ...s.childTranscripts,
      child_1: [],
    },
  }));
  ws.update(SID, {
    sessionUpdate: "user_message",
    messageId: "msg_2",
    content: [{ type: "text", text: "follow-up" }],
  });
  ws.update(SID, {
    sessionUpdate: "agent_message",
    messageId: "msg_a2",
    content: [{ type: "text", text: "later reply" }],
  });
  await vi.waitFor(() =>
    expect(store.getState().messages.map((m) => m.id)).toContain("msg_a2"),
  );
  // A second cursor anchored at the newer message, then the original
  // message's cursor is re-selected (newest rewindable wins).
  ws.update(SID, {
    sessionUpdate: "cursor_update",
    cursorId: "before:msg_2",
    anchor: { type: "user_message", messageId: "msg_2", position: "before" },
    capabilities: { rewind: {} },
  });
  ws.update(SID, {
    sessionUpdate: "cursor_update",
    cursorId: "before:msg_1",
    anchor: { type: "user_message", messageId: "msg_1", position: "before" },
    capabilities: { rewind: {} },
  });
  await vi.waitFor(() =>
    expect(store.getState().rewindCursor?.cursorId).toBe("before:msg_1"),
  );

  const pending = store.getState().editUserMessage("before:msg_1", "new text");
  ws.update(SID, { sessionUpdate: "session_rewound", cursorId: "before:msg_1" });
  ws.settleRewind();
  await pending;
  // The replacement prompt goes out text-only after the rewind answer.
  await vi.waitFor(() => expect(ws.prompts.length).toBe(1));
  expect(ws.prompts[0]?.prompt).toEqual([{ type: "text", text: "new text" }]);

  const state = store.getState();
  // The anchored message and every row after it are gone; the replacement
  // prompt's optimistic bubble is the only transcript row left.
  const texts = state.messages.map((m) => m.parts.map((p) => (p.type === "text" ? p.text : "")).join(""));
  expect(texts).toEqual(["new text"]);
  expect(state.messages.some((m) => m.id === "msg_a2" || m.id === "msg_2")).toBe(false);
  expect(state.rewindMark).toEqual({ kind: "edit", at: 0 });
  // Bridge-owned session state is untouched by the transcript cut.
  expect(state.background.sess_1?.tasks).toHaveLength(1);
  expect(state.childTranscripts.child_1).toBeDefined();
});

test("coming back to an unchanged session holds the cursor its state-only attach announces", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  const cursor = { cursorId: "before:msg_1", messageId: "msg_1" };
  await armRewind(ws, store, "msg_1", "before:msg_1", "hello");
  await vi.waitFor(() => expect(store.getState().rewindCursor).toEqual(cursor));

  // Leaving drops the held cursor with the view.
  await store.getState().openSession("inst1", "sess_2");
  await vi.waitFor(() => expect(store.getState().rewindCursor).toBeNull());

  // Back on an unchanged tail: a metadata-only attach replays no row, and
  // the bridge closes it with the newest user row's cursor.
  const loadsBefore = ws.loadFrames.length;
  ws.resumeResult = {
    replayMeta: { lastMessageId: "msg_1", totalMessages: 1, turnActive: false },
  };
  ws.onResume = (frame) => {
    if (frame.params?.sessionId !== SID) return;
    ws.update(SID, {
      sessionUpdate: "cursor_update",
      cursorId: "before:msg_1",
      anchor: { type: "user_message", messageId: "msg_1", position: "before" },
      capabilities: { rewind: {} },
    });
  };
  await store.getState().openSession("inst1", SID);
  await vi.waitFor(() => expect(store.getState().rewindCursor).toEqual(cursor));
  const attach = ws.loadFrames.slice(loadsBefore);
  expect(attach.map((f) => f.params?.replayFrom ?? null)).toEqual([null]);
  expect(store.getState().loadingSession).toBe(false);
});
