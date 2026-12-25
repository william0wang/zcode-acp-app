// @vitest-environment node
// Session re-entry (ADR-0015): a resident session keeps its painted messages
// on re-entry; a tail that changed while we were GONE (a turn missed offline)
// replays into a CAPTURED batch that merges at the Seam instead of clearing
// the view. In-flight output survives only while the turn still runs; an
// unalignable view falls back to the streamed replay; { reload: true } skips
// the merge. Live-watched content carries the same ids into replay, so a
// re-entry right after watching a turn is a metadata-only no-op.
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
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  sent: Frame[] = [];
  private held: Array<number | undefined> = [];

  constructor(_url: string) {
    FakeWebSocket.current = this;
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    this.sent.push(frame);
    if (frame.method === "initialize") {
      this.reply(frame.id, {
        protocolVersion: 2,
        capabilities: {},
        info: { name: "zcode-acp-server", version: "0.44.1" },
      });
    } else if (frame.method === "session/resume") {
      this.held.push(frame.id);
    }
  }

  server(frame: Frame): void {
    this.onmessage?.({ data: JSON.stringify(frame) });
  }

  settleLoad(result: unknown): void {
    const id = this.held.shift();
    if (id !== undefined) this.reply(id, result);
  }

  loads(): Frame[] {
    return this.sent.filter((f) => f.method === "session/resume");
  }

  loadLimit(frame: Frame): unknown {
    // ACP V2 (ADR-0011): no `replayFrom` is the metadata-only attach; a
    // tail replay rides the bridge's `_zcode_tail` cursor.
    const from = (frame.params?.replayFrom ?? null) as { type?: string; limit?: unknown } | null;
    return from?.type === "_zcode_tail" ? (from.limit ?? null) : 0;
  }

  close(): void {
    this.readyState = 3; // CLOSED
  }

  private reply(id: number | undefined, result: unknown): void {
    if (id === undefined) return;
    this.server({ jsonrpc: "2.0", id, result });
  }
}

// Per-test instance/session pairs — every test attaches its own instance, so
// load counts are absolute (no cross-test offsets).
const INSTANCES: Array<{ id: string; sessionId: string }> = [];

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
      ? JSON.stringify(
          INSTANCES.map(({ id, sessionId }) => ({
            id,
            workspace: "/w",
            sessions: [{ sessionId, updatedAt: 1 }],
          })),
        )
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

const flush = () => new Promise((r) => setTimeout(r, 250));

// A replayed chunk; mid marks the replay batch (the merge's split key).
function replayChunk(
  ws: FakeWebSocket,
  sessId: string,
  text: string,
  opts: { mid?: boolean; messageId?: string } = {},
): void {
  ws.server({
    jsonrpc: "2.0",
    method: "session/update",
    params: {
      sessionId: sessId,
      update: {
        sessionUpdate: "agent_message_chunk",
        content: { type: "text", text },
        ...(opts.messageId ? { messageId: opts.messageId } : {}),
      },
      ...(opts.mid === false
        ? {}
        : {
            _meta: { zcode: { mid: `stored_${text}` } },
          }),
    },
  });
}

// Attach to a FRESH instance (its own WebSocket) and wait for the session's
// first tail replay to be in flight.
async function attach(
  sessionId: string,
): Promise<{
  store: (typeof import("../src/store/appStore"))["useAppStore"];
  ws: FakeWebSocket;
}> {
  const { useAppStore } = await import("../src/store/appStore");
  const store = useAppStore;
  const instId = `inst_${sessionId}`;
  INSTANCES.push({ id: instId, sessionId });
  store.getState().connectToHub({ hubUrl: "http://hub", token: "t" });
  await vi.waitFor(() => expect(store.getState().instances.length).toBe(INSTANCES.length));
  // A previous test's instance stays connected: detach before connecting the
  // next one so each test owns exactly one socket and one session view.
  const prev = store.getState().instanceId;
  if (prev && prev !== instId) void store.getState().closeSession();
  void store.getState().connectInstance(instId);
  await vi.waitFor(() => expect(store.getState().connState).toBe("open"));
  await vi.waitFor(() => expect(store.getState().activeSessionId).toBe(sessionId));
  const ws = FakeWebSocket.current!;
  await vi.waitFor(() => expect(ws.loads().length).toBe(1));
  return { store, ws };
}

