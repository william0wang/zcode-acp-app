//! ACP-over-WebSocket connection — the Rust port of the TS `AcpConnection`
//! (`src/lib/acp.ts`): connect + `initialize` under one 15s deadline (zombie
//! sockets never fire WS events), JSON-RPC request/notification routing,
//! server-request (permission/elicitation) dispatch, streaming
//! `session/update` dispatch with the notification-level `_meta`, and the
//! bridge's private `_zcode/*` extensions.
//!
//! ACP V2 only (app ADR-0011): the handshake asks for protocol 2, and a
//! bridge that answers anything else is too old for this client
//! ([`ConnectError::TooOld`]) — there is no V1 fallback. The running state
//! of a session is read off the V2 `state_update` snapshots (derived here
//! into [`AcpHandlers::on_state_update`]); the V1 `$/zcode/turnState` and
//! `$/zcode/ask_settled` notifications no longer exist on this face.
//!
//! One connection owns one socket, bound to one bridge instance for its
//! whole lifetime; reconnection means building a new one (REMOTE-CLIENTS.md).
//!
//! Desktop Presence: `initialize` carries
//! `info: { name: "zcode-acp-remote-desktop", version }` — the identity
//! the hub peeks off the first frame (zcode-acp-server
//! `src/remote/hub-server.ts` `DESKTOP_CLIENT_NAME`); while it is connected,
//! every NEW session incubates headless (docs/adr/0010). The mobile TS app
//! sends its own name — this is the desktop-only addition.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::acp::{ConfigOption, SessionUpdate};
use crate::clock::{BoxFuture, Clock};
use crate::replay::read_replay_meta;
use crate::session::{current_mode_of, parse_config_options, LoadIntent};
use crate::ws::{WsEvent, WsFactory, WsStream};

/// The Desktop Presence identity (server hub-server.ts `DESKTOP_CLIENT_NAME`).
pub const DESKTOP_CLIENT_NAME: &str = "zcode-acp-remote-desktop";

/// Deadline for open + initialize; WS events alone can't be trusted to fire
/// (zombie sockets after deep sleep / network switch).
pub const CONNECT_TIMEOUT_MS: u64 = 15_000;

/// The protocol this client speaks (app ADR-0011: V2 only).
pub const PROTOCOL_VERSION: i64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpConnectionState {
    Connecting,
    Open,
    Closed,
}

/// A server->client request (permission / elicitation).
#[derive(Debug, Clone)]
pub struct ServerRequest {
    pub id: u64,
    pub method: String,
    pub params: Value,
}

/// What a V2 `state_update` snapshot says about the session's last
/// foreground work — present on the idle snapshot (the wall / LLM-only
/// clocks, how it ended) or, while a state is `running` and carries
/// `_meta.zcode.loading`, on what is being loaded.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StateInfo {
    pub turn_ms: Option<f64>,
    /// Bridge-measured LLM-only turn time (tool windows excluded); absent on
    /// older bridges, where the readout falls back to `turn_ms`.
    pub llm_ms: Option<f64>,
    /// The bridge's turn rate (`tps`, bridge ADR-0037's 2026-12-11
    /// amendment): the rate the last work ended with on an idle snapshot, the
    /// turn under way's estimate so far on any other. Absent on older
    /// bridges, until a running turn has a reading, and for work that
    /// reported no output tokens.
    pub tps: Option<f64>,
    pub stop_reason: Option<String>,
    /// Why the last work failed — present beside `stopReason: "error"`.
    pub error: Option<String>,
    pub loading: Option<Value>,
}

