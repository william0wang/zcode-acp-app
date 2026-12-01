// @vitest-environment node
// ADR-0011 R7/R8 over the V2 face: input prediction (next-input suggestions
// and the draft completion), the change-detail sheet with its file rewind,
// forking from a message, archiving through the hub, the compaction row, and
// the turn summaries an attach reads back.
import { afterAll, beforeAll, expect, test, vi } from "vitest";
import { applyOne } from "../src/store/replay";
import {
  parseChangeDetail,
  parseRewindPreview,
} from "../src/store/appStore";
import type { ChatMessage, SessionUpdate } from "../src/lib/types";

const SID = "sess_1";

interface Frame {
  jsonrpc: "2.0";
  id?: number;
  method?: string;
  params?: Record<string, unknown>;
}

type Reply = { result: unknown } | { error: { code: number; message: string } } | "hold";

// Minimal WS double: OPEN from birth, answers initialize/session/resume,
// records what the client sends, pushes server frames on demand, and lets a
// test answer other requests method by method (unanswered = held).
class FakeWebSocket {
  static OPEN = 1;
  static current: FakeWebSocket | null = null;
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  sent: Frame[] = [];
  /** Test hook: a reply per request, "hold" to answer later by hand. Static
   *  so it is in place before the store builds its socket. */
  static answer: ((method: string, params: Record<string, unknown>) => Reply | undefined) | null =
    null;
  /** Test hook: updates the bridge replays after a resume answer. */
  static replay: SessionUpdate[] | null = null;

  constructor(_url: string) {
    FakeWebSocket.current = this;
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    this.sent.push(frame);
    if (!frame.method || frame.id == null) return;
    const params = frame.params ?? {};
    const reply =
      frame.method === "initialize"
        ? { result: { protocolVersion: 2, capabilities: {} } }
        : frame.method === "session/resume"
          ? { result: {} }
          : (FakeWebSocket.answer?.(frame.method, params) ?? "hold");
    if (reply !== "hold") this.settle(frame.id, reply);
    if (frame.method === "session/resume" && FakeWebSocket.replay) {
      for (const update of FakeWebSocket.replay) this.update(update);
      this.update({ sessionUpdate: "replay_complete" });
    }
  }

  server(frame: Frame): void {
    this.onmessage?.({ data: JSON.stringify(frame) });
  }

  update(update: SessionUpdate): void {
    this.server({ jsonrpc: "2.0", method: "session/update", params: { sessionId: SID, update } });
  }

  /** Answer a held request. */
  settle(id: number, reply: Omit<Reply, "hold">): void {
    this.onmessage?.({ data: JSON.stringify({ jsonrpc: "2.0", id, ...reply }) });
  }

  requests(method: string): Frame[] {
    return this.sent.filter((f) => f.method === method && f.id != null);
  }

  last(method: string): Record<string, unknown> {
    return this.requests(method).at(-1)!.params!;
  }

  close(): void {
    this.readyState = 3;
  }
}

const fetchCalls: string[] = [];
const fetchMock = async (input: unknown): Promise<Response> => {
  const url = String(input);
  fetchCalls.push(url);
  const body = url.includes("/api/instances")
    ? JSON.stringify([{ id: "inst1", workspace: "/w", sessions: [{ sessionId: SID, updatedAt: 1 }] }])
    : url.includes("/api/quota")
      ? JSON.stringify({ glm: { kind: "unavailable" }, opencode: { kind: "not_configured" } })
      : "{}";
  return new Response(body, { status: 200, headers: { "Content-Type": "application/json" } });
};

beforeAll(() => {
  const backing = new Map<string, string>();
  (globalThis as Record<string, unknown>).localStorage = {
    getItem: (k: string) => backing.get(k) ?? null,
    setItem: (k: string, v: string) => void backing.set(k, String(v)),
    removeItem: (k: string) => void backing.delete(k),
    clear: () => void backing.clear(),
  };
  (globalThis as Record<string, unknown>).WebSocket = FakeWebSocket;
  (globalThis as Record<string, unknown>).fetch = fetchMock;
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
  });
  void useAppStore.getState().connectInstance("inst1");
  await vi.waitFor(() => expect(useAppStore.getState().connState).toBe("open"));
  await vi.waitFor(() => expect(useAppStore.getState().activeSessionId).toBe(SID));
  await vi.waitFor(() => expect(useAppStore.getState().loadingSession).toBe(false));
  return useAppStore;
}