test("resident re-entry keeps the painted view; a missed turn merges at the Seam; a Far Behind view reloads", async () => {
  const { store, ws } = await attach("sess_a");
  const state = () => store.getState();
  const has = (needle: string) =>
    state().messages.some((m) => JSON.stringify(m.parts).includes(needle));
  const byId = (id: string) => state().messages.find((m) => m.id === id);

  // Initial tail replay: two stored messages.
  replayChunk(ws, "sess_a", "H1", { messageId: "mid_h1" });
  replayChunk(ws, "sess_a", "H2", { messageId: "mid_h2" });
  ws.settleLoad({
    replayMeta: { cursor: "c0", hasMore: true, totalMessages: 2, lastMessageId: "mid_h2" },
  });
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(has("H1")).toBe(true);
  expect(has("H2")).toBe(true);

  // Resident re-entry with nothing new: one metadata-only load, no replay,
  // the painted array keeps its identity.
  const painted1 = state().messages;
  void state().loadSession("sess_a");
  await vi.waitFor(() => expect(ws.loads().length).toBe(2));
  expect(ws.loadLimit(ws.loads()[1])).toBe(0);
  ws.settleLoad({
    replayMeta: { cursor: "c0", hasMore: true, totalMessages: 2, lastMessageId: "mid_h2", turnActive: false },
  });
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(state().messages).toBe(painted1); // untouched, not re-rendered

  // A turn ran while we were GONE (offline, another surface): the painted
  // view never saw H3. The reconcile reports the moved tail id; the captured
  // replay repeats H2 and adds H3 — the merge keeps H1/H2 painted
  // (identity-stable) and appends only what is new. No cleared view.
  const painted2 = state().messages;
  void state().loadSession("sess_a");
  await vi.waitFor(() => expect(ws.loads().length).toBe(3));
  expect(ws.loadLimit(ws.loads()[2])).toBe(0);
  ws.settleLoad({
    replayMeta: { cursor: "c0", hasMore: true, totalMessages: 3, lastMessageId: "mid_h3", turnActive: false },
  });
  await vi.waitFor(() => expect(ws.loads().length).toBe(4));
  expect(ws.loadLimit(ws.loads()[3])).toBe(30); // captured tail replay
  replayChunk(ws, "sess_a", "H2", { messageId: "mid_h2" });
  replayChunk(ws, "sess_a", "H3", { messageId: "mid_h3" });
  ws.settleLoad({
    replayMeta: { cursor: "c1", hasMore: true, totalMessages: 3, lastMessageId: "mid_h3" },
  });
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(has("H1")).toBe(true);
  expect(has("H2")).toBe(true);
  expect(has("H3")).toBe(true);
  // H1/H2 kept their object identity: no re-render of the settled view.
  expect(byId("mid_h1")).toBe(painted2[0]);
  expect(byId("mid_h2")).toBe(painted2[1]);
  // Exactly one metadata reconcile + one tail replay for the re-entry.
  expect(ws.loads().length).toBe(4);

  // Far Behind: the replay shares no anchor with the painted view — the
  // merge returns null, the view clears, and the tail streams the
  // traditional way (captured attempt first, streamed replay after).
  void state().loadSession("sess_a");
  await vi.waitFor(() => expect(ws.loads().length).toBe(5));
  ws.settleLoad({
    replayMeta: { cursor: "cx", hasMore: false, totalMessages: 50, lastMessageId: "mid_x50", turnActive: false },
  });
  await vi.waitFor(() => expect(ws.loads().length).toBe(6));
  expect(ws.loadLimit(ws.loads()[5])).toBe(30);
  replayChunk(ws, "sess_a", "FRESH", { messageId: "mid_fresh" });
  ws.settleLoad({
    replayMeta: { cursor: "cx", hasMore: false, totalMessages: 50, lastMessageId: "mid_fresh" },
  });
  // The merge failed (no anchor): the cleared view re-requests the tail.
  await vi.waitFor(() => expect(ws.loads().length).toBe(7));
  expect(ws.loadLimit(ws.loads()[6])).toBe(30);
  replayChunk(ws, "sess_a", "FRESH", { messageId: "mid_fresh" });
  ws.settleLoad({
    replayMeta: { cursor: "cx", hasMore: false, totalMessages: 50, lastMessageId: "mid_fresh" },
  });
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(has("FRESH")).toBe(true);
  expect(has("H1")).toBe(false); // the unalignable view was dropped
});