/// Connection events, the TS `AcpHandlers` trait-for-trait.
pub trait AcpHandlers: Send + Sync {
    fn on_state(&self, state: AcpConnectionState);
    /// `meta` is the notification-level `_meta` (replay flags like
    /// `zcode.collapsed` ride there, not inside the update).
    fn on_update(&self, session_id: &str, update: &SessionUpdate, meta: Option<&Value>);
    fn on_server_request(&self, req: ServerRequest, respond: ServerResponder);
    fn on_cancel_request(&self, id: u64);
    /// The running state derived from a V2 `state_update` (the update itself
    /// still reaches `on_update`). `running` covers `running` (including the
    /// attach marker carrying `_meta.zcode.loading`) and `requires_action`;
    /// the idle snapshot carries the turn's clocks, its rate and its stop
    /// reason, a running one may carry the turn's live rate.
    fn on_state_update(&self, session_id: &str, running: bool, turn: Option<StateInfo>);
    fn on_workflow_list_changed(&self) {}
    /// `_zcode/session_closed` — the bridge's cross-client retirement
    /// notice: another client closed this conversation through the hub, and
    /// a serve bridge is about to self-exit when that was its last session
    /// (ADR-0006/0016). Holders drop the session's tab instead of reading
    /// the following disconnect as a dead backend to revive. One copy per
    /// session alias — route by the payload's session id. Default no-op.
    fn on_session_closed(&self, _session_id: &str) {}
    /// `_zcode/queue_changed` — upstream's prompt-queue view for the session
    /// (items, autoDrain, followupMode, inputRouting, availability): the
    /// single source for the queued-prompt UI. `view` is the whole params
    /// object (`sessionId` included). Default no-op.
    fn on_queue_changed(&self, _session_id: &str, _view: &Value) {}
}

/// Answer channel for a server request — carries the request id back on the
/// wire (`respondServerRequest`).
#[derive(Clone)]
pub struct ServerResponder {
    core: Arc<ConnCore>,
    id: u64,
}

impl std::fmt::Debug for ServerResponder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerResponder")
            .field("id", &self.id)
            .finish()
    }
}

impl ServerResponder {
    pub fn send(&self, result: Value) {
        self.core
            .send_json(&json!({ "jsonrpc": "2.0", "id": self.id, "result": result }));
    }
}

/// Request failure: the message (the TS spellings verbatim — callers and the
/// ported tests match on them), the JSON-RPC error's `data` when the server
/// sent one (the bridge names its reasons there, e.g. `reasonCode`), and its
/// `code` (`-32602` is the V2 "no such background work" answer; locally
/// refused sends carry none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpRequestError(pub String, pub Option<Value>, pub Option<i64>);

impl AcpRequestError {
    /// The bridge's `data.reasonCode` of a rejected request, when it named one.
    pub fn reason_code(&self) -> Option<&str> {
        self.1.as_ref()?.get("reasonCode").and_then(Value::as_str)
    }

    /// The JSON-RPC error code, for a server-sent error.
    pub fn code(&self) -> Option<i64> {
        self.2
    }
}

impl std::fmt::Display for AcpRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AcpRequestError {}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectError {
    #[error("connect timed out")]
    Timeout,
    #[error("connection closed before open")]
    ClosedBeforeOpen,
    #[error("WebSocket error (bad URL, token, or instance id)")]
    WebSocket,
    #[error("{0}")]
    Initialize(String),
    /// The bridge answered a pre-V2 handshake: this client speaks V2 only.
    #[error("bridge does not speak ACP V2")]
    TooOld,
}

/// `initialize` result — kept raw; helpers read the capability probes we
/// consume (`capabilities._meta.zcode.fs`, `info.version`).
#[derive(Debug, Clone)]
pub struct AcpInitializeResult {
    pub raw: Value,
}

impl AcpInitializeResult {
    pub fn protocol_version(&self) -> Option<i64> {
        self.raw.get("protocolVersion").and_then(Value::as_i64)
    }

    /// The zcode fs capability (Session Files gating).
    pub fn fs_capability(&self) -> bool {
        self.raw
            .pointer("/capabilities/_meta/zcode/fs")
            .and_then(Value::as_bool)
            == Some(true)
    }

    /// The standard `quota/status` capability: the agent declared `quota` as
    /// an object (TS `typeof capabilities.quota === "object" && !== null`).
    pub fn quota_capability(&self) -> bool {
        self.raw
            .pointer("/capabilities/quota")
            .is_some_and(Value::is_object)
    }

