// @vitest-environment node
// Engines (server ADR-0040, step one): which engine UI shows, and what a
// session of an engine may do. The pure rules first, then the store facts
// they read — the catalog, what a bridge announced at `initialize`, and the
// engine riding a create / resume / respawn.
import { beforeEach, expect, test } from "vitest";
import {
  engineLabel,
  engineOffered,
  instanceCapsOf,
  offeredEngines,
  sessionOps,
} from "../src/lib/engines";
import type { EngineProbe } from "../src/lib/types";

const probe = (
  kind: string,
  status: EngineProbe["probe"]["status"],
): EngineProbe => ({
  kind,
  label: kind === "antigravity" ? "Antigravity" : "ZCode",
  builtin: kind === "zcode",
  probe: { status, checkedAt: 1 },
});

const allOps = { fork: true, title: true, delete: true };
const noOps = { fork: false, title: false, delete: false };

// --- the picker -------------------------------------------------------------

test("an engine is offered when the hub lists it and its probe lets it be picked", () => {
  // The hub's catalog decides what exists: a custom agent, and an engine this
  // release has never heard of, are offered like any other — the client keeps
  // no list of its own. Only an error verdict stays off.
  expect(
    offeredEngines([
      probe("antigravity", "error"),
      probe("custom:mine", "ready"),
      probe("claude", "warning"),
      probe("zcode", "ready"),
    ]).map((e) => e.kind),
  ).toEqual(["zcode", "custom:mine", "claude"]);

  // A warning is still pickable, and the default engine leads whatever the
  // catalog's order.
  const listed = offeredEngines([
    probe("antigravity", "warning"),
    probe("zcode", "ready"),
  ]);
  expect(listed.map((e) => e.kind)).toEqual(["zcode", "antigravity"]);
  expect(offeredEngines(null)).toEqual([]);
});

test("the default engine is never held back by a verdict", () => {
  expect(engineOffered(probe("zcode", "error"))).toBe(true);
  expect(engineOffered(probe("antigravity", "error"))).toBe(false);
  expect(engineOffered(undefined)).toBe(false);
});

// --- what a session of an engine may do -------------------------------------

test("the default engine keeps every entry; another engine only what its bridge advertised", () => {
  // The ZCode bridge serves rename and delete over HTTP and declares neither.
  expect(sessionOps(undefined, undefined)).toEqual(allOps);
  expect(sessionOps("zcode", undefined)).toEqual(allOps);

  // Antigravity's relay declares none of the three.
  expect(sessionOps("antigravity", undefined)).toEqual(noOps);
  expect(
    sessionOps("antigravity", { fork: true, title: false, delete: true }),
  ).toEqual({
    fork: true,
    title: false,
    delete: true,
  });
  // Only an explicit true counts.
  expect(sessionOps("antigravity", { fork: undefined })).toEqual(noOps);
});

test("an engine's name comes from the first source that knows it", () => {
  expect(engineLabel(undefined, [])).toBe("ZCode");
  expect(engineLabel("zcode", [])).toBe("ZCode");
  // Nothing knows it: the kind itself, never a blank.
  expect(engineLabel("antigravity", [])).toBe("antigravity");
  // A source for another engine, or one with an empty label, counts for
  // nothing.
  expect(
    engineLabel("antigravity", [
      { kind: "zcode", label: "ZCode" },
      { kind: "antigravity", label: "" },
      { kind: "antigravity", label: "Antigravity" },
    ]),
  ).toBe("Antigravity");
});

test("a bridge's initialize answer is read per engine", () => {
  // The ZCode V2 face: fork declared over ACP, rename and delete over HTTP.
  expect(
    instanceCapsOf(
      {
        protocolVersion: 2,
        capabilities: { session: { fork: {}, archive: {} } },
      },
      undefined,
    ),
  ).toEqual({ ...noOps, fork: true, engine: null });
  // The hub's row names the engine for a bridge that announced none.
  expect(
    instanceCapsOf({ protocolVersion: 2, capabilities: {} }, "antigravity"),
  ).toEqual({
    ...noOps,
    engine: { kind: "antigravity", label: "" },
  });
  // A relay announces its agent over whatever its row says, and only what it
  // provides.
  expect(
    instanceCapsOf(
      {
        protocolVersion: 2,
        capabilities: { session: { fork: false, title: {} } },
        info: {
          _meta: { engine: { kind: "antigravity", label: "Antigravity" } },
        },
      },
      "zcode",
    ),
  ).toEqual({
    ...noOps,
    title: true,
    engine: { kind: "antigravity", label: "Antigravity" },
  });
});

