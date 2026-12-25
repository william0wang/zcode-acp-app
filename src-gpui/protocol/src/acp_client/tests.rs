//! Port of `tests/acp-connection.test.ts` (vitest) — transport-layer
//! coverage: the connect deadline (zombie sockets never fire WS events),
//! pending-request rejection on close, and the JSON-RPC routing paths
//! (server requests, cancel, update meta). The fake WS factory plays the
//! role of the test's `FakeWebSocket` global.
//!
//! On the ACP V2 wire (app ADR-0011): the handshake asks for protocol 2 and
//! refuses anything else, the running state rides `state_update` snapshots,
//! the private notifications are `_zcode/*`, and a cancel names its target
//! `requestId`.

use std::future::Future;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::{
    load_result_session_closed, parse_session_new_result, parse_session_resume_result,
    session_new_params, session_resume_params, set_config_params, AcpConnection,
    AcpConnectionState, AcpHandlers, AcpInitializeResult, ConnectError, StateInfo,
    DESKTOP_CLIENT_NAME, PROTOCOL_VERSION, REPLAY_TAIL_LIMIT,
};
use crate::clock::MockClock;
use crate::replay::read_replay_meta;
use crate::session::LoadIntent;
use crate::ws::fake::{FakeWs, FakeWsFactory};

// -- handler capture (the vi.fn() doubles) ------------------------------------

#[derive(Default)]
struct CaptureHandlers {
    states: Mutex<Vec<AcpConnectionState>>,
    updates: Mutex<Vec<(String, crate::acp::SessionUpdate, Option<Value>)>>,
    server_requests: Mutex<Vec<(super::ServerRequest, super::ServerResponder)>>,
    cancels: Mutex<Vec<u64>>,
    states_seen: Mutex<Vec<(String, bool, Option<StateInfo>)>>,
    workflow_list_changes: Mutex<u32>,
    session_closes: Mutex<Vec<String>>,
    queue_views: Mutex<Vec<(String, Value)>>,
}

impl AcpHandlers for CaptureHandlers {
    fn on_state(&self, state: AcpConnectionState) {
        self.states.lock().unwrap().push(state);
    }

    fn on_update(
        &self,
        session_id: &str,
        update: &crate::acp::SessionUpdate,
        meta: Option<&Value>,
    ) {
        self.updates
            .lock()
            .unwrap()
            .push((session_id.to_string(), update.clone(), meta.cloned()));
    }

    fn on_server_request(&self, req: super::ServerRequest, respond: super::ServerResponder) {
        self.server_requests.lock().unwrap().push((req, respond));
    }

    fn on_cancel_request(&self, id: u64) {
        self.cancels.lock().unwrap().push(id);
    }

    fn on_state_update(&self, session_id: &str, running: bool, turn: Option<StateInfo>) {
        self.states_seen
            .lock()
            .unwrap()
            .push((session_id.to_string(), running, turn));
    }

    fn on_workflow_list_changed(&self) {
        *self.workflow_list_changes.lock().unwrap() += 1;
    }

    fn on_session_closed(&self, session_id: &str) {
        self.session_closes
            .lock()
            .unwrap()
            .push(session_id.to_string());
    }

    fn on_queue_changed(&self, session_id: &str, view: &Value) {
        self.queue_views
            .lock()
            .unwrap()
            .push((session_id.to_string(), view.clone()));
    }
}

/// Poll a connect future once so the factory runs and the deadline sleep
/// registers, without waiting for it to settle.
async fn prime(
    fut: &mut (impl Future<Output = Result<(AcpConnection, AcpInitializeResult), ConnectError>> + Unpin),
) {
    tokio::select! {
        biased;
        result = fut => panic!("connect settled before open: {result:?}"),
        _ = tokio::task::yield_now() => {}
    }
}