    /// The bridge's advertised version (page-marker gating on the TS side).
    pub fn agent_version(&self) -> Option<&str> {
        self.raw.pointer("/info/version").and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Connecting,
    Open,
    Closed,
}

struct ConnCore {
    stream: Mutex<Option<Arc<dyn WsStream>>>,
    phase: Mutex<Phase>,
    socket_open: AtomicBool,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, AcpRequestError>>>>,
    closed_by_us: AtomicBool,
    handlers: Arc<dyn AcpHandlers>,
}

impl ConnCore {
    /// The TS `send()`: only while the socket is open, silently otherwise.
    fn send_json(&self, msg: &Value) {
        if !self.socket_open.load(Ordering::SeqCst) {
            return;
        }
        if let Some(stream) = self.stream.lock().unwrap().as_ref() {
            stream.send(&msg.to_string());
        }
    }

    fn respond(&self, id: u64, result: Value) {
        self.send_json(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn fail_all_pending(&self, message: &str) {
        let mut pending = self.pending.lock().unwrap();
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(AcpRequestError(message.to_string(), None, None)));
        }
    }
}

#[derive(Clone)]
pub struct AcpConnection {
    core: Arc<ConnCore>,
}

impl std::fmt::Debug for AcpConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AcpConnection")
    }
}

impl AcpConnection {
    /// Build the connection and start its handshake. Returns the handle
    /// immediately — the supervisor stores it BEFORE the handshake settles so
    /// a teardown mid-connect can close the socket (the TS store assigns
    /// `acp = conn` before `await conn.connect()`) — plus the connect future,
    /// which resolves once the socket is open and `initialize` completed.
    pub fn start(
        hub_url: &str,
        token: &str,
        instance_id: &str,
        handlers: Arc<dyn AcpHandlers>,
        factory: Arc<dyn WsFactory>,
        clock: Arc<dyn Clock>,
    ) -> (
        AcpConnection,
        BoxFuture<'static, Result<AcpInitializeResult, ConnectError>>,
    ) {
        handlers.on_state(AcpConnectionState::Connecting);
        let url = match crate::ws::ws_url(hub_url, instance_id) {
            Ok(url) => url,
            Err(_) => {
                let conn = AcpConnection {
                    core: Arc::new(ConnCore {
                        stream: Mutex::new(None),
                        phase: Mutex::new(Phase::Closed),
                        socket_open: AtomicBool::new(false),
                        next_id: AtomicU64::new(1),
                        pending: Mutex::new(HashMap::new()),
                        closed_by_us: AtomicBool::new(true),
                        handlers,
                    }),
                };
                let fut: BoxFuture<'static, _> =
                    Box::pin(async move { Err(ConnectError::WebSocket) });
                return (conn, fut);
            }
        };

        let core = Arc::new(ConnCore {
            // The factory future is awaited inside the connect future below,
            // but the handle must exist first — the stream slot fills in as
            // soon as the factory resolves; close() on a not-yet-created
            // socket marks the connection dead and the work short-circuits.
            stream: Mutex::new(None),
            phase: Mutex::new(Phase::Connecting),
            socket_open: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            closed_by_us: AtomicBool::new(false),
            handlers,
        });
        let conn = AcpConnection {
            core: Arc::clone(&core),
        };

        let token = token.to_string();
        let factory_url = url;
        let connect_fut = {
            let core = Arc::clone(&core);
            let factory = Arc::clone(&factory);
            let clock = Arc::clone(&clock);
            Box::pin(async move {
                // A zombie socket can sit open forever without ever answering
                // `initialize` — the deadline below is the only way out.
                let deadline = clock.sleep_ms(CONNECT_TIMEOUT_MS);
                let work = async {
                    let (stream, events) = factory
                        .connect(&factory_url, &token)
                        .await
                        .map_err(|_| ConnectError::WebSocket)?;
                    // A close() that raced the factory means the handshake is
                    // already moot.
                    if *core.phase.lock().unwrap() == Phase::Closed {
                        stream.close();
                        return Err(ConnectError::ClosedBeforeOpen);
                    }
                    *core.stream.lock().unwrap() = Some(stream);
                    let (open_tx, open_rx) = oneshot::channel::<Result<(), ConnectError>>();
                    tokio::spawn(pump(Arc::clone(&core), events, open_tx));

                    // Await open…
                    match open_rx.await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => return Err(e),
                        Err(_) => return Err(ConnectError::ClosedBeforeOpen),
                    }
                    // …then initialize (protocol 2 — this client speaks V2
                    // only). The form capability makes the bridge route
                    // ExitPlanMode / AskUserQuestion through the richer
                    // elicitation/create form deterministically (capabilities
                    // OR-merge across attached clients). URL elicitation (an
                    // MCP server's browser authorization) has no dialog here
                    // and is not declared: the bridge opens the browser on
                    // its own machine when nobody takes it. Prompt
                    // suggestions are a phone affordance and cost model
                    // calls, so they are not declared either. `info` is the
                    // Desktop Presence identity (module doc).
                    let params = json!({
                        "protocolVersion": PROTOCOL_VERSION,
                        "info": {
                            "name": DESKTOP_CLIENT_NAME,
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "capabilities": {
                            "elicitation": { "form": {} },
                            "session": { "rewind": {} },
                        },
                    });
                    let result = core
                        .request_eager("initialize", params)
                        .map_err(|e| ConnectError::Initialize(e.0))?;
                    let raw = result.await.map_err(|e| ConnectError::Initialize(e.0))?;
                    // Anything but protocol 2 is a bridge too old for this
                    // client — no fallback (app ADR-0011).
                    if raw.get("protocolVersion").and_then(Value::as_i64) != Some(PROTOCOL_VERSION)
                    {
                        return Err(ConnectError::TooOld);
                    }
                    Ok(raw)
                };
                tokio::pin!(work);
                tokio::pin!(deadline);
                tokio::select! {
                    biased;
                    result = &mut work => match result {
                        Ok(raw) => {
                            *core.phase.lock().unwrap() = Phase::Open;
                            // TS order: settle(resolve) then onState("open").
                            core.handlers.on_state(AcpConnectionState::Open);
                            Ok(AcpInitializeResult { raw })
                        }
                        Err(e) => {
                            close_core(&core);
                            Err(e)
                        }
                    },
                    _ = &mut deadline => {
                        close_core(&core);
                        Err(ConnectError::Timeout)
                    }
                }
            })
        };
        (conn, connect_fut)
    }