// --- the store --------------------------------------------------------------

interface Frame {
  jsonrpc: "2.0";
  method?: string;
  id?: number;
  params?: Record<string, unknown>;
  result?: unknown;
}

// What the next bridge answers `initialize` with — scripted per test, because
// what a bridge announces is the fact under test.
let initResult: unknown = { protocolVersion: 2, capabilities: {} };

// Answers initialize + session/resume + session/new — everything the connect
// flow needs.
class FakeWebSocket {
  static OPEN = 1;
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;

  constructor(_url: string) {
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    const frame = JSON.parse(data) as Frame;
    if (frame.method === "initialize") this.reply(frame.id, initResult);
    else if (frame.method === "session/resume")
      this.reply(frame.id, { sessionId: "sess1" });
    else if (frame.method === "session/new")
      this.reply(frame.id, { sessionId: "sess_new" });
  }

  reply(id: number | undefined, result: unknown): void {
    this.onmessage?.({ data: JSON.stringify({ jsonrpc: "2.0", id, result }) });
  }

  close(): void {
    this.readyState = 3;
    this.onclose?.();
  }
}
(globalThis as Record<string, unknown>).WebSocket = FakeWebSocket;

const catalog: EngineProbe[] = [
  probe("zcode", "ready"),
  probe("antigravity", "warning"),
];
const relayCaps = {
  fork: false,
  title: false,
  delete: false,
  engine: { kind: "antigravity", label: "Antigravity" },
};
const RELAY_INIT = {
  protocolVersion: 2,
  capabilities: { session: { prompt: {}, mcp: {} } },
  info: {
    name: "zcode-acp-relay",
    version: "0.1.0",
    _meta: { engine: relayCaps.engine },
  },
};

let createBodies: Record<string, unknown>[] = [];
let discoveryRows: unknown[] = [];
// Where a test needs the store's own list write to be the last one.
let discoveryHangs = false;
let backendsCalls: string[] = [];
let backendsAnswer: () => Promise<Response> = () =>
  Promise.reject(new Error("hub unreachable"));

/** A catalog answer that resolves after `ms`, to order two in-flight reads. */
const delayedCatalog = (ms: number): Response =>
  ({
    status: 200,
    ok: true,
    json: async () => {
      await new Promise((r) => setTimeout(r, ms));
      return { ok: true, engines: catalog, rejected: [] };
    },
  }) as unknown as Response;

const catalogAnswer = () =>
  Promise.resolve(Response.json({ ok: true, engines: catalog }));

beforeEach(async () => {
  initResult = { protocolVersion: 2, capabilities: {} };
  createBodies = [];
  discoveryRows = [{ id: "i1", workspace: "/w" }];
  discoveryHangs = false;
  backendsCalls = [];
  backendsAnswer = () => Promise.reject(new Error("hub unreachable"));
  const backing = new Map<string, string>();
  (globalThis as Record<string, unknown>).localStorage = {
    getItem: (k: string) => backing.get(k) ?? null,
    setItem: (k: string, v: string) => backing.set(k, String(v)),
    removeItem: (k: string) => backing.delete(k),
    clear: () => backing.clear(),
  };
  (globalThis as Record<string, unknown>).fetch = async (
    input: unknown,
    init?: RequestInit,
  ): Promise<Response> => {
    const url = String(input);
    if (url.includes("/fs/list")) {
      if (url.includes("/i1/"))
        return new Response("unknown instance", { status: 404 });
      return Response.json({ root: "/w", entries: [], truncated: false });
    }
    if (url.includes("/api/settings/backends")) {
      backendsCalls.push(init?.method ?? "GET");
      return backendsAnswer();
    }
    if (url.endsWith("/api/instances") && init?.method === "POST") {
      createBodies.push(
        JSON.parse(String(init.body)) as Record<string, unknown>,
      );
      return Response.json({ id: "i2", reused: false });
    }
    if (url.includes("/api/instances")) {
      if (discoveryHangs) return new Promise<Response>(() => undefined);
      return Response.json(discoveryRows);
    }
    if (url.includes("/api/quota")) return Response.json([]);
    throw new Error(
      `test bug: no scripted response for ${init?.method} ${url}`,
    );
  };
  // The store is a module singleton: disconnectHub runs the connection-reset
  // patch, which is what clears the engine state between tests.
  const useAppStore = await store();
  useAppStore.getState().disconnectHub();
});