type Store = Awaited<ReturnType<typeof connectedStore>>;

const userMessage = (id: string, extra: Partial<ChatMessage> = {}): ChatMessage => ({
  id,
  role: "user",
  createdAt: 0,
  parts: [{ type: "text", text: "hi" }],
  ...extra,
});

// ---------- the pure reads ----------

test("the change detail and the rewind preview read their wire shapes, dropping junk", () => {
  const detail = parseChangeDetail({
    files: 2,
    additions: 12,
    deletions: 3,
    state: "active",
    items: [
      {
        path: "src/a.ts",
        additions: 12,
        deletions: 3,
        writeCount: 2,
        toolNames: ["Edit", 7],
        patches: [{ oldStart: 1, lines: ["-old", "+new"] }],
      },
      { path: "", additions: 1 },
      null,
      "junk",
    ],
  });
  expect(detail.summary).toEqual({ files: 2, additions: 12, deletions: 3, state: "active" });
  expect(detail.files).toEqual([
    {
      path: "src/a.ts",
      additions: 12,
      deletions: 3,
      writeCount: 2,
      toolNames: ["Edit"],
      patches: [{ lines: ["-old", "+new"] }],
    },
  ]);
  // Nothing reported reads as an empty turn, never as a crash.
  expect(parseChangeDetail(null)).toEqual({ summary: { files: 0, additions: 0, deletions: 0 }, files: [] });

  const preview = parseRewindPreview({
    canApply: true,
    safeFiles: [
      { action: "restore", operationCount: 2, path: "src/a.ts", toolNames: ["Edit"] },
      { action: "delete", operationCount: 1, path: "src/new.ts", toolNames: ["Write"] },
    ],
    unsafeFiles: [
      { reason: "external_modified", path: "src/b.ts", operationCount: 1, message: "hash differs", toolNames: [] },
    ],
    ignoredFiles: [{ reason: "bash_ignored", path: "dist/out.js", operationCount: 3, toolNames: [] }],
  });
  expect(preview).toEqual({
    canApply: true,
    safeFiles: [
      { path: "src/a.ts", action: "restore", operationCount: 2 },
      { path: "src/new.ts", action: "delete", operationCount: 1 },
    ],
    unsafeFiles: [{ path: "src/b.ts", reason: "external_modified", message: "hash differs", operationCount: 1 }],
    ignoredFiles: [{ path: "dist/out.js", operationCount: 3 }],
  });
  expect(parseRewindPreview(null)).toBeNull();
  expect(parseRewindPreview("junk")).toBeNull();
  // canApply is read strictly: only a true allows the apply.
  expect(parseRewindPreview({ canApply: "yes" })?.canApply).toBe(false);
});

test("a compaction is one row through its lifecycle, and a turn summary lands on its user message", () => {
  const base = [userMessage("u1"), { id: "a1", role: "assistant", createdAt: 0, parts: [{ type: "text", text: "ok" }] }];
  let msgs = base;
  msgs = applyOne(msgs, { sessionUpdate: "compaction_update", compactionId: "c1", status: "in_progress" })!.messages!;
  expect(msgs.at(-1)?.parts).toEqual([{ type: "compaction", id: "c1", status: "in_progress" }]);
  // The end updates that row in place — no second divider.
  msgs = applyOne(msgs, { sessionUpdate: "compaction_update", compactionId: "c1", status: "completed", summary: [{ type: "text", text: "Earlier work…" }] })!.messages!;
  expect(msgs.filter((m) => m.parts.some((p) => p.type === "compaction"))).toHaveLength(1);
  expect(msgs.at(-1)?.parts).toEqual([
    { type: "compaction", id: "c1", status: "completed", summary: "Earlier work…" },
  ]);
  // A failure that arrives without a start still leaves a row, with its error.
  msgs = applyOne(msgs, { sessionUpdate: "compaction_update", compactionId: "c2", status: "failed", error: { message: "not compressed" } })!.messages!;
  expect(msgs.at(-1)?.parts.at(-1)).toEqual({ type: "compaction", id: "c2", status: "failed", error: "not compressed" });
  // An unknown status is not a lifecycle we draw.
  expect(applyOne(msgs, { sessionUpdate: "compaction_update", compactionId: "c3", status: "paused" })).toBeNull();

  // The turn summary: on the user message that started the turn, by id or by
  // its backend `mid`; the query handle rides along.
  const withMid = [...base, userMessage("u2", { mid: "sess_msg_2" })];
  const summary: SessionUpdate = {
    sessionUpdate: "_zcode_turn_summary",
    rowId: 9,
    entityId: "sess_msg_2",
    fileChanges: { additions: 5, deletions: 1, files: 1 },
  };
  const next = applyOne(withMid, summary)!.messages!;
  expect(next.at(-1)).toMatchObject({
    fileChanges: { additions: 5, deletions: 1, files: 1 },
    turnRef: { rowId: 9, entityId: "sess_msg_2" },
  });
  // Nothing to attach it to: no change at all.
  expect(applyOne(base, summary)).toBeNull();
});