test("in-flight output carries only while the turn still runs; a restored turn re-enters running", async () => {
  const { store, ws } = await attach("sess_b");
  const state = () => store.getState();
  const has = (needle: string) =>
    state().messages.some((m) => JSON.stringify(m.parts).includes(needle));
  const turnState = (running: boolean) =>
    ws.server({
      jsonrpc: "2.0",
      method: "session/update",
      params: {
        sessionId: "sess_b",
        update: { sessionUpdate: "state_update", state: running ? "running" : "idle" },
      },
    });

  // Seed one stored message.
  replayChunk(ws, "sess_b", "S1", { messageId: "mid_s1" });
  ws.settleLoad({
    replayMeta: { cursor: "c0", hasMore: false, totalMessages: 1, lastMessageId: "mid_s1" },
  });
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(has("S1")).toBe(true);

  // A foreign turn is streaming: its text is NOT in the journal yet.
  turnState(true);
  replayChunk(ws, "sess_b", "PART", { mid: false, messageId: "mid_part" });
  await flush();
  expect(has("PART")).toBe(true);
  expect(state().isRunning).toBe(true);

  // Re-entry with the turn still active: the captured replay (journal only,
  // no PART yet) must KEEP the in-flight text and restore the running state.
  void state().loadSession("sess_b");
  await vi.waitFor(() => expect(ws.loads().length).toBe(2));
  ws.settleLoad({
    replayMeta: { cursor: "c0", hasMore: false, totalMessages: 1, lastMessageId: "mid_s1", turnActive: true },
  });
  await vi.waitFor(() => expect(ws.loads().length).toBe(3));
  replayChunk(ws, "sess_b", "S1", { messageId: "mid_s1" });
  ws.settleLoad({
    replayMeta: { cursor: "c0", hasMore: false, totalMessages: 1, lastMessageId: "mid_s1", turnActive: true },
  });
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(has("PART")).toBe(true); // in-flight output survived the merge
  expect(state().isRunning).toBe(true); // running UI restored

  // The turn ends: the settle caches a settled snapshot and the running
  // state clears.
  turnState(false);
  await flush();
  expect(state().isRunning).toBe(false);
});

test("{ reload: true } skips the merge and streams the replay over a cleared view", async () => {
  const { store, ws } = await attach("sess_c");
  const state = () => store.getState();
  const has = (needle: string) =>
    state().messages.some((m) => JSON.stringify(m.parts).includes(needle));

  replayChunk(ws, "sess_c", "R1", { messageId: "mid_r1" });
  ws.settleLoad({
    replayMeta: { cursor: "c0", hasMore: false, totalMessages: 1, lastMessageId: "mid_r1" },
  });
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(has("R1")).toBe(true);

  // The caller knows the history was rewritten (edit/retry): no reconcile,
  // no capture, no merge — straight to the streamed replay.
  void state().loadSession("sess_c", { reload: true });
  await vi.waitFor(() => expect(ws.loads().length).toBe(2));
  expect(ws.loadLimit(ws.loads()[1])).toBe(30); // straight to the replay
  replayChunk(ws, "sess_c", "REWRITTEN", { messageId: "mid_rw" });
  ws.settleLoad({
    replayMeta: { cursor: "cx", hasMore: false, totalMessages: 1, lastMessageId: "mid_rw" },
  });
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(has("REWRITTEN")).toBe(true);
  expect(has("R1")).toBe(false);
  expect(ws.loads().length).toBe(2); // one load, no reconcile
});

// ACP V2 carries the slash menu on the `session/resume` RESPONSE alone (no
// `available_commands_update` notification, unlike V1), so every attach path
// has to take it from there — a re-entry that leaves the list cleared empties
// the "/" completion menu for the rest of the session.
test("the slash menu survives every re-entry path (V2: availableCommands ride the resume response)", async () => {
  const { store, ws } = await attach("sess_menu");
  const state = () => store.getState();
  const menu = () => state().availableCommands.map((c) => c.name);
  const commands = [{ name: "compact", description: "Compress the context" }];
  const settled = (lastMessageId: string, totalMessages: number, turnActive = false) => ({
    availableCommands: commands,
    replayMeta: {
      cursor: "c0",
      hasMore: false,
      totalMessages,
      lastMessageId,
      turnActive,
    },
  });

  // First attach (the streamed replay).
  replayChunk(ws, "sess_menu", "M1", { messageId: "mid_m1" });
  ws.settleLoad(settled("mid_m1", 1));
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(menu()).toEqual(["compact"]);

  // Resident re-entry, nothing changed.
  void state().loadSession("sess_menu");
  await vi.waitFor(() => expect(ws.loads().length).toBe(2));
  ws.settleLoad(settled("mid_m1", 1));
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(menu()).toEqual(["compact"]);

  // A turn landed while we were away: the captured tail replay.
  void state().loadSession("sess_menu");
  await vi.waitFor(() => expect(ws.loads().length).toBe(3));
  ws.settleLoad(settled("mid_m2", 2));
  await vi.waitFor(() => expect(ws.loads().length).toBe(4));
  replayChunk(ws, "sess_menu", "M1", { messageId: "mid_m1" });
  replayChunk(ws, "sess_menu", "M2", { messageId: "mid_m2" });
  ws.settleLoad(settled("mid_m2", 2));
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(menu()).toEqual(["compact"]);
});