type AppStore = typeof import("../src/store/appStore").useAppStore;

async function store(): Promise<AppStore> {
  // Imported lazily so the localStorage stub above is in place first.
  const mod = await import("../src/store/appStore");
  return mod.useAppStore;
}

/** Attached to instance i1 on a stub hub. */
async function connectedStore(): Promise<AppStore> {
  const useAppStore = await store();
  useAppStore.getState().connectToHub({ hubUrl: "http://hub/", token: "t" });
  useAppStore.setState({
    instanceId: "i1",
    activeSessionId: "sess1",
    connState: "open",
    instances: [{ id: "i1", workspace: "/w" }],
  });
  return useAppStore;
}

test("a hub without the engine route is marked unsupported — no engine UI", async () => {
  backendsAnswer = () =>
    Promise.resolve(new Response("not found", { status: 404 }));
  const useAppStore = await connectedStore();

  await useAppStore.getState().loadEngines();

  expect(useAppStore.getState()).toMatchObject({
    engines: null,
    enginesUnsupported: true,
    enginesLoading: false,
  });
});

test("a hub that answered 404 is asked again on the next open — an in-place upgrade is picked up", async () => {
  backendsAnswer = () =>
    Promise.resolve(new Response("not found", { status: 404 }));
  const useAppStore = await connectedStore();
  await useAppStore.getState().loadEngines();

  // The hub upgraded without the app reconnecting: the next open must not
  // stay on the old verdict.
  backendsAnswer = catalogAnswer;
  await useAppStore.getState().loadEngines();

  expect(useAppStore.getState()).toMatchObject({
    engines: catalog,
    enginesUnsupported: false,
  });
});

test("the catalog lands with each engine's verdict; a re-probe is a POST", async () => {
  const useAppStore = await connectedStore();
  backendsAnswer = catalogAnswer;

  await useAppStore.getState().loadEngines();
  expect(useAppStore.getState()).toMatchObject({
    engines: catalog,
    enginesUnsupported: false,
  });

  await useAppStore.getState().loadEngines({ force: true });
  expect(backendsCalls).toEqual(["GET", "POST"]);
});

test("a failed read is unknown, not unsupported — the last catalog stands", async () => {
  const useAppStore = await connectedStore();
  backendsAnswer = catalogAnswer;
  await useAppStore.getState().loadEngines();

  backendsAnswer = () => Promise.reject(new Error("hub unreachable"));
  await useAppStore.getState().loadEngines();

  expect(useAppStore.getState()).toMatchObject({
    engines: catalog,
    enginesUnsupported: false,
    enginesLoading: false,
  });
});

test("a read still running absorbs a second ask", async () => {
  const useAppStore = await connectedStore();
  backendsAnswer = () => Promise.resolve(delayedCatalog(30));

  const first = useAppStore.getState().loadEngines();
  expect(useAppStore.getState().enginesLoading).toBe(true);
  await useAppStore.getState().loadEngines();
  expect(backendsCalls).toEqual(["GET"]);

  await first;
  expect(useAppStore.getState()).toMatchObject({
    engines: catalog,
    enginesLoading: false,
  });
});