// ---------- the store over the fake socket ----------

test("next-input suggestions arrive by push, cap at three, and go with the next prompt", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  const push = (texts: string[]) =>
    ws.update({
      sessionUpdate: "prompt_suggestions_update",
      suggestions: texts.map((text) => ({ prompt: [{ type: "text", text }] })),
    });

  push(["Run the tests", "Summarize", "Commit", "A fourth"]);
  expect(store.getState().suggestions).toEqual({
    sessionId: SID,
    texts: ["Run the tests", "Summarize", "Commit"],
  });
  // An empty list withdraws what was offered.
  push([]);
  expect(store.getState().suggestions).toBeNull();

  push(["Run the tests"]);
  FakeWebSocket.answer = (method) => (method === "_zcode/input_prediction" ? { result: { decision: "unavailable" } } : undefined);
  void store.getState().sendPrompt("mine");
  expect(store.getState().suggestions).toBeNull();
  await vi.waitFor(() => expect(store.getState().isRunning).toBe(true));
});

test("a typing pause asks for a continuation; only the newest confident answer shows", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  FakeWebSocket.answer = () => "hold";

  store.getState().requestPrediction("run");
  // Nothing goes out before the pause (~650ms, upstream's trigger window).
  expect(ws.requests("_zcode/input_prediction")).toHaveLength(0);
  await vi.waitFor(() => expect(ws.requests("_zcode/input_prediction")).toHaveLength(1), { timeout: 3_000 });
  const first = ws.requests("_zcode/input_prediction")[0]!;
  expect(first.params).toMatchObject({ sessionId: SID, draft: "run" });
  expect(typeof first.params!.requestId).toBe("string");

  // The draft moved on: a second ask, and the first answer is void.
  store.getState().requestPrediction("run the");
  await vi.waitFor(() => expect(ws.requests("_zcode/input_prediction")).toHaveLength(2), { timeout: 3_000 });
  const second = ws.requests("_zcode/input_prediction")[1]!;
  expect(second.params).toMatchObject({ draft: "run the" });
  ws.settle(first.id!, { result: { decision: "show", requestId: first.params!.requestId, candidates: [{ text: " stale" }] } });
  expect(store.getState().prediction).toBeNull();

  // The newest answer shows, with its request id echoed.
  ws.settle(second.id!, { result: { decision: "show", requestId: second.params!.requestId, candidates: [{ text: " parser", confidence: 0.9 }] } });
  await vi.waitFor(() =>
    expect(store.getState().prediction).toEqual({ sessionId: SID, draft: "run the", text: " parser" }),
  );

  // A quiet decision, an answer for another request, and a failure are all no hint.
  const ask = async (draft: string, reply: Record<string, unknown> | { error: { code: number; message: string } }) => {
    const before = ws.requests("_zcode/input_prediction").length;
    store.getState().requestPrediction(draft);
    await vi.waitFor(() => expect(ws.requests("_zcode/input_prediction").length).toBe(before + 1), { timeout: 3_000 });
    const req = ws.requests("_zcode/input_prediction").at(-1)!;
    ws.settle(req.id!, "error" in reply ? reply : { result: { requestId: req.params!.requestId, ...reply } });
  };
  await ask("a", { decision: "suppress_below_threshold", candidates: [] });
  expect(store.getState().prediction).toBeNull();
  await ask("ab", { decision: "show", requestId: "someone-else", candidates: [{ text: " x" }] });
  expect(store.getState().prediction).toBeNull();
  await ask("abc", { decision: "show", candidates: [] });
  expect(store.getState().prediction).toBeNull();
  await ask("abcd", { error: { code: -32603, message: "backend gone" } });
  expect(store.getState().prediction).toBeNull();
  // An empty draft asks nothing at all.
  const n = ws.requests("_zcode/input_prediction").length;
  store.getState().requestPrediction("");
  expect(ws.requests("_zcode/input_prediction")).toHaveLength(n);
});