/// Drive a mid-handshake connect future forward alongside the (spawned)
/// pump task, so the initialize frame is actually sent. Unlike a spawned
/// task, a locally-held future is only polled at await points — advance(0)
/// alone would leave it parked forever.
async fn nudge(
    fut: &mut (impl Future<Output = Result<(AcpConnection, AcpInitializeResult), ConnectError>> + Unpin),
) {
    for _ in 0..8 {
        tokio::select! {
            biased;
            result = &mut *fut => panic!("connect settled early: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
    }
}

/// A V2 `initialize` answer (server `src/v2/initialize.ts`): the protocol,
/// the agent info, and the capability probes this client reads.
fn initialize_answer() -> Value {
    json!({
        "protocolVersion": 2,
        "info": { "name": "zcode-acp-server", "version": "0.98.0" },
        "capabilities": {
            "session": { "prompt": { "image": {} }, "fork": {}, "archive": {} },
            "quota": {},
            "_meta": { "zcode": { "fs": true } },
        },
    })
}

/// Runs connect() and completes the initialize handshake — the suite's
/// `opened()` helper.
async fn opened(
    handlers: Arc<CaptureHandlers>,
) -> (
    AcpConnection,
    Arc<FakeWsFactory>,
    Arc<MockClock>,
    Arc<FakeWs>,
) {
    let factory = FakeWsFactory::new(false, false);
    let clock = Arc::new(MockClock::new());
    let mut fut = Box::pin(AcpConnection::connect(
        "http://hub",
        "tok",
        "inst",
        handlers,
        factory.clone(),
        clock.clone(),
    ));
    prime(&mut fut).await;
    let ws = factory.current();
    ws.emit_open();
    nudge(&mut fut).await; // pump routes Open; initialize goes out
    let init_id = ws.sent.lock().unwrap()[0].get("id").cloned().unwrap();
    ws.server(json!({ "jsonrpc": "2.0", "id": init_id, "result": initialize_answer() }));
    let (conn, _init) = fut.await.expect("connect");
    (conn, factory, clock, ws)
}

// -- ports -------------------------------------------------------------------

#[tokio::test]
async fn connect_resolves_once_initialize_answers_and_reports_state_open() {
    let handlers = Arc::new(CaptureHandlers::default());
    let factory = FakeWsFactory::new(false, false);
    let clock = Arc::new(MockClock::new());
    let mut fut = Box::pin(AcpConnection::connect(
        "http://hub",
        "tok",
        "inst",
        handlers.clone(),
        factory.clone(),
        clock.clone(),
    ));
    prime(&mut fut).await;
    let ws = factory.current();
    ws.emit_open();
    nudge(&mut fut).await;

    let frames = ws.sent.lock().unwrap().clone();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["method"], "initialize");
    // ACP V2 only: the request names the protocol, the client identity and
    // its capabilities (`info` / `capabilities` — the V1 spellings are gone).
    assert_eq!(frames[0]["params"]["protocolVersion"], PROTOCOL_VERSION);
    assert_eq!(frames[0]["params"].get("clientCapabilities"), None);
    assert_eq!(frames[0]["params"].get("clientInfo"), None);
    // Plan approval / AskUserQuestion route through elicitation/create only
    // for clients that declare the form capability — assert we do.
    assert_eq!(
        frames[0]["params"]["capabilities"]["elicitation"]["form"],
        json!({})
    );
    // `session.rewind: {}` declares the client applies `session_rewound`.
    assert_eq!(
        frames[0]["params"]["capabilities"]["session"]["rewind"],
        json!({})
    );
    // Desktop Presence: the identity the hub peeks off this first frame
    // (server DESKTOP_CLIENT_NAME).
    assert_eq!(frames[0]["params"]["info"]["name"], DESKTOP_CLIENT_NAME);
    assert!(frames[0]["params"]["info"]["version"].is_string());

    ws.server(json!({ "jsonrpc": "2.0", "id": frames[0]["id"], "result": initialize_answer() }));
    let (conn, init) = fut.await.expect("connect");
    assert_eq!(init.protocol_version(), Some(PROTOCOL_VERSION));
    assert_eq!(init.agent_version(), Some("0.98.0"));
    assert!(init.fs_capability());
    assert!(init.quota_capability());
    assert!(conn.is_open());
    assert!(handlers
        .states
        .lock()
        .unwrap()
        .contains(&AcpConnectionState::Open));
}

#[tokio::test]
async fn a_bridge_answering_a_pre_v2_handshake_is_too_old() {
    let handlers = Arc::new(CaptureHandlers::default());
    let factory = FakeWsFactory::new(false, false);
    let clock = Arc::new(MockClock::new());
    let mut fut = Box::pin(AcpConnection::connect(
        "http://hub",
        "tok",
        "inst",
        handlers.clone(),
        factory.clone(),
        clock.clone(),
    ));
    prime(&mut fut).await;
    let ws = factory.current();
    ws.emit_open();
    nudge(&mut fut).await;
    let init_id = ws.sent.lock().unwrap()[0].get("id").cloned().unwrap();
    ws.server(json!({
        "jsonrpc": "2.0",
        "id": init_id,
        "result": { "protocolVersion": 1, "agentCapabilities": {} },
    }));

    // No fallback (app ADR-0011): the handshake is refused, the socket is
    // closed, and the caller gets the typed reason — never "open".
    let err = fut.await.unwrap_err();
    assert!(
        matches!(err, ConnectError::TooOld),
        "unexpected error: {err:?}"
    );
    assert!(ws.closed.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!handlers
        .states
        .lock()
        .unwrap()
        .contains(&AcpConnectionState::Open));
}

#[tokio::test]
async fn connect_times_out_when_the_socket_never_opens_zombie() {
    let handlers = Arc::new(CaptureHandlers::default());
    let factory = FakeWsFactory::new(false, false);
    let clock = Arc::new(MockClock::new());
    let mut fut = Box::pin(AcpConnection::connect(
        "http://hub",
        "tok",
        "inst",
        handlers.clone(),
        factory.clone(),
        clock.clone(),
    ));
    prime(&mut fut).await;
    let ws = factory.current();
    // No open ever arrives — the deadline is the only way out.
    clock.advance(super::CONNECT_TIMEOUT_MS).await;
    let err = fut.await.unwrap_err();
    assert!(
        matches!(err, ConnectError::Timeout),
        "unexpected error: {err:?}"
    );
    assert!(ws.closed.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!handlers
        .states
        .lock()
        .unwrap()
        .contains(&AcpConnectionState::Open));
}

#[tokio::test]
async fn requests_reject_with_connection_closed_when_we_close() {
    let (conn, _factory, _clock, _ws) = opened(Arc::new(CaptureHandlers::default())).await;
    let pending = conn.request("session/prompt", json!({ "sessionId": "s" }));
    conn.close();
    let err = pending.await.unwrap_err();
    assert_eq!(err.0, "connection closed");
}

#[tokio::test]
async fn peer_side_close_rejects_pending_and_reports_state_closed() {
    let handlers = Arc::new(CaptureHandlers::default());
    let (conn, _factory, _clock, ws) = opened(handlers.clone()).await;
    let pending = conn.request("session/prompt", json!({ "sessionId": "s" }));
    // Peer-side close: we did not close it, so state "closed" must surface.
    ws.die();
    let err = pending.await.unwrap_err();
    assert_eq!(err.0, "connection closed");
    assert!(handlers
        .states
        .lock()
        .unwrap()
        .contains(&AcpConnectionState::Closed));
}

#[tokio::test]
async fn requests_reject_with_connection_not_open_before_open() {
    let (conn, _factory, _clock, _ws) = opened(Arc::new(CaptureHandlers::default())).await;
    conn.close();
    let err = conn.request("session/prompt", json!({})).await.unwrap_err();
    assert_eq!(err.0, "connection not open");
}

#[tokio::test]
async fn server_requests_route_to_the_handler_and_the_answer_carries_the_id() {
    let handlers = Arc::new(CaptureHandlers::default());
    let (_conn, _factory, clock, ws) = opened(handlers.clone()).await;
    // The V2 permission request: the required `title` and `subject`, options
    // carrying their `kind`.
    ws.server(json!({
        "jsonrpc": "2.0",
        "id": 42,
        "method": "session/request_permission",
        "params": {
            "sessionId": "s",
            "title": "Bash",
            "subject": { "type": "tool_call", "toolCall": { "toolCallId": "tc_1" } },
            "options": [{ "optionId": "allow", "name": "Allow", "kind": "allow_once" }],
        },
    }));
    clock.advance(0).await; // let the pump route it
    let requests = handlers.server_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0.method, "session/request_permission");
    assert_eq!(
        requests[0].0.params["subject"]["toolCall"]["toolCallId"],
        "tc_1"
    );
    let respond = requests[0].1.clone();
    drop(requests);
    respond.send(json!({ "outcome": { "outcome": "selected", "optionId": "allow" } }));
    let answer = ws
        .sent
        .lock()
        .unwrap()
        .iter()
        .find(|f| f.get("id") == Some(&json!(42)))
        .cloned()
        .expect("answer frame");
    assert_eq!(
        answer["result"],
        json!({ "outcome": { "outcome": "selected", "optionId": "allow" } })
    );
}