// ACP V2 puts `replayMeta` under `_meta.zcode.replayMeta` and spells option ids
// as `configId` (no separate `modes` block). Reading only V1 top-level fields
// left `readReplayMeta === null` (wiping `isRunning` to false on every resume,
// collapsing the live thinking card, breaking pagination and cache reconcile)
// and left `configOptions[i].id === undefined` (breaking model/mode/thought
// sheets and `currentModeId`).
test("V2 session/resume restores running state, pagination, cache reconcile, configOptions, and currentModeId", async () => {
  const { store, ws } = await attach("sess_v2_meta");
  const state = () => store.getState();
  const v2ConfigOptions = [
    {
      configId: "mode",
      name: "Mode",
      category: "mode",
      currentValue: "plan",
      options: [
        { value: "build", name: "Build" },
        { value: "plan", name: "Plan" },
      ],
    },
    {
      configId: "thought",
      name: "Thought",
      category: "thought_level",
      currentValue: "high",
      options: [
        { value: "low", name: "Low" },
        { value: "high", name: "High" },
      ],
    },
  ];
  const v2Result = (lastMessageId: string, totalMessages: number, turnActive: boolean) => ({
    configOptions: v2ConfigOptions,
    _meta: {
      zcode: {
        replayMeta: {
          cursor: "c_v2",
          hasMore: true,
          totalMessages,
          lastMessageId,
          turnActive,
        },
      },
    },
  });

  // First attach while a turn is running: isRunning + activity + pagination +
  // normalized configOptions + currentModeId must all come through.
  replayChunk(ws, "sess_v2_meta", "Working", { messageId: "mid_v2_1" });
  ws.settleLoad(v2Result("mid_v2_1", 42, true));
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(state().isRunning).toBe(true);
  expect(state().sessionStates["sess_v2_meta"]?.running).toBe(true);
  expect(state().hasMore).toBe(true);
  expect(state().replayCursor).toBe("c_v2");
  expect(state().totalMessages).toBe(42);
  expect(state().configOptions.map((o) => o.id)).toEqual(["mode", "thought"]);
  expect(state().currentModeId).toBe("plan");

  // Turn ends, then resident re-entry with unchanged tail: V2 `_meta.zcode.replayMeta`
  // must hit the metadata-only unchanged path (1 load, NOT a redundant tail replay).
  ws.server({
    jsonrpc: "2.0",
    method: "session/update",
    params: {
      sessionId: "sess_v2_meta",
      update: { sessionUpdate: "state_update", state: "idle", stopReason: "end_turn" },
    },
  });
  await flush();
  expect(state().isRunning).toBe(false);

  void state().loadSession("sess_v2_meta");
  await vi.waitFor(() => expect(ws.loads().length).toBe(2));
  ws.settleLoad(v2Result("mid_v2_1", 42, false));
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(ws.loads().length).toBe(2);
  expect(state().configOptions.map((o) => o.id)).toEqual(["mode", "thought"]);
  expect(state().currentModeId).toBe("plan");
});