test("the change-detail sheet loads a turn, previews its restore, and applies it", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  const turnRef = { rowId: 9, entityId: "u9" };
  FakeWebSocket.answer = (method) => {
    if (method === "_zcode/rewind/file_changes")
      return { result: { files: 1, additions: 12, deletions: 3, items: [{ path: "src/a.ts", additions: 12, deletions: 3, writeCount: 1, toolNames: ["Edit"], patches: [] }] } };
    if (method === "_zcode/rewind/preview")
      return { result: { canApply: true, safeFiles: [{ action: "restore", operationCount: 1, path: "src/a.ts", toolNames: [] }], unsafeFiles: [], ignoredFiles: [] } };
    if (method === "_zcode/rewind/apply") return "hold";
    return undefined;
  };

  store.getState().openChangeDetail(SID, turnRef);
  expect(store.getState().changeDetail?.status).toBe("loading");
  expect(ws.last("_zcode/rewind/file_changes")).toEqual({ sessionId: SID, ...turnRef });
  await vi.waitFor(() => expect(store.getState().changeDetail?.status).toBe("ready"));
  expect(store.getState().changeDetail?.files[0]?.path).toBe("src/a.ts");

  await store.getState().previewFileRewind();
  expect(store.getState().changeDetail?.preview?.canApply).toBe(true);
  expect(ws.last("_zcode/rewind/preview")).toEqual({ sessionId: SID, ...turnRef });

  const applying = store.getState().applyFileRewind();
  expect(store.getState().changeDetail?.applying).toBe(true);
  ws.settle(ws.requests("_zcode/rewind/apply")[0]!.id!, { result: { ack: { status: "accepted" } } });
  await applying;
  expect(store.getState().changeDetail).toBeNull();
  expect(store.getState().notice).toBe("notice.filesRestored");

  // A rejected apply keeps the sheet and says so; a failed load is an error state.
  FakeWebSocket.answer = (method) =>
    method === "_zcode/rewind/file_changes" ? { result: { files: 1, additions: 1, deletions: 0, items: [] } }
    : method === "_zcode/rewind/preview" ? { result: { canApply: true, safeFiles: [{ action: "restore", operationCount: 1, path: "p", toolNames: [] }], unsafeFiles: [], ignoredFiles: [] } }
    : method === "_zcode/rewind/apply" ? { result: { ack: { status: "rejected", reasonCode: "guard.turnBusy" } } }
    : undefined;
  store.getState().openChangeDetail(SID, turnRef);
  await vi.waitFor(() => expect(store.getState().changeDetail?.status).toBe("ready"));
  await store.getState().previewFileRewind();
  const toast = vi.fn();
  store.setState({ notify: toast });
  await store.getState().applyFileRewind();
  expect(store.getState().changeDetail?.applying).toBe(false);
  expect(toast).toHaveBeenCalledWith("restore files failed: rejected");

  FakeWebSocket.answer = () => ({ error: { code: -32603, message: "stale" } });
  store.getState().openChangeDetail(SID, { rowId: 10, entityId: "u10" });
  await vi.waitFor(() => expect(store.getState().changeDetail?.status).toBe("error"));
  expect(store.getState().changeDetail?.error).toBe("stale");
  store.getState().closeChangeDetail();
  expect(store.getState().changeDetail).toBeNull();
});