test("an answer that lands after the server was switched is discarded", async () => {
  const useAppStore = await connectedStore();
  backendsAnswer = () => Promise.resolve(delayedCatalog(30));

  const pending = useAppStore.getState().loadEngines();
  useAppStore.getState().disconnectHub();
  useAppStore.getState().connectToHub({ hubUrl: "http://other/", token: "t2" });
  await pending;

  // The catalog describes the machine that was left.
  expect(useAppStore.getState().engines).toBeNull();
});

test("the previous server's late read does not clear the new server's loading flag", async () => {
  let reads = 0;
  backendsAnswer = () =>
    Promise.resolve(delayedCatalog(reads++ === 0 ? 20 : 60));
  const useAppStore = await connectedStore();

  const old = useAppStore.getState().loadEngines();
  useAppStore.getState().disconnectHub();
  useAppStore.getState().connectToHub({ hubUrl: "http://other/", token: "t2" });
  const current = useAppStore.getState().loadEngines();

  // The old read lands while the new server's is still in flight.
  await old;
  expect(useAppStore.getState().enginesLoading).toBe(true);
  await current;
  expect(useAppStore.getState()).toMatchObject({
    engines: catalog,
    enginesLoading: false,
  });
});

test("a disconnect forgets what the hub's bridges announced", async () => {
  const useAppStore = await connectedStore();
  backendsAnswer = catalogAnswer;
  useAppStore.setState({ instanceCaps: { i1: relayCaps } });
  await useAppStore.getState().loadEngines();

  useAppStore.getState().disconnectHub();

  expect(useAppStore.getState()).toMatchObject({
    instanceCaps: {},
    engines: null,
    enginesUnsupported: false,
  });
});

test("a dead bridge respawns as the engine it announced", async () => {
  const useAppStore = await connectedStore();
  useAppStore.setState({
    instances: [{ id: "i1", workspace: "/w", backendKind: "antigravity" }],
    instanceCaps: { i1: relayCaps },
  });

  // The fs route proves i1 gone; the retry rides the respawned instance.
  await useAppStore.getState().fsList("src");

  // Without the kind the hub would incubate a ZCode bridge, which could not
  // load the relay's store id.
  expect(createBodies).toEqual([
    {
      workspacePath: "/w",
      sessionId: "sess1",
      intent: "auto",
      backendKind: "antigravity",
    },
  ]);
});

test("a resume from another engine's history names that engine", async () => {
  const useAppStore = await connectedStore();

  await useAppStore
    .getState()
    .resumeProjectSession("/w", "sess1", "antigravity");
  // The default engine's resume is unchanged — no key on the wire.
  await useAppStore.getState().resumeProjectSession("/w", "sess2");

  expect(createBodies).toEqual([
    { workspacePath: "/w", sessionId: "sess1", backendKind: "antigravity" },
    { workspacePath: "/w", sessionId: "sess2" },
  ]);
});

test("what a bridge announces at initialize is remembered per instance", async () => {
  initResult = RELAY_INIT;
  const useAppStore = await connectedStore();

  await useAppStore
    .getState()
    .resumeProjectSession("/w", "sess1", "antigravity");

  expect(useAppStore.getState().instanceCaps["i2"]).toEqual(relayCaps);
});

test("a new session on another engine seeds its list row and its caps", async () => {
  initResult = RELAY_INIT;
  discoveryHangs = true;
  const useAppStore = await connectedStore();

  await expect(
    useAppStore.getState().createProjectSession("/w", "antigravity"),
  ).resolves.toBe(true);

  expect(createBodies).toEqual([
    { workspacePath: "/w", backendKind: "antigravity" },
  ]);
  // Discovery skips a conversation until its first prompt: the row is the
  // store's own, and carries the engine so it is tagged at once.
  expect(
    useAppStore.getState().instances.find((i) => i.id === "i2"),
  ).toMatchObject({
    backendKind: "antigravity",
    origin: "serve",
  });
  expect(useAppStore.getState()).toMatchObject({
    activeSessionId: "sess_new",
    instanceCaps: { i2: relayCaps },
  });
});