#[tokio::test]
async fn cancel_request_routes_to_on_cancel_request() {
    let handlers = Arc::new(CaptureHandlers::default());
    let (_conn, _factory, clock, ws) = opened(handlers.clone()).await;
    // V2 spells the target `requestId`…
    ws.server(
        json!({ "jsonrpc": "2.0", "method": "$/cancel_request", "params": { "requestId": 9 } }),
    );
    // …and the V1 spelling (`id`) still reads, for a bridge mid-upgrade.
    ws.server(json!({ "jsonrpc": "2.0", "method": "$/cancel_request", "params": { "id": 10 } }));
    clock.advance(0).await;
    assert_eq!(*handlers.cancels.lock().unwrap(), vec![9, 10]);
}

#[tokio::test]
async fn session_update_forwards_the_update_and_the_notification_level_meta() {
    let handlers = Arc::new(CaptureHandlers::default());
    let (_conn, _factory, clock, ws) = opened(handlers.clone()).await;
    ws.server(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "x" },
            },
        },
        "_meta": { "zcode": { "collapsed": true } },
    }));
    clock.advance(0).await;
    let updates = handlers.updates.lock().unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].0, "s");
    assert_eq!(updates[0].1.session_update, "agent_message_chunk");
    assert_eq!(
        updates[0].2.as_ref(),
        Some(&json!({ "zcode": { "collapsed": true } }))
    );
    // A non-state update derives no running state.
    assert!(handlers.states_seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_request_error_carries_the_bridge_data_and_its_reason_code() {
    let (conn, _factory, _clock, ws) = opened(Arc::new(CaptureHandlers::default())).await;
    let pending = conn.request("session/prompt", json!({ "sessionId": "s" }));
    let id = ws
        .sent
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|f| f.get("method").is_some())
        .unwrap()["id"]
        .clone();
    // The bridge names its reasons in the JSON-RPC error's `data`.
    ws.server(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32603,
            "message": "the held queue needs a disposition",
            "data": { "type": "zcode_command_rejected", "reasonCode": "heldQueueDispositionRequired" },
        },
    }));
    let err = pending.await.unwrap_err();
    assert_eq!(err.0, "the held queue needs a disposition");
    assert_eq!(err.reason_code(), Some("heldQueueDispositionRequired"));
    assert_eq!(err.code(), Some(-32603));

    // An error without data (a plain schema rejection) names no reason.
    let pending = conn.request("session/prompt", json!({ "sessionId": "s" }));
    let id = ws
        .sent
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|f| f.get("method").is_some())
        .unwrap()["id"]
        .clone();
    ws.server(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32602, "message": "prompt must not be empty" },
    }));
    let err = pending.await.unwrap_err();
    assert_eq!(
        err,
        super::AcpRequestError("prompt must not be empty".to_owned(), None, Some(-32602))
    );
    assert_eq!(err.reason_code(), None);
    // The JSON-RPC code rides along: -32602 is the V2 "no such background
    // work" answer a cancel has to tell from a refusal.
    assert_eq!(err.code(), Some(-32602));
}