test("forking from a message opens the new session on the same bridge", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  FakeWebSocket.answer = (method) => (method === "session/fork" ? { result: { sessionId: "sess_fork" } } : undefined);

  expect(await store.getState().forkFrom(SID, "after:u1")).toBe(true);
  // cwd is REQUIRED by the V2 schema (the SDK rejects the request without it).
  expect(ws.last("session/fork")).toEqual({ sessionId: SID, cwd: "/w", cursorId: "after:u1" });
  await vi.waitFor(() => expect(store.getState().activeSessionId).toBe("sess_fork"));

  // A bridge that answers without a session is a failure, said on the banner.
  FakeWebSocket.answer = () => ({ result: {} });
  expect(await store.getState().forkFrom("sess_fork", "after:u1")).toBe(false);
  expect(store.getState().notice).toContain("fork failed");
});

test("setting a config option sends the V2 value type and normalizes the answer", async () => {
  const store = await connectedStore();
  const ws = FakeWebSocket.current!;
  FakeWebSocket.answer = (method) =>
    method === "session/set_config_option"
      ? {
          result: {
            configOptions: [{ configId: "mode", name: "Mode", category: "mode", currentValue: "plan" }],
          },
        }
      : undefined;

  await store.getState().setConfigOption("mode", "plan");
  // The unit fakes cannot validate request shapes: the SDK's V2 schema does.
  // It requires the typed value (a bare one is V1's) and names the id configId.
  expect(ws.last("session/set_config_option")).toEqual({
    sessionId: SID,
    configId: "mode",
    type: "id",
    value: "plan",
  });
  expect(store.getState().configOptions.map((o) => o.id)).toEqual(["mode"]);
});

test("archiving goes through the hub's archive route, and a failure is said", async () => {
  const store = await connectedStore();
  expect(await store.getState().archiveSession("inst1", "sess_9", true)).toBe(true);
  expect(fetchCalls.at(-1)).toContain("/api/instances/inst1/sessions/sess_9/archive");
  expect(await store.getState().archiveSession("inst1", "sess_9", false)).toBe(true);
  expect(fetchCalls.at(-1)).toContain("/api/instances/inst1/sessions/sess_9/unarchive");

  (globalThis as Record<string, unknown>).fetch = async () =>
    new Response("nope", { status: 500 });
  expect(await store.getState().archiveSession("inst1", "sess_9", true)).toBe(false);
  expect(store.getState().notice).toContain("archive failed");
  (globalThis as Record<string, unknown>).fetch = fetchMock;
});

test("an attach reads back the turn summaries of the turns it missed", async () => {
  const { useAppStore } = await import("../src/store/appStore");
  // A fresh connection whose resume replays one user message: the summaries
  // are read onto THAT transcript, once it has landed.
  FakeWebSocket.replay = [{ sessionUpdate: "user_message", messageId: "u_replayed", content: { type: "text", text: "hi" } }];
  const summaries = [{ rowId: 4, entityId: "u_replayed", fileChanges: { additions: 5, deletions: 1, files: 1 } }];
  FakeWebSocket.answer = (method) =>
    method === "_zcode/turn_summaries" ? { result: { summaries } } : undefined;
  useAppStore.getState().connectToHub({ hubUrl: "http://hub2/", token: "t" });
  useAppStore.setState({
    instances: [{ id: "inst1", workspace: "/w", sessions: [{ sessionId: SID, updatedAt: 1 }] }],
    pendingPrompts: {},
    messages: [],
  });
  void useAppStore.getState().connectInstance("inst1");
  await vi.waitFor(() => expect(useAppStore.getState().connState).toBe("open"));
  await vi.waitFor(() =>
    expect(useAppStore.getState().messages[0]?.turnRef).toEqual({ rowId: 4, entityId: "u_replayed" }),
  );
  expect(useAppStore.getState().messages[0]?.fileChanges).toEqual({ additions: 5, deletions: 1, files: 1 });
  expect(FakeWebSocket.current!.last("_zcode/turn_summaries")).toEqual({ sessionId: SID });
});