test("V2 state_update running outranks stale replayMeta.turnActive:false and surfaces turn-error notices", async () => {
  const { store, ws } = await attach("sess_v2_state_wins");
  const state = () => store.getState();
  const has = (needle: string) =>
    state().messages.some((m) => JSON.stringify(m.parts).includes(needle));
  const v2Meta = (lastMessageId: string, totalMessages: number, turnActive: boolean) => ({
    _meta: {
      zcode: {
        replayMeta: {
          cursor: "c_state",
          hasMore: false,
          totalMessages,
          lastMessageId,
          turnActive,
        },
      },
    },
  });

  // Initial load: settled idle view.
  replayChunk(ws, "sess_v2_state_wins", "Done", { messageId: "mid_sw_1" });
  ws.settleLoad(v2Meta("mid_sw_1", 1, false));
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(state().isRunning).toBe(false);

  // Re-entry while a compaction or turn is active: the bridge sends V2
  // `state_update { state: "running" }` during the resume flight while
  // `replayMeta.turnActive` is still false. Must NOT treat as unchanged and
  // must keep `isRunning === true`.
  void state().loadSession("sess_v2_state_wins");
  await vi.waitFor(() => expect(ws.loads().length).toBe(2));
  ws.server({
    jsonrpc: "2.0",
    method: "session/update",
    params: {
      sessionId: "sess_v2_state_wins",
      update: { sessionUpdate: "state_update", state: "running", _meta: { zcode: { loading: { stage: "resume" } } } },
    },
  });
  ws.server({
    jsonrpc: "2.0",
    method: "session/update",
    params: {
      sessionId: "sess_v2_state_wins",
      update: { sessionUpdate: "state_update", state: "running" },
    },
  });
  ws.settleLoad(v2Meta("mid_sw_1", 1, false));
  // Because turnActive resolved true from state_update, a tail replay follows.
  await vi.waitFor(() => expect(ws.loads().length).toBe(3));
  replayChunk(ws, "sess_v2_state_wins", "Done", { messageId: "mid_sw_1" });
  replayChunk(ws, "sess_v2_state_wins", "Live", { messageId: "mid_sw_2" });
  ws.server({
    jsonrpc: "2.0",
    method: "session/update",
    params: {
      sessionId: "sess_v2_state_wins",
      update: { sessionUpdate: "state_update", state: "running" },
    },
  });
  ws.settleLoad(v2Meta("mid_sw_2", 2, false));
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  expect(has("Live")).toBe(true);
  expect(state().isRunning).toBe(true);
  expect(state().sessionStates["sess_v2_state_wins"]?.running).toBe(true);

  // Turn fails with an error reason: surface it in `notice`, then clear when
  // the next turn starts.
  ws.server({
    jsonrpc: "2.0",
    method: "session/update",
    params: {
      sessionId: "sess_v2_state_wins",
      update: {
        sessionUpdate: "state_update",
        state: "idle",
        stopReason: "error",
        error: { message: "upstream 502" },
      },
    },
  });
  await flush();
  expect(state().isRunning).toBe(false);
  expect(state().notice).toBe("turn failed: upstream 502");

  ws.server({
    jsonrpc: "2.0",
    method: "session/update",
    params: {
      sessionId: "sess_v2_state_wins",
      update: { sessionUpdate: "state_update", state: "running" },
    },
  });
  await flush();
  expect(state().isRunning).toBe(true);
  expect(state().notice).toBeNull();
});

test("an incomplete assistant tail (in-progress tool call) forces a tail replay even when lastMessageId matches", async () => {
  const { store, ws } = await attach("sess_tail_inc");
  const state = () => store.getState();
  const v2Meta = (lastMessageId: string, totalMessages: number) => ({
    _meta: {
      zcode: {
        replayMeta: {
          cursor: "c_inc",
          hasMore: false,
          totalMessages,
          lastMessageId,
          turnActive: false,
        },
      },
    },
  });

  // Initial load leaves an assistant message with an in_progress tool card.
  replayChunk(ws, "sess_tail_inc", "Running tool", { messageId: "mid_inc_1" });
  ws.server({
    jsonrpc: "2.0",
    method: "session/update",
    params: {
      sessionId: "sess_tail_inc",
      update: {
        sessionUpdate: "tool_call",
        toolCallId: "tc_1",
        title: "Bash",
        status: "in_progress",
      },
      _meta: { zcode: { mid: "stored_tc" } },
    },
  });
  ws.settleLoad(v2Meta("mid_inc_1", 1));
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();

  // Re-entry with identical lastMessageId and turnActive:false: must NOT take
  // the unchanged shortcut because the tool card is still in_progress.
  void state().loadSession("sess_tail_inc");
  await vi.waitFor(() => expect(ws.loads().length).toBe(2));
  ws.settleLoad(v2Meta("mid_inc_1", 1));
  await vi.waitFor(() => expect(ws.loads().length).toBe(3));
  replayChunk(ws, "sess_tail_inc", "Running tool", { messageId: "mid_inc_1" });
  ws.server({
    jsonrpc: "2.0",
    method: "session/update",
    params: {
      sessionId: "sess_tail_inc",
      update: {
        sessionUpdate: "tool_call",
        toolCallId: "tc_1",
        title: "Bash",
        status: "completed",
      },
      _meta: { zcode: { mid: "stored_tc" } },
    },
  });
  ws.settleLoad(v2Meta("mid_inc_1", 1));
  await vi.waitFor(() => expect(state().loadingSession).toBe(false));
  await flush();
  const toolPart = state()
    .messages.flatMap((m) => m.parts)
    .find((p) => p.type === "tool-call" && p.toolCallId === "tc_1");
  expect(toolPart?.type === "tool-call" && toolPart.status).toBe("completed");
});