// -- bridge extensions (not in the TS suite; same routing layer) -------------

#[tokio::test]
async fn state_update_derives_the_running_state_and_the_idle_block() {
    let handlers = Arc::new(CaptureHandlers::default());
    let (_conn, _factory, clock, ws) = opened(handlers.clone()).await;
    // The idle snapshot ends a turn, carrying the usage block and the
    // bridge-measured clocks (the LLM-only one must survive the router, or
    // the tps readout silently falls back to the tool-diluted wall clock).
    ws.server(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s",
            "update": {
                "sessionUpdate": "state_update",
                "state": "idle",
                "stopReason": "end_turn",
                "usage": { "inputTokens": 5 },
                "_meta": { "zcode": { "turnMs": 2400, "llmMs": 1000, "tps": 41.7 } },
            },
        },
    }));
    ws.server(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s",
            "update": { "sessionUpdate": "state_update", "state": "running" },
        },
    }));
    // An open ask is work in flight too, and so is the bridge's loading state.
    ws.server(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s",
            "update": { "sessionUpdate": "state_update", "state": "requires_action" },
        },
    }));
    ws.server(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s",
            "update": {
                "sessionUpdate": "state_update",
                "state": "running",
                "_meta": { "zcode": { "loading": { "stage": "resume" } } },
            },
        },
    }));
    // A failed turn's idle snapshot: the reason rides `error.message`.
    ws.server(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s",
            "update": {
                "sessionUpdate": "state_update",
                "state": "idle",
                "stopReason": "error",
                "error": { "message": "provider refused the request" },
            },
        },
    }));
    clock.advance(0).await;
    let states = handlers.states_seen.lock().unwrap();
    assert_eq!(states.len(), 5);
    assert_eq!(states[0].0, "s");
    assert!(!states[0].1);
    let turn = states[0].2.clone().expect("turn block on idle");
    assert_eq!(turn.turn_ms, Some(2400.0));
    assert_eq!(turn.llm_ms, Some(1000.0));
    assert_eq!(turn.tps, Some(41.7));
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));
    assert!(turn.loading.is_none());
    assert!(turn.error.is_none(), "a plain end carries no error");
    assert_eq!(states[1].1, true);
    assert!(states[1].2.is_none());
    assert_eq!(states[2].1, true);
    assert!(states[2].2.is_none());
    assert_eq!(states[3].1, true);
    let loading = states[3].2.clone().expect("loading block");
    assert_eq!(loading.loading, Some(json!({ "stage": "resume" })));
    assert!(!states[4].1);
    let failed = states[4].2.clone().expect("turn block on the failed idle");
    assert_eq!(failed.stop_reason.as_deref(), Some("error"));
    assert_eq!(
        failed.error.as_deref(),
        Some("provider refused the request")
    );
    // Every snapshot still reaches on_update (it rides the same frames).
    assert_eq!(handlers.updates.lock().unwrap().len(), 5);
}

