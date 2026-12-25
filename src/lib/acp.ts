import type { SessionUpdate } from "./types";

export type AcpConnectionState = "connecting" | "open" | "closed";

// Deadline for open + initialize; WS events alone can't be trusted to fire
// (zombie sockets after deep sleep / network switch).
const CONNECT_TIMEOUT_MS = 15_000;

/** This client's version, announced at initialize. */
const APP_VERSION = "2.0.0";

export interface ServerRequest {
  id: number;
  method: string;
  params: Record<string, unknown>;
}

export interface AcpHandlers {
  onState: (state: AcpConnectionState) => void;
  // `meta` is the notification-level `_meta` (replay flags like
  // zcode.collapsed ride there, not inside the update).
  onUpdate: (sessionId: string, update: SessionUpdate, meta?: unknown) => void;
  onServerRequest: (
    req: ServerRequest,
    respond: (result: unknown) => void,
  ) => void;
  onCancelRequest: (id: number) => void;
  // Running state, derived from the V2 `state_update` update (ADR-0011; the
  // update itself still reaches `onUpdate`). `running` covers every non-idle
  // state; an attach marker is the standard `running` state carrying
  // `_meta.zcode.loading`. The idle snapshot carries the wall time (`turnMs`,
  // plus `llmMs` — the LLM-only clock, wall time minus the union of
  // tool-execution windows) and its stop reason. `tps` is the bridge's own
  // figure: the rate the turn ended with on an idle snapshot, its estimate so
  // far on a running one (bridge ADR-0037, 2026-12-11); absent on an older
  // bridge and until a running turn has a reading.
  onTurnState?: (
    sessionId: string,
    running: boolean,
    turn?: {
      turnMs?: number;
      llmMs?: number;
      tps?: number;
      stopReason?: string;
      error?: string;
      loading?: unknown;
    },
  ) => void;
  // A subagent child session's transcript (ADR-0011 R5): the bridge addresses
  // the child's `session/update` frames to the CHILD id and sends them to the
  // parent session's holders. `isChildSession` routes such a frame to
  // `onChildUpdate` alone — never to the parent-facing handlers.
  isChildSession?: (sessionId: string) => boolean;
  onChildUpdate?: (sessionId: string, update: SessionUpdate, meta?: unknown) => void;
  // Bridge extension `_zcode/workflowListChanged` (bridge 0.57.0): the
  // directory watch fired — a workflow was saved/deleted/moved by any means
  // on the connected instance.
  onWorkflowListChanged?: () => void;
  // Bridge extension `_zcode/session_closed` (ADR-0006): another client
  // retired this conversation through the hub (one copy per session alias
  // reaches every attached socket). The receiver retires it locally the
  // same way its own close would — never a resume.
  onSessionClosed?: (sessionId: string) => void;
  // Bridge extension `_zcode/queue_changed`: upstream's prompt queue view
  // for the session (items, autoDrain, followupMode, inputRouting,
  // availability) — the single source for the queued-prompt UI.
  onQueueChanged?: (sessionId: string, view: Record<string, unknown>) => void;
  // V2 `prompt_suggestions_update` (ADR-0011 R7): next-input suggestions for
  // an idle session — plain texts; an empty list withdraws them.
  onSuggestions?: (sessionId: string, texts: string[]) => void;
}

interface PendingEntry {
  resolve: (value: unknown) => void;
  reject: (err: Error) => void;
}

// initialize result (ACP V2): the capability probe we consume is typed; the
// bridge's extensions ride in capabilities._meta (server ADR-0039).
export interface AcpInitializeResult {
  protocolVersion?: number;
  info?: {
    name?: string;
    version?: string;
    title?: string;
    // The engine behind this bridge (server ADR-0040): a relay announces its
    // external agent; the ZCode engine announces nothing.
    _meta?: { engine?: { kind?: unknown; label?: unknown } };
  };
  capabilities?: {
    session?: Record<string, unknown>;
    // The combined quota (`quota/status`: pools + meters).
    quota?: Record<string, unknown>;
    _meta?: {
      zcode?: {
        fs?: boolean;
        queue?: boolean;
        prediction?: boolean;
        fileRewind?: boolean;
        changeDetail?: boolean;
        partialInput?: boolean;
        childSessions?: boolean;
      };
    };
    [key: string]: unknown;
  };
  [key: string]: unknown;
}

/** A request the agent answered with an error (code and data ride along). */
export class AcpRequestError extends Error {
  constructor(
    message: string,
    readonly code?: number,
    readonly data?: Record<string, unknown>,
  ) {
    super(message);
    this.name = "AcpRequestError";
  }
}

/** The bridge is too old for this client (it answered a V1 handshake). */
export class BridgeTooOldError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "BridgeTooOldError";
  }
}

/** A V2 prompt's text blocks joined (`[{type: "text", text}]`). */
function contentTextOf(prompt: unknown): string {
  if (!Array.isArray(prompt)) return "";
  return prompt
    .map((b) =>
      b && typeof b === "object" && (b as { type?: unknown }).type === "text"
        ? String((b as { text?: unknown }).text ?? "")
        : "",
    )
    .join("");
}