    /// Convenience wrapper over [`AcpConnection::start`] for direct callers
    /// (the ported acp-connection tests and any single-shot consumer).
    pub async fn connect(
        hub_url: &str,
        token: &str,
        instance_id: &str,
        handlers: Arc<dyn AcpHandlers>,
        factory: Arc<dyn WsFactory>,
        clock: Arc<dyn Clock>,
    ) -> Result<(AcpConnection, AcpInitializeResult), ConnectError> {
        let (conn, fut) = Self::start(hub_url, token, instance_id, handlers, factory, clock);
        let init = fut.await?;
        Ok((conn, init))
    }

    /// JSON-RPC request. Registers the pending entry EAGERLY (at call time,
    /// like the TS promise executor) so a subsequent `close()` rejects it
    /// with "connection closed" rather than "connection not open". No
    /// timeout: a turn's history replay legitimately runs for a long time.
    pub fn request(
        &self,
        method: &str,
        params: Value,
    ) -> BoxFuture<'static, Result<Value, AcpRequestError>> {
        match self.core.request_eager(method, params) {
            Ok(fut) => fut,
            Err(err) => Box::pin(async move { Err(err) }),
        }
    }

    /// Notification (no id, no response).
    pub fn notify(&self, method: &str, params: Value) {
        self.core
            .send_json(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    pub fn respond_server_request(&self, id: u64, result: Value) {
        self.core.respond(id, result);
    }

    pub fn is_open(&self) -> bool {
        *self.core.phase.lock().unwrap() == Phase::Open
    }

    pub fn close(&self) {
        close_core(&self.core);
    }
}

impl ConnCore {
    /// Register + send a request, returning the boxed awaitable. `Err`
    /// carries the immediate failure ("connection not open" — the gate is
    /// the SOCKET state, like the TS `ws.readyState === OPEN` check, so the
    /// in-flight `initialize` itself passes it).
    fn request_eager(
        self: &Arc<Self>,
        method: &str,
        params: Value,
    ) -> Result<BoxFuture<'static, Result<Value, AcpRequestError>>, AcpRequestError> {
        if !self.socket_open.load(Ordering::SeqCst) {
            return Err(AcpRequestError(
                "connection not open".to_string(),
                None,
                None,
            ));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.send_json(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        Ok(Box::pin(async move {
            match rx.await {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(error)) => Err(error),
                // Pending entries are only dropped by fail_all_pending, so a
                // dropped channel always means "connection closed".
                Err(_) => Err(AcpRequestError("connection closed".to_string(), None, None)),
            }
        }))
    }
}

/// TS `close()`: mark closed-by-us, fail pending, close the socket.
fn close_core(core: &Arc<ConnCore>) {
    core.closed_by_us.store(true, Ordering::SeqCst);
    core.fail_all_pending("connection closed");
    if let Some(stream) = core.stream.lock().unwrap().take() {
        stream.close();
    }
    core.socket_open.store(false, Ordering::SeqCst);
    *core.phase.lock().unwrap() = Phase::Closed;
}

/// Frame pump: routes socket events to the pending map / handlers. Runs for
/// the lifetime of the socket; on `Closed` it mirrors `ws.onclose` — fail
/// every pending request, surface `closed` state unless we closed ourselves.
async fn pump(
    core: Arc<ConnCore>,
    mut events: mpsc::Receiver<WsEvent>,
    open_tx: oneshot::Sender<Result<(), ConnectError>>,
) {
    let mut open_tx = Some(open_tx);
    loop {
        match events.recv().await {
            Some(WsEvent::Open) => {
                core.socket_open.store(true, Ordering::SeqCst);
                if let Some(tx) = open_tx.take() {
                    let _ = tx.send(Ok(()));
                }
            }
            Some(WsEvent::Text(text)) => route_message(&core, &text),
            Some(WsEvent::Closed) | None => break,
        }
    }
    core.socket_open.store(false, Ordering::SeqCst);
    // Pre-open close settles the connect attempt instead.
    if let Some(tx) = open_tx.take() {
        let _ = tx.send(Err(ConnectError::ClosedBeforeOpen));
    }
    core.fail_all_pending("connection closed");
    if !core.closed_by_us.load(Ordering::SeqCst) {
        core.handlers.on_state(AcpConnectionState::Closed);
    }
    *core.phase.lock().unwrap() = Phase::Closed;
}

/// A V2 `state_update` snapshot → the running-state entry point (the TS
/// `dispatchState`). Idle carries the last foreground work's clocks and stop
/// reason; every other state (`running`, `requires_action`) reads as
/// running, and may carry the turn's live rate. An attach marker is the
/// standard `running` state whose `_meta.zcode.loading` is an object.
fn dispatch_state(core: &Arc<ConnCore>, session_id: &str, update: &SessionUpdate) {
    let rest = &update.rest;
    let state = rest.get("state").and_then(Value::as_str).unwrap_or("");
    let meta = rest.get("_meta").and_then(|m| m.get("zcode"));
    let num = |k: &str| meta.and_then(|m| m.get(k)).and_then(Value::as_f64);
    if state == "idle" {
        core.handlers.on_state_update(
            session_id,
            false,
            Some(StateInfo {
                turn_ms: num("turnMs"),
                llm_ms: num("llmMs"),
                tps: num("tps"),
                stop_reason: rest
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                error: rest
                    .get("error")
                    .and_then(|e| {
                        e.get("message")
                            .and_then(Value::as_str)
                            .or_else(|| e.as_str())
                    })
                    .map(str::to_string),
                loading: None,
            }),
        );
        return;
    }
    let tps = num("tps");
    // The loading progress and the live rate ride independently: either
    // alone makes the snapshot a turn block.
    let loading = if state == "running" {
        meta.and_then(|m| m.get("loading"))
            .filter(|l| l.is_object())
            .cloned()
    } else {
        None
    };
    let turn = if let Some(loading) = loading {
        Some(StateInfo {
            loading: Some(loading),
            tps,
            ..StateInfo::default()
        })
    } else if tps.is_some() {
        Some(StateInfo {
            tps,
            ..StateInfo::default()
        })
    } else {
        None
    };
    core.handlers.on_state_update(session_id, true, turn);
}

/// One inbound text frame — the TS `handleMessage`.
fn route_message(core: &Arc<ConnCore>, data: &str) {
    let Ok(msg) = serde_json::from_str::<Value>(data) else {
        return; // Binary frames and unparseable payloads are ignored.
    };

    if let Some(method) = msg.get("method").and_then(Value::as_str) {
        let id = msg.get("id");
        if id.is_some() {
            // Server -> client request (permission / elicitation). Bridge ids
            // are JSON numbers; anything else is not ours to answer.
            if let Some(id) = id.and_then(Value::as_u64) {
                let req = ServerRequest {
                    id,
                    method: method.to_string(),
                    params: msg.get("params").cloned().unwrap_or_else(|| json!({})),
                };
                let respond = ServerResponder {
                    core: Arc::clone(core),
                    id,
                };
                core.handlers.on_server_request(req, respond);
            }
            return;
        }
        let params = msg.get("params");
        match method {
            "session/update" => {
                // The replay `_meta` (zcode.collapsed etc.) is TOP-LEVEL on
                // the notification per the wire contract; params-level is a
                // fallback.
                let session_id = params
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Value::as_str);
                let update = params
                    .and_then(|p| p.get("update"))
                    .filter(|u| u.is_object());
                let (Some(session_id), Some(update)) = (session_id, update) else {
                    return;
                };
                let Ok(update) = serde_json::from_value::<SessionUpdate>(update.clone()) else {
                    return;
                };
                let meta = msg
                    .get("_meta")
                    .or_else(|| params.and_then(|p| p.get("_meta")))
                    .filter(|m| m.is_object());
                // The running state is derived first; the update itself still
                // reaches on_update (replay kinds ride the same frames).
                if update.session_update == "state_update" {
                    dispatch_state(core, session_id, &update);
                }
                core.handlers.on_update(session_id, &update, meta);
            }
            "_zcode/workflowListChanged" => core.handlers.on_workflow_list_changed(),
            "_zcode/session_closed" => {
                // Payload: {sessionId} — one copy per session alias.
                if let Some(session_id) = params
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Value::as_str)
                {
                    core.handlers.on_session_closed(session_id);
                }
            }
            "_zcode/queue_changed" => {
                // The view is the whole params object (sessionId included).
                if let Some(session_id) = params
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Value::as_str)
                {
                    let view = params.cloned().unwrap_or_else(|| json!({}));
                    core.handlers.on_queue_changed(session_id, &view);
                }
            }
            "$/cancel_request" => {
                // V2 spells the target `requestId` (V1 used `id`).
                let target = params
                    .and_then(|p| p.get("requestId").or_else(|| p.get("id")))
                    .and_then(Value::as_u64);
                if let Some(id) = target {
                    core.handlers.on_cancel_request(id);
                }
            }
            _ => {}
        }
        return;
    }

    if let Some(id) = msg.get("id").and_then(Value::as_u64) {
        let mut pending = core.pending.lock().unwrap();
        if let Some(tx) = pending.remove(&id) {
            if let Some(err) = msg.get("error") {
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("JSON-RPC error")
                    .to_string();
                let data = err.get("data").filter(|d| d.is_object()).cloned();
                let code = err.get("code").and_then(Value::as_i64);
                let _ = tx.send(Err(AcpRequestError(message, data, code)));
            } else {
                let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// session/new and session/resume wire shapes (src/store/appStore.ts)
// ---------------------------------------------------------------------------

/// Attach tail size: a `session/resume` replays only the last
/// [`REPLAY_TAIL_LIMIT`] messages; older pages arrive via
/// `_zcode/session/load_earlier`.
pub const REPLAY_TAIL_LIMIT: u64 = 30;

/// `session/new` params. `cwd` is REQUIRED by the ACP schema — the serve-mode
/// bridge ignores the value in favor of the process cwd, but the request is
/// rejected -32602 without one.
pub fn session_new_params(cwd: &str) -> Value {
    json!({ "cwd": cwd, "mcpServers": [] })
}

/// `session/resume` params. `cwd` is REQUIRED by the SDK schema (no default);
/// the bridge ignores the value on resume (roots are backend-authoritative),
/// so an unknown workspace sends a "/" placeholder. `limit` 0 is the
/// state-only sync (no `replayFrom`: nothing is replayed, the client gets
/// the snapshot and the option lists); a positive limit rides the bridge's
/// private cursor type (`_zcode_tail` — turn-aligned message count; V2
/// requires the `_` prefix on cursors it does not define). `intent` (see
/// [`crate::session::LoadIntent`]): only `Auto` is sent — `User` keeps the
/// wire shape free of the key (the field's absence is the bridge's "user"
/// default).
pub fn session_resume_params(session_id: &str, cwd: &str, limit: u64, intent: LoadIntent) -> Value {
    let mut zcode = json!({});
    if intent == LoadIntent::Auto {
        zcode["intent"] = json!("auto");
    }
    let mut params = json!({
        "sessionId": session_id,
        "cwd": cwd,
        "mcpServers": [],
        "_meta": { "zcode": zcode },
    });
    if limit > 0 {
        params["replayFrom"] = json!({ "type": "_zcode_tail", "limit": limit });
    }
    params
}

/// `session/set_config_option` params (model / mode / thought). ACP V2
/// TYPES the value: `type` sits beside it and a bare one is refused -32602
/// ("expected string, received undefined") — the V1 face took a bare value.
/// Every option the bridge advertises is an id-valued select, so the
/// spelling is always "id" (SDK 2.12.0 `ActiveSession.setConfigOption`).
pub fn set_config_params(session_id: &str, config_id: &str, value: &str) -> Value {
    json!({
        "sessionId": session_id,
        "configId": config_id,
        "type": "id",
        "value": value,
    })
}

/// The `_meta.zcode.sessionClosed` flag on a `session/resume` answer: the
/// bridge retired this conversation on a remote close and — because the
/// resume declared `auto` intent — answered without re-arming discovery. The
/// caller retires its tab locally and does not retry (REMOTE-CLIENTS
/// "Closing a session").
pub fn load_result_session_closed(result: &Value) -> bool {
    result
        .pointer("/_meta/zcode/sessionClosed")
        .and_then(Value::as_bool)
        == Some(true)
}

/// The session facts both `session/new` and `session/resume` answers carry
/// (src/store/appStore.ts `createProjectSession` / `loadSession`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionAttachInfo {
    pub session_id: Option<String>,
    pub config_options: Vec<ConfigOption>,
    pub current_mode_id: Option<String>,
    pub replay: Option<crate::replay::ReplayMeta>,
    /// The session's slash commands. A V2 attach learns them ONLY here: the
    /// face sends no `available_commands_update`, so a client that drops this
    /// field shows an empty "/" menu until the process restarts.
    pub available_commands: Vec<crate::acp::SlashCommand>,
}

fn parse_session_result(result: &Value) -> SessionAttachInfo {
    let config_options = parse_config_options(result);
    SessionAttachInfo {
        session_id: result
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string),
        current_mode_id: current_mode_of(&config_options),
        config_options,
        replay: None,
        available_commands: crate::replay::parse_slash_commands(result.get("availableCommands")),
    }
}

pub fn parse_session_new_result(result: &Value) -> SessionAttachInfo {
    parse_session_result(result)
}

pub fn parse_session_resume_result(result: &Value) -> SessionAttachInfo {
    let mut info = parse_session_result(result);
    info.replay = read_replay_meta(result);
    info
}

#[cfg(test)]
mod tests;