/// The live rate rides a RUNNING snapshot the same way (bridge ADR-0037's
/// 2026-12-11 amendment): a `requires_action` snapshot is running too, and
/// carries whatever reading the bridge last published.
#[tokio::test]
async fn a_running_snapshot_carries_the_turns_live_rate() {
    let handlers = Arc::new(CaptureHandlers::default());
    let (_conn, _factory, clock, ws) = opened(handlers.clone()).await;
    ws.server(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s",
            "update": {
                "sessionUpdate": "state_update",
                "state": "running",
                "_meta": { "zcode": { "tps": 87.3 } },
            },
        },
    }));
    ws.server(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s",
            "update": {
                "sessionUpdate": "state_update",
                "state": "requires_action",
                "_meta": { "zcode": { "tps": 87.3, "retry": { "attempt": 1 } } },
            },
        },
    }));
    clock.advance(0).await;
    let states = handlers.states_seen.lock().unwrap();
    assert_eq!(states.len(), 2);
    assert!(states[0].1 && states[1].1, "both read as running");
    let live = states[0].2.clone().expect("the live rate rides a block");
    assert_eq!(live.tps, Some(87.3));
    assert!(live.loading.is_none());
    assert_eq!(
        states[1].2.as_ref().and_then(|t| t.tps),
        Some(87.3),
        "an open question keeps the reading"
    );
}