// One AcpConnection owns one WebSocket, bound to one bridge instance for its
// whole lifetime (REMOTE-CLIENTS.md). Reconnection means building a new one.
export class AcpConnection {
  private ws: WebSocket | null = null;
  private nextId = 1;
  private pending = new Map<number, PendingEntry>();
  private closedByUs = false;

  constructor(
    private readonly hubUrl: string,
    private readonly token: string,
    private readonly instanceId: string,
    private readonly handlers: AcpHandlers,
  ) {}

  // Resolves once the socket is open and the V2 `initialize` has completed; the
  // result carries the agent capabilities for feature gating. A bridge that
  // answers anything but protocol 2 is too old for this client (ADR-0011:
  // V2 only, no fallback) and rejects with BridgeTooOldError.
  connect(): Promise<AcpInitializeResult> {
    return new Promise((resolve, reject) => {
      let settled = false;
      // A zombie socket (deep sleep, network switch) can sit open forever
      // without ever answering `initialize` — no WS event fires, so without
      // this deadline the connect() promise hangs and the reconnect loop
      // stalls with it.
      const timeout = setTimeout(() => {
        if (settled) return;
        settled = true;
        this.close();
        reject(new Error("connect timed out"));
      }, CONNECT_TIMEOUT_MS);
      this.handlers.onState("connecting");
      const ws = new WebSocket(this.wsUrl());
      this.ws = ws;
      const settle = <T>(fn: (v: T) => void, arg: T) => {
        if (settled) return;
        settled = true;
        clearTimeout(timeout);
        fn(arg);
      };

      ws.onopen = () => {
        this.request("initialize", {
          protocolVersion: 2,
          info: { name: "zcode-acp-app", version: APP_VERSION },
          capabilities: {
            // Form elicitation carries ExitPlanMode / AskUserQuestion. URL
            // elicitation (an MCP server's browser authorization) has no
            // screen here and is not declared: the bridge sends the form only
            // to clients that did, and opens the browser on its own machine
            // when nobody takes it.
            elicitation: { form: {} },
            // Next-input suggestions (prompt_suggestions_update), draft
            // completion and standard rewind cursors (ACP 2.16.0) are phone
            // affordances (ADR-0011 amendment).
            session: { promptSuggestions: {}, rewind: {} },
          },
        }).then(
          (result) => {
            const init = result as AcpInitializeResult;
            if (init.protocolVersion !== 2) {
              settle(reject, new BridgeTooOldError("bridge does not speak ACP V2"));
              this.close();
              return;
            }
            settle(resolve, init);
            this.handlers.onState("open");
          },
          (err: Error) => {
            settle(reject, err);
            this.close();
          },
        );
      };
      ws.onerror = () => {
        settle(
          reject,
          new Error("WebSocket error (bad URL, token, or instance id)"),
        );
      };
      ws.onclose = () => {
        this.failAllPending(new Error("connection closed"));
        settle(reject, new Error("connection closed before open"));
        if (!this.closedByUs) this.handlers.onState("closed");
      };
      ws.onmessage = (ev) => {
        if (typeof ev.data === "string") this.handleMessage(ev.data);
        // Binary frames are ignored per contract.
      };
    });
  }

  request(
    method: string,
    params: Record<string, unknown> = {},
  ): Promise<unknown> {
    const ws = this.ws;
    if (!ws || ws.readyState !== WebSocket.OPEN) {
      return Promise.reject(new Error("connection not open"));
    }
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      // No timeout: session/prompt legitimately runs for minutes.
      ws.send(JSON.stringify({ jsonrpc: "2.0", id, method, params }));
    });
  }

  notify(method: string, params: Record<string, unknown> = {}): void {
    this.send({ jsonrpc: "2.0", method, params });
  }

  respondServerRequest(id: number, result: unknown): void {
    this.send({ jsonrpc: "2.0", id, result });
  }

  close(): void {
    this.closedByUs = true;
    this.failAllPending(new Error("connection closed"));
    this.ws?.close();
    this.ws = null;
  }

  private wsUrl(): string {
    const url = new URL(this.hubUrl);
    if (url.protocol === "https:") url.protocol = "wss:";
    else if (url.protocol === "http:") url.protocol = "ws:";
    // ws:/wss: pass through unchanged
    url.pathname = url.pathname.replace(/\/+$/, "") + "/acp";
    // Browsers cannot set WS headers, hence ?token= (per contract).
    url.searchParams.set("instance", this.instanceId);
    url.searchParams.set("token", this.token);
    return url.toString();
  }

  private send(msg: unknown): void {
    const ws = this.ws;
    if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(msg));
  }

  private handleMessage(data: string): void {
    let msg: {
      id?: number;
      method?: string;
      params?: Record<string, unknown>;
      result?: unknown;
      error?: { message?: string; code?: number; data?: unknown };
      _meta?: unknown;
    };
    try {
      msg = JSON.parse(data);
    } catch {
      return;
    }

    if (typeof msg.method === "string") {
      if (msg.id !== undefined) {
        // Server -> client request (permission / elicitation).
        this.handlers.onServerRequest(
          { id: msg.id, method: msg.method, params: msg.params ?? {} },
          (result) => this.respondServerRequest(msg.id as number, result),
        );
      } else if (msg.method === "session/update") {
        // The replay `_meta` (zcode.collapsed etc.) is TOP-LEVEL on the
        // notification per the wire contract; params-level is a fallback.
        const p = msg.params as
          | { sessionId?: string; update?: SessionUpdate; _meta?: unknown }
          | undefined;
        if (p && typeof p.sessionId === "string" && p.update) {
          const meta = msg._meta ?? p._meta;
          if (this.handlers.isChildSession?.(p.sessionId)) {
            this.handlers.onChildUpdate?.(p.sessionId, p.update, meta);
            return;
          }
            if (p.update.sessionUpdate === "state_update") {
              this.dispatchState(p.sessionId, p.update);
            } else if (p.update.sessionUpdate === "prompt_suggestions_update") {
              const list = Array.isArray(p.update.suggestions) ? p.update.suggestions : [];
              this.handlers.onSuggestions?.(
                p.sessionId,
                list
                  .map((s) =>
                    contentTextOf((s as { prompt?: unknown } | null)?.prompt),
                  )
                  .filter((s): s is string => s.trim().length > 0),
              );
            }
            this.handlers.onUpdate(p.sessionId, p.update, meta);
        }
      } else if (msg.method === "_zcode/workflowListChanged") {
        this.handlers.onWorkflowListChanged?.();
      } else if (msg.method === "_zcode/session_closed") {
        const sid = (msg.params as { sessionId?: unknown } | undefined)?.sessionId;
        if (typeof sid === "string" && sid) this.handlers.onSessionClosed?.(sid);
      } else if (msg.method === "_zcode/queue_changed") {
        const p = msg.params as { sessionId?: unknown } | undefined;
        if (typeof p?.sessionId === "string") {
          const { sessionId, ...view } = p as { sessionId: string };
          this.handlers.onQueueChanged?.(sessionId, view);
        }
      } else if (msg.method === "$/cancel_request") {
        // V2 spells the target `requestId` (V1 used `id`).
        const p = msg.params as { id?: unknown; requestId?: unknown } | undefined;
        const id = p?.requestId ?? p?.id;
        if (typeof id === "number") this.handlers.onCancelRequest(id);
      }
      return;
    }

    if (typeof msg.id === "number") {
      const entry = this.pending.get(msg.id);
      if (!entry) return;
      this.pending.delete(msg.id);
      if (msg.error) {
        const data = (msg.error.data ?? undefined) as Record<string, unknown> | undefined;
        entry.reject(
          new AcpRequestError(
            msg.error.message ?? "JSON-RPC error",
            typeof msg.error.code === "number" ? msg.error.code : undefined,
            data && typeof data === "object" ? data : undefined,
          ),
        );
      } else entry.resolve(msg.result);
    }
  }

  /** A `state_update` snapshot → the store's running-state entry point. */
  private dispatchState(sessionId: string, update: SessionUpdate): void {
    const state = typeof update.state === "string" ? update.state : "";
    const meta = (update._meta as { zcode?: Record<string, unknown> } | undefined)?.zcode;
    const num = (k: string): number | undefined =>
      typeof meta?.[k] === "number" ? (meta![k] as number) : undefined;
    if (state === "idle") {
      const rawError = update.error;
      const error =
        typeof rawError === "string"
          ? rawError.trim() || undefined
          : typeof (rawError as { message?: unknown } | null)?.message === "string"
            ? (rawError as { message: string }).message.trim() || undefined
            : undefined;
      this.handlers.onTurnState?.(sessionId, false, {
        ...(num("turnMs") !== undefined ? { turnMs: num("turnMs") } : {}),
        ...(num("llmMs") !== undefined ? { llmMs: num("llmMs") } : {}),
        ...(num("tps") !== undefined ? { tps: num("tps") } : {}),
        ...(typeof update.stopReason === "string" ? { stopReason: update.stopReason } : {}),
        ...(error ? { error } : {}),
      });
      return;
    }
    // The attach marker is the standard `running` state carrying
    // `_meta.zcode.loading`; no other state is a loading marker.
    const rawLoading = meta?.loading;
    const loading =
      state === "running" && typeof rawLoading === "object" && rawLoading !== null
        ? rawLoading
        : undefined;
    const tps = num("tps");
    this.handlers.onTurnState?.(
      sessionId,
      true,
      loading === undefined && tps === undefined
        ? undefined
        : {
            ...(loading !== undefined ? { loading } : {}),
            ...(tps !== undefined ? { tps } : {}),
          },
    );
  }

  private failAllPending(err: Error): void {
    for (const entry of this.pending.values()) entry.reject(err);
    this.pending.clear();
  }
}