#[tokio::test]
async fn the_v1_turn_state_and_ask_settled_notifications_no_longer_route() {
    let handlers = Arc::new(CaptureHandlers::default());
    let (_conn, _factory, clock, ws) = opened(handlers.clone()).await;
    ws.server(json!({
        "jsonrpc": "2.0",
        "method": "$/zcode/turnState",
        "params": { "sessionId": "s", "running": true },
    }));
    ws.server(
        json!({ "jsonrpc": "2.0", "method": "_zcode/turnState", "params": { "sessionId": "s" } }),
    );
    ws.server(json!({ "jsonrpc": "2.0", "method": "$/zcode/ask_settled", "params": { "sessionId": "s" } }));
    clock.advance(0).await;
    assert!(handlers.states_seen.lock().unwrap().is_empty());
    assert!(handlers.updates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn workflow_list_changed_routes() {
    let handlers = Arc::new(CaptureHandlers::default());
    let (_conn, _factory, clock, ws) = opened(handlers.clone()).await;
    // The private notification under its V2 name…
    ws.server(json!({ "jsonrpc": "2.0", "method": "_zcode/workflowListChanged" }));
    // …not under the V1 one (`$/` is reserved by the protocol in V2).
    ws.server(json!({ "jsonrpc": "2.0", "method": "$/zcode/workflowListChanged" }));
    clock.advance(0).await;
    assert_eq!(*handlers.workflow_list_changes.lock().unwrap(), 1);
}

#[tokio::test]
async fn session_closed_routes_by_payload_session_id() {
    let handlers = Arc::new(CaptureHandlers::default());
    let (_conn, _factory, clock, ws) = opened(handlers.clone()).await;
    ws.server(json!({
        "jsonrpc": "2.0",
        "method": "_zcode/session_closed",
        "params": { "sessionId": "s" },
    }));
    // A copy without the id drops instead of misrouting.
    ws.server(json!({ "jsonrpc": "2.0", "method": "_zcode/session_closed", "params": {} }));
    clock.advance(0).await;
    assert_eq!(
        *handlers.session_closes.lock().unwrap(),
        vec!["s".to_string()]
    );
}

#[tokio::test]
async fn queue_changed_routes_the_whole_params_as_the_view() {
    let handlers = Arc::new(CaptureHandlers::default());
    let (_conn, _factory, clock, ws) = opened(handlers.clone()).await;
    ws.server(json!({
        "jsonrpc": "2.0",
        "method": "_zcode/queue_changed",
        "params": {
            "sessionId": "s",
            "queue": { "items": [{ "queueItemId": "q_1", "kind": "sendText", "text": "later" }], "autoDrain": true },
            "inputRouting": { "mode": "startNow" },
        },
    }));
    clock.advance(0).await;
    let views = handlers.queue_views.lock().unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].0, "s");
    assert_eq!(views[0].1["queue"]["items"][0]["queueItemId"], "q_1");
    assert_eq!(views[0].1["inputRouting"]["mode"], "startNow");
}

// -- session/new & session/resume wire shapes ---------------------------------

#[test]
fn session_new_params_shape() {
    let params = session_new_params("/w/proj");
    assert_eq!(params, json!({ "cwd": "/w/proj", "mcpServers": [] }));
}

#[test]
fn session_resume_params_shape() {
    // User intent is the wire default: an empty `zcode` block carries no key.
    let params = session_resume_params("sess_1", "/w", REPLAY_TAIL_LIMIT, LoadIntent::User);
    assert_eq!(
        params,
        json!({
            "sessionId": "sess_1",
            "cwd": "/w",
            "mcpServers": [],
            "_meta": { "zcode": {} },
            "replayFrom": { "type": "_zcode_tail", "limit": 30 },
        })
    );
    // State-only sync (limit 0): no replayFrom at all — nothing is replayed,
    // the client gets the snapshot and the option lists.
    let sync = session_resume_params("sess_1", "/", 0, LoadIntent::User);
    assert!(sync.get("replayFrom").is_none());
    assert_eq!(sync["_meta"], json!({ "zcode": {} }));
    // Auto intent rides the block (the reconnect re-attach).
    let auto = session_resume_params("sess_1", "/w", REPLAY_TAIL_LIMIT, LoadIntent::Auto);
    assert_eq!(auto["_meta"]["zcode"], json!({ "intent": "auto" }));
}

#[test]
fn session_set_config_params_types_the_value() {
    // Observed against the real bridge (0.98.0, 2026-11-30): the V1 shape
    // `{ sessionId, configId, value }` answers -32602 with
    // `data.type: expected string, received undefined`.
    assert_eq!(
        set_config_params("sess_1", "model", "acct\\GLM-5.3-Flash"),
        json!({
            "sessionId": "sess_1",
            "configId": "model",
            "type": "id",
            "value": "acct\\GLM-5.3-Flash",
        })
    );
}

#[test]
fn load_result_session_closed_flag() {
    // The disclosure (REMOTE-CLIENTS "Closing a session"): an AUTO resume of
    // a bridge-retired conversation replays history but answers
    // `_meta.zcode.sessionClosed: true` — retire the tab, do not retry.
    assert!(load_result_session_closed(&json!({
        "_meta": { "zcode": { "sessionClosed": true, "replayMeta": { "cursor": "c" } } },
    })));
    // Absent (live conversation, or a user resume — which re-arms) and
    // misspelled/false copies read as open.
    assert!(!load_result_session_closed(&json!({
        "_meta": { "zcode": { "replayMeta": { "cursor": "c" } } },
    })));
    assert!(!load_result_session_closed(&json!({
        "_meta": { "zcode": { "sessionClosed": false } },
    })));
    assert!(!load_result_session_closed(&json!({
        "_meta": { "zcode": { "sessionclosed": true } },
    })));
}

#[test]
fn replay_meta_and_attach_parsing() {
    // A `session/resume` answer (server `src/v2/resume.ts`): the option list
    // carries the mode, the replay metadata rides `_meta.zcode`.
    let result = json!({
        "configOptions": [
            { "configId": "mode", "category": "mode", "currentValue": "plan" },
            { "configId": "model", "category": "model", "currentValue": "glm-5.3" },
        ],
        "availableCommands": [{ "name": "compact", "description": "Compact", "type": "command" }],
        "_meta": {
            "zcode": {
                "replayMeta": {
                    "cursor": "cur-9",
                    "hasMore": true,
                    "totalMessages": 120,
                    "lastMessageId": "m-last",
                },
            },
        },
    });
    let meta = read_replay_meta(&result).expect("replayMeta");
    assert_eq!(meta.cursor.as_deref(), Some("cur-9"));
    assert_eq!(meta.has_more, Some(true));
    assert_eq!(meta.total_messages, Some(120));
    assert_eq!(meta.last_message_id.as_deref(), Some("m-last"));

    let attach = parse_session_resume_result(&result);
    // The answer names no session: the request's id is the one to keep.
    assert_eq!(attach.session_id, None);
    assert_eq!(attach.current_mode_id.as_deref(), Some("plan"));
    assert_eq!(attach.config_options.len(), 2);
    assert!(attach.replay.is_some());
    // The slash commands ride the answer — a V2 attach has no other source.
    assert_eq!(attach.available_commands.len(), 1);
    assert_eq!(attach.available_commands[0].name, "compact");

    // A load_earlier answer keeps its metadata top-level.
    assert_eq!(
        read_replay_meta(&json!({ "replayMeta": { "cursor": "older" } })).and_then(|m| m.cursor),
        Some("older".to_owned())
    );

    // session/new carries no replayMeta.
    let created = parse_session_new_result(&json!({
        "sessionId": "sess_2",
        "configOptions": [],
        "availableCommands": [{ "name": "init" }, { "name": 7 }, "junk"],
    }));
    assert_eq!(created.session_id.as_deref(), Some("sess_2"));
    assert_eq!(created.current_mode_id, None);
    assert!(created.replay.is_none());
    assert_eq!(created.available_commands.len(), 1, "nameless entries drop");
    assert_eq!(created.available_commands[0].name, "init");

    // A missing or non-array list reads as empty, never as an error.
    assert!(parse_session_new_result(&json!({ "sessionId": "s" }))
        .available_commands
        .is_empty());
    assert!(
        parse_session_new_result(&json!({ "availableCommands": "nope" }))
            .available_commands
            .is_empty()
    );

    // Absent replayMeta decodes as None (older bridges).
    assert!(read_replay_meta(&json!({})).is_none());
}
