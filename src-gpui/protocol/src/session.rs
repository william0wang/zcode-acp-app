//! Session data semantics state machine — port of the session slice of
//! `src/store/appStore.ts` (loadSession / loadEarlier / runPrompt / the
//! pending queue / the replay cache snapshot), driven on top of the pure
//! helpers in [`crate::replay`].
//!
//! The TS store interleaves wire I/O with state transitions inside async
//! functions; this core is the same logic with the I/O factored out as an
//! outbox. Every method that would send an ACP request pushes a
//! [`WireRequest`] onto the outbox ([`SessionCore::take_wire`]); the runtime
//! layer sends it and feeds the response back through the matching
//! `on_*_result` / `on_*_failed` method. Timers (the 120ms update-coalescing
//! batch, the 120ms late-page coalescer, the legacy earlier-window poll) are
//! the caller's job: it calls [`SessionCore::flush_update_batch`],
//! [`SessionCore::flush_late_page`] and [`SessionCore::poll_earlier_window`]
//! when its timer fires. `now_ms` parameters stand in for `Date.now()`.
//!
//! Not ported (UI/transport concerns outside the named semantics): toasts,
//! permission/elicitation dialogs, quota refresh, reconnect scheduling.
//! `pending_prompts` lives in memory here; the app layer persists it the way
//! the TS app persists it to localStorage.
//!
//! ACP V2 (app ADR-0011): `session/prompt` answers at INSERTION — the turn
//! itself is owned by the `state_update` snapshots
//! ([`SessionCore::on_state_update`]) — and upstream owns the prompt queue:
//! the bridge pushes its view (`_zcode/queue_changed`, stored in
//! [`SessionCore::server_queues`]) and forwards edits through
//! `_zcode/queue/*`. While connected that queue is the only source of what
//! is queued; `pending_prompts` is the outbox for what cannot reach it yet
//! (the connection is down, history is replaying, or the draft carries
//! images while the server would not start a turn with them).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::acp::{ConfigOption, ContextUsage, SessionUpdate, SlashCommand};
use crate::acp_client::{AcpRequestError, SessionAttachInfo, StateInfo};
use crate::background::{
    apply_background_update, BackgroundState, BackgroundTask, BACKGROUND_KINDS,
};
use crate::chat::{AttachmentDraft, ChatMessage, ChatPart, ChatRole, PromptDraft, TurnStats};
use crate::replay::parse_slash_commands;
use crate::replay::{
    apply_one, bridge_supports_page_marker, find_tool_call_part_index, is_earlier_page_meta,
    is_local_message_id, read_replay_meta, snapshot_tail_id, ApplyPatch, MessageFactory,
    NoticeInfo, PlanEntry, ReplayMeta, SessionCache, SessionSnapshot, TextPartKind,
    EARLIER_PAGE_LIMIT, REPLAY_TAIL_LIMIT,
};

/// Legacy earlier-window timing (pre-0.44.1 bridges send unmarked pages, and
/// the load_earlier response can overtake its own notifications on the wire):
/// the collection window stays open until the burst goes quiet, a hard cap
/// fires, or our own prompt starts.
pub const EARLIER_WINDOW_QUIET_MS: u64 = 600;
pub const EARLIER_WINDOW_CAP_MS: u64 = 20_000;

/// How long a force-send waits for its own cancelled turn to settle before
/// declaring it gone. The bridge's cancel path answers `session/prompt` with
/// `stopReason: "cancelled"` promptly, so a real settle lands well inside
/// this; the window only has to be long enough not to race a slow one.
pub const FORCE_SEND_STALL_MS: u64 = 8_000;

/// How upstream would place an input sent right now (the queue view's
/// `inputRouting.mode`). `Choice`: the queue is paused with items in it —
/// the user picks clear-then-send or keep-and-send first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRouting {
    StartNow,
    Enqueue,
    Guide,
    Reject,
    Choice,
}

impl InputRouting {
    fn from_wire(mode: Option<&str>) -> Option<Self> {
        Some(match mode? {
            "startNow" => Self::StartNow,
            "enqueue" => Self::Enqueue,
            "guide" => Self::Guide,
            "reject" => Self::Reject,
            "choice" => Self::Choice,
            _ => return None,
        })
    }
}

/// One session's last failed turn, as its idle snapshot reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnError {
    pub message: String,
    /// Already handed to the runtime (the banner or toast is out).
    raised: bool,
}

/// One item of upstream's prompt queue (`queue.items[]`). `kind` is
/// `sendText` for an ordinary prompt, `compact` for a queued /compact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerQueueItem {
    pub queue_item_id: String,
    pub kind: Option<String>,
    pub text: Option<String>,
    /// `queued` (the default) is at rest; `reserved` / `promoting` are on
    /// their way into a turn.
    pub dispatch_state: Option<String>,
    /// Another editor is rewriting this item in place: nothing but that
    /// editor may change or send it.
    pub edit_locked: bool,
    /// The editor holding `editLock` (`editLock.editorId`), when present.
    pub edit_lock_editor_id: Option<String>,
    /// Number of attachments on the queued item, if any.
    pub attachments_count: usize,
}

impl ServerQueueItem {
    /// At rest in the queue — not reserved, not on its way into a turn.
    pub fn at_rest(&self) -> bool {
        self.dispatch_state.as_deref().unwrap_or("queued") == "queued"
    }

    /// Upstream's editability rule: at rest, not a maintenance intent, and
    /// not frozen by any editor.
    pub fn is_editable(&self) -> bool {
        self.at_rest() && self.kind.as_deref() != Some("compact") && !self.edit_locked
    }

    /// Whether this item's edit lock belongs to `editor_id`.
    pub fn locked_by(&self, editor_id: &str) -> bool {
        self.edit_lock_editor_id.as_deref() == Some(editor_id)
    }
}

/// Upstream's prompt queue for one session, normalized off the wire (the
/// `_zcode/queue_changed` push and the `{view}` answers). The compare-and-set
/// watermark is left out: the bridge owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerQueueView {
    pub items: Vec<ServerQueueItem>,
    /// Off after a stop (`pause_reason`), or by hand: nothing drains until it
    /// is turned back on.
    pub auto_drain: bool,
    pub pause_reason: Option<String>,
    pub routing: Option<InputRouting>,
    pub routing_reason: Option<String>,
    /// Whether a follow-up sent during a turn is guided into the running
    /// turn (else it joins the queue).
    pub followup_guide: bool,
    /// The actions upstream REFUSES for this session (`availability`), with
    /// the reason code it names. Absent = allowed.
    pub refused: HashMap<String, String>,
}

impl ServerQueueView {
    /// Whether upstream allows `action` on this session (absent = allowed).
    pub fn allows(&self, action: &str) -> bool {
        !self.refused.contains_key(action)
    }

    /// Ids of all items currently in the queue, in queue order.
    pub fn item_ids(&self) -> Vec<String> {
        self.items
            .iter()
            .map(|item| item.queue_item_id.clone())
            .collect()
    }

    /// The `beforeQueueItemId` target `_zcode/queue/reorder` needs to move
    /// `queue_item_id` one slot (`direction < 0` earlier, `> 0` later).
    /// `Some(None)` moves to the tail; `None` means the item cannot move that
    /// way (not found or already at the edge).
    pub fn reorder_target(&self, queue_item_id: &str, direction: i8) -> Option<Option<String>> {
        if direction == 0 {
            return None;
        }
        let i = self
            .items
            .iter()
            .position(|item| item.queue_item_id == queue_item_id)?;
        if direction < 0 {
            if i > 0 {
                Some(Some(self.items[i - 1].queue_item_id.clone()))
            } else {
                None
            }
        } else if i + 2 < self.items.len() {
            Some(Some(self.items[i + 2].queue_item_id.clone()))
        } else if i + 1 < self.items.len() {
            Some(None)
        } else {
            None
        }
    }
}

impl Default for ServerQueueView {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            auto_drain: true,
            pause_reason: None,
            routing: None,
            routing_reason: None,
            followup_guide: false,
            refused: HashMap::new(),
        }
    }
}

/// Normalizes a `_zcode/queue_changed` payload (the view IS the params
/// object) or a `{view}` answer (the TS `parseQueueView`). Unknown routing
/// modes, pause reasons and non-item rows are dropped.
pub fn parse_queue_view(raw: &Value) -> ServerQueueView {
    let mut view = ServerQueueView::default();
    let Some(obj) = raw.as_object() else {
        return view;
    };
    let source = obj.get("view").filter(|v| v.is_object()).unwrap_or(raw);
    if let Some(queue) = source.get("queue").and_then(Value::as_object) {
        view.items = queue
            .get("items")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let queue_item_id = row.get("queueItemId")?.as_str()?.to_owned();
                        let edit_lock = row.get("editLock").filter(|l| l.is_object());
                        let edit_lock_editor_id = edit_lock
                            .and_then(|l| l.get("editorId"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let attachments_count = row
                            .get("attachments")
                            .and_then(Value::as_array)
                            .map(Vec::len)
                            .unwrap_or(0);
                        Some(ServerQueueItem {
                            queue_item_id,
                            kind: row.get("kind").and_then(Value::as_str).map(str::to_owned),
                            text: row.get("text").and_then(Value::as_str).map(str::to_owned),
                            dispatch_state: row
                                .pointer("/dispatch/state")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            edit_locked: edit_lock.is_some(),
                            edit_lock_editor_id,
                            attachments_count,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        view.auto_drain = queue.get("autoDrain").and_then(Value::as_bool) != Some(false);
        view.pause_reason = queue
            .get("pauseReason")
            .and_then(Value::as_str)
            .filter(|r| matches!(*r, "stopped" | "manual" | "error"))
            .map(str::to_owned);
    }
    if let Some(routing) = source.get("inputRouting").and_then(Value::as_object) {
        view.routing = InputRouting::from_wire(routing.get("mode").and_then(Value::as_str));
        view.routing_reason = routing
            .get("reasonCode")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    view.followup_guide = source.get("followupMode").and_then(Value::as_str) == Some("guide");
    if let Some(availability) = source.get("availability").and_then(Value::as_object) {
        for (action, verdict) in availability {
            if verdict.get("allowed").and_then(Value::as_bool) == Some(false) {
                view.refused.insert(
                    action.clone(),
                    verdict
                        .get("reasonCode")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
        }
    }
    view
}

/// A request the runtime layer must put on the wire. Responses come back
/// through the matching `on_*_result` / `on_*_failed` method, handing the
/// same request back for correlation.
#[derive(Debug, Clone, PartialEq)]
pub enum WireRequest {
    /// `session/resume` — no `replayFrom` is the metadata-only reconcile
    /// attach, a `_zcode_tail` cursor of [`REPLAY_TAIL_LIMIT`] the full tail
    /// replay.
    Load(LoadRequest),
    /// `_zcode/session/load_earlier`.
    LoadEarlier(LoadEarlierRequest),
    Prompt(PromptRequest),
    /// `session/cancel` notification (no response).
    CancelTurn {
        session_id: String,
    },
    /// `session/set_config_option` (model / mode / thought): the answer's
    /// `configOptions` array replaces the whole set; the bridge also
    /// broadcasts `config_option_update`, which lands through the regular
    /// update patch.
    SetConfig {
        session_id: String,
        config_id: String,
        value: String,
    },
    /// `session/rewind {sessionId, cursorId}`: the standard V2 rewind. A
    /// success answers after `session_rewound`; the pending replacement
    /// prompt then goes out at once.
    Rewind {
        session_id: String,
        cursor_id: String,
    },
    /// `_zcode/queue/get` — re-reads the session's server queue (a topic
    /// subscribed earlier pushes nothing on its own).
    QueueGet {
        session_id: String,
    },
    /// `_zcode/turn_summaries` — reads back the row window's finished-turn
    /// file-change summaries after an attach settles.
    TurnSummaries {
        session_id: String,
    },
    /// One `_zcode/queue/*` command (`sendNow`, `delete`, …) carrying
    /// `sessionId` plus `params`; the answer's `{view}` replaces the stored
    /// one.
    QueueCommand {
        session_id: String,
        method: String,
        params: Value,
    },
    /// `terminal/cancel` / `tool_call/cancel` for one background item (the
    /// answer only acknowledges; the item's final update confirms); `task`
    /// comes back with the answer. A subagent stops through
    /// [`Self::CancelTurn`] on its own session.
    CancelBackground {
        session_id: String,
        method: &'static str,
        params: Value,
        task: BackgroundTask,
    },
}

/// Which rewind action produced the current boundary chip (ADR-0012).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindKind {
    Edit,
    Retry,
}

/// Why a `session/resume` is issued — rides as `_meta.zcode.intent`
/// (REMOTE-CLIENTS "Closing a session"). `Auto` marks a CLIENT-AUTOMATIC
/// load (the reconnect re-attach of a tab's own session): for a conversation
/// the bridge retired on a remote close, it replays the history asked for
/// but does NOT re-arm discovery, answering `_meta.zcode.sessionClosed:
/// true` so the tab retires instead of resurrecting what someone closed
/// elsewhere. `User` — a human picking the session — keeps ADR-0006's
/// re-arm and is the wire default (no key sent).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadIntent {
    Auto,
    User,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadRequest {
    pub session_id: String,
    pub limit: u32,
    /// Correlation token: only the currently in-flight load's response is
    /// applied (a newer load_session supersedes an older in-flight one).
    pub seq: u64,
    pub intent: LoadIntent,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadEarlierRequest {
    pub session_id: String,
    /// The stored replay cursor, passed back VERBATIM — never recomputed
    /// client-side.
    pub before: String,
    pub limit: u32,
}

/// The user's choice when the server queue is paused with items waiting
/// (`InputRouting::Choice` / `heldQueueDispositionRequired`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldQueueDisposition {
    ClearQueueAndSend,
    KeepQueueAndSend,
}

impl HeldQueueDisposition {
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::ClearQueueAndSend => "clearQueueAndSend",
            Self::KeepQueueAndSend => "keepQueueAndSend",
        }
    }
}

/// The client's delivery hints on `session/prompt` (`_meta.zcode`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptMeta {
    /// A send the user asked to start at once (`"startNow"`), queue
    /// (`"queue"`) or guide (`"guide"`); absent, upstream routes by the
    /// session's follow-up mode.
    pub requested_delivery: Option<&'static str>,
    /// The held-queue choice (`"clearQueueAndSend"` / `"keepQueueAndSend"`),
    /// made against [`Self::expected_held_queue_item_ids`].
    pub held_queue_disposition: Option<&'static str>,
    pub expected_held_queue_item_ids: Vec<String>,
}

impl PromptMeta {
    /// The `_meta.zcode` object of the `session/prompt` request, `None` when
    /// no hint is set.
    fn wire(&self) -> Option<Value> {
        if self.requested_delivery.is_none()
            && self.held_queue_disposition.is_none()
            && self.expected_held_queue_item_ids.is_empty()
        {
            return None;
        }
        let mut zcode = json!({});
        if let Some(delivery) = self.requested_delivery {
            zcode["requestedDelivery"] = json!(delivery);
        }
        if let Some(disposition) = self.held_queue_disposition {
            zcode["heldQueueDisposition"] = json!(disposition);
        }
        if !self.expected_held_queue_item_ids.is_empty() {
            zcode["expectedHeldQueueItemIds"] = json!(self.expected_held_queue_item_ids);
        }
        Some(json!({ "zcode": zcode }))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PromptRequest {
    pub session_id: String,
    /// The wire prompt content blocks (text + image attachments).
    pub prompt: Vec<Value>,
    pub started_at_ms: u64,
    /// The optimistic user bubble `run_prompt` inserted for this request, so
    /// a failure before the turn ran can retract it when the draft goes back
    /// to the queue.
    pub bubble_id: String,
    pub meta: PromptMeta,
}

impl PromptRequest {
    /// The `session/prompt` params object.
    pub fn params(&self) -> Value {
        let mut params = json!({
            "sessionId": self.session_id,
            "prompt": self.prompt,
        });
        if let Some(meta) = self.meta.wire() {
            params["_meta"] = meta;
        }
        params
    }
}

/// A prompt of ours on the wire that was sent behind a running turn. It
/// paints as a queue row — never as a transcript message — until the bridge's
/// answer places it: `queued` / `guided` hands it to the server queue view,
/// `started` makes it the turn's user message.
#[derive(Debug, Clone, PartialEq)]
pub struct SendingPrompt {
    /// The id the transcript bubble carries once the answer says `started`
    /// (the request's [`PromptRequest::bubble_id`]).
    pub id: String,
    pub draft: PromptDraft,
}

/// Per-session display state (session-list badges). Not persisted: after a
/// reconnect other sessions read as idle until the next snapshot.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionActivity {
    pub running: bool,
    pub awaiting_permission: bool,
    pub finished_at: Option<u64>,
}

/// What `send_prompt` did with the draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// Sent now (request on the outbox).
    Ran,
    /// Parked in the outbox (replay loading, the connection is down, or an
    /// image draft the server would not start a turn with).
    Queued,
    /// The server queue is paused with items in it (upstream's held state)
    /// and wants a choice first: the draft waits in the outbox, the caller
    /// says why.
    Held,
    /// No active session.
    NoSession,
}

/// Why a prompt request failed — what the caller should say about it. The
/// draft is back at the head of the outbox in every case but `Transport`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptFailure {
    /// The request died with its connection: the turn may have run, and the
    /// reconnect replay rebuilds the truth — nothing is re-queued, nothing
    /// is said.
    Transport,
    /// The server queue is paused and holds items (`heldQueueDispositionRequired`):
    /// the draft waits until the queue moves or the user sends it through
    /// the held-queue choice.
    Held,
    /// The queue moved while the held-queue choice was open
    /// (`guard.heldQueueConfirmationStale`): ask again against the current
    /// queue.
    HeldStale,
    /// Images cannot ride the queued path (`attachmentsNotQueued`): the draft
    /// waits for a session that starts a turn with it. Nothing to say.
    Attachments,
    /// The rewound message could no longer be edited (`rewindLost`): reload
    /// the session and keep the draft in the composer.
    RewindLost,
    /// The edit prompt carried non-text blocks (`rewindNeedsText`): the rewind
    /// is still pending; send text only.
    RewindNeedsText,
    /// The server refused the prompt; `message` is its wording.
    Rejected(String),
}

/// Why a `_zcode/queue/*` command was refused — what the caller should say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueFailure {
    /// The request died with its connection: silent, the banner speaks.
    Transport,
    /// Refused by upstream (or failed on the bridge); the reason code it
    /// named, when it named one.
    Refused(Option<String>),
}

/// Why a force-send refused. The driver turns each into a visible notice:
/// a refusal that paints nothing reads as a dead button (the queue stays
/// parked and the user has no way to tell why).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForceSendRefusal {
    /// No active session — nothing owns the queue.
    NoSession,
    /// Neither the outbox nor the server queue holds anything to send.
    EmptyQueue,
    /// The server queue holds a waiting item, but upstream refuses to send it
    /// past the running turn (`guard.queuePromotionBusy` — the relay's queue
    /// puts nothing before a turn that runs). It goes out once the turn ends.
    SendNowRefused,
    /// A replay/reconcile is in flight: there is no turn to interrupt and
    /// the load's own settle flushes the queue.
    Replaying,
    /// The socket is down: run_prompt would silently swallow the draft, so
    /// the post-reconnect flush owns the queue until then.
    Disconnected,
}

/// What `force_send_pending` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForceSendOutcome {
    /// Target moved to the front and the running turn was cancelled so an
    /// image draft can go out on the settle (the cancelled turn's snapshot
    /// then flushes the reordered head — [`SessionCore::poll_force_send_stall`]
    /// covers a settle that never arrives).
    ReorderedAndCancelled,
    /// Target handed to the server: started at once (a text draft preempts
    /// on the server — upstream's send-now is one atomic step, no
    /// client-side cancel), or nothing was running.
    Sent,
    /// The outbox was empty: the server queue's first item at rest was
    /// promoted (`_zcode/queue/sendNow`).
    Promoted,
    /// Refused, with the reason the UI must surface.
    Refused(ForceSendRefusal),
}

/// What the bridge said about a background cancel
/// ([`SessionCore::cancel_background`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundCancelOutcome {
    /// Accepted: the item's final update confirms.
    Accepted,
    /// `-32602` — unknown or already finished; the item left the list.
    Gone,
    /// Refused for another reason: the control comes back.
    Refused,
    /// Nothing to answer for (the session or the item is gone).
    Ignored,
}

/// Outcome of feeding a `session/load_earlier` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarlierOutcome {
    /// The page was assembled and prepended (`true`), or the response landed
    /// for a session the store has since switched away from.
    Applied(bool),
    /// Legacy bridge: the collection window stays open — keep delivering
    /// updates and poll [`SessionCore::poll_earlier_window`] until it
    /// settles.
    AwaitingQuiet,
}

/// Outcome of one legacy earlier-window poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarlierPoll {
    StillCollecting,
    Applied(bool),
    Idle,
}

#[derive(Debug)]
struct QueuedUpdate {
    session_id: String,
    update: SessionUpdate,
    meta: Option<Value>,
}

#[derive(Debug)]
struct PendingLoad {
    seq: u64,
    session_id: String,
    /// The snapshot painted for this load (present iff the reconcile attach,
    /// limit 0, was issued from a cache hit).
    snapshot: Option<SessionSnapshot>,
    /// `SessionCore::state_update_seq` when this load was issued: any
    /// non-loading `state_update` arriving after this outranks
    /// `replayMeta.turnActive`.
    state_seq_at_start: u64,
}

/// The held rewind cursor: the newest `cursor_update` whose
/// `capabilities.rewind` is an object, until withdrawn or discarded. The
/// cursor id is opaque and only passed back verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindCursor {
    pub cursor_id: String,
    /// The anchored user message (`anchor.messageId`).
    pub message_id: String,
}

/// What a pending rewind will send once `session/rewind` answers: the
/// replacement prompt text (the original text for a regenerate, captured
/// before `session_rewound` cuts the row) and the chip kind.
#[derive(Debug, Clone, PartialEq)]
struct PendingRewindSend {
    kind: RewindKind,
    text: String,
}

/// A cursor's anchor and current rewind capability, keyed by opaque cursor
/// id. `session_rewound` resolves its cursor to the anchored message.
#[derive(Debug, Clone, PartialEq)]
struct CursorState {
    message_id: String,
    rewind: bool,
}

/// The session-scoped half of the app store. Field-for-field port of the
/// store's session state plus the module-level singletons that shape its
/// semantics (update batch, earlier window, local-prompt flag, message
/// counter, replay cache).
#[derive(Debug, Default)]
pub struct SessionCore {
    pub conn_open: bool,
    pub active_session_id: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub plan_entries: Option<Vec<PlanEntry>>,
    pub is_running: bool,
    /// The outbox: drafts that cannot reach the server queue yet (the
    /// connection is down, a replay is loading, or an image draft the server
    /// would not start a turn with); flushed in order the moment the session
    /// attaches / a turn settles / the input routing frees them. Keyed by
    /// session id so drafts survive session switches.
    pub pending_prompts: HashMap<String, Vec<PromptDraft>>,
    /// Upstream's prompt queue per session (V2): the view the bridge pushes
    /// and the `{view}` answers replace wholesale. No entry = an empty,
    /// free queue.
    pub server_queues: HashMap<String, ServerQueueView>,
    /// Background work per session (V2): what the bridge lists and describes
    /// — shells, subagents, workflow runs ([`crate::background`]).
    pub background: HashMap<String, BackgroundState>,
    /// A subagent child's transcript: the bridge mirrors the child's rows to
    /// the parent's holders as `session/update` frames addressed to the CHILD
    /// id. Keyed by child id; kept after the subagent ends, dropped with the
    /// parent tab.
    pub child_transcripts: HashMap<String, Vec<ChatMessage>>,
    /// child session id → the parent session whose background lists it.
    child_parent: HashMap<String, String>,
    /// Pagination state from the attach response's replayMeta.
    pub replay_cursor: Option<String>,
    pub has_more: bool,
    pub total_messages: Option<u64>,
    pub loading_earlier: bool,
    pub loading_session: bool,
    pub config_options: Vec<ConfigOption>,
    pub current_mode_id: Option<String>,
    pub usage: Option<ContextUsage>,
    /// Last turn's prompt-cache hit rate (percent). None until a turn
    /// reports cache numbers.
    pub cache_hit: Option<u32>,
    pub turn_stats: Option<TurnStats>,
    /// The rate of the turn UNDER WAY — the bridge's own estimate (`tps` on a
    /// running snapshot, bridge ADR-0037's 2026-12-11 amendment), rounded,
    /// shown in place of `turn_stats.tps` until the turn ends. None while
    /// no turn runs: every close of the running window clears it
    /// (`stop_running`), so it is set only while `is_running` is.
    pub live_tps: Option<f64>,
    /// Slash commands from available_commands_update (overwrite semantics).
    pub available_commands: Vec<SlashCommand>,
    /// Per-session running/permission state from bridge-wide broadcasts.
    pub session_states: HashMap<String, SessionActivity>,
    /// Unread counts (req 0.4): a turn END for a NON-active session counts
    /// +1 (cap 99); entering the session clears it. In-memory only — a
    /// live-attention signal, not history.
    pub unread: HashMap<String, u32>,
    /// Bridge marks load_earlier page updates `_meta.zcode.earlierPage`
    /// (zcode-acp-server 0.44.1+); gates the marker-based page routing.
    pub page_marker_capable: bool,
    /// ADR-0012 boundary chip: `(kind, index into messages)` where a rewind
    /// cut the discarded tail — rendered above that message so the
    /// discontinuity reads as intentional. Cleared on session switch and
    /// load_earlier (its prepend shifts indices); not persisted.
    pub rewind_mark: Option<(RewindKind, usize)>,

    // ---- module-level singletons from the TS closure ----
    /// True while a `session/prompt` WE sent is unanswered. On V2 the
    /// request answers at insertion, so this is a sub-millisecond window at
    /// worst; a turn that ends inside it is settled by the answer
    /// (`turn_ended_while_local`).
    pub local_prompt_active: bool,
    /// Sessions whose idle snapshot landed while our own prompt was still
    /// unanswered — the prompt's answer then settles the turn.
    turn_ended_while_local: HashSet<String>,
    /// Sessions whose running turn THIS client started (see
    /// [`Self::own_turn_active`]). It outlives `local_prompt_active`: a
    /// prompt sent into an idle session enters here at the send, an answer
    /// of `started` re-enters it, and only the session's idle snapshot (or an
    /// answer that says the input joined a queue / the running turn, or a
    /// rejection) takes it out.
    own_turns: HashSet<String>,
    /// The in-flight prompts that were sent into an idle session — the only
    /// prompts whose answer can take their session back out of `own_turns`
    /// (`queued` / `guided` means the input started no turn).
    turn_starter_prompts: HashSet<String>,
    /// Session-level notices (`notice` updates) drained by the runtime after
    /// each batch — the transcript is not their surface.
    notices: Vec<NoticeInfo>,
    /// The last turn's failure per session, read off an idle snapshot
    /// (`stopReason: "error"`). Raised once per distinct message: a re-attach
    /// replays the same failed snapshot and must not re-raise a banner the
    /// user dismissed.
    turn_errors: HashMap<String, TurnError>,
    /// Latest non-loading V2 `state_update` phase observed per session:
    /// `(monotonic_seq, running)`. V2 `session/resume` emits the authoritative
    /// `state_update` snapshot AFTER computing `replayMeta.turnActive`, so a
    /// non-loading snapshot arriving during a load outranks `turnActive`.
    state_update_seq: u64,
    last_non_loading_state: HashMap<String, (u64, bool)>,
    factory: MessageFactory,
    cache: SessionCache,
    /// The 120ms update-coalescing batch (drained by flush_update_batch).
    update_queue: Vec<QueuedUpdate>,
    /// While a session/load_earlier request is in flight its updates must be
    /// PREPENDED, not appended — buffered here until the request resolves.
    collecting_earlier: bool,
    earlier_buffer: Vec<QueuedUpdate>,
    earlier_session: Option<String>,
    earlier_stream_last_at: u64,
    earlier_cap_at: u64,
    pending_earlier_result: Option<Value>,
    /// Page updates (marked earlierPage) arriving OUTSIDE the collection
    /// window — the load_earlier response already landed. They are replay
    /// content by construction, never live, so they must not fall into the
    /// update batch (that lands them at the tail). Held briefly so a burst
    /// coalesces into ONE prepended segment.
    late_page_buffer: Vec<QueuedUpdate>,
    outbox: Vec<WireRequest>,
    load_seq: u64,
    pending_load: Option<PendingLoad>,
    /// The force-send stall guard: `(deadline_ms, session_id, rearms_left)`
    /// armed when a force-send cancelled OUR OWN running turn, because that
    /// path waits for the cancelled prompt's own settle-flush to release the
    /// reordered head. A settle that never arrives would otherwise park the
    /// queue forever.
    force_send_stall: Option<(u64, String, u32)>,
    /// Bubble ids of the prompts WE put on the wire and are still waiting on.
    /// Prompt responses carry the request back, so a settle can check it
    /// actually owns an in-flight prompt: the stall guard may have already
    /// declared an abandoned turn settled and started the next one, and that
    /// abandoned prompt's response then arrives late. Without this check it
    /// settled the NEW turn — clearing its running state and re-flushing the
    /// queue underneath it. A list, not one slot: V2 answers at insertion, and
    /// a second prompt sent before the first answer lands is still owed its
    /// own answer (the id adoption that merges the bridge's echo).
    in_flight_prompts: Vec<String>,
    /// Prompts of ours on the wire that were sent behind a running turn
    /// ([`SendingPrompt`]), per session in send order: they paint as queue
    /// rows, never as transcript messages, until their answer places them.
    /// Not the outbox — nothing can edit, discard or re-send these.
    sending_prompts: HashMap<String, Vec<SendingPrompt>>,
    /// Cursors announced by `cursor_update`, keyed by opaque cursor id.
    cursors: HashMap<String, CursorState>,
    /// The held rewindable cursor (latest user message; newest cursor with
    /// `capabilities.rewind` an object).
    pub rewind_cursor: Option<RewindCursor>,
    /// The pending replacement prompt of our own rewind, waiting for the
    /// `session/rewind` answer (`session_rewound` may arrive first).
    pending_rewind: Option<PendingRewindSend>,
    /// Session total tokens from `usage_update.cumulativeUsage`: each value
    /// replaces the previous one; never added to by `token_usage`.
    pub cumulative_usage: Option<Value>,
    /// The sum of `token_usage` updates received during the current turn
    /// (between turn start and idle snapshot).
    turn_token_usage: Option<Value>,
}

impl SessionCore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies the initialize result's agentInfo.version (drives
    /// `page_marker_capable`).
    pub fn on_initialize(&mut self, agent_version: Option<&str>) {
        self.page_marker_capable = bridge_supports_page_marker(agent_version);
    }

    /// Session-level notices collected from the last update batches (the
    /// runtime routes them to its transient or standing notice).
    pub fn take_notices(&mut self) -> Vec<NoticeInfo> {
        std::mem::take(&mut self.notices)
    }

    /// The failure an idle snapshot reported for this session, once per
    /// distinct message — None afterwards, until a new turn fails.
    pub fn take_turn_error(&mut self, session_id: &str) -> Option<String> {
        let error = self.turn_errors.get_mut(session_id)?;
        if error.raised {
            return None;
        }
        error.raised = true;
        Some(error.message.clone())
    }

    /// Drains the requests the core needs on the wire.
    pub fn take_wire(&mut self) -> Vec<WireRequest> {
        std::mem::take(&mut self.outbox)
    }

    /// The replay cache (for direct inspection; loads go through
    /// load_session).
    pub fn read_cache(&mut self, session_id: &str) -> Option<SessionSnapshot> {
        self.cache.read(session_id)
    }

    /// Whether the replay cache currently holds this session.
    pub fn cache_contains(&self, session_id: &str) -> bool {
        self.cache.contains(session_id)
    }

    pub fn remove_cache(&mut self, session_id: &str) {
        self.cache.remove(session_id);
    }

    // ---- update application ----

    /// Routes one `session/update`. Page updates ride the earlier buffer;
    /// live-turn updates streaming during the page request append normally
    /// instead of being prepended with the page. On a marker-capable bridge
    /// (0.44.1+) the marker alone routes the stragglers into the late-page
    /// buffer (prepended); an older bridge buffers everything during the
    /// collection window.
    pub fn on_update(
        &mut self,
        now_ms: u64,
        session_id: &str,
        update: SessionUpdate,
        meta: Option<Value>,
    ) {
        let kind = update.session_update.as_str();
        // Standard rewind cursors and the rewind cut apply at once: they are
        // session state, never transcript content to batch.
        if kind == "cursor_update" {
            self.apply_cursor_update(session_id, &update);
            return;
        }
        if kind == "session_rewound" {
            self.apply_session_rewound(now_ms, session_id, &update);
            return;
        }
        // Token accounting is kept outside the update batch: `token_usage`
        // must reach the idle snapshot that follows it, and the cumulative
        // total replaces wholesale.
        if kind == "token_usage" {
            self.apply_token_usage(session_id, &update);
            return;
        }
        if kind == "usage_update" {
            self.apply_cumulative_usage(session_id, &update);
        }
        // Background work is session-level state, not transcript: it applies
        // at once, outside the page/replay buffers (a resume replays the live
        // items after the transcript, so nothing here is replay-shaped). The
        // update still takes the transcript path below — a workflow's card is
        // ordinary content too. Foreground terminal frames (bare announce,
        // bytes, exit) are transcript content for the matching tool card,
        // never a background task.
        if BACKGROUND_KINDS.contains(&kind) {
            if matches!(kind, "terminal_update" | "terminal_output_chunk") {
                let owned = self.is_background_terminal(session_id, &update);
                let registration = kind == "terminal_update"
                    && update.rest.get("exitStatus").is_none()
                    && (update.rest.get("output").is_some()
                        || update
                            .rest
                            .get("_meta")
                            .and_then(|m| m.get("zcode"))
                            .and_then(|z| z.get("taskId"))
                            .is_some());
                if owned || registration {
                    self.apply_background(session_id, &update);
                    // A background list's terminal owns its frames; the
                    // transcript path leaves the cards alone.
                    return;
                }
                // A foreground terminal frame: nothing background to fold,
                // it flows to the tool card through the update batch.
            } else {
                self.apply_background(session_id, &update);
            }
        }
        if self.child_parent.contains_key(session_id) {
            // A subagent child's row: its transcript only — batched with the
            // parent's frames, never routed to the parent's transcript.
            self.update_queue.push(QueuedUpdate {
                session_id: session_id.to_owned(),
                update,
                meta,
            });
            return;
        }
        let marked =
            is_earlier_page_meta(update.rest.get("_meta")) || is_earlier_page_meta(meta.as_ref());
        let active = self.active_session_id.as_deref() == Some(session_id);
        if self.collecting_earlier && active && (!self.page_marker_capable || marked) {
            self.earlier_buffer.push(QueuedUpdate {
                session_id: session_id.to_owned(),
                update,
                meta,
            });
            self.earlier_stream_last_at = now_ms;
            return;
        }
        if marked {
            self.late_page_buffer.push(QueuedUpdate {
                session_id: session_id.to_owned(),
                update,
                meta,
            });
            return;
        }
        self.update_queue.push(QueuedUpdate {
            session_id: session_id.to_owned(),
            update,
            meta,
        });
    }

    /// Applies (or re-applies) whatever arrived since the last batch — the
    /// 120ms coalescing timer's body, called synchronously by
    /// flush_pending, which must not let the optimistic bubble overtake
    /// already-received turn content. Ends with a cache re-snapshot: a
    /// replay's final chunks typically sit here when the load response
    /// resolves, and snapshotting before this flush would write them out of
    /// the cache while totalMessages (from the response meta) already
    /// counted them.
    pub fn flush_update_batch(&mut self, now_ms: u64) {
        let batch = std::mem::take(&mut self.update_queue);
        if batch.is_empty() {
            return;
        }
        for q in &batch {
            if self.child_parent.contains_key(&q.session_id) {
                // A subagent child's row lands in the child's own transcript
                // (created by its first row): never in the parent's.
                let rows = self
                    .child_transcripts
                    .entry(q.session_id.clone())
                    .or_default();
                let _ = apply_one(rows, &q.update, q.meta.as_ref(), &mut self.factory, now_ms);
                continue;
            }
            let sid = match &self.active_session_id {
                Some(s) => s.as_str(),
                None => continue,
            };
            if q.session_id != sid {
                continue;
            }
            let patch = apply_one(
                &mut self.messages,
                &q.update,
                q.meta.as_ref(),
                &mut self.factory,
                now_ms,
            );
            self.apply_patch(patch);
        }
        self.cache_active_snapshot();
    }

    fn apply_patch(&mut self, patch: ApplyPatch) {
        match patch {
            ApplyPatch::Messages => {}
            ApplyPatch::Plan(entries) => self.plan_entries = entries,
            ApplyPatch::ConfigOptions(opts) => self.set_config_options(opts),
            ApplyPatch::Usage(usage) => self.usage = Some(usage),
            ApplyPatch::AvailableCommands(commands) => self.available_commands = commands,
            ApplyPatch::Notice(notice) => self.notices.push(notice),
            ApplyPatch::Nothing => {}
        }
    }

    /// A permission request may name a tool call whose `tool_call_update`
    /// never reached this transcript — the ask was re-delivered after a
    /// reconnect, or the card's update is held behind a page load. Fold the
    /// request's own view of the call in as a pending card, so the approval
    /// card and the transcript agree on what is being approved (the TS
    /// `foldPermissionToolCall`). A card that already exists is the live
    /// path's to update: nothing is done then, nor for another session, nor
    /// while a replay rebuilds the transcript (its held updates build the
    /// card after). Returns whether a card was created.
    pub fn fold_permission_tool_call(
        &mut self,
        now_ms: u64,
        session_id: &str,
        tool_call: &Value,
    ) -> bool {
        let (Some(tool_call_id), Value::Object(fields)) = (
            tool_call.get("toolCallId").and_then(Value::as_str),
            tool_call,
        ) else {
            return false;
        };
        if self.active_session_id.as_deref() != Some(session_id)
            || self.loading_session
            || self.collecting_earlier
            || find_tool_call_part_index(&self.messages, tool_call_id).is_some()
        {
            return false;
        }
        // `{ sessionUpdate, status: "pending", ...toolCall }`: the subject's
        // own status, when it carries one, wins like the spread does.
        let mut rest = fields.clone();
        rest.insert(
            "sessionUpdate".to_owned(),
            Value::String("tool_call_update".to_owned()),
        );
        rest.entry("status".to_owned())
            .or_insert_with(|| Value::String("pending".to_owned()));
        let update = SessionUpdate {
            session_update: "tool_call_update".to_owned(),
            rest,
        };
        let patch = apply_one(&mut self.messages, &update, None, &mut self.factory, now_ms);
        let created = matches!(patch, ApplyPatch::Messages);
        if created {
            self.cache_active_snapshot();
        }
        created
    }

    /// The option list is the whole set (overwrite). On V2 it carries the
    /// mode too — the `category: "mode"` option's current value — so a mode
    /// switch arriving as an update moves the toolbar with it, and a list
    /// without a mode option clears it (the TS store reads the mode off
    /// every answer it applies).
    fn set_config_options(&mut self, opts: Vec<ConfigOption>) {
        self.current_mode_id = current_mode_of(&opts);
        self.config_options = opts;
    }

    /// Prepends whatever late page updates accumulated as its own
    /// oldest-first segment (the 120ms late-page coalescer's body). Stale
    /// sessions are dropped.
    pub fn flush_late_page(&mut self, now_ms: u64) {
        let page = std::mem::take(&mut self.late_page_buffer);
        if page.is_empty() {
            return;
        }
        let sid = match &self.active_session_id {
            Some(s) => s.clone(),
            None => return,
        };
        let mut segment: Vec<ChatMessage> = Vec::new();
        let mut mine = false;
        for q in &page {
            if q.session_id != sid {
                continue;
            }
            mine = true;
            apply_one(
                &mut segment,
                &q.update,
                q.meta.as_ref(),
                &mut self.factory,
                now_ms,
            );
        }
        if !mine || segment.is_empty() {
            return;
        }
        let mut rest = std::mem::take(&mut self.messages);
        if !rest.is_empty()
            && segment.last().map(|m| m.id.as_str()) == rest.first().map(|m| m.id.as_str())
        {
            // Seam dedupe: the same message split across pages.
            let seam = segment.pop().expect("segment non-empty");
            if segment.is_empty() {
                // The whole page was the seam: nothing to prepend, keep the
                // current head as is.
                self.messages = rest;
                return;
            }
            let head = rest.remove(0);
            let mut merged = seam;
            merged.parts.extend(head.parts);
            rest.insert(0, merged);
        }
        segment.extend(rest);
        self.messages = segment;
    }

    /// Folds a background-shaped update into its session's view and keeps
    /// the child → parent index behind the transcript routing.
    fn apply_background(&mut self, session_id: &str, update: &SessionUpdate) {
        if update.session_update == "subagent_update" {
            // The announcement (it carries capabilities; a mirror update does
            // not) precedes a full replay of the child's transcript — on a
            // resume, to that connection alone. What this client held for the
            // child is superseded, queued frames included.
            let child = update
                .rest
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let announced = update
                .rest
                .get("capabilities")
                .is_some_and(|c| !c.is_null());
            if let Some(child) = child {
                if announced {
                    self.child_transcripts.remove(&child);
                    self.update_queue.retain(|q| q.session_id != child);
                    self.late_page_buffer.retain(|q| q.session_id != child);
                    self.earlier_buffer.retain(|q| q.session_id != child);
                }
                self.child_parent.insert(child, session_id.to_owned());
            }
        }
        let fresh = BackgroundState::default();
        let state = self.background.get(session_id).unwrap_or(&fresh);
        if let Some(next) = apply_background_update(state, update) {
            self.background.insert(session_id.to_owned(), next);
        }
    }

    /// Drops every session's background work and the subagent transcripts:
    /// the tab now shows another conversation.
    fn forget_background(&mut self) {
        self.background.clear();
        self.child_transcripts.clear();
        self.child_parent.clear();
    }

    fn drop_queued_updates(&mut self) {
        self.update_queue.clear();
        self.collecting_earlier = false;
        self.earlier_buffer.clear();
        self.late_page_buffer.clear();
        self.pending_earlier_result = None;
        self.earlier_session = None;
    }

    /// Whether `update`'s terminal belongs to a background task this session
    /// already lists (the background list owns its bytes and exit; the
    /// transcript card is left alone).
    fn is_background_terminal(&self, session_id: &str, update: &SessionUpdate) -> bool {
        if !matches!(
            update.session_update.as_str(),
            "terminal_update" | "terminal_output_chunk"
        ) {
            return false;
        }
        let Some(terminal_id) = update.rest.get("terminalId").and_then(Value::as_str) else {
            return false;
        };
        self.background.get(session_id).is_some_and(|state| {
            state
                .tasks
                .iter()
                .any(|t| matches!(t, BackgroundTask::Terminal(x) if x.terminal_id == terminal_id))
        })
    }

    /// Tracks a `cursor_update`: an anchor plus the capabilities it carries.
    /// A `capabilities.rewind` object makes it the held rewind cursor,
    /// `rewind: null` withdraws it; the anchor rides only the first update.
    fn apply_cursor_update(&mut self, session_id: &str, update: &SessionUpdate) {
        if self.active_session_id.as_deref() != Some(session_id) {
            return;
        }
        let Some(cursor_id) = update
            .rest
            .get("cursorId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let anchor_message = update
            .rest
            .get("anchor")
            .and_then(|a| a.get("type").and_then(Value::as_str).map(|t| (a, t)))
            .filter(|(_, t)| *t == "user_message")
            .and_then(|(a, _)| a.get("messageId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let rewind_cap = update
            .rest
            .get("capabilities")
            .and_then(|c| c.get("rewind"));
        let entry = self.cursors.remove(cursor_id);
        let message_id = anchor_message.or_else(|| entry.as_ref().map(|e| e.message_id.clone()));
        let Some(message_id) = message_id else {
            if let Some(entry) = entry {
                self.cursors.insert(cursor_id.to_owned(), entry);
            }
            return;
        };
        let rewind = match rewind_cap {
            Some(v) if v.is_object() => true,
            Some(v) if v.is_null() => false,
            Some(_) => false,
            None => entry.as_ref().map(|e| e.rewind).unwrap_or(false),
        };
        if rewind_cap.is_some() && !rewind {
            // A withdrawal frees the held slot when it was this cursor.
            if self
                .rewind_cursor
                .as_ref()
                .is_some_and(|c| c.cursor_id == cursor_id)
            {
                self.rewind_cursor = None;
            }
            self.cursors.insert(
                cursor_id.to_owned(),
                CursorState {
                    message_id: message_id.clone(),
                    rewind: false,
                },
            );
            return;
        }
        self.cursors.insert(
            cursor_id.to_owned(),
            CursorState {
                message_id: message_id.clone(),
                rewind,
            },
        );
        if rewind {
            self.rewind_cursor = Some(RewindCursor {
                cursor_id: cursor_id.to_owned(),
                message_id,
            });
        }
    }

    /// A `session_rewound`: remove the anchored user message and every
    /// entity after it, discard the rewound cursor and every cursor anchored
    /// to a removed entity, and clear a cached resume watermark naming a
    /// removed message. The composer is untouched.
    fn apply_session_rewound(&mut self, now_ms: u64, session_id: &str, update: &SessionUpdate) {
        if self.active_session_id.as_deref() != Some(session_id) {
            return;
        }
        // Earlier frames still sitting in the coalescing batch belong before
        // the cut; apply them first so the truncation below removes the tail
        // they built instead of letting them land after it.
        self.flush_update_batch(now_ms);
        let Some(cursor_id) = update
            .rest
            .get("cursorId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let anchored_message = self
            .cursors
            .get(cursor_id)
            .map(|c| c.message_id.clone())
            .or_else(|| {
                self.rewind_cursor
                    .as_ref()
                    .filter(|c| c.cursor_id == cursor_id)
                    .map(|c| c.message_id.clone())
            });
        let Some(message_id) = anchored_message else {
            // Unknown cursor: still drop the held cursor if it names it.
            if self
                .rewind_cursor
                .as_ref()
                .is_some_and(|c| c.cursor_id == cursor_id)
            {
                self.rewind_cursor = None;
            }
            return;
        };
        let cut = self
            .messages
            .iter()
            .position(|m| m.id == message_id || m.mid.as_deref() == Some(message_id.as_str()));
        let Some(cut) = cut else {
            return;
        };
        // Any update already buffered for the removed tail dies with it.
        let removed_ids: HashSet<String> = self.messages[cut..]
            .iter()
            .flat_map(|m| std::iter::once(m.id.clone()).chain(m.mid.clone()))
            .collect();
        self.messages.truncate(cut);
        self.plan_entries = None;
        // Discard the rewound cursor and every cursor anchored to a removed
        // entity.
        self.cursors
            .retain(|cid, c| !(cid == cursor_id || removed_ids.contains(&c.message_id)));
        if self
            .rewind_cursor
            .as_ref()
            .is_some_and(|c| c.cursor_id == cursor_id || removed_ids.contains(&c.message_id))
        {
            self.rewind_cursor = None;
        }
        // The background list and child transcripts are bridge-owned: a task
        // the rewound turn started may still be running, and the next snapshot
        // / task events keep them true. Only the transcript is cut here.
        // Clear resume watermarks that name a removed message.
        self.clear_watermarks(session_id, &removed_ids);
        // The boundary chip sits where the cut happened. A pending rewind
        // of ours names its kind; another holder's is an edit boundary.
        let kind = self
            .pending_rewind
            .as_ref()
            .map(|p| p.kind)
            .unwrap_or(RewindKind::Edit);
        self.rewind_mark = Some((kind, cut));
    }

    /// Clear a cached resume watermark (`last_message_id`) naming a removed
    /// message, in the replay cache and any pending load snapshot.
    fn clear_watermarks(&mut self, session_id: &str, removed: &HashSet<String>) {
        self.cache
            .clear_tail_if(session_id, |id| removed.contains(id));
        if let Some(pending) = self.pending_load.as_mut() {
            if pending.session_id == session_id {
                if let Some(snap) = pending.snapshot.as_mut() {
                    if snap
                        .last_message_id
                        .as_deref()
                        .is_some_and(|id| removed.contains(id))
                    {
                        snap.last_message_id = None;
                    }
                }
            }
        }
    }

    /// `token_usage`: sums into the turn accumulator while a turn is active;
    /// outside a turn it counts toward nothing per-turn (the cumulative total
    /// already includes it).
    fn apply_token_usage(&mut self, session_id: &str, update: &SessionUpdate) {
        if self.active_session_id.as_deref() != Some(session_id) {
            return;
        }
        if !self.is_running {
            return;
        }
        let Some(usage) = update.rest.get("usage").filter(|u| u.is_object()) else {
            return;
        };
        self.turn_token_usage = Some(match self.turn_token_usage.take() {
            Some(prev) => add_usage(&prev, usage),
            None => usage.clone(),
        });
    }

    /// `usage_update.cumulativeUsage`: replaces the session total wholesale;
    /// `token_usage` never adds to it.
    fn apply_cumulative_usage(&mut self, session_id: &str, update: &SessionUpdate) {
        if self.active_session_id.as_deref() != Some(session_id) {
            return;
        }
        if let Some(cumulative) = update.rest.get("cumulativeUsage") {
            self.cumulative_usage = if cumulative.is_object() {
                Some(cumulative.clone())
            } else {
                None
            };
        }
    }

    // ---- cache snapshot ----

    /// Snapshots the active session into the replay cache. Skipped while a
    /// turn is in flight (ours or foreign): mid-turn messages are partial,
    /// and the optimistic prompt bubble may never reach the bridge. Also
    /// skipped while loading_session — a replay/reconcile is mid-flight and
    /// the store holds a half-applied history. Both writers that settle a
    /// turn (the idle state snapshot, a prompt answer that finds the turn
    /// already ended) re-snapshot through [`Self::settle_turn_end`].
    fn cache_active_snapshot(&mut self) {
        let sid = match &self.active_session_id {
            Some(s) => s.clone(),
            None => return,
        };
        if self.loading_session {
            return;
        }
        if self.is_running || self.local_prompt_active {
            return;
        }
        self.cache.write(
            &sid,
            SessionSnapshot {
                messages: self.messages.clone(),
                plan_entries: self.plan_entries.clone(),
                replay_cursor: self.replay_cursor.clone(),
                has_more: self.has_more,
                total_messages: self.total_messages,
                last_message_id: snapshot_tail_id(&self.messages),
                config_options: self.config_options.clone(),
                current_mode_id: self.current_mode_id.clone(),
                usage: self.usage,
                cache_hit: self.cache_hit,
                turn_stats: self.turn_stats,
            },
        );
    }

    // ---- turn usage readouts ----

    /// Folds a turn's usage block (the turn-end snapshot a NEW bridge sends
    /// for attach-only clients alike) into the title-bar readouts. Turns
    /// without cache numbers keep the previous rate; tps needs output tokens
    /// plus a wall time (absent on foreign turns from an old bridge).
    /// `tps` is the rate the bridge publishes (bridge ADR-0037's 2026-12-11
    /// amendment) — only displayed here. On an older bridge it is absent and
    /// the rate is divided instead: by `llm_secs`, the bridge-measured
    /// LLM-only clock (`llmMs`: wall time minus the union of tool-execution
    /// windows) when present, so tool-heavy turns stop diluting the rate,
    /// else by the wall time. `seconds` stays the wall duration on the
    /// readout.
    fn apply_turn_usage(
        &mut self,
        session_id: &str,
        usage: &Value,
        seconds: Option<f64>,
        llm_secs: Option<f64>,
        tps: Option<f64>,
    ) {
        let hit = cache_hit_rate(usage);
        let out_tok = usage
            .get("outputTokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if hit.is_none() && !(out_tok > 0.0 && seconds.is_some()) {
            return;
        }
        if self.active_session_id.as_deref() != Some(session_id) {
            return;
        }
        if let Some(h) = hit {
            self.cache_hit = Some(h);
        }
        if out_tok > 0.0 {
            let denom = llm_secs
                .filter(|s| *s > 0.0)
                .or_else(|| seconds.filter(|s| *s > 0.0));
            if let Some(secs) = denom {
                self.turn_stats = Some(TurnStats {
                    tps: tps.map_or_else(|| (out_tok / secs).round(), |t| t.round()),
                    output_tokens: out_tok.round() as u64,
                    seconds: (seconds.unwrap_or(0.0) * 10.0).round() / 10.0,
                });
            }
        }
    }

    /// A V2 `state_update` snapshot: session-list activity plus, for the
    /// active session, the running UI. The idle snapshot carries the turn's
    /// usage block and clocks, and it — not the prompt response — ends the
    /// turn for the sender too (V2 answers `session/prompt` at insertion).
    /// An attach marker is the standard `running` state carrying
    /// `_meta.zcode.loading`; `turn` then describes what is being loaded.
    ///
    /// Every attach ends with an idle snapshot, so "just finished" and the
    /// unread count are raised only for a turn this client saw running: a
    /// load in flight never reaches the session list, and the idle that
    /// closes an attach leaves it as it was.
    pub fn on_state_update(
        &mut self,
        now_ms: u64,
        session_id: &str,
        running: bool,
        turn: Option<&StateInfo>,
    ) {
        // A subagent child's phase rides its `subagent_update`; its own
        // snapshots are no activity of a session this client is looking at.
        if self.child_parent.contains_key(session_id) {
            return;
        }
        let loading = turn.is_some_and(|info| info.loading.is_some());
        if !loading {
            self.state_update_seq += 1;
            self.last_non_loading_state
                .insert(session_id.to_owned(), (self.state_update_seq, running));
            if running {
                // A real new turn (not an attach loading marker): whatever
                // failed before it is history.
                self.turn_errors.remove(session_id);
            } else if let Some(error) = turn.and_then(|info| {
                let msg = info
                    .error
                    .as_deref()
                    .map(str::trim)
                    .filter(|e| !e.is_empty());
                if let Some(msg) = msg {
                    Some(msg.to_owned())
                } else if info.stop_reason.as_deref() == Some("error") {
                    Some("turn failed".to_owned())
                } else {
                    None
                }
            }) {
                // The idle snapshot names why the last work failed. The same
                // message again (a re-attach replaying the snapshot) keeps its
                // raised flag; a new failure re-arms it.
                match self.turn_errors.get_mut(session_id) {
                    Some(prev) if prev.message == error => {}
                    _ => {
                        self.turn_errors.insert(
                            session_id.to_owned(),
                            TurnError {
                                message: error,
                                raised: false,
                            },
                        );
                    }
                }
            }
        }
        // Session-list activity (awaiting > running > just finished > idle).
        if !running {
            // The session's turn is over, so none of ours runs on it.
            self.own_turns.remove(session_id);
        }
        let prev = self
            .session_states
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        // Whether the snapshot ends a turn this client saw run.
        let turn_ended = !loading && !running && prev.running;
        if !loading {
            let next = if running {
                SessionActivity {
                    running: true,
                    awaiting_permission: false,
                    finished_at: None,
                }
            } else if turn_ended {
                SessionActivity {
                    running: false,
                    awaiting_permission: false,
                    finished_at: Some(now_ms),
                }
            } else {
                prev.clone()
            };
            if next != prev {
                self.session_states.insert(session_id.to_owned(), next);
            }
        }

        if self.active_session_id.as_deref() != Some(session_id) {
            // A turn END for a session this client is not looking at is one
            // unread bubble's worth of attention (req 0.4, the TS counter).
            if turn_ended {
                let next = self.unread.get(session_id).copied().unwrap_or(0).min(98) + 1;
                self.unread.insert(session_id.to_owned(), next);
            }
            return;
        }
        if running {
            let was_running = self.is_running;
            if !was_running && !loading {
                // A real new turn opens: no earlier turn's tokens carry in.
                self.turn_token_usage = None;
            }
            self.is_running = true;
            // The bridge's live rate of the turn under way (bridge ADR-0037's
            // 2026-12-11 amendment). A running window opens on no reading —
            // the first lands some seconds in — so the previous turn's never
            // shows there; a snapshot that carries none keeps the one shown
            // (an older bridge never has one, and an open question pauses the
            // bridge's publication).
            self.live_tps = match turn.and_then(|info| info.tps).filter(|t| *t > 0.0) {
                Some(tps) => Some(tps.round()),
                None if was_running => self.live_tps,
                None => None,
            };
            return;
        }
        // A turn that ended takes its live rate with it; the last turn's
        // readouts below are the figure it ended with.
        self.live_tps = None;
        if let Some(info) = turn {
            let usage = self.turn_token_usage.take();
            if let Some(usage) = usage.as_ref().filter(|u| !u.is_null()) {
                let seconds = info.turn_ms.map(|ms| (ms / 1000.0).max(0.1));
                let llm_secs = info.llm_ms.map(|ms| ms / 1000.0);
                self.apply_turn_usage(session_id, usage, seconds, llm_secs, info.tps);
            }
        }
        // A turn that ended while our own prompt was still unanswered is
        // settled by that answer — clearing the flags here would flush the
        // outbox underneath a prompt still being inserted.
        if self.local_prompt_active {
            self.turn_ended_while_local.insert(session_id.to_owned());
            return;
        }
        self.settle_turn_end(now_ms, session_id);
    }

    // ---- the outbox ----

    /// Close the running window. The live rate of the turn under way goes
    /// with it: the figure belongs to the turn that was left, never to the
    /// next one opened on this screen — a session switch or a dropped link
    /// ends a window with no idle snapshot.
    fn stop_running(&mut self) {
        self.is_running = false;
        self.live_tps = None;
        self.turn_token_usage = None;
    }

    /// Turn end: the spinner goes, the view is cached, the outbox's head
    /// goes out.
    fn settle_turn_end(&mut self, now_ms: u64, session_id: &str) {
        if self.active_session_id.as_deref() != Some(session_id) {
            return;
        }
        self.stop_running();
        self.disarm_force_send_stall();
        self.cache_active_snapshot();
        self.flush_pending(now_ms);
    }

    /// Single flush point for the outbox: after a turn settles, and when an
    /// attach lands or the input routing changes. The batch flush is
    /// synchronous, so concurrent callers stay safe.
    fn flush_pending(&mut self, now_ms: u64) {
        // The optimistic bubble inserted below must see every ARRIVED
        // update: a turn's trailing chunks precede its settle snapshot on
        // the wire but may still sit in the coalescing batch — inserting
        // first would land the queued message in the middle of the finished
        // turn.
        self.flush_update_batch(now_ms);
        if !self.conn_open {
            return;
        }
        let sid = match &self.active_session_id {
            Some(s) => s.clone(),
            None => return,
        };
        if self.loading_session || self.is_running {
            return;
        }
        let next = match self.pending_prompts.get(&sid).and_then(|q| q.first()) {
            Some(d) => d.clone(),
            None => return,
        };
        // An image draft only goes out on a path that starts a turn at once
        // (see [`Self::send_prompt`]); the drafts behind it keep their turn.
        let routing = self.routing_of(&sid);
        if !next.images.is_empty() && routing != InputRouting::StartNow {
            return;
        }
        // A paused queue holding items wants the user's choice before
        // anything joins it; until then the draft waits here.
        if routing == InputRouting::Choice {
            return;
        }
        let rest = self
            .pending_prompts
            .get(&sid)
            .map(|q| q[1..].to_vec())
            .unwrap_or_default();
        self.set_queue(&sid, rest);
        self.run_prompt(now_ms, next, PromptMeta::default());
    }

    /// Every queue mutation goes through here so callers can persist the map
    /// (drafts must survive switches/restarts). Empty queues drop the key.
    fn set_queue(&mut self, sid: &str, next: Vec<PromptDraft>) {
        if next.is_empty() {
            self.pending_prompts.remove(sid);
        } else {
            self.pending_prompts.insert(sid.to_owned(), next);
        }
    }

    /// How an input sent right now would be placed; an unknown queue reads
    /// as a free session.
    pub fn routing_of(&self, session_id: &str) -> InputRouting {
        self.server_queues
            .get(session_id)
            .and_then(|v| v.routing)
            .unwrap_or(InputRouting::StartNow)
    }

    /// Whether upstream allows a queue action on the session (absent =
    /// allowed).
    pub fn queue_allows(&self, session_id: &str, action: &str) -> bool {
        self.server_queues
            .get(session_id)
            .map(|v| !v.refused.contains_key(action))
            .unwrap_or(true)
    }

    /// The composer's send. While the connection is up and the session is
    /// settled, the prompt goes straight to the server: on an idle session it
    /// starts the turn, during one it joins the server queue or is guided
    /// into the running turn by the session's follow-up mode (upstream
    /// decides; the answer's `delivery` says which). The outbox takes what
    /// cannot reach the server queue yet: the connection is down, history is
    /// replaying, or the draft carries images while the server would not
    /// start a turn with them (the queued path is text-only). The composer
    /// is cleared before this runs, so dropping instead of queueing would
    /// lose the draft for good.
    pub fn send_prompt(
        &mut self,
        now_ms: u64,
        text: &str,
        images: Vec<AttachmentDraft>,
    ) -> SendOutcome {
        let sid = match &self.active_session_id {
            Some(s) => s.clone(),
            None => return SendOutcome::NoSession,
        };
        let draft = PromptDraft {
            text: text.to_owned(),
            images,
        };
        let routing = self.routing_of(&sid);
        if !self.conn_open
            || self.loading_session
            || (!draft.images.is_empty() && (self.is_running || routing != InputRouting::StartNow))
        {
            self.park(&sid, draft);
            return SendOutcome::Queued;
        }
        if routing == InputRouting::Choice {
            // The server queue is paused and holds items (upstream's held
            // state): nothing joins it before the user's clear-or-keep
            // choice. The draft waits in the outbox; the caller names it.
            self.park(&sid, draft);
            return SendOutcome::Held;
        }
        self.run_prompt(now_ms, draft, PromptMeta::default());
        SendOutcome::Ran
    }

    /// Sends a draft carrying the user's held-queue choice
    /// (`clearQueueAndSend` / `keepQueueAndSend`) against the exact queue item
    /// ids the dialog displayed. Returns `false` if disconnected, loading, or
    /// no active session.
    pub fn send_prompt_with_held_disposition(
        &mut self,
        now_ms: u64,
        draft: PromptDraft,
        disposition: HeldQueueDisposition,
        expected_held_queue_item_ids: Vec<String>,
    ) -> bool {
        if self.active_session_id.is_none() || !self.conn_open || self.loading_session {
            return false;
        }
        self.run_prompt(
            now_ms,
            draft,
            PromptMeta {
                requested_delivery: None,
                held_queue_disposition: Some(disposition.as_wire()),
                expected_held_queue_item_ids,
            },
        );
        true
    }

    /// The current server queue item ids for `session_id` (what a held-queue
    /// choice is asked against).
    pub fn held_queue_item_ids(&self, session_id: &str) -> Vec<String> {
        self.server_queues
            .get(session_id)
            .map(ServerQueueView::item_ids)
            .unwrap_or_default()
    }

    /// Removes and returns the first draft in `session_id`'s outbox, if any.
    pub fn take_first_pending(&mut self, session_id: &str) -> Option<PromptDraft> {
        let mut queue = self.pending_prompts.remove(session_id)?;
        if queue.is_empty() {
            return None;
        }
        let first = queue.remove(0);
        self.set_queue(session_id, queue);
        Some(first)
    }

    /// Removes and returns the last draft in `session_id`'s outbox, if any.
    pub fn take_last_pending(&mut self, session_id: &str) -> Option<PromptDraft> {
        let mut queue = self.pending_prompts.remove(session_id)?;
        let last = queue.pop()?;
        self.set_queue(session_id, queue);
        Some(last)
    }

    /// Appends a draft to the session's outbox.
    fn park(&mut self, sid: &str, draft: PromptDraft) {
        let mut queue = self.pending_prompts.remove(sid).unwrap_or_default();
        queue.push(draft);
        self.set_queue(sid, queue);
    }

    /// Puts a draft back at the HEAD of the outbox (a prompt that never
    /// ran) and retracts its optimistic bubble.
    fn requeue_head(&mut self, req: &PromptRequest) {
        self.messages.retain(|m| m.id != req.bubble_id);
        let sid = &req.session_id;
        let mut queue = self.pending_prompts.remove(sid).unwrap_or_default();
        queue.insert(0, draft_from_prompt(&req.prompt));
        self.set_queue(sid, queue);
    }

    /// Puts the prompt on the wire and shows it where its answer will find
    /// it. Into an idle session that is the optimistic user bubble (the
    /// bridge echoes an inserted user message as a whole `user_message` under
    /// the backend's id — the answer's `messageId` is adopted onto this bubble
    /// so the echo merges). Behind a running turn the input joins the server
    /// queue or the running turn (upstream decides): nothing is painted in the
    /// transcript — the draft waits in the queue tray as a sending row, and
    /// only an answer of `started` (the old turn ended before the insertion)
    /// makes it a message (observed 2026-12-09: the bubble sat in the
    /// conversation right beside the queue row, reading as sent). Always a
    /// NEW message: two prompts sent back-to-back are two turns even when the
    /// first produced no assistant output before the outbox flushed —
    /// appending to the previous user bubble merged them into one and
    /// garbled the transcript.
    fn run_prompt(&mut self, now_ms: u64, draft: PromptDraft, meta: PromptMeta) {
        let sid = match &self.active_session_id {
            Some(s) => s.clone(),
            None => return,
        };
        if !self.conn_open || self.loading_session {
            return;
        }
        let mut prompt: Vec<Value> = Vec::new();
        if !draft.text.is_empty() {
            prompt.push(json!({ "type": "text", "text": draft.text }));
        }
        for img in &draft.images {
            prompt.push(json!({
                "type": "image",
                "data": img.data,
                "mimeType": img.mime_type,
            }));
        }
        // Upstream's own routing is the better witness where it is known.
        let behind_turn = self.is_running
            || matches!(
                self.routing_of(&sid),
                InputRouting::Enqueue | InputRouting::Guide
            );
        let msg = self.drafted_message(now_ms, &draft, None);
        let bubble_id = msg.id.clone();
        if behind_turn {
            self.sending_prompts
                .entry(sid.clone())
                .or_default()
                .push(SendingPrompt {
                    id: bubble_id.clone(),
                    draft,
                });
        } else {
            self.messages.push(msg);
        }

        // Sent into an idle session, this prompt starts the turn that
        // follows — this client's own turn from here until the session's
        // idle snapshot.
        if !self.is_running {
            self.own_turns.insert(sid.clone());
            self.turn_starter_prompts.insert(bubble_id.clone());
        }
        self.is_running = true;
        self.local_prompt_active = true;
        self.in_flight_prompts.push(bubble_id.clone());
        self.outbox.push(WireRequest::Prompt(PromptRequest {
            session_id: sid,
            prompt,
            started_at_ms: now_ms,
            bubble_id,
            meta,
        }));
    }

    /// The transcript row of a prompt draft — its text and display-form
    /// images — under the backend's `id` when it already has one.
    fn drafted_message(
        &mut self,
        now_ms: u64,
        draft: &PromptDraft,
        id: Option<&str>,
    ) -> ChatMessage {
        let mut msg = self.factory.new_message(ChatRole::User, now_ms);
        if let Some(id) = id {
            msg.id = id.to_owned();
            msg.mid = Some(id.to_owned());
        }
        if !draft.text.is_empty() {
            append_text(&mut msg, &draft.text);
        }
        for img in &draft.images {
            // Display form is the data URL; the wire block stays base64.
            msg.parts.push(ChatPart::Image {
                image: format!("data:{};base64,{}", img.mime_type, img.data),
            });
        }
        msg
    }

    /// The prompts of `session_id` still on the wire behind a running turn,
    /// in send order (the rows the queue tray shows as sending).
    pub fn sending_prompts(&self, session_id: &str) -> &[SendingPrompt] {
        self.sending_prompts
            .get(session_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Takes the sending prompt `bubble_id` off `session_id`'s rows: its
    /// answer placed it. `None` when it was not waiting there.
    fn take_sending(&mut self, session_id: &str, bubble_id: &str) -> Option<SendingPrompt> {
        let prompts = self.sending_prompts.get_mut(session_id)?;
        let at = prompts.iter().position(|p| p.id == bubble_id)?;
        let prompt = prompts.remove(at);
        if prompts.is_empty() {
            self.sending_prompts.remove(session_id);
        }
        Some(prompt)
    }

    /// Whether this prompt response belongs to the prompt the core is
    /// actually waiting on. A response for a prompt we already gave up on
    /// (the stall guard released it and a newer turn is running) must not
    /// settle the newer turn.
    fn owns_in_flight_prompt(&self, req: &PromptRequest) -> bool {
        self.in_flight_prompts.iter().any(|id| *id == req.bubble_id)
    }

    /// Whether any prompt of ours is still unanswered.
    fn sync_local_prompt_active(&mut self) {
        self.local_prompt_active = !self.in_flight_prompts.is_empty();
    }

    /// A prompt answer (or failure) of ours landed: it leaves the in-flight
    /// set, and the stall guard armed for it stands down once no prompt of
    /// ours is unanswered any more. Returns whether the prompt was sent into
    /// an idle session (see [`Self::turn_starter_prompts`]).
    fn retire_in_flight_prompt(&mut self, req: &PromptRequest) -> bool {
        let may_start = self.turn_starter_prompts.remove(&req.bubble_id);
        self.in_flight_prompts.retain(|id| *id != req.bubble_id);
        self.sync_local_prompt_active();
        if !self.local_prompt_active {
            self.disarm_force_send_stall();
        }
        may_start
    }

    /// Whether a running turn on this tab is one THIS client started — the
    /// quit dialog's gate and the "stop own turns" target. Turns other
    /// clients started never count, however they reached this tab.
    pub fn own_turn_active(&self) -> bool {
        !self.own_turns.is_empty()
    }

    // ---- background work (V2) ----

    /// A session's background tasks, in activation order (oldest first;
    /// finished ones linger until dismissed, and newly active work — a
    /// resumed subagent — moves to the end).
    pub fn background_tasks(&self, session_id: &str) -> &[BackgroundTask] {
        self.background
            .get(session_id)
            .map(|state| state.tasks.as_slice())
            .unwrap_or(&[])
    }

    /// How many of a session's background items are still in flight.
    pub fn background_live_count(&self, session_id: &str) -> usize {
        self.background
            .get(session_id)
            .map_or(0, BackgroundState::live_count)
    }

    /// A subagent child's transcript so far.
    pub fn child_transcript(&self, child_id: &str) -> Option<&[ChatMessage]> {
        self.child_transcripts.get(child_id).map(Vec::as_slice)
    }

    /// The parent session a child id belongs to, when one is known.
    pub fn child_parent(&self, child_id: &str) -> Option<&str> {
        self.child_parent.get(child_id).map(String::as_str)
    }

    /// Take one background item off its session's list (a finished item's
    /// dismiss control). For a subagent, drop its mirrored transcript and
    /// child → parent routing entry as well so dismissed subagents do not
    /// linger in memory.
    pub fn dismiss_background(&mut self, session_id: &str, key: &str) {
        if let Some(state) = self.background.get_mut(session_id) {
            state.remove(key);
        }
        if let Some(child_id) = key.strip_prefix("subagent:") {
            self.child_transcripts.remove(child_id);
            self.child_parent.remove(child_id);
        }
    }

    /// Stop one background item of the ACTIVE session (V2): a shell through
    /// `terminal/cancel`, a workflow run through `tool_call/cancel`, a
    /// subagent through its own `session/cancel`. An item the session no
    /// longer lists, or that is not cancellable, sends nothing.
    pub fn cancel_background(&mut self, task: &BackgroundTask) -> bool {
        let Some(sid) = self.active_session_id.clone() else {
            return false;
        };
        let Some(state) = self.background.get(&sid) else {
            return false;
        };
        let known = state
            .tasks
            .iter()
            .any(|t| t.key() == task.key() && t.cancellable());
        if !(self.conn_open && known) {
            return false;
        }
        let request = match task {
            BackgroundTask::Subagent(sub) => {
                let session_id = sub.session_id.clone();
                WireRequest::CancelTurn { session_id }
            }
            BackgroundTask::Terminal(terminal) => WireRequest::CancelBackground {
                session_id: sid.clone(),
                method: "terminal/cancel",
                params: json!({ "terminalId": terminal.terminal_id }),
                task: task.clone(),
            },
            BackgroundTask::Workflow(workflow) => WireRequest::CancelBackground {
                session_id: sid.clone(),
                method: "tool_call/cancel",
                params: json!({ "toolCallId": workflow.tool_call_id }),
                task: task.clone(),
            },
        };
        self.outbox.push(request);
        // Handed over — the final update confirms. The control goes now so a
        // second click cannot race a second request.
        if let Some(item) = self
            .background
            .get_mut(&sid)
            .and_then(|state| state.task_mut(&task.key()))
        {
            item.set_cancellable(false);
        }
        true
    }

    /// The cancel request's answer. Accepted: nothing to do, the final update
    /// confirms. `-32602`: the bridge no longer knows the work (unknown, or
    /// already finished) — a card still showing it live missed its end and
    /// the item leaves the list. Anything else puts the control back.
    pub fn on_background_cancel_result(
        &mut self,
        task: &BackgroundTask,
        result: Result<&Value, &AcpRequestError>,
    ) -> BackgroundCancelOutcome {
        let Some(sid) = self.active_session_id.clone() else {
            return BackgroundCancelOutcome::Ignored;
        };
        let outcome = match result {
            Ok(_) => BackgroundCancelOutcome::Accepted,
            Err(e) if e.code() == Some(-32602) => BackgroundCancelOutcome::Gone,
            Err(_) => BackgroundCancelOutcome::Refused,
        };
        let Some(state) = self.background.get_mut(&sid) else {
            return BackgroundCancelOutcome::Ignored;
        };
        match outcome {
            BackgroundCancelOutcome::Accepted => {}
            BackgroundCancelOutcome::Gone => {
                state.remove(&task.key());
            }
            BackgroundCancelOutcome::Refused => {
                if let Some(item) = state.task_mut(&task.key()) {
                    item.set_cancellable(true);
                }
            }
            BackgroundCancelOutcome::Ignored => {}
        }
        outcome
    }

    /// The sessions ([`Self::own_turn_active`]) whose running turn this
    /// client started, on this tab.
    pub fn own_turn_sessions(&self) -> impl Iterator<Item = &str> {
        self.own_turns.iter().map(String::as_str)
    }

    /// A `session/prompt` answer landed — V2 answers at insertion, so
    /// this is not the turn's end: `delivery: "started"` adopts the
    /// backend's message id onto the optimistic bubble (the bridge echoes
    /// the inserted message under it) and the state snapshots own the turn
    /// from here; `queued` / `guided` means the input joined the server
    /// queue or the running turn — the bubble has no turn of its own.
    pub fn on_prompt_result(&mut self, now_ms: u64, req: &PromptRequest, result: &Value) {
        // A response for a prompt we already gave up on: the stall guard
        // released that turn and a NEWER prompt is the one in flight.
        // Settling here would clear the newer turn's running state and flush
        // the queue underneath it — so this late answer is dropped outright.
        if !self.owns_in_flight_prompt(req) {
            return;
        }
        let may_start = self.retire_in_flight_prompt(req);
        // Inserted: from here the state snapshots own the turn.
        let delivery = result
            .pointer("/_meta/zcode/delivery")
            .and_then(Value::as_str);
        let message_id = result
            .get("messageId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let joined = delivery == Some("queued") || delivery == Some("guided");
        if joined {
            // The input started no turn of its own: a prompt that had this
            // session down as idle no longer speaks for it.
            if may_start {
                self.own_turns.remove(&req.session_id);
            }
            self.messages.retain(|m| m.id != req.bubble_id);
            // The server queue view shows it from here.
            self.take_sending(&req.session_id, &req.bubble_id);
            if self.active_session_id.as_deref() == Some(req.session_id.as_str())
                && !self
                    .session_states
                    .get(&req.session_id)
                    .map(|s| s.running)
                    .unwrap_or(false)
            {
                self.stop_running();
            }
            if delivery == Some("queued") {
                // Show the item now rather than on the next push.
                self.refresh_server_queue(&req.session_id);
            }
        } else {
            // The input started the session's turn — this client's own,
            // whatever the session looked like when it was sent.
            self.own_turns.insert(req.session_id.clone());
            // Sent behind a running turn, so nothing was painted — and the
            // input started a turn after all (the old one ended between our
            // snapshot and the insertion): it is that turn's user message.
            // What already arrived lands first — the bridge's echo included,
            // which rides the coalescing batch and may have opened the row.
            if let Some(sending) = self.take_sending(&req.session_id, &req.bubble_id) {
                self.flush_update_batch(now_ms);
                let echoed = message_id.is_some_and(|id| self.messages.iter().any(|m| m.id == id));
                if !echoed {
                    let msg = self.drafted_message(now_ms, &sending.draft, message_id);
                    self.messages.push(msg);
                }
            }
            if let Some(message_id) = message_id {
                if self.messages.iter().any(|m| m.id == req.bubble_id) {
                    // The bridge initiates its echo before it answers, so the
                    // echo can be applied first (it rides the coalescing batch):
                    // the message it opened under the backend id is this same
                    // prompt — the bubble (images included) replaces it.
                    self.messages.retain(|m| m.id != message_id);
                }
                if let Some(m) = self.messages.iter_mut().find(|m| m.id == req.bubble_id) {
                    // The same id the history replay carries, and the rewind
                    // handle of the row.
                    m.id = message_id.to_owned();
                    m.mid = Some(message_id.to_owned());
                }
            }
        }
        // A turn that already ended (the idle snapshot landed while a prompt
        // of ours was unanswered) settles once none is.
        if !self.local_prompt_active && self.turn_ended_while_local.remove(&req.session_id) {
            self.settle_turn_end(now_ms, &req.session_id);
        }
    }

    /// The prompt response failed. A transport failure ("connection closed" /
    /// "connection not open") keeps the drop-and-replay behavior — the turn
    /// may have run, and re-sending could duplicate it. Any other failure
    /// means the turn never ran: the optimistic bubble is retracted and the
    /// draft goes back to the HEAD of the outbox instead of vanishing. The
    /// rejected settle does NOT flush: a still-rejecting bridge would
    /// livelock the queue into a reject-resend loop.
    ///
    /// Returns what the caller should say; `None` for a late answer of an
    /// abandoned turn.
    pub fn on_prompt_failed(
        &mut self,
        req: Option<&PromptRequest>,
        error: &AcpRequestError,
    ) -> Option<PromptFailure> {
        // Same late-answer rule as on_prompt_result: a failure for a prompt
        // we already gave up on neither requeues that abandoned draft (the
        // force-send deliberately skipped it) nor settles the newer turn.
        let req = req.filter(|r| self.owns_in_flight_prompt(r))?;
        let may_start = self.retire_in_flight_prompt(req);
        // Its answer landed: a row that waited as sending stops waiting —
        // the draft is back in the outbox below, or the replay rebuilds.
        self.take_sending(&req.session_id, &req.bubble_id);
        if is_transport_error(&error.0) {
            // The reconnect replay rebuilds the truth; the draft is NOT
            // re-queued (a re-send could duplicate it).
            return Some(PromptFailure::Transport);
        }
        // The turn never ran: a prompt that had this session down as idle no
        // longer speaks for it.
        if may_start {
            self.own_turns.remove(&req.session_id);
        }
        let reason = error.reason_code();
        self.requeue_head(req);
        let rewind_failure = match reason {
            Some("rewindLost") => {
                // Nothing is pending any more: the runtime reloads the
                // session and prefills the draft from the outbox head.
                self.pending_rewind = None;
                Some(PromptFailure::RewindLost)
            }
            Some("rewindNeedsText") => {
                // The rewind is still pending: the runtime retries text only.
                Some(PromptFailure::RewindNeedsText)
            }
            _ => None,
        };
        if let Some(failure) = rewind_failure {
            if !self.local_prompt_active
                && self.active_session_id.as_deref() == Some(req.session_id.as_str())
            {
                self.stop_running();
                self.cache_active_snapshot();
            }
            return Some(failure);
        }
        // No turn started for this prompt. A prompt of ours still unanswered
        // may own one, though — its snapshots keep the composer locked.
        if !self.local_prompt_active
            && self.active_session_id.as_deref() == Some(req.session_id.as_str())
        {
            self.stop_running();
            self.cache_active_snapshot();
        }
        Some(match reason {
            Some("heldQueueDispositionRequired") => PromptFailure::Held,
            Some("guard.heldQueueConfirmationStale") => PromptFailure::HeldStale,
            Some("attachmentsNotQueued") => PromptFailure::Attachments,
            _ => PromptFailure::Rejected(error.0.clone()),
        })
    }

    /// Interrupts the running turn so a queued follow-up goes out
    /// immediately. With an index, the targeted draft goes out — that
    /// bubble's button sends THAT message, not the queue head (the order of
    /// the rest is untouched).
    pub fn force_send_pending(&mut self, now_ms: u64, index: Option<usize>) -> ForceSendOutcome {
        let sid = match &self.active_session_id {
            Some(s) => s.clone(),
            None => return ForceSendOutcome::Refused(ForceSendRefusal::NoSession),
        };
        let queue = self.pending_prompts.get(&sid).cloned().unwrap_or_default();
        let Some(draft) = queue
            .get(index.unwrap_or(0).min(queue.len().saturating_sub(1)))
            .cloned()
        else {
            // Nothing of ours is waiting: promote the server queue's first
            // item that is at rest and not frozen for an editor.
            let item = self.server_queues.get(&sid).and_then(|v| {
                v.items
                    .iter()
                    .find(|item| item.at_rest() && !item.edit_locked)
                    .map(|item| item.queue_item_id.clone())
            });
            let Some(queue_item_id) = item else {
                return ForceSendOutcome::Refused(ForceSendRefusal::EmptyQueue);
            };
            if !self.conn_open {
                return ForceSendOutcome::Refused(ForceSendRefusal::Disconnected);
            }
            if self.loading_session {
                return ForceSendOutcome::Refused(ForceSendRefusal::Replaying);
            }
            // An item waits, but upstream will not send it past the running
            // turn (the relay's queue: `guard.queuePromotionBusy`). Not an
            // empty queue — that notice read as "the message already went
            // out" while it was still waiting (observed 2026-12-09).
            if !self.queue_allows(&sid, "sendQueuedNow") {
                return ForceSendOutcome::Refused(ForceSendRefusal::SendNowRefused);
            }
            self.outbox.push(WireRequest::QueueCommand {
                session_id: sid,
                method: "_zcode/queue/sendNow".to_owned(),
                params: json!({ "queueItemId": queue_item_id }),
            });
            return ForceSendOutcome::Promoted;
        };
        // During replay there is no turn to interrupt; the queue fires on
        // load. Disconnected: run_prompt would silently swallow the draft —
        // the post-reconnect flush owns the queue until the socket is back.
        if !self.conn_open {
            return ForceSendOutcome::Refused(ForceSendRefusal::Disconnected);
        }
        if self.loading_session {
            return ForceSendOutcome::Refused(ForceSendRefusal::Replaying);
        }
        let i = index.unwrap_or(0).min(queue.len() - 1);
        let rest: Vec<PromptDraft> = queue
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(_, d)| d.clone())
            .collect();
        if self.is_running && draft.images.is_empty() {
            // Text preempts on the server — upstream's send-now is one
            // atomic step, no client-side cancel.
            self.set_queue(&sid, rest);
            self.run_prompt(
                now_ms,
                draft,
                PromptMeta {
                    requested_delivery: Some("startNow"),
                    ..PromptMeta::default()
                },
            );
            return ForceSendOutcome::Sent;
        }
        if self.is_running {
            // An image draft cannot ride the preemption: cancel, then send
            // on the settle.
            let mut reordered = vec![draft.clone()];
            reordered.extend(rest);
            self.set_queue(&sid, reordered);
            self.outbox.push(WireRequest::CancelTurn {
                session_id: sid.clone(),
            });
            if self.local_prompt_active {
                // Own prompt unanswered: its answer settles here and the
                // settle-flush sends the reordered head. Arm the stall guard:
                // the answer can be lost, and a settle-flush that never runs
                // parks the queue forever with nothing on screen to say so.
                self.arm_force_send_stall(now_ms, sid);
                return ForceSendOutcome::ReorderedAndCancelled;
            }
            // Foreign/restored turn: the idle snapshot may never reach this
            // client (it is pushed to the holders of the moment, and a
            // dropped link loses it) — waiting for a settle dead-ends the
            // queue. The cancel stops the turn; a session still draining
            // when the prompt lands refuses the images
            // (`attachmentsNotQueued`) and the draft returns to the outbox
            // for the next settle.
            self.stop_running();
            self.cache_active_snapshot();
            self.flush_pending(now_ms);
            return ForceSendOutcome::Sent;
        }
        self.set_queue(&sid, rest);
        self.run_prompt(now_ms, draft, PromptMeta::default());
        ForceSendOutcome::Sent
    }

    /// Arms the "cancelled but never settled" guard for our own turn. The
    /// settle-flush normally fires within a frame of the cancel; if it does
    /// not, [`SessionCore::poll_force_send_stall`] releases the queue.
    fn arm_force_send_stall(&mut self, now_ms: u64, sid: String) {
        self.force_send_stall = Some((now_ms.saturating_add(FORCE_SEND_STALL_MS), sid, 1));
    }

    /// Drops the stall guard (any settle path disarms it — the queue is
    /// moving again on its own).
    fn disarm_force_send_stall(&mut self) {
        self.force_send_stall = None;
    }

    /// The force-send stall guard's tick. A cancelled turn whose prompt
    /// response never comes back to this connection — the bridge answered the
    /// cancel while the turn was already finalising, or the response landed on
    /// a connection that has since been replaced — leaves the running flags
    /// stuck, and every later force-send takes the `ReorderedAndCancelled`
    /// branch again and re-cancels a turn that is gone. The button then does
    /// nothing forever, which is the reported symptom.
    ///
    /// The guard gives the settle two full windows (a genuinely live turn
    /// usually settles well inside the first) and then declares the turn
    /// settled locally and flushes the queue. Releasing is safe on the bridge
    /// side: `session/prompt` preempts whatever is still in flight there.
    ///
    /// Returns true when the guard fired NOW (the caller re-renders).
    pub fn poll_force_send_stall(&mut self, now_ms: u64) -> bool {
        let Some((deadline, sid, rearms)) = self.force_send_stall.clone() else {
            return false;
        };
        if now_ms < deadline {
            return false;
        }
        self.force_send_stall = None;
        // The session moved on underneath the guard: nothing to release.
        if self.active_session_id.as_deref() != Some(sid.as_str()) {
            return false;
        }
        // A prompt of ours may still be the one in flight. One re-arm covers a
        // slow settle; past that the flag is not going to clear (the response
        // is lost), so releasing is the only way the queue ever moves again.
        if self.local_prompt_active && rearms > 0 {
            self.force_send_stall =
                Some((now_ms.saturating_add(FORCE_SEND_STALL_MS), sid, rearms - 1));
            return false;
        }
        // Abandoning the turn: dropping its identity is what makes the late
        // response harmless — it no longer matches the in-flight prompt, so
        // on_prompt_result ignores it instead of settling the turn the
        // flush below is about to start.
        self.local_prompt_active = false;
        self.in_flight_prompts.clear();
        self.sending_prompts.clear();
        self.turn_starter_prompts.clear();
        if self.is_running {
            self.stop_running();
            self.cache_active_snapshot();
        }
        self.flush_pending(now_ms);
        true
    }

    /// Queue a config pick (appStore `setConfigOption`): the tab toolbar's
    /// model / mode / thought write. Silently swallowed without a live
    /// session — the chips only render with one.
    pub fn set_config_option(&mut self, config_id: &str, value: &str) {
        let Some(session_id) = self.active_session_id.clone() else {
            return;
        };
        if !self.conn_open {
            return;
        }
        self.outbox.push(WireRequest::SetConfig {
            session_id,
            config_id: config_id.to_owned(),
            value: value.to_owned(),
        });
    }

    /// The set_config_option answer: a present `configOptions` array
    /// replaces the whole set — even an empty one, the TS `Array.isArray`
    /// guard verbatim.
    pub fn on_set_config_result(&mut self, result: &Value) {
        if let Some(arr) = result.get("configOptions").and_then(Value::as_array) {
            self.set_config_options(
                arr.iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect(),
            );
        }
    }

    /// Drops one queued draft.
    pub fn discard_pending(&mut self, index: usize) {
        let sid = match &self.active_session_id {
            Some(s) => s.clone(),
            None => return,
        };
        let queue = match self.pending_prompts.get(&sid) {
            Some(q) => q.clone(),
            None => return,
        };
        if index >= queue.len() {
            return;
        }
        let rest: Vec<PromptDraft> = queue
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(_, d)| d.clone())
            .collect();
        self.set_queue(&sid, rest);
    }

    /// Returns a queued draft to the composer for editing: it leaves the
    /// queue and re-enters the input as a prefill (text + staged images).
    pub fn edit_pending(&mut self, index: usize) -> Option<PromptDraft> {
        let sid = self.active_session_id.clone()?;
        let queue = self.pending_prompts.get(&sid)?.clone();
        if index >= queue.len() {
            return None;
        }
        let draft = queue[index].clone();
        let rest: Vec<PromptDraft> = queue
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(_, d)| d.clone())
            .collect();
        self.set_queue(&sid, rest);
        Some(draft)
    }

    // ---- the server prompt queue ----

    /// Re-reads the session's server queue (`_zcode/queue/get`): it moves
    /// while the session is away or the socket is down, and a topic
    /// subscribed earlier pushes nothing on its own.
    pub fn refresh_server_queue(&mut self, session_id: &str) {
        if self.conn_open {
            self.outbox.push(WireRequest::QueueGet {
                session_id: session_id.to_owned(),
            });
        }
    }

    /// Reads back the session's finished-turn file-change summaries
    /// (`_zcode/turn_summaries`): live `_zcode_turn_summary` updates reach only
    /// holders of the moment, so a re-entering client catches up here.
    pub fn refresh_turn_summaries(&mut self, session_id: &str) {
        if self.conn_open && self.active_session_id.as_deref() == Some(session_id) {
            self.outbox.push(WireRequest::TurnSummaries {
                session_id: session_id.to_owned(),
            });
        }
    }

    /// Applies a `_zcode/turn_summaries` response onto the active session's
    /// messages and updates its cached snapshot when anything changed.
    pub fn on_turn_summaries_result(
        &mut self,
        now_ms: u64,
        session_id: &str,
        result: &Value,
    ) -> bool {
        if self.active_session_id.as_deref() != Some(session_id) {
            return false;
        }
        let Some(summaries) = result.get("summaries").and_then(Value::as_array) else {
            return false;
        };
        let mut changed = false;
        for summary in summaries {
            let Some(obj) = summary.as_object() else {
                continue;
            };
            let update = SessionUpdate::with_rest("_zcode_turn_summary", obj.clone());
            if matches!(
                apply_one(&mut self.messages, &update, None, &mut self.factory, now_ms),
                ApplyPatch::Messages
            ) {
                changed = true;
            }
        }
        if changed {
            self.cache_active_snapshot();
        }
        changed
    }

    /// A queue view landed — the `_zcode/queue_changed` push or a `{view}`
    /// answer. Stored wholesale unless it says what the stored one already
    /// says (every upstream control patch re-sends the whole view while a
    /// turn runs). A routing change can free an outbox draft (an image one
    /// waits for a session that would start a turn with it). Returns true
    /// when the view changed.
    pub fn on_queue_view(&mut self, now_ms: u64, session_id: &str, raw: &Value) -> bool {
        let next = parse_queue_view(raw);
        if self.server_queues.get(session_id) == Some(&next) {
            return false;
        }
        let was_routing = self.routing_of(session_id);
        self.server_queues.insert(session_id.to_owned(), next);
        if self.routing_of(session_id) != was_routing
            && self.active_session_id.as_deref() == Some(session_id)
        {
            self.flush_pending(now_ms);
        }
        true
    }

    /// A `_zcode/queue/get` or `_zcode/queue/*` answer: its `{view}` (when
    /// it carries one) replaces the stored view.
    pub fn on_queue_result(&mut self, now_ms: u64, session_id: &str, result: &Value) {
        if let Some(view) = result.get("view").filter(|v| v.is_object()) {
            self.on_queue_view(now_ms, session_id, view);
        }
    }

    /// A queue request failed. A command's rejection re-reads the view
    /// (another client may have moved the queue under it) and names the
    /// refusal; one that died with its connection is silent.
    pub fn on_queue_failed(&mut self, session_id: &str, error: &AcpRequestError) -> QueueFailure {
        if is_transport_error(&error.0) {
            return QueueFailure::Transport;
        }
        self.refresh_server_queue(session_id);
        QueueFailure::Refused(error.reason_code().map(str::to_owned))
    }

    /// "Send now" on a server queue item (`_zcode/queue/sendNow`), when
    /// upstream allows it.
    pub fn queue_send_now(&mut self, session_id: &str, queue_item_id: &str) -> bool {
        self.queue_command(
            session_id,
            "_zcode/queue/sendNow",
            json!({ "queueItemId": queue_item_id }),
            Some("sendQueuedNow"),
        )
    }

    /// Drops a server queue item (`_zcode/queue/delete`).
    pub fn queue_delete(&mut self, session_id: &str, queue_item_id: &str) -> bool {
        self.queue_command(
            session_id,
            "_zcode/queue/delete",
            json!({ "queueItemId": queue_item_id }),
            Some("queueEdit"),
        )
    }

    /// Moves a server queue item one slot earlier (`direction < 0`) or later
    /// (`direction > 0`) via `_zcode/queue/reorder`.
    pub fn queue_reorder(&mut self, session_id: &str, queue_item_id: &str, direction: i8) -> bool {
        let Some(target) = self
            .server_queues
            .get(session_id)
            .and_then(|v| v.reorder_target(queue_item_id, direction))
        else {
            return false;
        };
        self.queue_command(
            session_id,
            "_zcode/queue/reorder",
            json!({
                "queueItemId": queue_item_id,
                "beforeQueueItemId": target,
            }),
            Some("queueEdit"),
        )
    }

    /// Turns automatic queue draining on or off (`_zcode/queue/setAutoDrain`).
    pub fn queue_set_auto_drain(&mut self, session_id: &str, auto_drain: bool) -> bool {
        self.queue_command(
            session_id,
            "_zcode/queue/setAutoDrain",
            json!({ "autoDrain": auto_drain }),
            None,
        )
    }

    /// Switches how prompts sent during a turn are delivered: `"guide"` or
    /// `"queue"` (`_zcode/queue/setMode`).
    pub fn queue_set_followup_mode(&mut self, session_id: &str, guide: bool) -> bool {
        self.queue_command(
            session_id,
            "_zcode/queue/setMode",
            json!({ "mode": if guide { "guide" } else { "queue" } }),
            Some("setFollowupMode"),
        )
    }

    /// Applies model/mode configuration to queued items
    /// (`_zcode/queue/applyConfig`).
    pub fn queue_apply_config(
        &mut self,
        session_id: &str,
        queue_item_ids: &[String],
        model_selection: Option<Value>,
        mode: Option<&str>,
    ) -> bool {
        let mut params = json!({ "queueItemIds": queue_item_ids });
        if let Some(model) = model_selection {
            params["modelSelection"] = model;
        }
        if let Some(mode) = mode {
            params["mode"] = json!(mode);
        }
        self.queue_command(
            session_id,
            "_zcode/queue/applyConfig",
            params,
            Some("queueEdit"),
        )
    }

    /// Acquires the in-place edit lock on a queued item
    /// (`_zcode/queue/lockEdit`).
    pub fn queue_lock_edit(
        &mut self,
        session_id: &str,
        queue_item_id: &str,
        editor_id: &str,
    ) -> bool {
        self.queue_command(
            session_id,
            "_zcode/queue/lockEdit",
            json!({ "queueItemId": queue_item_id, "editorId": editor_id }),
            Some("queueEdit"),
        )
    }

    /// Releases an in-place edit lock (`_zcode/queue/releaseEdit`). Any client
    /// may release a lock.
    pub fn queue_release_edit(&mut self, session_id: &str, queue_item_id: &str) -> bool {
        self.queue_command(
            session_id,
            "_zcode/queue/releaseEdit",
            json!({ "queueItemId": queue_item_id }),
            None,
        )
    }

    /// Rewrites a locked queued item in place (`_zcode/queue/edit`).
    pub fn queue_edit_in_place(
        &mut self,
        session_id: &str,
        queue_item_id: &str,
        new_text: &str,
        editor_id: &str,
    ) -> bool {
        self.queue_command(
            session_id,
            "_zcode/queue/edit",
            json!({
                "queueItemId": queue_item_id,
                "newText": new_text,
                "editorId": editor_id,
            }),
            Some("queueEdit"),
        )
    }

    /// A server queue item's text — what "edit" hands to the composer.
    /// `None` for a queued maintenance intent (it shows a label, not text)
    /// or an unknown id.
    pub fn queue_item_text(&self, session_id: &str, queue_item_id: &str) -> Option<String> {
        self.server_queues
            .get(session_id)?
            .items
            .iter()
            .find(|item| {
                item.queue_item_id == queue_item_id && item.kind.as_deref() != Some("compact")
            })
            .and_then(|item| item.text.clone())
    }

    fn queue_command(
        &mut self,
        session_id: &str,
        method: &str,
        params: Value,
        action: Option<&str>,
    ) -> bool {
        if !self.conn_open || action.is_some_and(|a| !self.queue_allows(session_id, a)) {
            return false;
        }
        self.outbox.push(WireRequest::QueueCommand {
            session_id: session_id.to_owned(),
            method: method.to_owned(),
            params,
        });
        true
    }

    // ---- rewind (ACP 2.16.0: cursors, session/rewind, session_rewound) ----

    /// The text of the user message a rewind cursor anchors, as the bridge
    /// reads it for its regenerate match: every text part joined with `""`.
    fn anchored_user_text(&self, message_id: &str) -> Option<String> {
        let msg = self
            .messages
            .iter()
            .find(|m| m.id == message_id || m.mid.as_deref() == Some(message_id))?;
        let mut text = String::new();
        for p in &msg.parts {
            match p {
                ChatPart::Text { text: part } => text.push_str(part),
                _ => {}
            }
        }
        Some(text)
    }

    /// Edit-and-resend over the standard `session/rewind`: `cursor_id` is
    /// the held rewind cursor's opaque id; after the answer the replacement
    /// prompt (text-only) goes out at once. True when the request was
    /// queued.
    pub fn edit_user_message(&mut self, cursor_id: &str, new_text: &str) -> bool {
        self.begin_rewind(cursor_id, RewindKind::Edit, new_text.to_owned())
    }

    /// Regenerate the anchored user message: the original text is captured
    /// now, BEFORE `session_rewound` removes the row; the bridge matches the
    /// emitted prompt text to recognize the regenerate.
    pub fn regenerate(&mut self, cursor_id: &str) -> bool {
        let Some(cursor) = self
            .rewind_cursor
            .as_ref()
            .filter(|c| c.cursor_id == cursor_id)
        else {
            return false;
        };
        let Some(text) = self.anchored_user_text(&cursor.message_id) else {
            return false;
        };
        self.begin_rewind(cursor_id, RewindKind::Retry, text)
    }

    fn begin_rewind(&mut self, cursor_id: &str, kind: RewindKind, text: String) -> bool {
        let sid = match &self.active_session_id {
            Some(s) => s.clone(),
            None => return false,
        };
        if !self.conn_open
            || self
                .rewind_cursor
                .as_ref()
                .is_none_or(|c| c.cursor_id != cursor_id)
        {
            return false;
        }
        self.is_running = true;
        self.pending_rewind = Some(PendingRewindSend { kind, text });
        self.outbox.push(WireRequest::Rewind {
            session_id: sid,
            cursor_id: cursor_id.to_owned(),
        });
        true
    }

    /// The `session/rewind` request settled. On success the pending
    /// replacement prompt goes out at once (text-only blocks); on `-32602`
    /// the stale cursor is dropped and the view refreshed. Other failures
    /// unlock and leave the view alone.
    pub fn on_rewind_result(&mut self, now_ms: u64, result: Result<Value, AcpRequestError>) {
        match result {
            Ok(_) => {
                let Some(PendingRewindSend { text, .. }) = self.pending_rewind.take() else {
                    return;
                };
                self.stop_running();
                self.run_prompt(
                    now_ms,
                    PromptDraft {
                        text,
                        images: Vec::new(),
                    },
                    PromptMeta::default(),
                );
            }
            Err(error) => {
                self.pending_rewind = None;
                self.stop_running();
                if error.code() == Some(-32602) {
                    // The cursor was unknown or no longer rewindable: nothing
                    // was cancelled or cut. Drop the stale cursor and refresh.
                    if let Some(cursor) = &self.rewind_cursor {
                        let stale = cursor.cursor_id.clone();
                        self.cursors.remove(&stale);
                    }
                    self.rewind_cursor = None;
                    if let Some(sid) = self.active_session_id.clone() {
                        self.load_session(&sid);
                    }
                }
            }
        }
    }

    // ---- load flows ----

    /// `session/resume`: replay is the catch-up mechanism after any
    /// disconnect. A cache hit paints the snapshot right away (the composer
    /// stays locked via loading_session) and issues a metadata-only
    /// reconcile (no `replayFrom`) instead of replaying the tail from
    /// scratch. A human picked the session: user intent (see [`LoadIntent`]).
    pub fn load_session(&mut self, session_id: &str) {
        self.load_session_as(session_id, LoadIntent::User);
    }

    /// `session/new` answered: the tab now holds a fresh, idle session with
    /// no history (the TS createProjectSession shape).
    pub fn on_new_session(&mut self, info: &SessionAttachInfo) {
        self.drop_queued_updates();
        self.forget_background();
        self.active_session_id = info.session_id.clone();
        self.messages.clear();
        self.plan_entries = None;
        self.replay_cursor = None;
        self.has_more = false;
        self.total_messages = None;
        // The answer is the only V2 source of the slash commands — adopt it.
        self.available_commands = info.available_commands.clone();
        self.loading_earlier = false;
        self.loading_session = false;
        self.stop_running();
        self.rewind_mark = None;
        self.rewind_cursor = None;
        self.cursors.clear();
        self.pending_rewind = None;
        self.turn_token_usage = None;
        self.cumulative_usage = None;
        self.local_prompt_active = false;
        self.in_flight_prompts.clear();
        self.sending_prompts.clear();
        self.turn_starter_prompts.clear();
        self.turn_ended_while_local.clear();
        self.own_turns.clear();
        self.disarm_force_send_stall();
        self.set_config_options(info.config_options.clone());
        if let Some(session_id) = &info.session_id {
            self.refresh_server_queue(session_id);
        }
    }

    /// [`Self::load_session`] with an explicit [`LoadIntent`] — the reconnect
    /// re-attach of a tab's own session passes `Auto`.
    pub fn load_session_as(&mut self, session_id: &str, intent: LoadIntent) {
        if !self.conn_open {
            return;
        }
        // Replay arrives as session/update notifications; reset first. The
        // background view survives a reload of the SAME session (a reconnect
        // re-attach; the resume then replays the live items over it) and goes
        // with a switch to another one.
        let switched_session = self.active_session_id.as_deref() != Some(session_id);
        if switched_session {
            self.forget_background();
        }
        self.drop_queued_updates();
        let cached = self.cache.read(session_id);
        match &cached {
            Some(snap) => {
                self.messages = snap.messages.clone();
                self.plan_entries = snap.plan_entries.clone();
                self.replay_cursor = snap.replay_cursor.clone();
                self.has_more = snap.has_more;
                self.total_messages = snap.total_messages;
                self.config_options = snap.config_options.clone();
                self.current_mode_id = snap.current_mode_id.clone();
                self.usage = snap.usage;
                self.cache_hit = snap.cache_hit;
                self.turn_stats = snap.turn_stats;
            }
            None => {
                self.messages.clear();
                self.plan_entries = None;
                self.replay_cursor = None;
                self.has_more = false;
                self.total_messages = None;
                self.config_options.clear();
                self.current_mode_id = None;
                self.usage = None;
                self.cache_hit = None;
                self.turn_stats = None;
            }
        }
        self.active_session_id = Some(session_id.to_owned());
        // Entering the session reads it (req 0.4).
        self.unread.remove(session_id);
        // A re-attach of the session already showing keeps its slash menu
        // until the answer replaces the list; another session's commands
        // never leak across the switch.
        if switched_session {
            self.available_commands.clear();
        }
        self.loading_earlier = false;
        self.loading_session = true;
        self.stop_running();
        self.rewind_mark = None;
        if switched_session {
            self.rewind_cursor = None;
            self.cursors.clear();
            self.pending_rewind = None;
            self.cumulative_usage = None;
        }
        // The in-flight prompt belonged to the session being left (or to a
        // turn this load is about to replace): its response must not settle
        // whatever the attach restores. The attach's own state snapshot then
        // says whether a turn runs — not whose it is.
        self.local_prompt_active = false;
        self.in_flight_prompts.clear();
        self.sending_prompts.clear();
        self.turn_starter_prompts.clear();
        self.turn_ended_while_local.clear();
        self.own_turns.clear();
        self.disarm_force_send_stall();

        self.load_seq += 1;
        let limit = if cached.is_some() {
            0
        } else {
            REPLAY_TAIL_LIMIT
        };
        self.pending_load = Some(PendingLoad {
            seq: self.load_seq,
            session_id: session_id.to_owned(),
            snapshot: cached,
            state_seq_at_start: self.non_loading_state_seq(session_id),
        });
        self.outbox.push(WireRequest::Load(LoadRequest {
            session_id: session_id.to_owned(),
            limit,
            seq: self.load_seq,
            intent,
        }));
    }

    fn non_loading_state_seq(&self, session_id: &str) -> u64 {
        self.last_non_loading_state
            .get(session_id)
            .map(|&(seq, _)| seq)
            .unwrap_or(0)
    }

    /// Running state for a settling `session/resume`: a non-loading V2
    /// `state_update` received during this load outranks `replayMeta.turnActive`
    /// (covering compaction windows and turns that started mid-resume);
    /// otherwise fall back to `replayMeta.turnActive`.
    fn resolved_turn_active(
        &self,
        session_id: &str,
        meta_turn_active: Option<bool>,
        since_seq: u64,
    ) -> bool {
        if let Some(&(seq, running)) = self.last_non_loading_state.get(session_id) {
            if seq > since_seq {
                return running;
            }
        }
        meta_turn_active == Some(true)
    }

    /// A `session/resume` answer landed. For the metadata-only reconcile
    /// attach (no `replayFrom`) this either keeps the painted snapshot
    /// (history unchanged) or clears it and issues the full tail replay; for
    /// the tail replay it applies the pagination metadata. A live non-loading
    /// `state_update` received during the resume outranks `replayMeta.turnActive`.
    pub fn on_load_result(&mut self, now_ms: u64, req: &LoadRequest, result: &Value) {
        let pending = match self.pending_load.take() {
            Some(p) if p.seq == req.seq && p.session_id == req.session_id => p,
            _ => return, // superseded by a newer load
        };
        let meta: ReplayMeta = read_replay_meta(result).unwrap_or_default();
        let still_active = self.active_session_id.as_deref() == Some(req.session_id.as_str());
        let turn_active = self.resolved_turn_active(
            &req.session_id,
            meta.turn_active,
            pending.state_seq_at_start,
        );
        // Every attach answer carries the session's slash commands (the V2
        // face's only source — there is no available_commands_update to
        // wait for), so each branch that settles this session adopts them.
        let commands = parse_slash_commands(result.get("availableCommands"));

        if req.limit == 0 {
            // Reconcile the painted snapshot: "did anything happen while we
            // were gone". The tail id (bridge additive) is the primary key —
            // counts only refresh on replay, so a turn watched live leaves
            // the cached totalMessages stale and a count-only check would
            // force a full replay of an unchanged tail on every re-entry.
            // Ids compare verbatim: a thought-tailed turn has `thought_x` on
            // both sides. Bridges without the field, an id-less tail, or a
            // LOCAL optimistic tail fall back to the count check. An active
            // turn or an incomplete assistant tail (empty shell, in-progress
            // tool call or compaction) never takes the unchanged shortcut: the
            // last message can still grow under the same id.
            let cached = pending
                .snapshot
                .expect("limit-0 loads issue from a cache hit");
            let server_tail = meta.last_message_id.as_ref();
            let cached_tail = if is_local_message_id(cached.last_message_id.as_deref()) {
                None
            } else {
                cached.last_message_id.as_ref()
            };
            let tail_incomplete = is_tail_incomplete(&cached.messages);
            let unchanged = !turn_active
                && !tail_incomplete
                && match (server_tail, cached_tail) {
                    (Some(s), Some(c)) => s == c,
                    _ => {
                        meta.total_messages.is_some()
                            && meta.total_messages == cached.total_messages
                    }
                };
            let config_options = parse_config_options(result);
            if unchanged {
                if still_active {
                    // Unchanged: keep the painted messages/cursor/hasMore —
                    // they stay valid for load_earlier. The metadata-only
                    // cursor anchors at history's END (a different
                    // convention than the tail slice's START), so it must
                    // not be stored.
                    self.set_config_options(config_options.clone());
                    self.available_commands = commands;
                    self.stop_running();
                    self.loading_session = false;
                }
                let mut updated = cached;
                // Keep the count from rotting even though the id carried the
                // verdict — an old-bridge fallback reconcile reads it next.
                if let Some(t) = meta.total_messages {
                    updated.total_messages = Some(t);
                }
                updated.config_options = config_options;
                updated.current_mode_id = self.current_mode_id.clone();
                self.cache.write(req.session_id.as_str(), updated);
                self.refresh_server_queue(req.session_id.as_str());
                self.refresh_turn_summaries(req.session_id.as_str());
                self.flush_pending(now_ms);
                return;
            }
            // History moved while away: drop the painted snapshot and replay
            // the tail wholesale — merging the replay stream into the cached
            // messages would double the chunk parts of every shared message.
            if still_active {
                self.messages.clear();
                self.plan_entries = None;
                self.replay_cursor = None;
                self.has_more = false;
                self.total_messages = None;
            }
            // Issue the full tail replay; its own response applies below.
            // Same intent as the reconcile that triggered it (an auto
            // re-attach stays auto — its answer carries the disclosure too).
            self.load_seq += 1;
            let session_id = req.session_id.clone();
            let state_seq_at_start = self.non_loading_state_seq(&session_id);
            self.pending_load = Some(PendingLoad {
                seq: self.load_seq,
                session_id: session_id.clone(),
                snapshot: None,
                state_seq_at_start,
            });
            self.outbox.push(WireRequest::Load(LoadRequest {
                session_id,
                limit: REPLAY_TAIL_LIMIT,
                seq: self.load_seq,
                intent: req.intent,
            }));
            return;
        }

        // Tail replay applied: pagination metadata.
        self.replay_cursor = meta.cursor;
        self.has_more = meta.has_more.unwrap_or(false);
        self.total_messages = meta.total_messages;
        self.set_config_options(parse_config_options(result));
        self.available_commands = commands;
        if still_active {
            self.is_running = turn_active;
        }
        if turn_active
            && self
                .session_states
                .get(&req.session_id)
                .is_none_or(|a| !a.running)
        {
            self.session_states.insert(
                req.session_id.clone(),
                SessionActivity {
                    running: true,
                    awaiting_permission: false,
                    finished_at: None,
                },
            );
        }
        self.loading_session = false;
        self.cache_active_snapshot();
        // History is live: re-read the queue and send whatever queued while
        // the replay streamed (flush_pending no-ops while a restored turn is
        // running — its idle snapshot does the flushing then).
        self.refresh_server_queue(req.session_id.as_str());
        self.refresh_turn_summaries(req.session_id.as_str());
        self.flush_pending(now_ms);
    }

    /// A `session/resume` failed. The in-flight batch AND the
    /// partially-applied replay are dropped: the wire may have delivered
    // half the tail notifications before the failure, and flushing (or
    // keeping) them paints a mid-conversation stub that reads as reordered
    // history until the next reload. The reconnect replay is the only
    // catch-up — until it lands, show nothing rather than a half. A failed
    // metadata-only reconcile keeps the painted snapshot: it is a complete,
    // self-consistent view, and the next reconnect retries the load.
    /// Superseded requests (a newer load is in flight) are ignored.
    pub fn on_load_failed(&mut self, req: &LoadRequest) {
        let matches = self
            .pending_load
            .as_ref()
            .map(|p| p.seq == req.seq && p.session_id == req.session_id)
            .unwrap_or(false);
        if matches {
            self.pending_load = None;
        }
        self.drop_queued_updates();
        self.loading_session = false;
        // The resume's loading snapshot read as running; with the load dead
        // nothing would clear it.
        if self.active_session_id.as_deref() == Some(req.session_id.as_str()) {
            self.stop_running();
        }
        if req.limit == REPLAY_TAIL_LIMIT
            && self.active_session_id.as_deref() == Some(req.session_id.as_str())
        {
            self.messages.clear();
        }
    }

    /// Leaves the open session but keeps the instance connection semantics
    /// intact: the replay cache and pending queues survive so re-opening
    /// paints immediately.
    pub fn close_session(&mut self) {
        self.drop_queued_updates();
        self.forget_background();
        self.active_session_id = None;
        self.messages.clear();
        self.plan_entries = None;
        self.replay_cursor = None;
        self.has_more = false;
        self.total_messages = None;
        self.loading_earlier = false;
        self.config_options.clear();
        self.current_mode_id = None;
        self.usage = None;
        self.cache_hit = None;
        self.turn_stats = None;
        self.available_commands.clear();
        self.loading_session = false;
        self.stop_running();
        self.rewind_mark = None;
        self.rewind_cursor = None;
        self.cursors.clear();
        self.pending_rewind = None;
        self.cumulative_usage = None;
        self.turn_token_usage = None;
        self.local_prompt_active = false;
        self.in_flight_prompts.clear();
        self.sending_prompts.clear();
        self.turn_starter_prompts.clear();
        self.own_turns.clear();
        self.disarm_force_send_stall();
    }

    // ---- load_earlier ----

    /// Fetches one page of older history (`_zcode/session/load_earlier`).
    /// The stored cursor is passed back VERBATIM as `before` — the bridge
    /// owns cursor computation; the client never recomputes it.
    pub fn load_earlier(&mut self, now_ms: u64) {
        if !self.conn_open {
            return;
        }
        let sid = match &self.active_session_id {
            Some(s) => s.clone(),
            None => return,
        };
        // Mid-reconcile/replay: the cursor belongs to the about-to-be
        // replaced view; the page would land on the wrong history.
        let before = match &self.replay_cursor {
            Some(c) if self.has_more => c.clone(),
            _ => return,
        };
        if self.loading_session || self.loading_earlier {
            return;
        }
        self.loading_earlier = true;
        self.collecting_earlier = true;
        self.earlier_buffer.clear();
        self.earlier_session = Some(sid.clone());
        self.earlier_stream_last_at = now_ms;
        self.outbox
            .push(WireRequest::LoadEarlier(LoadEarlierRequest {
                session_id: sid,
                before,
                limit: EARLIER_PAGE_LIMIT,
            }));
    }

    /// The `_zcode/session/load_earlier` response landed. On a marker-capable
    /// bridge the window closes now: stragglers carry the marker and take
    /// the late-page buffer (still a prepend). A legacy bridge cannot mark
    /// its pages and the response can overtake them on the wire — hold the
    /// window until the burst settles ([`EarlierOutcome::AwaitingQuiet`]).
    pub fn on_load_earlier_result(&mut self, now_ms: u64, result: &Value) -> EarlierOutcome {
        if self.page_marker_capable {
            self.collecting_earlier = false;
            EarlierOutcome::Applied(self.finish_load_earlier(now_ms, result))
        } else {
            self.earlier_cap_at = now_ms + EARLIER_WINDOW_CAP_MS;
            self.pending_earlier_result = Some(result.clone());
            EarlierOutcome::AwaitingQuiet
        }
    }

    /// One legacy window poll (the TS 200ms settle loop step). On the
    /// settling transition the buffered page assembles and prepends.
    pub fn poll_earlier_window(&mut self, now_ms: u64) -> EarlierPoll {
        if !self.collecting_earlier {
            return EarlierPoll::Idle;
        }
        let settled = now_ms.saturating_sub(self.earlier_stream_last_at) >= EARLIER_WINDOW_QUIET_MS
            || now_ms >= self.earlier_cap_at
            || self.local_prompt_active;
        if !settled {
            return EarlierPoll::StillCollecting;
        }
        self.collecting_earlier = false;
        let result = self.pending_earlier_result.take().unwrap_or(Value::Null);
        EarlierPoll::Applied(self.finish_load_earlier(now_ms, &result))
    }

    /// Builds the buffered page as its own oldest-first segment, then
    /// prepends it. plan/config/usage in old pages are stale: messages only.
    /// The response's cursor becomes the new pagination cursor (again
    /// verbatim — the server computed it).
    fn finish_load_earlier(&mut self, now_ms: u64, result: &Value) -> bool {
        let page = std::mem::take(&mut self.earlier_buffer);
        let requested_session = self.earlier_session.clone();
        let meta: ReplayMeta = read_replay_meta(result).unwrap_or_default();

        if let (Some(active), Some(requested)) = (&self.active_session_id, &requested_session) {
            if active == requested {
                let mut segment: Vec<ChatMessage> = Vec::new();
                for q in &page {
                    if q.session_id != *requested {
                        continue;
                    }
                    apply_one(
                        &mut segment,
                        &q.update,
                        q.meta.as_ref(),
                        &mut self.factory,
                        now_ms,
                    );
                }
                let mut rest = std::mem::take(&mut self.messages);
                if !segment.is_empty()
                    && !rest.is_empty()
                    && segment.last().map(|m| m.id.as_str()) == rest.first().map(|m| m.id.as_str())
                {
                    // Seam dedupe: the same message split across pages.
                    let seam = segment.pop().expect("segment non-empty");
                    let head = rest.remove(0);
                    let mut merged = seam;
                    merged.parts.extend(head.parts);
                    rest.insert(0, merged);
                }
                segment.extend(rest);
                self.messages = segment;
                self.replay_cursor = meta.cursor;
                self.has_more = meta.has_more.unwrap_or(false);
                self.loading_earlier = false;
                // The prepend shifts message indices — the chip's anchor
                // dies with it (it was for the immediate reload view).
                self.rewind_mark = None;
            }
            // else: the store switched away mid-flight — the page's
            // messages/cursor land nowhere (the next load re-bases), exactly
            // the TS no-op branch.
        }
        self.cache_active_snapshot();
        true
    }

    /// The `_zcode/session/load_earlier` request failed. "cursor expired"
    /// means history shrank (compaction): a fresh tail attach rebuilds from
    /// the metadata — `true` is returned when that reload was issued (the
    /// load request is on the outbox).
    pub fn on_load_earlier_failed(&mut self, session_id: &str, message: &str) -> bool {
        self.collecting_earlier = false;
        self.earlier_buffer.clear();
        self.pending_earlier_result = None;
        self.loading_earlier = false;
        if message.contains("cursor expired") {
            self.load_session(session_id);
            return true;
        }
        false
    }

    // ---- internals ----

    /// The approval slice's activity write (appStore.ts `setActivity(sid, {
    /// awaitingPermission })`): only `awaiting_permission` is patched — a
    /// pending permission/elicitation ask sets it, the answer / race loss /
    /// settle clears it.
    pub fn set_activity_awaiting(&mut self, session_id: &str, awaiting: bool) {
        let prev = self
            .session_states
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        if prev.awaiting_permission == awaiting {
            return;
        }
        let mut next = prev;
        next.awaiting_permission = awaiting;
        self.session_states.insert(session_id.to_owned(), next);
    }
}

/// ACP 2.16.0 `Usage`: `inputTokens` INCLUDES the cache tokens, so the cache
/// hit rate is `cachedReadTokens / inputTokens`. None when the turn reported
/// no cache numbers at all (the caller keeps the previous rate then).
pub fn cache_hit_rate(usage: &Value) -> Option<u32> {
    if !usage.is_object() {
        return None;
    }
    let cached_read = usage.get("cachedReadTokens").and_then(Value::as_f64)?;
    let input = usage.get("inputTokens").and_then(Value::as_f64)?;
    if input > 0.0 {
        Some((cached_read / input * 100.0).round() as u32)
    } else {
        None
    }
}

/// Sum two `Usage` objects: a count either side did not report stays
/// unreported; `totalTokens` sums when both carry it.
fn add_usage(a: &Value, b: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for field in [
        "totalTokens",
        "inputTokens",
        "outputTokens",
        "thoughtTokens",
        "cachedReadTokens",
        "cachedWriteTokens",
    ] {
        let x = a.get(field).and_then(Value::as_f64);
        let y = b.get(field).and_then(Value::as_f64);
        if let (Some(x), Some(y)) = (x, y) {
            out.insert(field.to_owned(), json!(x + y));
        }
    }
    Value::Object(out)
}

fn append_text(msg: &mut crate::chat::ChatMessage, text: &str) {
    crate::replay::append_text_part(msg, text, TextPartKind::Text);
}

/// True when the painted view ends on an assistant message that is still
/// unfinished (an empty shell or an in-progress tool card / compaction): even
/// if `lastMessageId` matches on reconcile, the row may have completed in
/// place and must be replayed rather than treated as unchanged.
fn is_tail_incomplete(messages: &[ChatMessage]) -> bool {
    let Some(tail) = messages.last() else {
        return false;
    };
    if tail.role != ChatRole::Assistant {
        return false;
    }
    let has_visible = tail.parts.iter().any(|p| match p {
        ChatPart::Text { text } | ChatPart::Thought { text } => !text.trim().is_empty(),
        _ => true,
    });
    let has_in_flight = tail.parts.iter().any(|p| match p {
        ChatPart::ToolCall(tc) => tc.status == "pending" || tc.status == "in_progress",
        ChatPart::Compaction(c) => c.status == "in_progress",
        _ => false,
    });
    !has_visible || has_in_flight
}

/// Transport-level prompt failures: the request never got a server answer,
/// so the turn may or may not have run — replay decides, never a re-send.
/// The strings are AcpRequestError's two non-server shapes (acp_client.rs).
fn is_transport_error(error: &str) -> bool {
    error == "connection closed" || error == "connection not open"
}

/// Rebuild the queue draft from the wire prompt blocks `run_prompt` sent
/// (one text block, then image attachments).
fn draft_from_prompt(prompt: &[Value]) -> PromptDraft {
    let mut text = String::new();
    let mut images = Vec::new();
    for block in prompt {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(t);
                }
            }
            Some("image") => {
                let data = block
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mime_type = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !data.is_empty() {
                    images.push(AttachmentDraft {
                        mime_type: mime_type.to_owned(),
                        data: data.to_owned(),
                    });
                }
            }
            _ => {}
        }
    }
    PromptDraft { text, images }
}

/// The `configOptions` array of an attach or set-config answer (`configId`
/// on the wire, `id` in the model); anything else reads as an empty set.
pub fn parse_config_options(result: &Value) -> Vec<ConfigOption> {
    result
        .get("configOptions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

/// The current mode out of an option list: V2 has no `modes` block — the
/// mode rides the option list (`category: "mode"`, its `currentValue`).
pub fn current_mode_of(options: &[ConfigOption]) -> Option<String> {
    options
        .iter()
        .filter(|o| o.category.as_deref() == Some("mode"))
        .filter_map(|o| o.current_value.clone())
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::AttachmentDraft;
    use serde_json::json;

    // =====================================================================
    // Equivalence anchors — ports of the TS app's vitest suites that pin
    // these semantics (tests/pending-queue.test.ts,
    // tests/pending-flush-race.test.ts, tests/cache-snapshot-race.test.ts,
    // tests/session-cache.test.ts, tests/earlier-page-routing.test.ts,
    // tests/earlier-page-fallback.test.ts, tests/earlier-late-page.test.ts,
    // tests/load-failure-stale-half.test.ts, tests/cache-hit.test.ts,
    // tests/server-queue.test.ts), on the ACP V2 wire: `session/prompt`
    // answers at insertion, the `state_update` snapshots own the turn, and
    // upstream owns the prompt queue.
    // The FakeWebSocket doubles become direct drives: a held response is a
    // request popped off the outbox and settled later; the 120ms coalescing
    // timer becomes an explicit flush_update_batch call.
    // =====================================================================

    fn text_update(kind: &str, mid: Option<&str>, text: &str) -> SessionUpdate {
        let mut rest = serde_json::Map::new();
        rest.insert(
            "content".to_owned(),
            json!({ "type": "text", "text": text }),
        );
        if let Some(mid) = mid {
            rest.insert("messageId".to_owned(), json!(mid));
        }
        SessionUpdate::with_rest(kind, rest)
    }

    /// A whole V2 message (`user_message` / `agent_message` / `agent_thought`).
    fn whole(kind: &str, message_id: &str, text: &str) -> SessionUpdate {
        SessionUpdate::with_rest(
            kind,
            serde_json::Map::from_iter([
                ("messageId".to_owned(), json!(message_id)),
                (
                    "content".to_owned(),
                    json!([{ "type": "text", "text": text }]),
                ),
            ]),
        )
    }

    /// The fork cursor the bridge sends right behind a user message.
    fn cursor_update(message_id: &str) -> SessionUpdate {
        SessionUpdate::with_rest(
            "cursor_update",
            serde_json::Map::from_iter([
                ("cursorId".to_owned(), json!(format!("after:{message_id}"))),
                (
                    "anchor".to_owned(),
                    json!({
                        "type": "user_message",
                        "messageId": message_id,
                        "position": "after",
                    }),
                ),
                ("capabilities".to_owned(), json!({ "fork": {} })),
            ]),
        )
    }

    /// The rewind cursor the bridge announces for the latest user message.
    fn rewind_cursor_update(message_id: &str) -> SessionUpdate {
        SessionUpdate::with_rest(
            "cursor_update",
            serde_json::Map::from_iter([
                ("cursorId".to_owned(), json!(format!("before:{message_id}"))),
                (
                    "anchor".to_owned(),
                    json!({
                        "type": "user_message",
                        "messageId": message_id,
                        "position": "before",
                    }),
                ),
                ("capabilities".to_owned(), json!({ "rewind": {} })),
            ]),
        )
    }

    fn withdraw_rewind_cursor(cursor_id: &str) -> SessionUpdate {
        SessionUpdate::with_rest(
            "cursor_update",
            serde_json::Map::from_iter([
                ("cursorId".to_owned(), json!(cursor_id)),
                ("capabilities".to_owned(), json!({ "rewind": null })),
            ]),
        )
    }

    fn session_rewound(cursor_id: &str) -> SessionUpdate {
        SessionUpdate::with_rest(
            "session_rewound",
            serde_json::Map::from_iter([("cursorId".to_owned(), json!(cursor_id))]),
        )
    }

    fn token_usage(usage: Value) -> SessionUpdate {
        SessionUpdate::with_rest(
            "token_usage",
            serde_json::Map::from_iter([("usage".to_owned(), usage)]),
        )
    }

    fn usage_update(rest: Value) -> SessionUpdate {
        SessionUpdate::with_rest(
            "usage_update",
            rest.as_object().cloned().unwrap_or_default(),
        )
    }

    /// Marks the update itself `_meta.zcode.earlierPage` (same placement as
    /// the tool-fold flags).
    fn marked(mut u: SessionUpdate) -> SessionUpdate {
        u.rest.insert(
            "_meta".to_owned(),
            json!({ "zcode": { "earlierPage": true } }),
        );
        u
    }

    /// A `session/resume` answer: V2 carries the replay metadata under
    /// `_meta.zcode.replayMeta` (an `_zcode/session/load_earlier` answer
    /// keeps it top-level).
    fn resume_result(meta: Value) -> Value {
        json!({ "_meta": { "zcode": { "replayMeta": meta } } })
    }

    /// Lands a `session/resume` answer. A settled attach always queues a
    /// `_zcode/queue/get` (the server queue is re-read); it is taken off the
    /// outbox here so a test sees only what it drives.
    fn land(core: &mut SessionCore, now_ms: u64, req: &LoadRequest, result: Value) {
        core.on_load_result(now_ms, req, &result);
        core.outbox.retain(|w| {
            !matches!(
                w,
                WireRequest::QueueGet { .. } | WireRequest::TurnSummaries { .. }
            )
        });
    }

    /// A running `state_update` (`running`, `requires_action` alike).
    fn running(core: &mut SessionCore, now_ms: u64, sid: &str) {
        core.on_state_update(now_ms, sid, true, None);
    }

    /// An idle `state_update` without a usage block.
    fn idle(core: &mut SessionCore, now_ms: u64, sid: &str) {
        core.on_state_update(now_ms, sid, false, None);
    }

    /// The idle snapshot that ends a turn: its usage block and clocks.
    fn idle_with(
        core: &mut SessionCore,
        now_ms: u64,
        sid: &str,
        usage: Value,
        turn_ms: f64,
        llm_ms: Option<f64>,
    ) {
        idle_with_rate(core, now_ms, sid, usage, turn_ms, llm_ms, None);
    }

    /// `idle_with`, with the rate the bridge publishes beside the clocks.
    /// The turn's usage reaches the client as `token_usage` updates ahead of
    /// the idle snapshot.
    fn idle_with_rate(
        core: &mut SessionCore,
        now_ms: u64,
        sid: &str,
        usage: Value,
        turn_ms: f64,
        llm_ms: Option<f64>,
        tps: Option<f64>,
    ) {
        if core.is_running {
            core.on_update(now_ms, sid, token_usage(usage), None);
        }
        core.on_state_update(
            now_ms,
            sid,
            false,
            Some(&StateInfo {
                turn_ms: Some(turn_ms),
                llm_ms,
                tps,
                stop_reason: Some("end_turn".to_owned()),
                error: None,
                loading: None,
            }),
        );
    }

    /// A running `state_update` carrying the bridge's live rate.
    fn running_with_rate(core: &mut SessionCore, now_ms: u64, sid: &str, tps: f64) {
        core.on_state_update(
            now_ms,
            sid,
            true,
            Some(&StateInfo {
                tps: Some(tps),
                ..StateInfo::default()
            }),
        );
    }

    /// The insertion ack of a prompt that started a turn: the backend's
    /// message id.
    fn started(message_id: &str) -> Value {
        json!({
            "messageId": message_id,
            "_meta": { "zcode": { "delivery": "started" } }
        })
    }

    /// The insertion ack of an input that joined the server queue or the
    /// running turn: its provisional id names no message.
    fn delivered_as(kind: &str) -> Value {
        json!({
            "messageId": format!("prov_{kind}"),
            "_meta": { "zcode": { "delivery": kind } }
        })
    }

    fn err(message: &str) -> AcpRequestError {
        AcpRequestError(message.to_owned(), None, None)
    }

    /// A request the bridge refused: `data.reasonCode` names the reason.
    fn err_with(message: &str, data: Value) -> AcpRequestError {
        AcpRequestError(message.to_owned(), Some(data), None)
    }

    fn image() -> AttachmentDraft {
        AttachmentDraft {
            mime_type: "image/png".into(),
            data: "aGk=".into(),
        }
    }

    /// Parks a TEXT draft in the outbox the way the wire does it for text:
    /// typed while the socket was down (connected, text always reaches the
    /// server — only a `choice` routing parks it, see send_prompt).
    fn park(core: &mut SessionCore, now_ms: u64, text: &str) {
        core.conn_open = false;
        assert_eq!(core.send_prompt(now_ms, text, vec![]), SendOutcome::Queued);
        core.conn_open = true;
    }

    /// A `_zcode/queue_changed` push — the view IS the params object.
    fn queue_view(sid: &str, routing: &str, item_ids: &[&str]) -> Value {
        json!({
            "sessionId": sid,
            "queue": {
                "items": item_ids
                    .iter()
                    .map(|id| json!({
                        "queueItemId": id,
                        "kind": "sendText",
                        "text": format!("queued {id}"),
                        "dispatch": { "state": "queued" }
                    }))
                    .collect::<Vec<_>>(),
                "autoDrain": routing != "choice",
            },
            "inputRouting": { "mode": routing },
            "availability": {},
            "followupMode": "queue",
        })
    }

    fn expect_load(core: &mut SessionCore) -> LoadRequest {
        let wire = core.take_wire();
        assert_eq!(wire.len(), 1, "expected one wire request, got {wire:?}");
        match wire.into_iter().next().expect("one request") {
            WireRequest::Load(req) => req,
            other => panic!("expected Load, got {other:?}"),
        }
    }

    fn expect_load_earlier(core: &mut SessionCore) -> LoadEarlierRequest {
        let wire = core.take_wire();
        assert_eq!(wire.len(), 1, "expected one wire request, got {wire:?}");
        match wire.into_iter().next().expect("one request") {
            WireRequest::LoadEarlier(req) => req,
            other => panic!("expected LoadEarlier, got {other:?}"),
        }
    }

    /// The `_zcode/queue/get` a settled attach (or a queue-failure recovery)
    /// queues; returns its session. Settled attaches also queue
    /// `_zcode/turn_summaries` right after it.
    fn expect_queue_get(core: &mut SessionCore) -> String {
        let wire = core.take_wire();
        match wire.as_slice() {
            [WireRequest::QueueGet { session_id }] => session_id.clone(),
            [WireRequest::QueueGet { session_id }, WireRequest::TurnSummaries { session_id: ts }]
                if session_id == ts =>
            {
                session_id.clone()
            }
            other => panic!("expected QueueGet (+ optional TurnSummaries), got {other:?}"),
        }
    }

    fn find_prompt(core: &mut SessionCore) -> PromptRequest {
        core.take_wire()
            .into_iter()
            .find_map(|w| match w {
                WireRequest::Prompt(p) => Some(p),
                _ => None,
            })
            .expect("a Prompt request on the wire")
    }

    fn prompt_text(req: &PromptRequest) -> String {
        serde_json::to_string(&req.prompt).unwrap()
    }

    fn idx_of(core: &SessionCore, needle: &str) -> Option<usize> {
        core.messages
            .iter()
            .position(|m| serde_json::to_string(&m.parts).unwrap().contains(needle))
    }

    fn ids(core: &SessionCore) -> Vec<String> {
        core.messages.iter().map(|m| m.id.clone()).collect()
    }

    fn queue_texts(core: &SessionCore, sid: &str) -> Vec<String> {
        core.pending_prompts
            .get(sid)
            .map(|q| q.iter().map(|d| d.text.clone()).collect())
            .unwrap_or_default()
    }

    /// The texts of the prompts still on the wire behind a running turn.
    fn sending_texts(core: &SessionCore, sid: &str) -> Vec<String> {
        core.sending_prompts(sid)
            .iter()
            .map(|p| p.draft.text.clone())
            .collect()
    }

    fn usage_cached() -> Value {
        // inputTokens includes the cache tokens (ACP 2.16.0 Usage).
        json!({
            "totalTokens": 10500,
            "inputTokens": 10000,
            "outputTokens": 500,
            "cachedReadTokens": 8000,
            "cachedWriteTokens": 1000,
        })
    }

    /// connectedStore(): open connection, marker-capable bridge, sess_1
    /// attached with an empty resume answer.
    fn connected_core() -> SessionCore {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.44.1"));
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        assert_eq!(req.limit, REPLAY_TAIL_LIMIT);
        land(&mut core, 1000, &req, resume_result(json!({})));
        assert!(!core.loading_session);
        assert!(core.take_wire().is_empty());
        core
    }

    fn fresh_core_with_replay(result: Value) -> SessionCore {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.44.1"));
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        land(&mut core, 1000, &req, result);
        assert!(!core.loading_session);
        core
    }

    /// earlier-late-page.test.ts's boot(): a tail of msg_x then msg_y loaded
    /// through a full replay carrying the pagination cursor.
    fn booted_with_tail(version: &str, tail_cursor: &str) -> SessionCore {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some(version));
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        for (kind, mid, text) in [
            ("user_message_chunk", "msg_x", "recent q "),
            ("agent_message_chunk", "msg_x", "recent a "),
            ("user_message_chunk", "msg_y", "latest q "),
            ("agent_message_chunk", "msg_y", "latest a "),
        ] {
            core.on_update(1000, "sess_1", text_update(kind, Some(mid), text), None);
        }
        land(
            &mut core,
            1001,
            &req,
            resume_result(json!({ "cursor": tail_cursor, "hasMore": true, "totalMessages": 10 })),
        );
        assert_eq!(ids(&core), vec!["msg_x", "msg_y"]);
        core
    }

    /// The older page: two exchanges (msg_a older than msg_b), marked only on
    /// a marker-capable bridge.
    fn page_updates(marker: bool) -> Vec<SessionUpdate> {
        [
            ("user_message_chunk", "msg_a", "old q "),
            ("agent_message_chunk", "msg_a", "old a "),
            ("user_message_chunk", "msg_b", "older q "),
            ("agent_message_chunk", "msg_b", "older a "),
        ]
        .iter()
        .map(|(kind, mid, text)| {
            let u = text_update(kind, Some(mid), text);
            if marker {
                marked(u)
            } else {
                u
            }
        })
        .collect()
    }

    // ---- session-level updates on the V2 wire ----

    #[test]
    fn set_config_option_guards_and_round_trip() {
        let mut core = SessionCore::new();

        // No live session: swallowed (the chips do not render without one).
        core.set_config_option("model", "glm-5.3");
        assert!(core.take_wire().is_empty());

        core.conn_open = true;
        core.active_session_id = Some("sess_1".to_owned());
        core.set_config_option("model", "glm-5.3");
        match core.take_wire().as_slice() {
            [WireRequest::SetConfig {
                session_id,
                config_id,
                value,
            }] => {
                assert_eq!(
                    (session_id.as_str(), config_id.as_str(), value.as_str()),
                    ("sess_1", "model", "glm-5.3")
                );
            }
            other => panic!("expected SetConfig, got {other:?}"),
        }

        // The answer's configOptions replace the whole set. V2 names the
        // option `configId` and carries the mode inside the list.
        core.on_set_config_result(&json!({
            "configOptions": [
                { "configId": "model", "category": "model", "currentValue": "glm-5.3",
                  "options": [ { "value": "glm-5.3", "name": "GLM-5.3" } ] },
                { "configId": "mode", "category": "mode", "currentValue": "plan",
                  "options": [ { "value": "code", "name": "Code" }, { "value": "plan", "name": "Plan" } ] }
            ]
        }));
        assert_eq!(core.config_options.len(), 2);
        assert_eq!(
            core.config_options[0].current_value.as_deref(),
            Some("glm-5.3")
        );
        assert_eq!(core.current_mode_id.as_deref(), Some("plan"));

        // Absent key: no-op (a bare error object must not wipe the chips).
        core.on_set_config_result(&json!({ "error": "x" }));
        assert_eq!(core.config_options.len(), 2);
        assert_eq!(core.current_mode_id.as_deref(), Some("plan"));
    }

    #[test]
    fn a_config_option_update_carries_the_mode_on_v2() {
        let mut core = connected_core();
        let options = |current: &str| {
            serde_json::Map::from_iter([(
                "configOptions".to_owned(),
                json!([{ "configId": "mode", "category": "mode", "currentValue": current }]),
            )])
        };

        core.on_update(
            2000,
            "sess_1",
            SessionUpdate::with_rest("config_option_update", options("plan")),
            None,
        );
        core.flush_update_batch(2100);
        assert_eq!(core.current_mode_id.as_deref(), Some("plan"));

        // The V1 mode notification has no V2 counterpart: the bridge drops
        // it, and so does this client.
        core.on_update(
            2101,
            "sess_1",
            SessionUpdate::with_rest(
                "current_mode_update",
                serde_json::Map::from_iter([("currentModeId".to_owned(), json!("code"))]),
            ),
            None,
        );
        core.flush_update_batch(2200);
        assert_eq!(core.current_mode_id.as_deref(), Some("plan"));
    }

    #[test]
    fn a_notice_update_is_routed_off_the_transcript() {
        let mut core = connected_core();
        core.on_update(
            2000,
            "sess_1",
            SessionUpdate::with_rest(
                "notice",
                serde_json::Map::from_iter([
                    ("severity".to_owned(), json!("warning")),
                    ("title".to_owned(), json!("Plugins degraded")),
                ]),
            ),
            None,
        );
        assert!(core.take_notices().is_empty(), "batched like every update");
        core.flush_update_batch(2100);
        assert_eq!(
            core.take_notices(),
            vec![NoticeInfo {
                severity: "warning".to_owned(),
                title: "Plugins degraded".to_owned(),
                description: None,
            }]
        );
        assert!(core.take_notices().is_empty());
        assert!(core.messages.is_empty());
    }

    // ---- the turn is the snapshots' (tests/pending-flush-race.test.ts) ----

    #[test]
    fn a_started_answer_adopts_the_backend_id_and_the_echo_merges() {
        let mut core = connected_core();
        assert_eq!(core.send_prompt(2000, "hi", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        assert!(core.is_running && core.local_prompt_active);
        assert!(
            req.params().get("_meta").is_none(),
            "no hint on a plain send"
        );
        assert!(core.take_wire().is_empty(), "no cancel, no queue read");

        // The answer is the INSERTION ack, not the turn's end.
        core.on_prompt_result(2005, &req, &started("msg_1"));
        assert!(core.is_running, "the snapshots own the turn from here");
        assert!(!core.local_prompt_active);
        assert_eq!(ids(&core), vec!["msg_1"]);
        assert_eq!(core.messages[0].mid.as_deref(), Some("msg_1"));

        // The bridge echoes the inserted message under that id, then its
        // fork cursor: neither opens a message.
        core.on_update(2006, "sess_1", whole("user_message", "msg_1", "hi"), None);
        core.on_update(2007, "sess_1", cursor_update("msg_1"), None);
        core.flush_update_batch(2010);
        assert_eq!(ids(&core), vec!["msg_1"]);

        idle(&mut core, 2100, "sess_1");
        assert!(!core.is_running);
    }

    // ---- turns this client started (the quit dialog's gate) ----

    /// A prompt sent into an idle session makes the running turn ours from
    /// the send, and it STAYS ours past the insertion answer (V2: the answer
    /// is not the turn's end) until the session's idle snapshot.
    #[test]
    fn a_prompt_sent_into_an_idle_session_makes_the_turn_ours_until_it_goes_idle() {
        let mut core = connected_core();
        assert!(!core.own_turn_active(), "no prompt, no turn of ours");

        assert_eq!(core.send_prompt(2000, "hi", vec![]), SendOutcome::Ran);
        assert!(core.own_turn_active());
        let req = find_prompt(&mut core);
        core.on_prompt_result(2005, &req, &started("msg_1"));
        assert!(
            core.own_turn_active(),
            "the insertion answer is not the turn's end"
        );
        assert_eq!(core.own_turn_sessions().collect::<Vec<_>>(), vec!["sess_1"]);

        idle(&mut core, 2100, "sess_1");
        assert!(!core.own_turn_active(), "the idle snapshot ends it");
        assert_eq!(core.own_turn_sessions().count(), 0);
    }

    /// A running snapshot never makes a turn ours: one another client
    /// started stays theirs however long it runs, and an input of ours that
    /// merely joins it (guided) or the server queue (queued) starts no turn
    /// of ours.
    #[test]
    fn a_turn_another_client_started_is_never_ours_even_when_our_input_joins_it() {
        let mut core = connected_core();
        running(&mut core, 2000, "sess_1");
        assert!(!core.own_turn_active());

        assert_eq!(core.send_prompt(2010, "and also", vec![]), SendOutcome::Ran);
        assert!(!core.own_turn_active(), "nothing of ours started a turn");
        let req = find_prompt(&mut core);
        core.on_prompt_result(2015, &req, &delivered_as("guided"));
        assert!(!core.own_turn_active());

        assert_eq!(core.send_prompt(2020, "later", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        core.on_prompt_result(2025, &req, &delivered_as("queued"));
        assert!(!core.own_turn_active());

        // A prompt that found the session "running" in fact started the NEXT
        // turn (the old one ended between our snapshot and the insertion):
        // the answer says so, and that turn is ours whatever went before.
        assert_eq!(core.send_prompt(2030, "next", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        core.on_prompt_result(2035, &req, &started("msg_n"));
        assert!(core.own_turn_active());
    }

    /// A prompt sent into an idle session whose answer is `queued` takes the
    /// session back out (the input joined the server queue — no turn of ours
    /// runs); one sent BEHIND a running turn of ours leaves that turn ours.
    #[test]
    fn a_queued_answer_only_takes_an_idle_sent_prompt_back_out() {
        let mut core = connected_core();

        // Into an idle session, queued: nothing of ours runs.
        assert_eq!(core.send_prompt(2000, "first", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        core.on_prompt_result(2005, &req, &delivered_as("queued"));
        assert!(!core.own_turn_active());

        // A turn of ours runs; a second prompt behind it is queued.
        assert_eq!(core.send_prompt(2100, "mine", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        core.on_prompt_result(2105, &req, &started("msg_1"));
        assert_eq!(core.send_prompt(2110, "behind", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        core.on_prompt_result(2115, &req, &delivered_as("queued"));
        assert!(core.own_turn_active(), "the turn we started still runs");
    }

    /// A prompt sent behind a running turn joins the server queue: it shows
    /// as a queue row only, never as a transcript message — not even between
    /// the send and the bridge's `queued` answer. The optimistic bubble used
    /// to sit in the conversation right next to the queue row (observed
    /// 2026-12-09), reading as a message that went out.
    #[test]
    fn a_prompt_sent_behind_a_running_turn_never_paints_in_the_transcript() {
        let mut core = connected_core();
        running(&mut core, 2000, "sess_1");

        assert_eq!(core.send_prompt(2010, "later", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        assert!(
            idx_of(&core, "later").is_none(),
            "a prompt the running turn queues is no transcript message"
        );
        // It waits by the queue instead, and nothing can be done to it yet.
        assert_eq!(
            core.sending_prompts("sess_1")[0].id,
            req.bubble_id,
            "the row is the request's, for its answer to find"
        );
        assert_eq!(sending_texts(&core, "sess_1"), vec!["later"]);
        assert!(core.pending_prompts.get("sess_1").is_none());

        // The queue push and the answer: the item is queued, the transcript
        // still never heard of it, and the row is the server queue's now.
        core.on_queue_view(2011, "sess_1", &queue_view("sess_1", "enqueue", &["q_1"]));
        core.on_prompt_result(2012, &req, &delivered_as("queued"));
        assert!(idx_of(&core, "later").is_none());
        assert!(core.sending_prompts("sess_1").is_empty());
        assert_eq!(core.server_queues["sess_1"].items.len(), 1);
        assert!(!core.local_prompt_active);
    }

    /// Behind a running turn nothing is painted — so when the answer says the
    /// input STARTED a turn after all (the old one ended between our snapshot
    /// and the insertion), the answer paints it: the turn's own user message,
    /// under the backend's id. An echo the bridge already applied (it rides
    /// the coalescing batch) is that row already: no second one.
    #[test]
    fn a_prompt_sent_behind_a_running_turn_paints_once_its_answer_says_it_started() {
        let mut core = connected_core();
        running(&mut core, 2000, "sess_1");
        assert_eq!(core.send_prompt(2010, "next", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        assert!(idx_of(&core, "next").is_none());

        core.on_prompt_result(2011, &req, &started("msg_n"));
        assert_eq!(ids(&core), vec!["msg_n"]);
        assert!(idx_of(&core, "next").is_some());
        assert!(core.sending_prompts("sess_1").is_empty());
        assert!(core.own_turn_active());

        // The echo lands after the answer: it merges into the painted row.
        core.on_update(2012, "sess_1", whole("user_message", "msg_n", "next"), None);
        core.flush_update_batch(2020);
        assert_eq!(ids(&core), vec!["msg_n"]);

        // Echo first, answer second: what arrived is applied before the
        // answer looks, so the opened row is kept and nothing paints twice.
        running(&mut core, 2100, "sess_1");
        assert_eq!(core.send_prompt(2110, "again", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        core.on_update(
            2111,
            "sess_1",
            whole("user_message", "msg_k", "again"),
            None,
        );
        assert!(
            idx_of(&core, "again").is_none(),
            "the echo is still batched"
        );
        core.on_prompt_result(2112, &req, &started("msg_k"));
        assert_eq!(ids(&core), vec!["msg_n", "msg_k"]);
    }

    /// A prompt sent behind a running turn that the server refuses is no
    /// different from any other: the draft is back at the HEAD of the outbox
    /// and its sending row is gone — nothing was painted, nothing to retract.
    #[test]
    fn a_rejected_prompt_sent_behind_a_running_turn_returns_to_the_outbox() {
        let mut core = connected_core();
        running(&mut core, 2000, "sess_1");
        assert_eq!(core.send_prompt(2010, "later", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        assert_eq!(sending_texts(&core, "sess_1"), vec!["later"]);

        assert_eq!(
            core.on_prompt_failed(Some(&req), &err("backend still busy")),
            Some(PromptFailure::Rejected("backend still busy".to_owned()))
        );
        assert!(core.sending_prompts("sess_1").is_empty());
        assert_eq!(queue_texts(&core, "sess_1"), vec!["later"]);
        assert!(idx_of(&core, "later").is_none());
    }

    /// A prompt of ours that never ran (refused) leaves no turn of ours
    /// behind.
    #[test]
    fn a_prompt_that_never_ran_leaves_no_turn_of_ours() {
        let mut core = connected_core();
        assert_eq!(core.send_prompt(2000, "hi", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        assert_eq!(
            core.on_prompt_failed(Some(&req), &err("backend still busy")),
            Some(PromptFailure::Rejected("backend still busy".to_owned()))
        );
        assert!(!core.own_turn_active());
    }

    /// A prompt that MAY have run (the link died mid-request) is not ours to
    /// write off: it stays a turn of ours until a snapshot settles the
    /// session — the idle one the reconnect replay brings.
    #[test]
    fn a_prompt_lost_with_the_link_leaves_its_turn_to_the_replay() {
        let mut core = connected_core();
        assert_eq!(core.send_prompt(2100, "maybe", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        assert_eq!(
            core.on_prompt_failed(Some(&req), &err("connection closed")),
            Some(PromptFailure::Transport)
        );
        assert!(core.own_turn_active(), "the turn may have run");
        idle(&mut core, 2200, "sess_1");
        assert!(
            !core.own_turn_active(),
            "the replay's idle snapshot settles it"
        );
    }

    /// The idle snapshot of the turn BEFORE ours can land while our prompt
    /// is still unanswered: it must not lose the turn the prompt then
    /// starts.
    #[test]
    fn an_idle_snapshot_racing_the_answer_does_not_lose_the_turn_we_started() {
        let mut core = connected_core();
        assert_eq!(core.send_prompt(2000, "hi", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);

        // The stale idle snapshot (the previous turn's end).
        idle(&mut core, 2002, "sess_1");
        assert!(!core.own_turn_active());

        // The answer says the input started a turn: ours again, and the
        // deferred settle clears the running flag only until the running
        // snapshot of the new turn lands.
        core.on_prompt_result(2005, &req, &started("msg_1"));
        assert!(core.own_turn_active());
        running(&mut core, 2006, "sess_1");
        assert!(core.is_running && core.own_turn_active());

        idle(&mut core, 2100, "sess_1");
        assert!(!core.is_running && !core.own_turn_active());
    }

    #[test]
    fn an_echo_applied_before_the_answer_does_not_open_a_second_bubble() {
        let mut core = connected_core();
        assert_eq!(
            core.send_prompt(2000, "hi", vec![image()]),
            SendOutcome::Ran
        );
        let req = find_prompt(&mut core);

        // The bridge initiates the echo before it answers; a slow answer lets
        // the coalescing batch apply it while the bubble still has its local id.
        core.on_update(2001, "sess_1", whole("user_message", "msg_1", "hi"), None);
        core.flush_update_batch(2120);
        assert_eq!(ids(&core), vec!["m1", "msg_1"]);

        core.on_prompt_result(2130, &req, &started("msg_1"));
        assert_eq!(ids(&core), vec!["msg_1"]);
        let bubble = &core.messages[0];
        assert_eq!(bubble.mid.as_deref(), Some("msg_1"));
        assert!(
            matches!(
                bubble.parts.as_slice(),
                [ChatPart::Text { .. }, ChatPart::Image { .. }]
            ),
            "the bubble (image included) replaces the echo's text-only message"
        );
    }

    #[test]
    fn two_prompts_in_flight_each_keep_their_own_answer() {
        let mut core = connected_core();
        assert_eq!(core.send_prompt(2000, "A", vec![]), SendOutcome::Ran);
        let req_a = find_prompt(&mut core);
        // The follow-up goes straight to the server while A is unanswered.
        assert_eq!(core.send_prompt(2010, "B", vec![]), SendOutcome::Ran);
        let req_b = find_prompt(&mut core);
        running(&mut core, 2015, "sess_1");

        // B joined the server queue: its bubble goes, A's answer is still owed.
        core.on_prompt_result(2020, &req_b, &delivered_as("queued"));
        assert!(core.local_prompt_active, "A is still owed its answer");
        assert!(core.is_running);
        assert!(
            core.pending_prompts.get("sess_1").is_none(),
            "queued upstream, not here"
        );
        assert_eq!(expect_queue_get(&mut core), "sess_1");

        // A started a turn: its id is adopted, the echo merges.
        core.on_update(2025, "sess_1", whole("user_message", "msg_a", "A"), None);
        core.on_prompt_result(2026, &req_a, &started("msg_a"));
        assert!(!core.local_prompt_active);
        core.flush_update_batch(2030);
        assert_eq!(ids(&core), vec!["msg_a"]);
        assert!(core.is_running, "the turn runs until its idle snapshot");
        idle(&mut core, 2040, "sess_1");
        assert!(!core.is_running);
    }

    /// An input typed during the turn goes straight to the server and paints
    /// nothing in the transcript (the bubble used to sit there until the
    /// answer took it back): a sending row by the queue holds it until the
    /// answer says where the input went.
    #[test]
    fn queued_and_guided_answers_behind_a_running_turn_paint_nothing() {
        let mut core = connected_core();
        running(&mut core, 2000, "sess_1");

        // It lands in the server queue: the item is the queue's to show.
        assert_eq!(core.send_prompt(2010, "later", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        assert!(core.messages.is_empty());
        assert_eq!(sending_texts(&core, "sess_1"), vec!["later"]);
        core.on_prompt_result(2020, &req, &delivered_as("queued"));
        assert!(core.messages.is_empty());
        assert!(core.sending_prompts("sess_1").is_empty());
        assert!(
            core.is_running,
            "the running turn is not this client's to settle"
        );
        assert_eq!(
            expect_queue_get(&mut core),
            "sess_1",
            "the queue is re-read now, not on the next push"
        );

        // Guided into the running turn: no queue item, no re-read.
        assert_eq!(core.send_prompt(2030, "steer", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        core.on_prompt_result(2040, &req, &delivered_as("guided"));
        assert!(core.messages.is_empty());
        assert!(core.sending_prompts("sess_1").is_empty());
        assert!(core.take_wire().is_empty());
        assert!(core.is_running);
    }

    #[test]
    fn a_turn_that_ends_before_the_prompt_answer_settles_on_that_answer() {
        let mut core = connected_core();
        park(&mut core, 2000, "next");
        assert_eq!(core.send_prompt(2010, "A", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        running(&mut core, 2020, "sess_1");

        // The turn outruns its own answer.
        idle(&mut core, 2030, "sess_1");
        assert!(core.is_running, "the answer owns the settle");
        assert_eq!(queue_texts(&core, "sess_1"), vec!["next"]);
        core.on_prompt_result(2040, &req, &started("msg_a"));
        let next = find_prompt(&mut core);
        assert!(prompt_text(&next).contains("next"), "the settle flushed it");
        // The settle sent it at once: its own prompt is the one in flight now.
        assert_eq!(core.in_flight_prompts, vec![next.bubble_id.clone()]);
        assert!(core.pending_prompts.get("sess_1").is_none());

        // Two prompts of ours unanswered: the settle waits for the last one,
        // whatever its delivery says.
        core.on_prompt_result(2041, &next, &started("msg_n"));
        assert_eq!(core.send_prompt(2100, "C", vec![]), SendOutcome::Ran);
        let req_c = find_prompt(&mut core);
        assert_eq!(core.send_prompt(2101, "D", vec![]), SendOutcome::Ran);
        let req_d = find_prompt(&mut core);
        idle(&mut core, 2102, "sess_1");
        core.on_prompt_result(2103, &req_c, &started("msg_c"));
        assert!(core.is_running, "D is still owed its answer");
        core.on_prompt_result(2104, &req_d, &delivered_as("queued"));
        assert!(!core.is_running && !core.local_prompt_active);
    }

    #[test]
    fn the_idle_snapshot_ends_the_turn_feeds_the_readouts_and_caches_the_view() {
        let mut core = connected_core();
        running(&mut core, 2000, "sess_1");
        assert!(core.is_running);
        core.on_update(
            2001,
            "sess_1",
            text_update("agent_message_chunk", Some("asst_a"), "answer"),
            None,
        );
        assert!(
            core.read_cache("sess_1")
                .expect("snapshot cached")
                .messages
                .is_empty(),
            "a running turn is not cached"
        );

        // cachedRead 8000 / input 10000 = 80%; 500 tokens over 4s = 125 tok/s.
        idle_with(&mut core, 2100, "sess_1", usage_cached(), 4000.0, None);
        assert!(!core.is_running);
        assert_eq!(core.cache_hit, Some(80));
        let ts = core.turn_stats.expect("turnStats set");
        assert_eq!(ts.tps, 125.0);
        assert_eq!(ts.output_tokens, 500);
        assert_eq!(ts.seconds, 4.0);
        // The trailing chunks were applied before the snapshot was taken.
        let cached = core.read_cache("sess_1").expect("snapshot cached");
        assert!(cached.messages.iter().any(|m| m.id == "asst_a"));
    }

    #[test]
    fn llm_ms_is_the_tps_denominator_and_seconds_stays_wall() {
        // ADR-0037 (bridge): `llmMs` — the LLM-only clock (wall time minus
        // the union of tool-execution windows) — is the tps denominator;
        // `seconds` keeps showing the wall duration.
        let mut core = fresh_core_with_replay(resume_result(json!({})));
        running(&mut core, 2000, "sess_1");
        idle_with(
            &mut core,
            2100,
            "sess_1",
            json!({ "totalTokens": 1200, "inputTokens": 1000, "outputTokens": 200 }),
            4000.0,       // wall would read 50 tok/s…
            Some(1000.0), // …but only 1s was model time → 200 tok/s
        );
        let ts = core.turn_stats.expect("turnStats set");
        assert_eq!(ts.tps, 200.0);
        assert_eq!(ts.seconds, 4.0);
        assert_eq!(ts.output_tokens, 200);

        // An older bridge (no llmMs): the wall clock is the denominator again.
        running(&mut core, 2300, "sess_1");
        idle_with(
            &mut core,
            2400,
            "sess_1",
            json!({ "totalTokens": 1200, "inputTokens": 1000, "outputTokens": 200 }),
            4000.0,
            None,
        );
        assert_eq!(core.turn_stats.expect("turnStats set").tps, 50.0);
    }

    #[test]
    fn the_bridges_tps_is_shown_as_it_comes_and_a_running_one_is_the_live_rate() {
        // Bridge ADR-0037 (2026-12-11): the bridge publishes the rate — the
        // figure the turn ended with on its idle snapshot, an estimate of it
        // while the turn runs. Only displayed here.
        let mut core = fresh_core_with_replay(resume_result(json!({})));
        running(&mut core, 2000, "sess_1");
        // The first seconds of a turn carry no reading.
        assert_eq!(core.live_tps, None);
        running_with_rate(&mut core, 2500, "sess_1", 87.3);
        assert_eq!(core.live_tps, Some(87.0));
        assert_eq!(core.turn_stats, None, "nothing of a finished turn yet");
        // A running snapshot with no rate of its own keeps the one shown.
        running(&mut core, 2600, "sess_1");
        assert_eq!(core.live_tps, Some(87.0));

        // The idle snapshot's figure wins over the readout's own division —
        // a different number on purpose: 200 tokens over 1s would read 200.
        idle_with_rate(
            &mut core,
            2700,
            "sess_1",
            json!({ "totalTokens": 1200, "inputTokens": 1000, "outputTokens": 200 }),
            4000.0,
            Some(1000.0),
            Some(150.4),
        );
        assert_eq!(core.live_tps, None, "the turn that ended takes it");
        let ts = core.turn_stats.expect("turnStats set");
        assert_eq!(ts.tps, 150.0);
        assert_eq!(ts.seconds, 4.0);

        // The next turn opens on none, and a turn that ends without a figure
        // of its own (a cancelled one) leaves none behind.
        running(&mut core, 3000, "sess_1");
        assert_eq!(core.live_tps, None);
        running_with_rate(&mut core, 3500, "sess_1", 61.2);
        assert_eq!(core.live_tps, Some(61.0));
        idle(&mut core, 3600, "sess_1");
        assert_eq!(core.live_tps, None);
        assert!(!core.is_running);
        // A turn elsewhere in the session list is no reading of this tab's.
        running_with_rate(&mut core, 3700, "sess_1", 61.2);
        running_with_rate(&mut core, 3750, "sess_2", 99.0);
        assert_eq!(core.live_tps, Some(61.0));
    }

    #[test]
    fn leaving_a_running_session_takes_its_live_rate_along() {
        // A switch (or a reload) closes the running window with no idle
        // snapshot of the turn that was left: its reading must not survive
        // into the next turn opened on this screen.
        let mut core = fresh_core_with_replay(resume_result(json!({})));
        running_with_rate(&mut core, 2000, "sess_1", 70.4);
        assert_eq!(core.live_tps, Some(70.0));
        core.load_session("sess_1");
        assert!(!core.is_running);
        assert_eq!(core.live_tps, None);
        running(&mut core, 3000, "sess_1");
        assert_eq!(core.live_tps, None);
    }

    #[test]
    fn a_turn_ending_elsewhere_counts_unread_and_feeds_no_readout_here() {
        let mut core = connected_core();
        running(&mut core, 2000, "sess_2");
        assert!(!core.is_running);
        assert!(core.session_states["sess_2"].running);
        idle_with(&mut core, 2100, "sess_2", usage_cached(), 4000.0, None);
        assert_eq!(core.unread["sess_2"], 1);
        assert!(!core.session_states["sess_2"].running);
        assert_eq!(core.cache_hit, None);
        assert_eq!(core.turn_stats, None);
    }

    #[test]
    fn a_failed_load_clears_the_running_state_its_loading_snapshot_raised() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.load_session("sess_1");
        let req = expect_load(&mut core);

        // The resume opens with the bridge's loading snapshot.
        core.on_state_update(
            1000,
            "sess_1",
            true,
            Some(&StateInfo {
                loading: Some(json!({ "stage": "storage", "phase": "hydrating" })),
                ..StateInfo::default()
            }),
        );
        assert!(core.is_running && core.loading_session);
        core.on_load_failed(&req);
        assert!(!core.is_running && !core.loading_session);
        assert!(core.session_states.is_empty());
    }

    #[test]
    fn the_idle_snapshot_that_closes_an_attach_is_not_a_finished_turn() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        let loading = StateInfo {
            loading: Some(json!({ "stage": "resume" })),
            ..StateInfo::default()
        };

        core.on_state_update(1000, "sess_1", true, Some(&loading));
        assert!(core.is_running && core.loading_session);
        assert!(
            core.session_states.is_empty(),
            "a load in flight is no running session on the list"
        );
        idle(&mut core, 1100, "sess_1");
        land(&mut core, 1100, &req, resume_result(json!({})));
        assert!(!core.is_running && !core.loading_session);
        assert!(
            core.session_states
                .get("sess_1")
                .is_none_or(|activity| activity.finished_at.is_none()),
            "opening a session is not a turn that just ended"
        );

        // A turn watched running still reads as just finished.
        running(&mut core, 1200, "sess_1");
        idle(&mut core, 1300, "sess_1");
        assert_eq!(core.session_states["sess_1"].finished_at, Some(1300));
    }

    #[test]
    fn a_background_sessions_reattach_counts_as_no_unread() {
        let mut core = connected_core();
        let loading = StateInfo {
            loading: Some(json!({ "stage": "resume" })),
            ..StateInfo::default()
        };

        // Another tab's session re-attaches over this connection: its load
        // and the idle that closes it change nothing for the user.
        core.on_state_update(1000, "sess_2", true, Some(&loading));
        idle(&mut core, 1100, "sess_2");
        assert_eq!(core.unread.get("sess_2"), None);
        assert!(core.session_states.get("sess_2").is_none());

        // A turn of that session watched running still counts.
        running(&mut core, 1200, "sess_2");
        idle(&mut core, 1300, "sess_2");
        assert_eq!(core.unread["sess_2"], 1);
        assert_eq!(core.session_states["sess_2"].finished_at, Some(1300));
    }

    // ---- background work (V2) ----

    /// A background-shaped update from its fields (`sessionUpdate` included).
    fn bg(kind: &str, rest: Value) -> SessionUpdate {
        SessionUpdate::with_rest(kind, rest.as_object().cloned().expect("an object"))
    }

    fn wire_err(message: &str, code: i64) -> AcpRequestError {
        AcpRequestError(message.to_owned(), None, Some(code))
    }

    #[test]
    fn background_updates_fold_into_the_view_and_a_workflow_card_still_lands_in_the_transcript() {
        let mut core = connected_core();
        core.on_update(
            2000,
            "sess_1",
            bg(
                "terminal_update",
                json!({
                    "terminalId": "call_b",
                    "output": { "data": "" },
                    "capabilities": { "cancel": {} },
                    "_meta": { "zcode": { "taskId": "exec_1", "title": "npm test" } },
                }),
            ),
            None,
        );
        assert_eq!(core.background_live_count("sess_1"), 1);
        core.on_update(
            2001,
            "sess_1",
            bg(
                "terminal_output_chunk",
                json!({ "terminalId": "call_b", "data": "bGluZSAxCg==" }),
            ),
            None,
        );
        // A workflow's registration is both background work and the ordinary
        // card it updates: the view counts it, the transcript shows it.
        core.on_update(
            2002,
            "sess_1",
            bg(
                "tool_call_update",
                json!({
                    "toolCallId": "call_wf",
                    "title": "CreateWorkflow",
                    "status": "in_progress",
                    "capabilities": { "cancel": {} },
                    "_meta": { "zcode": { "taskId": "run_42" } },
                }),
            ),
            None,
        );
        assert_eq!(core.background_live_count("sess_1"), 2);
        let tasks = core.background_tasks("sess_1");
        assert_eq!(tasks[1].key(), "tool_call:call_wf");
        assert!(
            core.messages.is_empty(),
            "nothing landed yet: updates batch"
        );
        core.flush_update_batch(2120);
        assert_eq!(core.messages.len(), 1);
        assert!(matches!(
            &core.messages[0].parts[0],
            ChatPart::ToolCall(card) if card.tool_call_id == "call_wf"
        ));
        assert_eq!(
            core.background
                .get("sess_1")
                .map(|s| s.tasks[0].title().to_owned()),
            Some("npm test".to_owned())
        );

        // The snapshot's list is the authority: the shell ended without its
        // final update reaching this client, so the list no longer names it.
        core.on_update(
            2030,
            "sess_1",
            bg(
                "state_update",
                json!({ "state": "idle", "background": [{ "type": "tool_call", "toolCallId": "call_wf" }] }),
            ),
            None,
        );
        assert_eq!(core.background_live_count("sess_1"), 1);
        assert_eq!(core.background_tasks("sess_1").len(), 1);
    }

    #[test]
    fn a_subagents_rows_land_in_its_own_transcript_and_its_snapshots_are_no_activity() {
        let mut core = connected_core();
        let announced = || {
            bg(
                "subagent_update",
                json!({
                    "sessionId": "child_1",
                    "title": "research the parser",
                    "capabilities": { "cancel": {} },
                    "state": { "state": "running" },
                }),
            )
        };
        core.on_update(2000, "sess_1", announced(), None);
        assert_eq!(core.child_parent("child_1"), Some("sess_1"));
        assert_eq!(core.background_live_count("sess_1"), 1);

        core.on_update(
            2001,
            "child_1",
            text_update("user_message_chunk", Some("msg_u1"), "check the file"),
            None,
        );
        core.on_update(
            2002,
            "child_1",
            text_update("agent_message_chunk", Some("msg_a1"), "looking"),
            None,
        );
        // The child's own snapshots: no running state, no unread bubble.
        core.on_state_update(2003, "child_1", true, None);
        core.on_state_update(2004, "child_1", false, None);
        assert!(core.session_states.is_empty());
        assert!(core.unread.is_empty());
        assert!(!core.is_running);

        core.flush_update_batch(2120);
        let rows = core
            .child_transcript("child_1")
            .expect("the child's transcript");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].role, ChatRole::User);
        assert_eq!(rows[1].id, "msg_a1");
        assert!(
            core.messages.is_empty(),
            "the parent's transcript never shows them"
        );

        // A re-announcement (a resume's replay) supersedes what was held —
        // a row still queued for the child included.
        core.on_update(
            2130,
            "child_1",
            text_update("agent_message_chunk", Some("msg_a1"), "stale tail"),
            None,
        );
        core.on_update(2131, "sess_1", announced(), None);
        core.on_update(
            2132,
            "child_1",
            text_update("user_message_chunk", Some("msg_u1"), "check the file"),
            None,
        );
        core.flush_update_batch(2250);
        let rows = core.child_transcript("child_1").expect("still held");
        assert_eq!(rows.len(), 1, "rebuilt from the replay, not appended to");
        assert_eq!(rows[0].parts.len(), 1);
    }

    #[test]
    fn a_resumed_subagent_announcement_clears_its_old_transcript_and_returns_to_live() {
        let mut core = connected_core();
        let announced = |resumed: bool| {
            bg(
                "subagent_update",
                json!({
                    "sessionId": "child_1",
                    "title": "research the parser",
                    "capabilities": { "cancel": {} },
                    "state": { "state": "running" },
                    "_meta": { "zcode": { "taskId": "agent_1", if resumed { "resumed" } else { "replayed" }: true } },
                }),
            )
        };
        core.on_update(2000, "sess_1", announced(false), None);
        core.on_update(
            2001,
            "child_1",
            text_update("agent_message_chunk", Some("msg_a1"), "done"),
            None,
        );
        core.flush_update_batch(2120);
        assert_eq!(core.child_transcript("child_1").map(|r| r.len()), Some(1));

        // The run ends; its transcript lingers for reading.
        core.on_update(
            2200,
            "sess_1",
            bg(
                "subagent_update",
                json!({ "sessionId": "child_1", "capabilities": null, "state": { "state": "idle", "stopReason": "end_turn" } }),
            ),
            None,
        );
        assert_eq!(core.background_live_count("sess_1"), 0);
        assert_eq!(core.child_transcript("child_1").map(|r| r.len()), Some(1));

        // SendMessage resumed it: the bridge re-announces with `resumed`. The
        // task is live again and the superseded transcript is cleared for the
        // replay that follows.
        core.on_update(2300, "sess_1", announced(true), None);
        assert_eq!(core.background_live_count("sess_1"), 1);
        assert!(core.background_tasks("sess_1")[0].is_live());
        assert!(
            core.child_transcript("child_1").is_none(),
            "a resumed run's opening transcript is rebuilt, not merged into the old one"
        );
        core.on_update(
            2301,
            "child_1",
            text_update("user_message_chunk", Some("msg_u2"), "check again"),
            None,
        );
        core.flush_update_batch(2420);
        let rows = core.child_transcript("child_1").expect("rebuilt");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "msg_u2");
    }

    #[test]
    fn a_background_cancel_rides_the_wire_for_its_kind_and_the_answer_settles_the_control() {
        let mut core = connected_core();
        let shell = bg(
            "terminal_update",
            json!({
                "terminalId": "call_b",
                "output": { "data": "" },
                "capabilities": { "cancel": {} },
            }),
        );
        core.on_update(2000, "sess_1", shell, None);
        let workflow = bg(
            "tool_call_update",
            json!({
                "toolCallId": "call_wf",
                "status": "in_progress",
                "capabilities": { "cancel": {} },
                "_meta": { "zcode": { "taskId": "run_42" } },
            }),
        );
        core.on_update(2001, "sess_1", workflow, None);
        core.on_update(
            2002,
            "sess_1",
            bg(
                "subagent_update",
                json!({
                    "sessionId": "child_1",
                    "title": "research the parser",
                    "capabilities": { "cancel": {} },
                    "state": { "state": "running" },
                }),
            ),
            None,
        );
        let task = |core: &SessionCore, key: &str| {
            core.background_tasks("sess_1")
                .iter()
                .find(|t| t.key() == key)
                .cloned()
                .expect("the task")
        };

        // A shell cancels through its terminal, a workflow run through its
        // tool call, a subagent through its own session/cancel. Each request
        // carries the item as it stood when it was sent.
        let shell = task(&core, "terminal:call_b");
        let run = task(&core, "tool_call:call_wf");
        assert!(core.cancel_background(&shell));
        assert!(core.cancel_background(&run));
        assert!(core.cancel_background(&task(&core, "subagent:child_1")));
        let wire = [
            WireRequest::CancelBackground {
                session_id: "sess_1".to_owned(),
                method: "terminal/cancel",
                params: json!({ "terminalId": "call_b" }),
                task: shell,
            },
            WireRequest::CancelBackground {
                session_id: "sess_1".to_owned(),
                method: "tool_call/cancel",
                params: json!({ "toolCallId": "call_wf" }),
                task: run,
            },
            WireRequest::CancelTurn {
                session_id: "child_1".to_owned(),
            },
        ];
        assert_eq!(core.take_wire(), wire);
        // Handed over: a second click cannot race a second request.
        assert!(!core.cancel_background(&task(&core, "terminal:call_b")));
        assert!(core.take_wire().is_empty());

        // Accepted: the final update confirms; the control stays away.
        assert_eq!(
            core.on_background_cancel_result(&task(&core, "terminal:call_b"), Ok(&json!({}))),
            BackgroundCancelOutcome::Accepted
        );
        assert!(!task(&core, "terminal:call_b").cancellable());
        // Refused otherwise: the control comes back.
        assert_eq!(
            core.on_background_cancel_result(
                &task(&core, "subagent:child_1"),
                Err(&wire_err("boom", -32603))
            ),
            BackgroundCancelOutcome::Refused
        );
        assert!(task(&core, "subagent:child_1").cancellable());
        // Unknown or already finished: the item leaves the list.
        assert_eq!(
            core.on_background_cancel_result(
                &task(&core, "tool_call:call_wf"),
                Err(&wire_err("no such background work", -32602))
            ),
            BackgroundCancelOutcome::Gone
        );
        assert!(core
            .background_tasks("sess_1")
            .iter()
            .all(|t| t.key() != "tool_call:call_wf"));

        // An item that is not cancellable any more, or that the session no
        // longer lists, sends nothing.
        let shell = task(&core, "terminal:call_b");
        core.dismiss_background("sess_1", "terminal:call_b");
        assert!(!core.cancel_background(&shell), "nor does a dismissed one");
        core.dismiss_background("sess_1", "terminal:call_b");
        assert_eq!(core.background_tasks("sess_1").len(), 1);
    }

    #[test]
    fn switching_sessions_forgets_background_work_and_a_reload_of_the_same_one_keeps_it() {
        let mut core = connected_core();
        core.on_update(
            2000,
            "sess_1",
            bg(
                "terminal_update",
                json!({ "terminalId": "call_b", "output": { "data": "" } }),
            ),
            None,
        );
        assert_eq!(core.background_live_count("sess_1"), 1);

        // The reconnect re-attach of the same session keeps the view (the
        // resume then replays the live items over it).
        core.load_session_as("sess_1", LoadIntent::Auto);
        assert_eq!(core.background_live_count("sess_1"), 1);

        // Another conversation on the tab: everything goes.
        core.load_session_as("sess_2", LoadIntent::User);
        assert!(core.background.is_empty());
        assert!(core.child_transcripts.is_empty());
        assert!(core.child_parent.is_empty());
    }

    #[test]
    fn dismissing_a_subagent_clears_its_child_transcript_and_parent_mapping() {
        let mut core = connected_core();
        core.on_update(
            2000,
            "sess_1",
            bg(
                "subagent_update",
                json!({
                    "sessionId": "child_1",
                    "title": "audit module",
                    "capabilities": { "cancel": {} },
                    "state": { "state": "running" },
                }),
            ),
            None,
        );
        core.on_update(
            2001,
            "child_1",
            text_update("agent_message_chunk", Some("msg_a1"), "found two issues"),
            None,
        );
        core.flush_update_batch(2130);
        assert!(core.child_transcript("child_1").is_some());
        assert_eq!(core.child_parent("child_1"), Some("sess_1"));

        core.dismiss_background("sess_1", "subagent:child_1");
        assert!(core.background_tasks("sess_1").is_empty());
        assert!(core.child_transcript("child_1").is_none());
        assert!(core.child_parent("child_1").is_none());
    }

    // ---- the outbox vs the server queue ----

    #[test]
    fn send_prompt_parks_what_cannot_reach_the_server_queue() {
        let mut core = connected_core();

        // Idle: text starts a turn at once, and so does an image draft.
        assert_eq!(core.send_prompt(2000, "plain", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        core.on_prompt_result(2001, &req, &started("msg_1"));
        idle(&mut core, 2002, "sess_1");
        assert_eq!(
            core.send_prompt(2010, "shot", vec![image()]),
            SendOutcome::Ran
        );
        let req = find_prompt(&mut core);
        core.on_prompt_result(2011, &req, &started("msg_2"));
        idle(&mut core, 2012, "sess_1");

        // Under a running turn an image draft cannot ride the queued path
        // (it is text-only upstream): it waits in the outbox, text does not.
        running(&mut core, 2020, "sess_1");
        assert_eq!(core.send_prompt(2021, "later", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        core.on_prompt_result(2022, &req, &delivered_as("guided"));
        assert_eq!(
            core.send_prompt(2023, "shot again", vec![image()]),
            SendOutcome::Queued
        );
        assert_eq!(queue_texts(&core, "sess_1"), vec!["shot again"]);
        idle(&mut core, 2030, "sess_1");
        let req = find_prompt(&mut core);
        assert!(prompt_text(&req).contains("image"), "the settle sends it");
        core.on_prompt_result(2031, &req, &started("msg_3"));
        idle(&mut core, 2032, "sess_1");

        // While history replays nothing is sent…
        core.loading_session = true;
        assert_eq!(
            core.send_prompt(2040, "mid-replay", vec![]),
            SendOutcome::Queued
        );
        core.loading_session = false;
        // …nor while the socket is down.
        core.conn_open = false;
        assert_eq!(
            core.send_prompt(2050, "asleep", vec![]),
            SendOutcome::Queued
        );
        core.conn_open = true;
        assert_eq!(queue_texts(&core, "sess_1"), vec!["mid-replay", "asleep"]);
        core.discard_pending(0);
        core.discard_pending(0);

        // A paused queue holding items wants a choice first.
        core.on_queue_view(2060, "sess_1", &queue_view("sess_1", "choice", &["q_1"]));
        assert_eq!(core.send_prompt(2061, "held", vec![]), SendOutcome::Held);
        assert_eq!(queue_texts(&core, "sess_1"), vec!["held"]);

        // A routing that queues frees the held text — upstream queues it…
        core.on_queue_view(2070, "sess_1", &queue_view("sess_1", "enqueue", &["q_1"]));
        let req = find_prompt(&mut core);
        assert!(
            prompt_text(&req).contains("held"),
            "the held draft goes out once the routing frees it"
        );
        core.on_prompt_result(2072, &req, &delivered_as("queued"));
        assert_eq!(expect_queue_get(&mut core), "sess_1");
        // …but an image draft cannot ride it.
        assert_eq!(
            core.send_prompt(2073, "queued shot", vec![image()]),
            SendOutcome::Queued
        );
        assert_eq!(queue_texts(&core, "sess_1"), vec!["queued shot"]);

        // No session at all.
        core.active_session_id = None;
        assert_eq!(
            core.send_prompt(2080, "nowhere", vec![]),
            SendOutcome::NoSession
        );
    }

    #[test]
    fn the_outbox_flushes_one_head_per_settle_and_only_when_the_routing_allows_it() {
        let mut core = connected_core();
        park(&mut core, 2050, "first");
        park(&mut core, 2051, "second");

        // A settled attach flushes the head only: the next head waits for
        // that prompt's turn (sent right behind it, upstream would queue it).
        core.load_session("sess_1");
        let req0 = expect_load(&mut core);
        assert_eq!(req0.limit, 0);
        land(&mut core, 2100, &req0, resume_result(json!({})));
        let req30 = expect_load(&mut core);
        assert_eq!(req30.limit, REPLAY_TAIL_LIMIT);
        land(&mut core, 2200, &req30, resume_result(json!({})));
        let req = find_prompt(&mut core);
        assert!(prompt_text(&req).contains("first"));
        assert_eq!(queue_texts(&core, "sess_1"), vec!["second"]);
        // The answer is not the turn's end: nothing flushes yet.
        core.on_prompt_result(2201, &req, &started("msg_1"));
        assert_eq!(queue_texts(&core, "sess_1"), vec!["second"]);
        idle(&mut core, 2300, "sess_1");
        let req = find_prompt(&mut core);
        assert!(prompt_text(&req).contains("second"));
        assert!(core.pending_prompts.get("sess_1").is_none());
        core.on_prompt_result(2301, &req, &started("msg_2"));
        idle(&mut core, 2350, "sess_1");

        // An image head waits for a session that starts a turn with it: a
        // routing that would queue it holds the whole outbox…
        core.conn_open = false;
        assert_eq!(
            core.send_prompt(2400, "shot", vec![image()]),
            SendOutcome::Queued
        );
        assert_eq!(
            core.send_prompt(2401, "behind", vec![]),
            SendOutcome::Queued
        );
        core.conn_open = true;
        core.on_queue_view(2402, "sess_1", &queue_view("sess_1", "enqueue", &["q_1"]));
        assert!(
            core.take_wire().is_empty(),
            "an image head cannot ride a queue that would park it"
        );
        assert_eq!(queue_texts(&core, "sess_1"), vec!["shot", "behind"]);

        // …a routing that starts a turn now releases it (and only it).
        core.on_queue_view(2410, "sess_1", &queue_view("sess_1", "startNow", &[]));
        let req = find_prompt(&mut core);
        assert!(prompt_text(&req).contains("image"));
        assert_eq!(queue_texts(&core, "sess_1"), vec!["behind"]);
        core.on_prompt_result(2411, &req, &started("msg_3"));

        // A paused queue holding items wants the user's choice first: even
        // the settle of the running turn sends nothing.
        core.on_queue_view(2420, "sess_1", &queue_view("sess_1", "choice", &["q_1"]));
        assert!(core.take_wire().is_empty());
        idle(&mut core, 2430, "sess_1");
        assert!(core.take_wire().is_empty());
        assert_eq!(queue_texts(&core, "sess_1"), vec!["behind"]);
        core.on_queue_view(2440, "sess_1", &queue_view("sess_1", "startNow", &[]));
        let req = find_prompt(&mut core);
        assert!(prompt_text(&req).contains("behind"));
        assert!(core.pending_prompts.get("sess_1").is_none());
    }

    // ---- tests/pending-queue.test.ts ----

    #[test]
    fn prompt_sent_while_disconnected_parks_and_flushes_after_reconnect() {
        let mut core = connected_core();

        // The phone-slept state: the socket is gone but the session
        // selection survives for the respawn.
        core.conn_open = false;
        assert_eq!(
            core.send_prompt(2000, "typed while asleep", vec![]),
            SendOutcome::Queued
        );
        assert_eq!(queue_texts(&core, "sess_1"), vec!["typed while asleep"]);

        // Force-send while disconnected must NOT dequeue (run_prompt would
        // swallow the draft silently).
        assert_eq!(
            core.force_send_pending(2000, None),
            ForceSendOutcome::Refused(ForceSendRefusal::Disconnected)
        );
        assert_eq!(core.pending_prompts["sess_1"].len(), 1);

        // Reconnect path: attach -> resume -> flush. The cached sess_1
        // paints and reconciles; no meta -> moved history -> the full tail
        // replay -> settled -> flush.
        core.conn_open = true;
        core.load_session("sess_1");
        let req0 = expect_load(&mut core);
        assert_eq!(req0.limit, 0);
        land(&mut core, 2100, &req0, resume_result(json!({})));
        let req30 = expect_load(&mut core);
        assert_eq!(req30.limit, REPLAY_TAIL_LIMIT);
        land(&mut core, 2200, &req30, resume_result(json!({})));
        let prompt = find_prompt(&mut core);
        assert!(prompt_text(&prompt).contains("typed while asleep"));
        assert!(core.pending_prompts.get("sess_1").is_none());
    }

    #[test]
    fn edit_pending_returns_the_draft_and_keeps_queue_order() {
        let mut core = connected_core();

        core.conn_open = false;
        assert_eq!(
            core.send_prompt(2000, "first", vec![image()]),
            SendOutcome::Queued
        );
        assert_eq!(
            core.send_prompt(2100, "second", vec![]),
            SendOutcome::Queued
        );
        core.conn_open = true;

        let prefill = core.edit_pending(0).expect("draft returned");
        assert_eq!(queue_texts(&core, "sess_1"), vec!["second"]);
        assert_eq!(prefill.text, "first");
        assert_eq!(prefill.images.len(), 1);
        assert_eq!(prefill.images[0].data, "aGk=");
        assert_eq!(prefill.images[0].mime_type, "image/png");
    }

    #[test]
    fn back_to_back_prompts_stay_separate_bubbles_even_with_no_assistant_turn_between() {
        let mut core = connected_core();

        // B was typed while the link was down; A goes out first.
        park(&mut core, 2000, "B");
        assert_eq!(core.send_prompt(2010, "A", vec![]), SendOutcome::Ran);
        let req_a = find_prompt(&mut core);

        // A settles with ZERO assistant output: the flush must still open a
        // NEW user bubble for B — not append B onto A's bubble.
        core.on_prompt_result(2020, &req_a, &started("msg_a"));
        idle(&mut core, 2030, "sess_1");
        let req_b = find_prompt(&mut core);
        core.on_prompt_result(2040, &req_b, &started("msg_b"));

        let users: Vec<&ChatMessage> = core
            .messages
            .iter()
            .filter(|m| m.role == ChatRole::User)
            .collect();
        assert_eq!(users.len(), 2);
        let first = serde_json::to_string(&users[0].parts).unwrap();
        let second = serde_json::to_string(&users[1].parts).unwrap();
        assert!(first.contains("A"));
        assert!(second.contains("B"));
        assert_ne!(users[0].id, users[1].id);
        assert_eq!(ids(&core), vec!["msg_a", "msg_b"]);
    }

    #[test]
    fn a_parked_followup_lands_after_the_running_turns_content() {
        let mut core = connected_core();
        park(&mut core, 2000, "B");
        assert_eq!(core.send_prompt(2010, "A", vec![]), SendOutcome::Ran);
        let req_a = find_prompt(&mut core);
        assert!(core.is_running);

        // One wire burst — the turn's trailing chunks, the idle snapshot,
        // then the insertion answer, back-to-back inside the coalescing
        // window.
        core.on_update(
            2200,
            "sess_1",
            text_update("agent_message_chunk", Some("asst_a"), "HEAD-OF-TURN-A"),
            None,
        );
        core.on_update(
            2201,
            "sess_1",
            text_update("agent_message_chunk", Some("asst_a"), "-TAIL-OF-TURN-A"),
            None,
        );
        idle(&mut core, 2202, "sess_1");
        core.on_prompt_result(2203, &req_a, &started("msg_a"));

        // B was flushed and sent; let its own turn settle.
        let req_b = find_prompt(&mut core);
        core.on_prompt_result(2210, &req_b, &started("msg_b"));

        let user_a = idx_of(&core, "\"A\"").expect("A bubble");
        let user_b = idx_of(&core, "\"B\"").expect("B bubble");
        let head_a = idx_of(&core, "HEAD-OF-TURN-A").expect("head chunk");
        let tail_a = idx_of(&core, "-TAIL-OF-TURN-A").expect("tail chunk");

        // B must be its own message (not merged into A's bubble), and it
        // must come after ALL of turn A's content.
        assert_eq!(user_a, 0);
        assert!(user_b > user_a);
        assert!(user_b > head_a);
        assert!(user_b > tail_a);
    }

    #[test]
    fn force_send_targets_that_draft_not_the_queue_head() {
        let mut core = connected_core();

        // A runs (ours, unanswered); B and C are image drafts waiting behind it.
        assert_eq!(core.send_prompt(2000, "A", vec![]), SendOutcome::Ran);
        let req_a = find_prompt(&mut core);
        assert_eq!(
            core.send_prompt(2010, "B", vec![image()]),
            SendOutcome::Queued
        );
        assert_eq!(
            core.send_prompt(2011, "C", vec![image()]),
            SendOutcome::Queued
        );

        // Target C: it moves to the front and the running turn is cancelled;
        // A's answer then settles the turn and flushes C, B stays queued.
        assert_eq!(
            core.force_send_pending(2300, Some(1)),
            ForceSendOutcome::ReorderedAndCancelled
        );
        assert!(matches!(
            core.take_wire().as_slice(),
            [WireRequest::CancelTurn { session_id }] if session_id == "sess_1"
        ));
        assert_eq!(queue_texts(&core, "sess_1"), vec!["C", "B"]);

        // The cancel's idle snapshot lands before the answer: the settle
        // waits for the answer, nothing is sent underneath our own prompt.
        idle(&mut core, 2310, "sess_1");
        assert!(core.is_running);
        assert_eq!(queue_texts(&core, "sess_1"), vec!["C", "B"]);

        core.on_prompt_result(2320, &req_a, &started("msg_a"));
        let req_c = find_prompt(&mut core);
        assert!(prompt_text(&req_c).contains("image"));
        assert_eq!(
            core.in_flight_prompts,
            vec![req_c.bubble_id.clone()],
            "C's turn is the running one now"
        );
        assert!(core.force_send_stall.is_none());
        assert!(core.take_wire().is_empty());
        assert_eq!(queue_texts(&core, "sess_1"), vec!["B"]);
    }

    #[test]
    fn force_send_under_a_turn_nobody_here_drove_flushes_now() {
        let mut core = connected_core();

        // A turn driven from ANOTHER client: its snapshots are all this
        // client sees — no prompt of ours is owed an answer here.
        running(&mut core, 2000, "sess_1");
        assert_eq!(
            core.send_prompt(2010, "B", vec![image()]),
            SendOutcome::Queued
        );
        assert_eq!(
            core.send_prompt(2011, "C", vec![image()]),
            SendOutcome::Queued
        );

        // Force-send B: the image draft cannot preempt, so the turn is
        // cancelled and B goes out at once.
        assert_eq!(core.force_send_pending(2300, None), ForceSendOutcome::Sent);
        let wire = core.take_wire();
        assert!(matches!(
            wire.as_slice(),
            [WireRequest::CancelTurn { .. }, WireRequest::Prompt(_)]
        ));
        let req_b = match wire.into_iter().nth(1) {
            Some(WireRequest::Prompt(p)) => p,
            other => panic!("expected B's prompt after the cancel, got {other:?}"),
        };
        assert!(core.is_running && core.local_prompt_active);
        assert_eq!(queue_texts(&core, "sess_1"), vec!["C"]);

        // B's own turn settles through its idle snapshot: C follows.
        core.on_prompt_result(2400, &req_b, &started("msg_b"));
        assert!(core.is_running, "an answer is not the turn's end");
        idle(&mut core, 2500, "sess_1");
        let req_c = find_prompt(&mut core);
        assert!(prompt_text(&req_c).contains("image"));
        assert!(core.pending_prompts.get("sess_1").is_none());
    }

    #[test]
    fn a_parked_text_draft_preempts_on_the_server_without_a_cancel() {
        let mut core = connected_core();

        // Typed while the socket was down; the link returns to a running turn.
        park(&mut core, 2000, "urgent");
        running(&mut core, 2010, "sess_1");
        assert_eq!(core.force_send_pending(2020, None), ForceSendOutcome::Sent);
        let req = find_prompt(&mut core);
        assert_eq!(
            req.params()["_meta"]["zcode"]["requestedDelivery"],
            json!("startNow")
        );
        assert!(core.pending_prompts.get("sess_1").is_none());
        assert!(
            core.take_wire().is_empty(),
            "no cancel: upstream's send-now is one atomic step"
        );
        core.on_prompt_result(2030, &req, &started("msg_u"));
        idle(&mut core, 2040, "sess_1");

        // On an idle session the parked head simply goes out, hints and all absent.
        park(&mut core, 2050, "plain");
        assert_eq!(
            core.force_send_pending(2060, Some(0)),
            ForceSendOutcome::Sent
        );
        let req = find_prompt(&mut core);
        assert!(req.params().get("_meta").is_none());
    }

    #[test]
    fn a_cancelled_turn_whose_answer_never_comes_releases_the_queue_instead_of_wedging() {
        let mut core = connected_core();

        // A runs (ours, unanswered); B is an image draft waiting behind it.
        assert_eq!(core.send_prompt(2000, "A", vec![]), SendOutcome::Ran);
        let _req_a = find_prompt(&mut core);
        assert_eq!(
            core.send_prompt(2010, "B", vec![image()]),
            SendOutcome::Queued
        );

        // Force-send B: our own turn is cancelled and the settle-flush is
        // supposed to send B. A's answer never comes back to this connection
        // (it can be lost with a link change), so nothing moves.
        assert_eq!(
            core.force_send_pending(2300, None),
            ForceSendOutcome::ReorderedAndCancelled
        );
        assert!(core.is_running && core.local_prompt_active);
        assert_eq!(queue_texts(&core, "sess_1"), vec!["B"]);
        let first = 2300 + FORCE_SEND_STALL_MS;

        // Before the deadline the guard holds (a slow-but-alive answer must
        // still win), and a prompt still flagged in flight gets ONE re-arm.
        assert!(!core.poll_force_send_stall(first - 1));
        assert!(!core.poll_force_send_stall(first));
        assert!(core.is_running && core.local_prompt_active);
        assert_eq!(queue_texts(&core, "sess_1"), vec!["B"]);

        // Still flagged at the SECOND deadline: the answer is lost, not
        // slow. Releasing is the only way the queue ever moves again — and
        // it is safe, because session/prompt preempts whatever the bridge is
        // still running.
        assert!(core.poll_force_send_stall(first + FORCE_SEND_STALL_MS));
        let req_b = find_prompt(&mut core);
        assert!(prompt_text(&req_b).contains("image"));
        assert!(core.is_running && core.local_prompt_active);
        assert!(core.pending_prompts.get("sess_1").is_none());

        // The guard is one-shot: a later tick does not re-settle this turn.
        assert!(!core.poll_force_send_stall(first + FORCE_SEND_STALL_MS * 3));
    }

    #[test]
    fn a_late_answer_from_an_abandoned_prompt_cannot_touch_the_newer_turn() {
        let mut core = connected_core();

        // A runs (ours, unanswered); B and C are image drafts waiting behind it.
        assert_eq!(core.send_prompt(2000, "A", vec![]), SendOutcome::Ran);
        let req_a = find_prompt(&mut core);
        assert_eq!(
            core.send_prompt(2010, "B", vec![image()]),
            SendOutcome::Queued
        );
        assert_eq!(
            core.send_prompt(2011, "C", vec![image()]),
            SendOutcome::Queued
        );
        assert_eq!(
            core.force_send_pending(2300, Some(1)),
            ForceSendOutcome::ReorderedAndCancelled
        );
        assert_eq!(queue_texts(&core, "sess_1"), vec!["C", "B"]);

        // A's answer never arrives: the stall guard releases the queue and C
        // goes out — C's prompt is now the one in flight.
        let first = 2300 + FORCE_SEND_STALL_MS;
        assert!(!core.poll_force_send_stall(first));
        assert!(core.poll_force_send_stall(first + FORCE_SEND_STALL_MS));
        let req_c = find_prompt(&mut core);
        assert!(core.is_running && core.local_prompt_active);
        assert_eq!(
            queue_texts(&core, "sess_1"),
            vec!["B"],
            "the head went out, B keeps its turn"
        );

        // NOW A's abandoned answer finally lands. It must not settle C.
        let late = first + FORCE_SEND_STALL_MS + 100;
        core.on_prompt_result(late, &req_a, &started("msg_a"));
        assert!(
            core.is_running,
            "a late answer must not settle the newer turn"
        );
        assert!(core.local_prompt_active);
        assert_eq!(
            core.in_flight_prompts,
            vec![req_c.bubble_id.clone()],
            "the newer turn still owns the in-flight slot"
        );

        // Its late FAILURE neither requeues A's draft nor settles C.
        assert_eq!(
            core.on_prompt_failed(Some(&req_a), &err("already running")),
            None
        );
        assert!(core.is_running && core.local_prompt_active);
        assert_eq!(
            queue_texts(&core, "sess_1"),
            vec!["B"],
            "the abandoned draft must not come back"
        );
        assert_eq!(core.in_flight_prompts, vec![req_c.bubble_id.clone()]);

        // C's own answer adopts its id; its idle snapshot settles the turn
        // and B follows — B's turn is the running one from then on.
        core.on_prompt_result(late + 200, &req_c, &started("msg_c"));
        assert!(!core.local_prompt_active && core.is_running);
        idle(&mut core, late + 300, "sess_1");
        let req_b = find_prompt(&mut core);
        assert!(prompt_text(&req_b).contains("image"));
        assert_eq!(core.in_flight_prompts, vec![req_b.bubble_id.clone()]);
        assert!(core.pending_prompts.get("sess_1").is_none());
    }

    #[test]
    fn a_refused_force_send_says_why() {
        let mut core = connected_core();

        // Neither the outbox nor the server queue holds anything.
        assert_eq!(
            core.force_send_pending(2000, None),
            ForceSendOutcome::Refused(ForceSendRefusal::EmptyQueue)
        );

        // Replaying: no turn to interrupt, the load's settle flushes.
        park(&mut core, 2010, "x");
        core.loading_session = true;
        assert_eq!(
            core.force_send_pending(2200, None),
            ForceSendOutcome::Refused(ForceSendRefusal::Replaying)
        );

        // Disconnected: the reconnect flush owns the queue.
        core.loading_session = false;
        core.conn_open = false;
        assert_eq!(
            core.force_send_pending(2300, None),
            ForceSendOutcome::Refused(ForceSendRefusal::Disconnected)
        );
        assert_eq!(core.pending_prompts["sess_1"].len(), 1);

        // No session at all.
        core.active_session_id = None;
        assert_eq!(
            core.force_send_pending(2400, None),
            ForceSendOutcome::Refused(ForceSendRefusal::NoSession)
        );
    }

    #[test]
    fn a_rejected_prompt_goes_back_to_the_head_of_the_outbox_and_names_its_reason() {
        let mut core = connected_core();
        park(&mut core, 2000, "behind");
        assert_eq!(core.send_prompt(2100, "keep me", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        let bubble_id = req.bubble_id.clone();

        // The server refused the prompt (the turn never ran): the bubble is
        // retracted, the draft is back at the HEAD (ahead of the parked
        // follow-up), and NOTHING is re-sent — the rejected settle does not
        // flush (a still-rejecting bridge would livelock the queue into a
        // reject-resend loop).
        assert_eq!(
            core.on_prompt_failed(Some(&req), &err("backend still busy")),
            Some(PromptFailure::Rejected("backend still busy".to_owned()))
        );
        assert!(core.messages.iter().all(|m| m.id != bubble_id));
        assert_eq!(queue_texts(&core, "sess_1"), vec!["keep me", "behind"]);
        assert!(!core.is_running && !core.local_prompt_active);
        assert!(core.take_wire().is_empty());

        // The bridge's typed reasons ride `data.reasonCode`.
        assert_eq!(core.send_prompt(2300, "x", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        assert_eq!(
            core.on_prompt_failed(
                Some(&req),
                &err_with(
                    "attachments cannot be queued or preempt",
                    json!({ "type": "zcode_prompt_failed", "reasonCode": "attachmentsNotQueued" })
                )
            ),
            Some(PromptFailure::Attachments)
        );
        assert_eq!(queue_texts(&core, "sess_1"), vec!["x", "keep me", "behind"]);
        assert_eq!(core.send_prompt(2310, "y", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        assert_eq!(
            core.on_prompt_failed(
                Some(&req),
                &err_with(
                    "the held queue needs a disposition",
                    json!({ "type": "zcode_command_rejected", "reasonCode": "heldQueueDispositionRequired" })
                )
            ),
            Some(PromptFailure::Held)
        );
        assert_eq!(
            queue_texts(&core, "sess_1"),
            vec!["y", "x", "keep me", "behind"]
        );

        // The next settle flushes the head.
        idle(&mut core, 2400, "sess_1");
        let retry = find_prompt(&mut core);
        assert!(prompt_text(&retry).contains("\"y\""));
        assert_eq!(queue_texts(&core, "sess_1"), vec!["x", "keep me", "behind"]);
    }

    #[test]
    fn a_transport_failed_prompt_keeps_the_drop_and_replay_behavior() {
        let mut core = connected_core();
        assert_eq!(
            core.send_prompt(2000, "maybe ran", vec![]),
            SendOutcome::Ran
        );
        let req = find_prompt(&mut core);
        running(&mut core, 2001, "sess_1");
        assert_eq!(
            core.on_prompt_failed(Some(&req), &err("connection closed")),
            Some(PromptFailure::Transport)
        );

        // No re-queue: the turn may have run — the reconnect replay rebuilds
        // the truth, a re-send could duplicate it. The running state is the
        // snapshots' to clear, not the dead request's.
        assert!(core.pending_prompts.get("sess_1").is_none());
        assert!(core.is_running);
        assert!(!core.local_prompt_active);
        assert!(
            idx_of(&core, "maybe ran").is_some(),
            "the bubble stays for the replay to confirm or replace"
        );
    }

    // ---- the server queue (tests/server-queue.test.ts) ----

    #[test]
    fn parse_queue_view_reads_the_push_and_the_view_answer() {
        let push = json!({
            "sessionId": "sess_1",
            "queue": {
                "items": [
                    { "queueItemId": "q_1", "kind": "sendText", "text": "later",
                      "dispatch": { "state": "queued" } },
                    { "queueItemId": "q_2", "kind": "compact", "text": "/compact",
                      "dispatch": { "state": "promoting" },
                      "editLock": { "editorId": "e1", "clientId": "c1" } },
                    { "kind": "sendText", "text": "no id" }
                ],
                "autoDrain": false,
                "pauseReason": "stopped"
            },
            "inputRouting": { "mode": "choice", "reasonCode": "queue.held" },
            "availability": {
                "sendQueuedNow": { "allowed": false, "reasonCode": "guard.queuePaused" },
                "queueEdit": { "allowed": true }
            },
            "followupMode": "guide",
            "revision": 12,
            "logEpoch": "e"
        });
        let view = parse_queue_view(&push);
        assert_eq!(view.items.len(), 2);
        assert_eq!(view.items[0].queue_item_id, "q_1");
        assert_eq!(view.items[0].text.as_deref(), Some("later"));
        assert!(view.items[0].at_rest());
        assert!(!view.items[1].at_rest(), "promoting");
        assert!(view.items[1].edit_locked);
        assert!(!view.auto_drain);
        assert_eq!(view.pause_reason.as_deref(), Some("stopped"));
        assert_eq!(view.routing, Some(InputRouting::Choice));
        assert_eq!(view.routing_reason.as_deref(), Some("queue.held"));
        assert_eq!(
            view.refused.get("sendQueuedNow").map(String::as_str),
            Some("guard.queuePaused")
        );
        assert!(!view.refused.contains_key("queueEdit"));
        assert!(view.followup_guide);

        // The {view} of a queue answer is the same object one level in.
        let answer = json!({
            "ack": { "status": "accepted" },
            "view": {
                "queue": { "items": [], "autoDrain": true },
                "inputRouting": { "mode": "startNow" }
            }
        });
        let view = parse_queue_view(&answer);
        assert!(view.items.is_empty());
        assert!(view.auto_drain);
        assert_eq!(view.routing, Some(InputRouting::StartNow));
        assert!(!view.followup_guide);

        // Anything else reads as a free queue.
        assert_eq!(parse_queue_view(&json!("nope")), ServerQueueView::default());
        assert_eq!(parse_queue_view(&Value::Null), ServerQueueView::default());
    }

    #[test]
    fn a_queue_view_is_stored_wholesale_and_an_unchanged_one_is_a_no_op() {
        let mut core = connected_core();
        let view = queue_view("sess_1", "enqueue", &["q_1", "q_2"]);
        assert!(core.on_queue_view(2000, "sess_1", &view));
        let item_ids = |core: &SessionCore| {
            core.server_queues["sess_1"]
                .items
                .iter()
                .map(|i| i.queue_item_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(item_ids(&core), vec!["q_1", "q_2"]);

        // Upstream re-sends the whole view on every control patch while a
        // turn runs: an identical one changes nothing.
        assert!(!core.on_queue_view(2001, "sess_1", &view));

        // A `_zcode/queue/get` or `_zcode/queue/*` answer wraps the same view.
        core.on_queue_result(
            2002,
            "sess_1",
            &json!({
                "ack": { "status": "accepted" },
                "view": queue_view("sess_1", "enqueue", &["q_2"])
            }),
        );
        assert_eq!(item_ids(&core), vec!["q_2"]);
        core.on_queue_result(2003, "sess_1", &json!({ "ack": { "status": "noop" } }));
        assert_eq!(
            item_ids(&core),
            vec!["q_2"],
            "an answer without a view changes nothing"
        );

        // Another session's view is stored under its own key.
        core.on_queue_view(2004, "sess_2", &queue_view("sess_2", "choice", &["q_9"]));
        assert_eq!(core.routing_of("sess_2"), InputRouting::Choice);
        assert_eq!(core.routing_of("sess_1"), InputRouting::Enqueue);
        assert_eq!(
            core.routing_of("sess_3"),
            InputRouting::StartNow,
            "an unknown queue reads as a free session"
        );
    }

    #[test]
    fn force_send_promotes_the_server_queue_head_when_nothing_is_parked() {
        let mut core = connected_core();

        // Nothing queued anywhere.
        assert_eq!(
            core.force_send_pending(2000, None),
            ForceSendOutcome::Refused(ForceSendRefusal::EmptyQueue)
        );

        // The server queue's first item at rest is promoted through upstream.
        core.on_queue_view(2001, "sess_1", &queue_view("sess_1", "startNow", &["q_1"]));
        assert_eq!(
            core.force_send_pending(2010, None),
            ForceSendOutcome::Promoted
        );
        assert!(matches!(
            core.take_wire().as_slice(),
            [WireRequest::QueueCommand { session_id, method, params }]
                if session_id == "sess_1"
                    && method == "_zcode/queue/sendNow"
                    && *params == json!({ "queueItemId": "q_1" })
        ));

        // Upstream refusing the action is its own refusal — the item still
        // waits…
        let mut refused = queue_view("sess_1", "startNow", &["q_1"]);
        refused["availability"] =
            json!({ "sendQueuedNow": { "allowed": false, "reasonCode": "guard.x" } });
        core.on_queue_view(2020, "sess_1", &refused);
        assert_eq!(
            core.force_send_pending(2021, None),
            ForceSendOutcome::Refused(ForceSendRefusal::SendNowRefused)
        );

        // …while an item on its way into a turn and one frozen for an editor
        // leave nothing to send.
        let mut view = queue_view("sess_1", "startNow", &["q_1", "q_2"]);
        view["queue"]["items"][0]["dispatch"]["state"] = json!("reserved");
        view["queue"]["items"][1]["editLock"] = json!({ "editorId": "e", "clientId": "c" });
        core.on_queue_view(2030, "sess_1", &view);
        assert_eq!(
            core.force_send_pending(2031, None),
            ForceSendOutcome::Refused(ForceSendRefusal::EmptyQueue)
        );

        // A parked draft of ours still goes first.
        view["queue"]["items"][0]["dispatch"]["state"] = json!("queued");
        core.on_queue_view(2040, "sess_1", &view);
        park(&mut core, 2041, "mine");
        assert_eq!(core.force_send_pending(2042, None), ForceSendOutcome::Sent);
        assert!(matches!(
            core.take_wire().as_slice(),
            [WireRequest::Prompt(p)] if prompt_text(p).contains("mine")
        ));
    }

    /// Upstream refusing the send-now is not an empty queue: the relay's
    /// queue puts nothing before a running turn (`guard.queuePromotionBusy`)
    /// while the item keeps waiting. Read as `EmptyQueue` the notice claimed
    /// "the message already went out" (observed 2026-12-09).
    #[test]
    fn a_send_now_upstream_refuses_is_not_an_empty_queue() {
        let mut core = connected_core();
        running(&mut core, 2000, "sess_1");
        let mut view = queue_view("sess_1", "enqueue", &["q_1"]);
        view["availability"] = json!({
            "queueEdit": { "allowed": false, "reasonCode": "queue.actionUnsupported" },
            "sendQueuedNow": { "allowed": false, "reasonCode": "guard.queuePromotionBusy" },
        });
        core.on_queue_view(2001, "sess_1", &view);

        let outcome = core.force_send_pending(2010, None);
        assert_eq!(
            outcome,
            ForceSendOutcome::Refused(ForceSendRefusal::SendNowRefused),
            "the queue holds a waiting item: upstream refused the send-now"
        );
    }

    #[test]
    fn queue_commands_ride_the_wire_unless_upstream_refuses_the_action() {
        let mut core = connected_core();
        core.on_queue_view(2000, "sess_1", &queue_view("sess_1", "startNow", &["q_1"]));
        assert_eq!(
            core.queue_item_text("sess_1", "q_1").as_deref(),
            Some("queued q_1")
        );
        assert_eq!(core.queue_item_text("sess_1", "q_404"), None);

        assert!(core.queue_send_now("sess_1", "q_1"));
        assert!(core.queue_delete("sess_1", "q_1"));
        let wire = core.take_wire();
        let commands: Vec<(String, Value)> = wire
            .iter()
            .filter_map(|w| match w {
                WireRequest::QueueCommand {
                    session_id,
                    method,
                    params,
                } if session_id == "sess_1" => Some((method.clone(), params.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            commands,
            vec![
                (
                    "_zcode/queue/sendNow".to_owned(),
                    json!({ "queueItemId": "q_1" })
                ),
                (
                    "_zcode/queue/delete".to_owned(),
                    json!({ "queueItemId": "q_1" })
                ),
            ]
        );
        assert_eq!(wire.len(), 2);

        // A queued /compact is a label, not editable text.
        core.on_queue_view(
            2010,
            "sess_1",
            &json!({
                "queue": { "items": [
                    { "queueItemId": "q_c", "kind": "compact", "text": "/compact",
                      "dispatch": { "state": "queued" } }
                ], "autoDrain": true },
                "inputRouting": { "mode": "startNow" }
            }),
        );
        assert_eq!(core.queue_item_text("sess_1", "q_c"), None);

        // The action availability gates the command before it is sent.
        let mut view = queue_view("sess_1", "startNow", &["q_1"]);
        view["availability"] = json!({
            "sendQueuedNow": { "allowed": false, "reasonCode": "guard.queuePaused" },
            "queueEdit": { "allowed": false, "reasonCode": "guard.locked" }
        });
        core.on_queue_view(2020, "sess_1", &view);
        assert!(!core.queue_send_now("sess_1", "q_1"));
        assert!(!core.queue_delete("sess_1", "q_1"));

        // Disconnected: nothing goes out.
        core.on_queue_view(2030, "sess_1", &queue_view("sess_1", "startNow", &["q_1"]));
        core.conn_open = false;
        assert!(!core.queue_send_now("sess_1", "q_1"));
        assert!(!core.queue_delete("sess_1", "q_1"));
        assert!(core.outbox.is_empty());
    }

    #[test]
    fn queue_failures_name_the_reason_or_stay_silent_for_a_dead_link() {
        let mut core = connected_core();
        core.on_queue_view(2000, "sess_1", &queue_view("sess_1", "startNow", &["q_1"]));
        core.queue_send_now("sess_1", "q_1");
        let _ = core.take_wire();

        // Upstream's rejection (another client moved the queue under the
        // command): re-read the view, name the reason code.
        assert_eq!(
            core.on_queue_failed(
                "sess_1",
                &err_with(
                    "stale",
                    json!({ "type": "zcode_command_rejected", "reasonCode": "fault.command.stale" })
                )
            ),
            QueueFailure::Refused(Some("fault.command.stale".to_owned()))
        );
        assert_eq!(expect_queue_get(&mut core), "sess_1");

        // A bridge failure without a reason code is still a refusal.
        assert_eq!(
            core.on_queue_failed(
                "sess_1",
                &err("the session's conversation state is not known yet")
            ),
            QueueFailure::Refused(None)
        );
        assert_eq!(expect_queue_get(&mut core), "sess_1");

        // A request that died with its connection says nothing.
        assert_eq!(
            core.on_queue_failed("sess_1", &err("connection closed")),
            QueueFailure::Transport
        );
        assert!(core.outbox.is_empty());
    }

    #[test]
    fn extended_queue_commands_carry_upstream_params_and_respect_availability() {
        let mut core = connected_core();
        core.on_queue_view(
            2000,
            "sess_1",
            &queue_view("sess_1", "startNow", &["q_1", "q_2", "q_3"]),
        );
        let commands = |core: &mut SessionCore| -> Vec<(String, Value)> {
            core.take_wire()
                .into_iter()
                .filter_map(|w| match w {
                    WireRequest::QueueCommand {
                        session_id,
                        method,
                        params,
                    } if session_id == "sess_1" => Some((method, params)),
                    _ => None,
                })
                .collect()
        };

        // Reorder: moving q_2 earlier targets q_1; moving q_1 later targets q_3;
        // moving q_2 later targets the tail (null).
        assert!(core.queue_reorder("sess_1", "q_2", -1));
        assert!(core.queue_reorder("sess_1", "q_1", 1));
        assert!(core.queue_reorder("sess_1", "q_2", 1));
        assert_eq!(
            commands(&mut core),
            vec![
                (
                    "_zcode/queue/reorder".to_owned(),
                    json!({ "queueItemId": "q_2", "beforeQueueItemId": "q_1" }),
                ),
                (
                    "_zcode/queue/reorder".to_owned(),
                    json!({ "queueItemId": "q_1", "beforeQueueItemId": "q_3" }),
                ),
                (
                    "_zcode/queue/reorder".to_owned(),
                    json!({ "queueItemId": "q_2", "beforeQueueItemId": Value::Null }),
                ),
            ]
        );
        // Edge or unknown items emit nothing.
        assert!(!core.queue_reorder("sess_1", "q_1", -1));
        assert!(!core.queue_reorder("sess_1", "q_3", 1));
        assert!(!core.queue_reorder("sess_1", "q_404", -1));
        assert!(core.outbox.is_empty());

        // Session-wide settings + applyConfig + in-place edit lock lifecycle.
        assert!(core.queue_set_auto_drain("sess_1", false));
        assert!(core.queue_set_followup_mode("sess_1", true));
        assert!(core.queue_apply_config(
            "sess_1",
            &["q_1".to_owned()],
            Some(json!({ "providerId": "p", "modelId": "m" })),
            Some("plan"),
        ));
        assert!(core.queue_lock_edit("sess_1", "q_1", "editor-a"));
        assert!(core.queue_edit_in_place("sess_1", "q_1", "rewritten", "editor-a"));
        assert!(core.queue_release_edit("sess_1", "q_1"));
        assert_eq!(
            commands(&mut core),
            vec![
                (
                    "_zcode/queue/setAutoDrain".to_owned(),
                    json!({ "autoDrain": false }),
                ),
                (
                    "_zcode/queue/setMode".to_owned(),
                    json!({ "mode": "guide" }),
                ),
                (
                    "_zcode/queue/applyConfig".to_owned(),
                    json!({
                        "queueItemIds": ["q_1"],
                        "modelSelection": { "providerId": "p", "modelId": "m" },
                        "mode": "plan",
                    }),
                ),
                (
                    "_zcode/queue/lockEdit".to_owned(),
                    json!({ "queueItemId": "q_1", "editorId": "editor-a" }),
                ),
                (
                    "_zcode/queue/edit".to_owned(),
                    json!({
                        "queueItemId": "q_1",
                        "newText": "rewritten",
                        "editorId": "editor-a",
                    }),
                ),
                (
                    "_zcode/queue/releaseEdit".to_owned(),
                    json!({ "queueItemId": "q_1" }),
                ),
            ]
        );

        // Availability refuses setFollowupMode and queueEdit while still
        // letting setAutoDrain / releaseEdit through.
        let mut view = queue_view("sess_1", "startNow", &["q_1"]);
        view["availability"] = json!({
            "setFollowupMode": { "allowed": false, "reasonCode": "guard.modeLocked" },
            "queueEdit": { "allowed": false, "reasonCode": "guard.locked" },
        });
        core.on_queue_view(2010, "sess_1", &view);
        assert!(!core.queue_set_followup_mode("sess_1", false));
        assert!(!core.queue_lock_edit("sess_1", "q_1", "editor-a"));
        assert!(!core.queue_edit_in_place("sess_1", "q_1", "x", "editor-a"));
        assert!(core.queue_set_auto_drain("sess_1", true));
        assert!(core.queue_release_edit("sess_1", "q_1"));
        assert_eq!(commands(&mut core).len(), 2);
    }

    #[test]
    fn held_queue_disposition_and_stale_confirmation_round_trip() {
        let mut core = connected_core();
        core.on_queue_view(
            2000,
            "sess_1",
            &queue_view("sess_1", "choice", &["q_a", "q_b"]),
        );
        assert_eq!(
            core.held_queue_item_ids("sess_1"),
            vec!["q_a".to_owned(), "q_b".to_owned()]
        );

        // Sending with a disposition puts both `_meta.zcode` hints on the wire.
        let draft = PromptDraft {
            text: "send now".to_owned(),
            images: vec![],
        };
        assert!(core.send_prompt_with_held_disposition(
            2010,
            draft,
            HeldQueueDisposition::ClearQueueAndSend,
            vec!["q_a".to_owned(), "q_b".to_owned()],
        ));
        let req = find_prompt(&mut core);
        assert_eq!(
            req.params().pointer("/_meta/zcode/heldQueueDisposition"),
            Some(&json!("clearQueueAndSend"))
        );
        assert_eq!(
            req.params()
                .pointer("/_meta/zcode/expectedHeldQueueItemIds"),
            Some(&json!(["q_a", "q_b"]))
        );

        // A stale confirmation maps to PromptFailure::HeldStale.
        assert_eq!(
            core.on_prompt_failed(
                Some(&req),
                &err_with(
                    "held queue moved",
                    json!({ "reasonCode": "guard.heldQueueConfirmationStale" }),
                ),
            ),
            Some(PromptFailure::HeldStale)
        );
        let recovered = core.take_first_pending("sess_1").expect("draft recovered");
        assert_eq!(recovered.text, "send now");
    }

    #[test]
    fn a_settled_attach_rereads_the_server_queue() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.98.0"));
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        assert!(
            core.outbox.is_empty(),
            "nothing is read while the replay streams"
        );
        core.on_update(
            1000,
            "sess_1",
            text_update("agent_message_chunk", Some("m_1"), "hello"),
            None,
        );
        core.on_load_result(
            1001,
            &req,
            &resume_result(json!({ "cursor": "c0", "hasMore": true, "totalMessages": 41 })),
        );
        assert_eq!(expect_queue_get(&mut core), "sess_1");

        // The view lands.
        core.on_queue_view(1002, "sess_1", &queue_view("sess_1", "enqueue", &["q_1"]));
        assert_eq!(core.routing_of("sess_1"), InputRouting::Enqueue);

        // An unchanged reconcile re-reads it too: the queue moves while the
        // session is away, and a topic subscribed earlier pushes nothing.
        core.load_session("sess_1");
        let req0 = expect_load(&mut core);
        assert_eq!(req0.limit, 0);
        core.on_load_result(
            1100,
            &req0,
            &resume_result(json!({ "lastMessageId": "m_1", "totalMessages": 41 })),
        );
        assert_eq!(expect_queue_get(&mut core), "sess_1");
        assert!(!core.loading_session);
    }

    /// A V2 attach learns the slash commands ONLY from the answer (the face
    /// sends no `available_commands_update`): every branch that settles a
    /// session adopts them, a re-attach keeps the menu while reconciling, and
    /// another session's list never leaks across a switch.
    #[test]
    fn every_attach_answer_restores_the_slash_commands() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.100.1"));
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        assert!(
            core.available_commands.is_empty(),
            "nothing before the answer"
        );
        core.on_update(
            1000,
            "sess_1",
            text_update("agent_message_chunk", Some("m_1"), "hello"),
            None,
        );
        let mut tail =
            resume_result(json!({ "cursor": "c0", "hasMore": false, "totalMessages": 1 }));
        tail["availableCommands"] = json!([
            { "name": "compact", "description": "Compress conversation context" },
            { "description": "no name — dropped" },
        ]);
        core.on_load_result(1001, &req, &tail);
        let names: Vec<&str> = core
            .available_commands
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["compact"]);
        let _ = expect_queue_get(&mut core);

        // A same-session re-attach keeps the menu while the reconcile flies…
        core.load_session("sess_1");
        let req0 = expect_load(&mut core);
        assert_eq!(req0.limit, 0);
        assert_eq!(
            core.available_commands.len(),
            1,
            "the menu survives a re-attach"
        );

        // …and the unchanged reconcile adopts the answer's list.
        let mut meta_only = resume_result(json!({ "lastMessageId": "m_1", "totalMessages": 1 }));
        meta_only["availableCommands"] = json!([{ "name": "mcp" }]);
        core.on_load_result(1100, &req0, &meta_only);
        assert_eq!(core.available_commands[0].name, "mcp");
        let _ = expect_queue_get(&mut core);

        // A history-moved reconcile chains the full tail replay, whose answer
        // owns the list from there.
        core.load_session("sess_1");
        let req0b = expect_load(&mut core);
        let mut moved = resume_result(json!({ "lastMessageId": "m_2", "totalMessages": 3 }));
        moved["availableCommands"] = json!([{ "name": "goal" }]);
        core.on_load_result(1200, &req0b, &moved);
        let req1 = expect_load(&mut core);
        assert_eq!(req1.limit, REPLAY_TAIL_LIMIT);
        assert_eq!(
            core.available_commands[0].name, "mcp",
            "the painted list stays until the tail lands"
        );
        let mut tail2 =
            resume_result(json!({ "cursor": "c1", "hasMore": false, "totalMessages": 3 }));
        tail2["availableCommands"] = json!([{ "name": "quota" }]);
        core.on_load_result(1300, &req1, &tail2);
        assert_eq!(core.available_commands[0].name, "quota");
        let _ = expect_queue_get(&mut core);

        // Another session's commands never carry across the switch.
        core.load_session("sess_2");
        assert!(core.available_commands.is_empty());
        let _ = expect_load(&mut core);
    }

    /// An idle snapshot that reports a failure (`stopReason: "error"` +
    /// `error.message`) hands the runtime its reason exactly once per
    /// distinct message: a re-attach replays the same snapshot, and a banner
    /// the user dismissed must not come back with it. A new turn retires it.
    #[test]
    fn a_failed_turn_snapshot_raises_its_reason_once() {
        let mut core = connected_core();
        running(&mut core, 1000, "sess_1");
        let failed = StateInfo {
            stop_reason: Some("error".to_owned()),
            error: Some("provider refused".to_owned()),
            ..StateInfo::default()
        };
        core.on_state_update(1500, "sess_1", false, Some(&failed));
        assert_eq!(
            core.take_turn_error("sess_1").as_deref(),
            Some("provider refused")
        );
        assert_eq!(core.take_turn_error("sess_1"), None, "raised once");

        // The reconnect opens with the standard running loading marker
        // followed by the same failed idle snapshot: loading must NOT clear
        // `turn_errors` or re-raise the already dismissed failure.
        let loading = StateInfo {
            loading: Some(json!({ "stage": "resume" })),
            ..StateInfo::default()
        };
        core.on_state_update(1550, "sess_1", true, Some(&loading));
        core.on_state_update(1600, "sess_1", false, Some(&failed));
        assert_eq!(
            core.take_turn_error("sess_1"),
            None,
            "not re-raised after loading"
        );

        // A new turn, then a different failure: raised again.
        running(&mut core, 2000, "sess_1");
        let other = StateInfo {
            stop_reason: Some("error".to_owned()),
            error: Some("context exceeded".to_owned()),
            ..StateInfo::default()
        };
        core.on_state_update(2500, "sess_1", false, Some(&other));
        assert_eq!(
            core.take_turn_error("sess_1").as_deref(),
            Some("context exceeded")
        );

        // `stopReason: "error"` with an empty/missing error falls back to
        // `"turn failed"` instead of dropping the failure silently.
        running(&mut core, 2700, "sess_1");
        let bare = StateInfo {
            stop_reason: Some("error".to_owned()),
            error: None,
            ..StateInfo::default()
        };
        core.on_state_update(2800, "sess_1", false, Some(&bare));
        assert_eq!(
            core.take_turn_error("sess_1").as_deref(),
            Some("turn failed")
        );

        // A plain idle end raises nothing.
        running(&mut core, 3000, "sess_1");
        idle_with(&mut core, 3500, "sess_1", json!({}), 1.0, None);
        assert_eq!(core.take_turn_error("sess_1"), None);
    }

    /// A live V2 `state_update { state: "running" }` arriving during a resume
    /// outranks stale `replayMeta.turnActive: false` — forcing a tail replay
    /// instead of taking the `unchanged` shortcut and keeping `is_running`.
    #[test]
    fn v2_running_state_update_outranks_stale_turn_active_and_forces_replay() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.100.3"));
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        core.on_update(
            1000,
            "sess_1",
            text_update("agent_message_chunk", Some("m_1"), "done"),
            None,
        );
        idle(&mut core, 1001, "sess_1");
        land(
            &mut core,
            1001,
            &req,
            resume_result(
                json!({ "lastMessageId": "m_1", "totalMessages": 1, "turnActive": false }),
            ),
        );
        assert!(!core.is_running);

        // Re-attach while a compaction/turn is active: bridge sends
        // loading marker then `state: "running"` before the limit-0 answer
        // with stale `turnActive: false`.
        core.load_session("sess_1");
        let req0 = expect_load(&mut core);
        assert_eq!(req0.limit, 0);
        let loading = StateInfo {
            loading: Some(json!({ "stage": "resume" })),
            ..StateInfo::default()
        };
        core.on_state_update(2000, "sess_1", true, Some(&loading));
        running(&mut core, 2001, "sess_1");
        land(
            &mut core,
            2002,
            &req0,
            resume_result(
                json!({ "lastMessageId": "m_1", "totalMessages": 1, "turnActive": false }),
            ),
        );
        // Must NOT take the unchanged shortcut: a tail replay is chained.
        let req_tail = expect_load(&mut core);
        assert_eq!(req_tail.limit, REPLAY_TAIL_LIMIT);
        core.on_update(
            2003,
            "sess_1",
            text_update("agent_message_chunk", Some("m_2"), "working"),
            None,
        );
        running(&mut core, 2004, "sess_1");
        land(
            &mut core,
            2005,
            &req_tail,
            resume_result(
                json!({ "lastMessageId": "m_2", "totalMessages": 2, "turnActive": false }),
            ),
        );
        assert!(!core.loading_session);
        assert!(
            core.is_running,
            "live state_update running beats turnActive:false"
        );
        assert!(core.session_states["sess_1"].running);
    }

    /// An incomplete cached assistant tail (in-progress tool card) must not
    /// take the `unchanged` shortcut even when `lastMessageId` matches.
    #[test]
    fn incomplete_assistant_tail_forces_replay_on_reconcile() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.100.3"));
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        core.on_update(
            1000,
            "sess_1",
            text_update("agent_message_chunk", Some("m_1"), "running tool"),
            None,
        );
        core.on_update(
            1001,
            "sess_1",
            SessionUpdate::with_rest(
                "tool_call_update",
                serde_json::Map::from_iter([
                    ("toolCallId".to_owned(), json!("tc_1")),
                    ("title".to_owned(), json!("Bash")),
                    ("status".to_owned(), json!("in_progress")),
                ]),
            ),
            None,
        );
        idle(&mut core, 1002, "sess_1");
        land(
            &mut core,
            1002,
            &req,
            resume_result(
                json!({ "lastMessageId": "m_1", "totalMessages": 1, "turnActive": false }),
            ),
        );

        // Re-entry with identical lastMessageId and idle state: must chain a
        // tail replay so the completed tool card replaces the in_progress one.
        core.load_session("sess_1");
        let req0 = expect_load(&mut core);
        assert_eq!(req0.limit, 0);
        idle(&mut core, 1100, "sess_1");
        land(
            &mut core,
            1101,
            &req0,
            resume_result(
                json!({ "lastMessageId": "m_1", "totalMessages": 1, "turnActive": false }),
            ),
        );
        let req_tail = expect_load(&mut core);
        assert_eq!(req_tail.limit, REPLAY_TAIL_LIMIT);
    }

    /// A permission request whose subject card never reached the transcript
    /// (the ask was re-delivered after a reconnect) folds the request's own
    /// view of the call in as a pending card — once; a card the stream
    /// already built, another session, and a transcript under replay are
    /// left alone (ports of tests/permission-fold.test.ts).
    #[test]
    fn a_permission_subject_without_its_card_is_folded_in() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.100.1"));
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        assert_eq!(req.limit, REPLAY_TAIL_LIMIT);
        // Still replaying: the held updates build the card after.
        assert!(!core.fold_permission_tool_call(
            1000,
            "sess_1",
            &json!({ "toolCallId": "tc_1", "title": "Bash", "kind": "execute" })
        ));
        core.on_load_result(
            1001,
            &req,
            &resume_result(json!({ "cursor": "c0", "hasMore": false, "totalMessages": 0 })),
        );
        let _ = expect_queue_get(&mut core);

        // Another session's ask never touches this transcript.
        assert!(!core.fold_permission_tool_call(
            1002,
            "sess_other",
            &json!({ "toolCallId": "tc_x", "title": "Bash" })
        ));

        // The missing card: folded in as pending, with its raw input.
        assert!(core.fold_permission_tool_call(
            1003,
            "sess_1",
            &json!({
                "toolCallId": "tc_1",
                "title": "Bash: npm install",
                "kind": "execute",
                "rawInput": { "command": "npm install" },
            })
        ));
        let (mi, pi) = find_tool_call_part_index(&core.messages, "tc_1").expect("the folded card");
        let ChatPart::ToolCall(card) = &core.messages[mi].parts[pi] else {
            panic!("a tool card");
        };
        assert_eq!(card.status, "pending");
        assert_eq!(card.tool_name, "Bash: npm install");
        assert!(card
            .raw_input
            .as_deref()
            .is_some_and(|r| r.contains("npm install")));

        // The live card exists now: a second ask for it is the live path's.
        assert!(!core.fold_permission_tool_call(
            1004,
            "sess_1",
            &json!({ "toolCallId": "tc_1", "title": "Bash: npm install" })
        ));
        assert_eq!(core.messages.len(), 1, "no duplicate card");

        // No id, or a non-object subject: nothing to fold.
        assert!(!core.fold_permission_tool_call(1005, "sess_1", &json!({ "title": "Bash" })));
        assert!(!core.fold_permission_tool_call(1005, "sess_1", &json!("tc_9")));
    }

    #[test]
    fn a_new_session_resets_the_view_and_rereads_its_queue() {
        let mut core = connected_core();
        running(&mut core, 2000, "sess_1");
        core.on_update(
            2001,
            "sess_1",
            text_update("agent_message_chunk", Some("m_1"), "half"),
            None,
        );
        core.on_queue_view(2002, "sess_1", &queue_view("sess_1", "enqueue", &["q_1"]));
        core.on_update(2002, "sess_1", rewind_cursor_update("m_1"), None);
        assert!(core.edit_user_message("before:m_1", "edited"));
        let _ = core.take_wire();

        core.on_new_session(&SessionAttachInfo {
            session_id: Some("sess_2".to_owned()),
            config_options: vec![serde_json::from_value(json!({
                "configId": "mode", "category": "mode", "currentValue": "build"
            }))
            .unwrap()],
            current_mode_id: Some("build".to_owned()),
            replay: None,
            available_commands: vec![SlashCommand {
                name: "fork".to_owned(),
                description: None,
                input: None,
            }],
        });
        assert_eq!(core.active_session_id.as_deref(), Some("sess_2"));
        assert!(core.messages.is_empty());
        // The fresh session's slash menu comes from its own answer.
        assert_eq!(core.available_commands[0].name, "fork");
        assert!(!core.is_running && !core.loading_session && !core.local_prompt_active);
        assert!(core.rewind_mark.is_none());
        assert!(core.rewind_cursor.is_none());
        assert!(core.pending_rewind.is_none());
        assert!(
            core.update_queue.is_empty(),
            "the old session's batch is dropped"
        );
        assert_eq!(core.current_mode_id.as_deref(), Some("build"));
        assert_eq!(expect_queue_get(&mut core), "sess_2");
    }

    // ---- tests/cache-snapshot-race.test.ts ----

    #[test]
    fn a_queued_tail_chunk_when_the_resume_answer_lands_still_reaches_the_cache() {
        // First attach: full tail replay, held. EARLY flushes through the
        // coalescer; FINAL is queued and the answer lands immediately after —
        // inside FINAL's coalescing window.
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.44.1"));
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        assert_eq!(req.limit, REPLAY_TAIL_LIMIT);
        core.on_update(
            1000,
            "sess_1",
            text_update("agent_message_chunk", Some("m_EARLY"), "EARLY"),
            None,
        );
        core.flush_update_batch(1100); // EARLY past its flush tick
        assert!(idx_of(&core, "EARLY").is_some());
        core.on_update(
            1200,
            "sess_1",
            text_update("agent_message_chunk", Some("m_FINAL"), "FINAL"),
            None,
        ); // still queued when the answer resolves
        land(
            &mut core,
            1201,
            &req,
            resume_result(json!({ "cursor": "c0", "hasMore": false, "totalMessages": 2 })),
        );
        assert!(!core.loading_session);

        // The live core applied FINAL through flush_pending's batch-first
        // seam...
        assert!(idx_of(&core, "FINAL").is_some());
        // ...and the cache (what a wake-reconnect paints) must agree with it.
        let cached = core.read_cache("sess_1").expect("snapshot cached");
        assert!(cached
            .messages
            .iter()
            .any(|m| serde_json::to_string(&m.parts).unwrap().contains("FINAL")));
        assert_eq!(cached.total_messages, Some(2));

        // Wake-reconnect shape: cache paint + metadata-only reconcile that
        // reports the SAME tail id — the painted view must still show FINAL.
        core.load_session("sess_1");
        assert!(core.loading_session);
        assert!(idx_of(&core, "FINAL").is_some()); // painted from the cache
        let req0 = expect_load(&mut core);
        assert_eq!(req0.limit, 0);
        land(
            &mut core,
            1300,
            &req0,
            resume_result(
                json!({ "lastMessageId": "m_FINAL", "hasMore": false, "totalMessages": 2 }),
            ),
        );
        assert!(!core.loading_session);
        assert!(idx_of(&core, "FINAL").is_some());
        assert!(core.take_wire().is_empty()); // no tail replay was sent
    }

    // ---- tests/session-cache.test.ts ----

    #[test]
    fn cache_hit_paints_reconciles_metadata_only_moved_history_replays_and_survives_close() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.44.1"));

        // First attach: a full tail replay (limit 30) with one replayed
        // message.
        core.load_session("sess_1");
        let req30 = expect_load(&mut core);
        assert_eq!(req30.limit, REPLAY_TAIL_LIMIT);
        core.on_update(
            1000,
            "sess_1",
            text_update("agent_message_chunk", Some("m_SEED"), "SEED"),
            None,
        );
        land(
            &mut core,
            1001,
            &req30,
            resume_result(json!({ "cursor": "c0", "hasMore": true, "totalMessages": 99 })),
        );
        assert!(!core.loading_session);
        assert!(idx_of(&core, "SEED").is_some());

        // Wake-reconnect re-attach: the cached snapshot paints
        // synchronously...
        core.load_session("sess_1");
        assert!(core.loading_session);
        assert!(idx_of(&core, "SEED").is_some());
        let req0 = expect_load(&mut core);
        // ...then a metadata-only reconcile (limit 0) confirms nothing
        // changed, and re-sends the option list (the mode rides in it on V2).
        assert_eq!(req0.limit, 0);
        land(
            &mut core,
            1100,
            &req0,
            json!({
                "_meta": { "zcode": { "replayMeta": {
                    "cursor": "end", "hasMore": true, "totalMessages": 99, "lastMessageId": "m_SEED"
                } } },
                "configOptions": [ { "configId": "mode", "category": "mode", "currentValue": "code" } ],
            }),
        );
        assert!(!core.loading_session);
        assert!(idx_of(&core, "SEED").is_some()); // zero replay: painted messages kept
        assert_eq!(core.total_messages, Some(99));
        assert_eq!(core.current_mode_id.as_deref(), Some("code"));
        assert!(core.take_wire().is_empty()); // no tail replay was sent

        // History moved while away: the painted snapshot is dropped and the
        // tail replays the traditional way.
        core.load_session("sess_1");
        let req0b = expect_load(&mut core);
        land(
            &mut core,
            1200,
            &req0b,
            resume_result(
                json!({ "cursor": "end", "hasMore": true, "totalMessages": 100, "lastMessageId": "m_OTHER" }),
            ),
        );
        let req30b = expect_load(&mut core);
        assert_eq!(req30b.limit, REPLAY_TAIL_LIMIT);
        assert!(core.messages.is_empty()); // painted cache dropped
        core.on_update(
            1300,
            "sess_1",
            text_update("agent_message_chunk", Some("m_NEW"), "NEW"),
            None,
        );
        land(
            &mut core,
            1301,
            &req30b,
            resume_result(json!({ "cursor": "c1", "hasMore": false, "totalMessages": 100 })),
        );
        assert!(!core.loading_session);
        assert!(idx_of(&core, "NEW").is_some());
        assert!(idx_of(&core, "SEED").is_none()); // replaced by the fresh replay
        assert_eq!(core.total_messages, Some(100));
        // The replay's (empty) option list replaced the reconciled one.
        assert_eq!(core.current_mode_id, None);

        // closeSession leaves the session view but keeps the cache:
        // re-opening paints immediately and reconciles metadata-only again.
        core.close_session();
        assert!(core.messages.is_empty());
        assert!(core.active_session_id.is_none());
        core.load_session("sess_1");
        assert!(idx_of(&core, "NEW").is_some()); // painted before any response
        let req0c = expect_load(&mut core);
        assert_eq!(req0c.limit, 0);
        land(
            &mut core,
            1400,
            &req0c,
            resume_result(
                json!({ "lastMessageId": "m_NEW", "hasMore": false, "totalMessages": 100 }),
            ),
        );
        assert!(!core.loading_session);
    }

    /// The AUTO intent (the reconnect re-attach) rides the whole cache-
    /// reconcile flow: the follow-up tail replay a moved history triggers
    /// inherits it — its answer carries the close disclosure too. A
    /// human-picked session's loads never carry it (the wire default).
    #[test]
    fn load_intent_rides_the_reconcile_tail_replay() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.44.1"));

        // Seed the cache with one replayed message.
        core.load_session("sess_1");
        let req30 = expect_load(&mut core);
        assert_eq!(req30.intent, LoadIntent::User, "a picked session is user");
        core.on_update(
            1000,
            "sess_1",
            text_update("agent_message_chunk", Some("m_SEED"), "SEED"),
            None,
        );
        land(
            &mut core,
            1001,
            &req30,
            resume_result(json!({ "cursor": "c0", "hasMore": true, "totalMessages": 9 })),
        );

        // Wake-reconnect re-attach (auto): the reconcile is auto, and the
        // tail replay the moved history triggers inherits it.
        core.load_session_as("sess_1", LoadIntent::Auto);
        let req0 = expect_load(&mut core);
        assert_eq!(req0.limit, 0);
        assert_eq!(req0.intent, LoadIntent::Auto);
        land(
            &mut core,
            1100,
            &req0,
            resume_result(json!({ "cursor": "end", "hasMore": true, "totalMessages": 10 })),
        );
        let req30b = expect_load(&mut core);
        assert_eq!(req30b.limit, REPLAY_TAIL_LIMIT);
        assert_eq!(
            req30b.intent,
            LoadIntent::Auto,
            "the tail replay stays auto"
        );
    }

    #[test]
    fn cache_is_lru_bounded_the_oldest_session_falls_back_to_a_full_replay() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.44.1"));
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        land(
            &mut core,
            1000,
            &req,
            resume_result(json!({ "cursor": "c", "hasMore": false, "totalMessages": 1 })),
        );

        // Answer every resume synchronously; each attach caches its session.
        for id in ["lr_1", "lr_2", "lr_3", "lr_4", "lr_5", "lr_6"] {
            core.load_session(id);
            let req = expect_load(&mut core);
            land(
                &mut core,
                1100,
                &req,
                resume_result(json!({ "cursor": "c", "hasMore": false, "totalMessages": 1 })),
            );
            assert!(!core.loading_session);
        }
        // Cache now holds sess_1 (oldest) + lr_1..lr_6 = 7 > 6: sess_1 was
        // evicted.
        assert!(core.cache_contains("lr_6"));
        assert!(!core.cache_contains("sess_1"));

        core.load_session("sess_1");
        let req = expect_load(&mut core);
        assert_eq!(req.limit, REPLAY_TAIL_LIMIT); // cache miss
        land(
            &mut core,
            1200,
            &req,
            resume_result(json!({ "cursor": "c", "hasMore": false, "totalMessages": 1 })),
        );
        assert!(!core.loading_session);
    }

    #[test]
    fn a_turn_watched_live_reenters_without_a_full_replay_tail_id_reconcile() {
        // Base: a fresh replay left totalMessages=1, messages empty.
        let mut core = fresh_core_with_replay(resume_result(json!({
            "cursor": "c", "hasMore": false, "totalMessages": 1
        })));

        // A foreign turn runs while we watch: the live chunk lands, the turn
        // ends, and the idle snapshot caches it — with a totalMessages count
        // that still predates the turn.
        running(&mut core, 2000, "sess_1");
        assert!(core.is_running);
        core.on_update(
            2001,
            "sess_1",
            text_update("agent_message_chunk", Some("m_LIVE1"), "LIVE1"),
            None,
        );
        core.flush_update_batch(2100); // the 120ms coalescer fires
        idle(&mut core, 2101, "sess_1");
        assert!(!core.is_running);
        assert!(idx_of(&core, "LIVE1").is_some());

        // Re-entry: the cache paints instantly; the metadata-only reconcile
        // reports the turn's messages (count moved) but the SAME tail id —
        // the id carries the verdict and the unchanged tail must NOT replay
        // from scratch.
        core.load_session("sess_1");
        assert!(idx_of(&core, "LIVE1").is_some()); // painted before any response
        let req0 = expect_load(&mut core);
        assert_eq!(req0.limit, 0);
        land(
            &mut core,
            2200,
            &req0,
            resume_result(json!({
                "cursor": "c", "hasMore": false, "totalMessages": 2, "lastMessageId": "m_LIVE1"
            })),
        );
        assert!(!core.loading_session);
        assert!(idx_of(&core, "LIVE1").is_some()); // kept, not dropped for a replay
        assert!(core.take_wire().is_empty()); // and no full replay was sent

        // Old bridge (no lastMessageId in the meta): the fallback is the
        // count check, and a moved count still forces the traditional full
        // replay.
        core.load_session("sess_1");
        let req0b = expect_load(&mut core);
        assert_eq!(req0b.limit, 0);
        land(
            &mut core,
            2300,
            &req0b,
            resume_result(json!({ "cursor": "c", "hasMore": false, "totalMessages": 3 })),
        );
        let req30 = expect_load(&mut core);
        assert_eq!(req30.limit, REPLAY_TAIL_LIMIT); // full replay
        land(
            &mut core,
            2400,
            &req30,
            resume_result(json!({ "cursor": "c3", "hasMore": false, "totalMessages": 3 })),
        );
        assert!(!core.loading_session);
    }

    #[test]
    fn thought_tailed_turn_reconciles_on_the_raw_thought_id_local_tail_falls_back_to_count() {
        let mut core = fresh_core_with_replay(resume_result(json!({
            "cursor": "c3", "hasMore": false, "totalMessages": 3
        })));

        // Foreign turn ending on a thought: the journal's newest entry — and
        // so the bridge's lastMessageId — is the thought's own
        // `thought_`-prefixed id.
        running(&mut core, 2000, "sess_1");
        core.on_update(
            2001,
            "sess_1",
            text_update("agent_message_chunk", Some("m_t1"), "T1"),
            None,
        );
        core.on_update(
            2002,
            "sess_1",
            text_update("agent_thought_chunk", Some("thought_m_t1"), "TH1"),
            None,
        );
        idle(&mut core, 2100, "sess_1");
        assert!(idx_of(&core, "TH1").is_some());

        // Re-entry: both tails are the RAW thought id — equal ids keep the
        // painted snapshot. (The old prefix-stripping compare mismatched this
        // and forced a full tail replay on every re-entry.)
        core.load_session("sess_1");
        let req0 = expect_load(&mut core);
        assert_eq!(req0.limit, 0);
        land(
            &mut core,
            2200,
            &req0,
            resume_result(json!({
                "cursor": "c", "hasMore": false, "totalMessages": 2, "lastMessageId": "thought_m_t1"
            })),
        );
        assert!(!core.loading_session);
        assert!(idx_of(&core, "TH1").is_some()); // kept, not dropped for a replay
        assert!(core.take_wire().is_empty()); // and no full replay was sent

        // A prompt whose answer named no message id (a bridge-local command)
        // leaves its optimistic bubble on a LOCAL m-counter id that can never
        // match a backend one: the count check decides — an equal count keeps
        // the snapshot, still no replay.
        assert_eq!(core.send_prompt(2300, "/clear", vec![]), SendOutcome::Ran);
        let req_p = find_prompt(&mut core);
        core.on_prompt_result(2310, &req_p, &json!({}));
        idle(&mut core, 2315, "sess_1");
        assert!(!core.is_running);
        assert!(idx_of(&core, "/clear").is_some());

        core.load_session("sess_1");
        let req0b = expect_load(&mut core);
        land(
            &mut core,
            2400,
            &req0b,
            resume_result(
                json!({ "cursor": "c", "hasMore": false, "totalMessages": 3, "lastMessageId": "m_t1" }),
            ),
        );
        assert!(!core.loading_session);
        assert!(idx_of(&core, "/clear").is_some()); // count check carried the verdict
        assert!(core.take_wire().is_empty()); // no full replay

        // ...but a moved count under a local tail still forces the full
        // replay.
        core.load_session("sess_1");
        let req0c = expect_load(&mut core);
        land(
            &mut core,
            2500,
            &req0c,
            resume_result(
                json!({ "cursor": "c", "hasMore": false, "totalMessages": 9, "lastMessageId": "m_t1" }),
            ),
        );
        let req30 = expect_load(&mut core);
        assert_eq!(req30.limit, REPLAY_TAIL_LIMIT);
        land(
            &mut core,
            2600,
            &req30,
            resume_result(json!({ "cursor": "c9", "hasMore": false, "totalMessages": 9 })),
        );
        assert!(!core.loading_session);
    }

    // ---- tests/cache-hit.test.ts ----

    #[test]
    fn the_idle_snapshot_feeds_the_cache_hit_readout_and_a_reload_keeps_it() {
        let mut core = fresh_core_with_replay(resume_result(json!({})));
        assert_eq!(core.cache_hit, None);

        assert_eq!(core.send_prompt(2000, "hi", vec![]), SendOutcome::Ran);
        let req = find_prompt(&mut core);
        core.on_prompt_result(2100, &req, &started("msg_1"));
        assert_eq!(
            core.cache_hit, None,
            "the insertion answer carries no usage"
        );
        // 8000 cached read / 10000 input (cache-inclusive) = 80%.
        idle_with(&mut core, 2200, "sess_1", usage_cached(), 3000.0, None);
        assert_eq!(core.cache_hit, Some(80));

        // Reloading the session (switch away and back) keeps the readout:
        // the turn-end snapshot caches cacheHit, so the title bar does not
        // blank until the next locally-run turn.
        core.load_session("sess_1");
        assert_eq!(core.cache_hit, Some(80)); // painted from the cache
        let req0 = expect_load(&mut core);
        land(
            &mut core,
            2300,
            &req0,
            resume_result(json!({ "lastMessageId": "msg_1", "totalMessages": 1 })),
        );
        assert_eq!(core.cache_hit, Some(80));
    }

    // ---- tests/earlier-page-routing.test.ts ----

    #[test]
    fn live_updates_during_a_page_request_append_only_marked_updates_prepend() {
        let mut core = booted_with_tail("0.44.1", "c0");

        // Seed one live message (applies normally, before any paging).
        core.on_update(
            2000,
            "sess_1",
            text_update("agent_message_chunk", Some("m_SEED"), "SEED"),
            None,
        );
        core.flush_update_batch(2100);
        assert!(idx_of(&core, "SEED").is_some());

        // Fire the page request; it stays in flight until settled.
        core.load_earlier(2200);
        let req = expect_load_earlier(&mut core);
        assert_eq!(req.before, "c0"); // cursor passed back verbatim
        assert_eq!(req.limit, EARLIER_PAGE_LIMIT);

        // In flight: one MARKED page update + one UNMARKED live update. The
        // live one must NOT be captured into the page buffer (the pre-fix
        // gate buffered everything and prepended it on top of the running
        // turn).
        core.on_update(
            2210,
            "sess_1",
            marked(text_update(
                "agent_message_chunk",
                Some("m_OLD-PAGE"),
                "OLD-PAGE",
            )),
            None,
        );
        core.on_update(
            2211,
            "sess_1",
            text_update("agent_message_chunk", Some("m_LIVE-TAIL"), "LIVE-TAIL"),
            None,
        );

        assert_eq!(
            core.on_load_earlier_result(
                2212,
                &json!({ "replayMeta": { "cursor": "c1", "hasMore": false } })
            ),
            EarlierOutcome::Applied(true)
        );
        core.flush_update_batch(2213); // the live update's coalescing window
        assert_eq!(core.replay_cursor.as_deref(), Some("c1"));
        assert!(!core.has_more);
        assert!(!core.loading_earlier);

        let old = idx_of(&core, "OLD-PAGE").expect("page applied");
        let seed = idx_of(&core, "SEED").expect("seed present");
        let live = idx_of(&core, "LIVE-TAIL").expect("live tail present");
        // The page lands on top; the live update stays at the bottom.
        assert!(old < seed);
        assert!(live > seed);
    }

    // ---- tests/earlier-page-fallback.test.ts ----

    #[test]
    fn an_old_bridge_without_markers_buffers_the_whole_window() {
        let mut core = booted_with_tail("0.44.0", "c0");

        core.on_update(
            2000,
            "sess_1",
            text_update("agent_message_chunk", Some("m_SEED"), "SEED"),
            None,
        );
        core.flush_update_batch(2100);

        core.load_earlier(2200);
        let req = expect_load_earlier(&mut core);
        assert_eq!(req.before, "c0");

        // In flight: one MARKED page update + one UNMARKED live update — on
        // a legacy bridge BOTH ride the buffer (the pre-marker behavior).
        core.on_update(
            2210,
            "sess_1",
            marked(text_update(
                "agent_message_chunk",
                Some("m_OLD-PAGE"),
                "OLD-PAGE",
            )),
            None,
        );
        core.on_update(
            2211,
            "sess_1",
            text_update("agent_message_chunk", Some("m_LIVE-TAIL"), "LIVE-TAIL"),
            None,
        );

        assert_eq!(
            core.on_load_earlier_result(
                2212,
                &json!({ "replayMeta": { "cursor": "c1", "hasMore": false } })
            ),
            EarlierOutcome::AwaitingQuiet
        );
        // The collection window survives the answer and settles only after
        // the burst goes quiet.
        assert_eq!(core.poll_earlier_window(2300), EarlierPoll::StillCollecting);
        assert_eq!(core.poll_earlier_window(2812), EarlierPoll::Applied(true));

        let old = idx_of(&core, "OLD-PAGE").expect("page applied");
        let live = idx_of(&core, "LIVE-TAIL").expect("live tail present");
        let seed = idx_of(&core, "SEED").expect("seed present");
        // Fallback: the whole window rode the buffer, so the page prepends
        // and the live update rides it on top of SEED.
        assert!(old < live);
        assert!(live < seed);
    }

    // ---- tests/earlier-late-page.test.ts ----

    #[test]
    fn ordered_pages_still_work_notifications_then_answer() {
        // Marker-capable bridge: pages arrive before the answer.
        let mut core = booted_with_tail("0.44.1", "c_tail");
        core.load_earlier(2000);
        let req = expect_load_earlier(&mut core);
        assert_eq!(req.before, "c_tail");
        for u in page_updates(true) {
            core.on_update(2001, "sess_1", u, None);
        }
        assert_eq!(
            core.on_load_earlier_result(
                2002,
                &json!({ "replayMeta": { "cursor": "c_page", "hasMore": false, "replayedMessages": 2 } })
            ),
            EarlierOutcome::Applied(true)
        );
        assert_eq!(ids(&core), vec!["msg_a", "msg_b", "msg_x", "msg_y"]);
        assert_eq!(core.replay_cursor.as_deref(), Some("c_page"));
        assert!(!core.loading_earlier);

        // Legacy bridge: the same ordered page, unmarked — the window settles
        // after the quiet period and still prepends.
        let mut core = booted_with_tail("0.43.0", "c_tail");
        core.load_earlier(2000);
        let _req = expect_load_earlier(&mut core);
        for u in page_updates(false) {
            core.on_update(2001, "sess_1", u, None);
        }
        assert_eq!(
            core.on_load_earlier_result(
                2002,
                &json!({ "replayMeta": { "cursor": "c_page", "hasMore": false, "replayedMessages": 2 } })
            ),
            EarlierOutcome::AwaitingQuiet
        );
        assert_eq!(core.poll_earlier_window(2603), EarlierPoll::Applied(true));
        assert_eq!(ids(&core), vec!["msg_a", "msg_b", "msg_x", "msg_y"]);
        assert_eq!(core.replay_cursor.as_deref(), Some("c_page"));
        assert!(!core.loading_earlier);
    }

    #[test]
    fn late_page_updates_prepend_before_the_tail_never_land_at_the_end() {
        let mut core = booted_with_tail("0.44.1", "c_tail");
        core.load_earlier(2000);
        let _req = expect_load_earlier(&mut core);

        // Response-first: the page applied as empty (nothing collected
        // in-window).
        assert_eq!(
            core.on_load_earlier_result(
                2001,
                &json!({ "replayMeta": { "cursor": "c_page", "hasMore": false, "replayedMessages": 2 } })
            ),
            EarlierOutcome::Applied(true)
        );
        assert_eq!(ids(&core), vec!["msg_x", "msg_y"]);

        // The page's marked updates arrive after the answer — outside the
        // collection window. They must still PREPEND (older content, top),
        // not append after the newest messages.
        for u in page_updates(true) {
            core.on_update(2100, "sess_1", u, None);
        }
        core.flush_late_page(2300); // the 120ms late-page coalescer fires
        assert_eq!(ids(&core), vec!["msg_a", "msg_b", "msg_x", "msg_y"]);
    }

    #[test]
    fn legacy_bridge_unmarked_page_arriving_after_the_answer_still_prepends() {
        let mut core = booted_with_tail("0.43.0", "c_tail");
        core.load_earlier(2000);
        let _req = expect_load_earlier(&mut core);

        // The answer lands first (window stays open for a legacy bridge).
        assert_eq!(
            core.on_load_earlier_result(
                2001,
                &json!({ "replayMeta": { "cursor": "c_page", "hasMore": false } })
            ),
            EarlierOutcome::AwaitingQuiet
        );
        // The page's unmarked frames follow 300ms later.
        for u in page_updates(false) {
            core.on_update(2300, "sess_1", u, None);
        }
        // The settle window holds until the burst goes quiet, then prepends.
        assert_eq!(core.poll_earlier_window(2400), EarlierPoll::StillCollecting);
        assert_eq!(core.poll_earlier_window(2901), EarlierPoll::Applied(true));
        assert_eq!(ids(&core), vec!["msg_a", "msg_b", "msg_x", "msg_y"]);
    }

    #[test]
    fn seam_message_split_across_pages_merges_parts() {
        // The seam-dedupe branch of the page assembly: the same message id on
        // both sides of the page boundary merges its parts instead of
        // duplicating the message.
        let mut core = booted_with_tail("0.44.1", "c_tail");
        core.load_earlier(2000);
        let _req = expect_load_earlier(&mut core);
        // The page carries msg_x chunks (the seam with the loaded tail).
        core.on_update(
            2001,
            "sess_1",
            marked(text_update("user_message_chunk", Some("msg_x"), "older q ")),
            None,
        );
        core.on_update(
            2002,
            "sess_1",
            marked(text_update(
                "agent_message_chunk",
                Some("msg_x"),
                "older a ",
            )),
            None,
        );
        assert_eq!(
            core.on_load_earlier_result(
                2003,
                &json!({ "replayMeta": { "cursor": "c_page", "hasMore": false } })
            ),
            EarlierOutcome::Applied(true)
        );
        assert_eq!(ids(&core), vec!["msg_x", "msg_y"]); // still one msg_x
        let merged_parts = serde_json::to_string(&core.messages[0].parts).unwrap();
        assert!(merged_parts.contains("older q "));
        assert!(merged_parts.contains("recent q "));
    }

    #[test]
    fn earlier_failure_with_cursor_expired_rebuilds_from_a_fresh_tail_attach() {
        let mut core = booted_with_tail("0.44.1", "c0");
        core.load_earlier(2000);
        let _req = expect_load_earlier(&mut core);
        assert!(core.loading_earlier);

        // History shrank (compaction): the cursor is stale server-side.
        let reloaded = core.on_load_earlier_failed("sess_1", "load_earlier failed: cursor expired");
        assert!(reloaded);
        assert!(!core.loading_earlier);
        // A fresh attach is on the wire (cache hit -> limit 0).
        let req0 = expect_load(&mut core);
        assert_eq!(req0.limit, 0);
        land(
            &mut core,
            2100,
            &req0,
            resume_result(
                json!({ "cursor": "c0", "hasMore": false, "totalMessages": 10, "lastMessageId": "msg_y" }),
            ),
        );
        assert!(!core.loading_session);
    }

    // ---- tests/load-failure-stale-half.test.ts ----

    #[test]
    fn a_mid_load_disconnect_must_not_keep_or_flush_the_partial_replay() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.on_initialize(Some("0.44.1"));
        core.load_session("sess_1");
        let req = expect_load(&mut core);

        // The bridge streams part of the tail (three messages, four chunks
        // each), then the phone's link dies before the resume answer
        // arrives. The held request rejects transiently ("connection
        // closed" — notices are not ported, so the transient flag only
        // shaped the notice).
        for m in 1..=3u64 {
            for ch in 1..=4u64 {
                core.on_update(
                    1000 + m * 10 + ch,
                    "sess_1",
                    text_update(
                        "agent_message_chunk",
                        Some(&format!("msg_{m}")),
                        &format!("m{m}-chunk{ch} "),
                    ),
                    None,
                );
            }
        }
        core.on_load_failed(&req);

        // Let any armed coalescing timer fire — the exact window where the
        // stale half used to land.
        core.flush_update_batch(1100);
        assert!(!core.loading_session);
        // Nothing: the reconnect replay is the only catch-up. A stale half
        // reads as "conversation starts in the middle / reordered".
        assert!(core.messages.is_empty());
    }

    // ACP 2.16.0 rewind: cursors, session/rewind, session_rewound, and the
    // text-only replacement prompt.
    fn rewound_boot() -> SessionCore {
        let mut core = connected_core();
        core.on_update(
            1001,
            "sess_1",
            whole("user_message", "u_old", "older question"),
            None,
        );
        core.on_update(
            1002,
            "sess_1",
            whole("agent_message", "a_old", "older answer"),
            None,
        );
        core.on_update(
            1003,
            "sess_1",
            whole("user_message", "u_new", "latest question"),
            None,
        );
        core.on_update(
            1004,
            "sess_1",
            whole("agent_message", "a_new", "latest answer"),
            None,
        );
        core.on_update(1005, "sess_1", rewind_cursor_update("u_new"), None);
        core.flush_update_batch(1006);
        core
    }

    #[test]
    fn edit_rewinds_truncates_the_tail_and_sends_the_text_only_prompt_after_the_answer() {
        let mut core = rewound_boot();
        assert_eq!(ids(&core), vec!["u_old", "a_old", "u_new", "a_new"]);
        assert_eq!(
            core.rewind_cursor
                .as_ref()
                .map(|c| (c.cursor_id.as_str(), c.message_id.as_str())),
            Some(("before:u_new", "u_new"))
        );

        assert!(core.edit_user_message("before:u_new", "edited question"));
        assert!(core.is_running);
        assert!(matches!(
            core.take_wire().as_slice(),
            [WireRequest::Rewind { session_id, cursor_id }]
                if session_id == "sess_1" && cursor_id == "before:u_new"
        ));

        // session_rewound arrives BEFORE the answer: the anchored message and
        // everything after it go, the cursor is discarded, and the chip sits
        // at the cut. The composer is untouched.
        core.on_update(1100, "sess_1", session_rewound("before:u29"), None);
        core.on_update(1101, "sess_1", session_rewound("before:u_new"), None);
        assert_eq!(ids(&core), vec!["u_old", "a_old"]);
        assert!(core.rewind_cursor.is_none());
        assert_eq!(core.rewind_mark, Some((RewindKind::Edit, 2)));
        assert!(
            core.pending_rewind.is_some(),
            "the prompt waits for the answer"
        );

        // The answer releases the replacement prompt: text-only blocks.
        core.on_rewind_result(1102, Ok(json!({})));
        let prompt = find_prompt(&mut core);
        assert_eq!(prompt.session_id, "sess_1");
        assert_eq!(
            prompt.prompt,
            vec![json!({ "type": "text", "text": "edited question" })]
        );
        assert!(core.pending_rewind.is_none());
        core.on_prompt_result(1110, &prompt, &started("u_new2"));
        assert_eq!(ids(&core), vec!["u_old", "a_old", "u_new2"]);
    }

    #[test]
    fn regenerate_captures_the_original_text_before_the_rewound_row_is_removed() {
        let mut core = rewound_boot();
        assert!(core.regenerate("before:u_new"));
        assert!(matches!(
            core.take_wire().as_slice(),
            [WireRequest::Rewind { cursor_id, .. }] if cursor_id == "before:u_new"
        ));
        core.on_update(1100, "sess_1", session_rewound("before:u_new"), None);
        assert!(core.messages.iter().all(|m| m.id != "u_new"));
        core.on_rewind_result(1101, Ok(json!({})));
        let prompt = find_prompt(&mut core);
        assert_eq!(
            prompt.prompt,
            vec![json!({ "type": "text", "text": "latest question" })]
        );
    }

    #[test]
    fn a_withdrawn_or_superseded_cursor_is_not_offered() {
        let mut core = rewound_boot();
        // A newer user message supersedes: the bridge withdraws the old
        // cursor and announces the newest one.
        core.on_update(1100, "sess_1", withdraw_rewind_cursor("before:u_new"), None);
        assert!(core.rewind_cursor.is_none());
        assert!(!core.edit_user_message("before:u_new", "x"));

        // A fork cursor is not rewindable.
        core.on_update(1101, "sess_1", cursor_update("u_new"), None);
        assert!(core.rewind_cursor.is_none());
    }

    #[test]
    fn a_session_rewound_from_another_holder_drops_removed_cursors_and_watermarks() {
        let mut core = rewound_boot();
        // A second cursor anchored to the removed tail.
        core.on_update(
            1050,
            "sess_1",
            SessionUpdate::with_rest(
                "cursor_update",
                serde_json::Map::from_iter([
                    ("cursorId".to_owned(), json!("after:a_new")),
                    (
                        "anchor".to_owned(),
                        json!({ "type": "user_message", "messageId": "a_new", "position": "after" }),
                    ),
                    ("capabilities".to_owned(), json!({ "fork": {} })),
                ]),
            ),
            None,
        );
        // Seed a cached snapshot whose watermark names a removed message.
        let mut snap = core.cache.read("sess_1").unwrap_or_default();
        snap.last_message_id = Some("a_new".to_owned());
        core.cache.write("sess_1", snap);
        // Composer draft survives.
        core.pending_prompts.insert(
            "sess_1".to_owned(),
            vec![PromptDraft {
                text: "typed while another client rewinds".to_owned(),
                images: vec![],
            }],
        );

        core.on_update(1200, "sess_1", session_rewound("before:u_new"), None);
        assert_eq!(ids(&core), vec!["u_old", "a_old"]);
        assert!(core.rewind_cursor.is_none());
        assert!(!core.cursors.contains_key("after:a_new"));
        assert_eq!(core.rewind_mark, Some((RewindKind::Edit, 2)));
        assert_eq!(
            queue_texts(&core, "sess_1"),
            vec!["typed while another client rewinds"],
            "the composer is untouched"
        );
        let cached = core.cache.read("sess_1").expect("snapshot still cached");
        assert_eq!(
            cached.last_message_id, None,
            "the removed watermark is cleared"
        );
    }

    #[test]
    fn a_rewound_tail_leaves_background_tasks_and_child_transcripts_alone() {
        // After a resume the bridge replays the whole transcript and THEN
        // re-announces every live background item (message count already at
        // the total). Rewinding the latest user message cuts the transcript
        // only: the background list and child mirrors are bridge-owned.
        let mut core = rewound_boot();
        core.on_update(
            1100,
            "sess_1",
            bg(
                "terminal_update",
                json!({
                    "terminalId": "call_bg",
                    "output": { "data": "" },
                    "capabilities": { "cancel": {} },
                    "_meta": { "zcode": { "taskId": "exec_1", "title": "npm test" } },
                }),
            ),
            None,
        );
        core.on_update(
            1101,
            "sess_1",
            bg(
                "subagent_update",
                json!({
                    "sessionId": "child_1",
                    "title": "research the parser",
                    "capabilities": { "cancel": {} },
                    "state": { "state": "running" },
                }),
            ),
            None,
        );
        core.on_update(
            1102,
            "child_1",
            text_update("agent_message_chunk", Some("msg_a1"), "still working"),
            None,
        );
        core.flush_update_batch(1103);
        assert_eq!(core.background_live_count("sess_1"), 2);
        assert_eq!(core.child_transcript("child_1").map(|r| r.len()), Some(1));

        core.on_update(1200, "sess_1", session_rewound("before:u_new"), None);
        assert_eq!(ids(&core), vec!["u_old", "a_old"]);
        assert_eq!(
            core.background_live_count("sess_1"),
            2,
            "still-running tasks stay listed after the transcript cut"
        );
        assert!(core
            .background_tasks("sess_1")
            .iter()
            .any(|t| t.key() == "terminal:call_bg"));
        assert_eq!(
            core.child_transcript("child_1").map(|r| r.len()),
            Some(1),
            "the child mirror stays alive"
        );
        assert_eq!(core.child_parent("child_1"), Some("sess_1"));
    }

    #[test]
    fn a_cursor_error_drops_the_stale_cursor_and_refreshes_the_view() {
        let mut core = rewound_boot();
        assert!(core.edit_user_message("before:u_new", "edited"));
        let _ = core.take_wire();
        core.on_rewind_result(
            1200,
            Err(AcpRequestError(
                "unknown cursor".to_owned(),
                Some(json!({ "reasonCode": "unknownCursor" })),
                Some(-32602),
            )),
        );
        assert!(core.rewind_cursor.is_none());
        assert!(!core.is_running);
        // Refresh = a session load on the outbox; no prompt went out.
        assert!(matches!(
            core.take_wire().as_slice(),
            [WireRequest::Load(_)]
        ));
        assert!(core.pending_rewind.is_none());
    }

    #[test]
    fn consecutive_token_usage_updates_sum_per_turn_and_outside_a_turn_count_nothing() {
        let mut core = connected_core();
        // Outside a turn: ignored for turn stats.
        core.on_update(
            1999,
            "sess_1",
            token_usage(json!({ "totalTokens": 999, "inputTokens": 900, "outputTokens": 99 })),
            None,
        );
        assert!(core.turn_token_usage.is_none());

        core.on_update(2000, "sess_1", whole("user_message", "u_1", "hi"), None);
        running(&mut core, 2003, "sess_1");
        // Two backend turns before one idle snapshot.
        core.on_update(
            2004,
            "sess_1",
            token_usage(json!({
                "totalTokens": 150, "inputTokens": 120, "outputTokens": 30,
                "thoughtTokens": 8, "cachedReadTokens": 100, "cachedWriteTokens": 0
            })),
            None,
        );
        core.on_update(
            2005,
            "sess_1",
            token_usage(json!({
                "totalTokens": 150, "inputTokens": 120, "outputTokens": 30,
                "thoughtTokens": 2, "cachedReadTokens": 20, "cachedWriteTokens": 4
            })),
            None,
        );
        core.on_state_update(
            2006,
            "sess_1",
            false,
            Some(&StateInfo {
                turn_ms: Some(4000.0),
                stop_reason: Some("end_turn".to_owned()),
                ..StateInfo::default()
            }),
        );
        // Summed: output 60 over 4s = 15 tok/s; cache 120 / input 240 = 50%.
        assert_eq!(core.cache_hit, Some(50));
        let ts = core.turn_stats.expect("turn stats");
        assert_eq!(ts.output_tokens, 60);
        assert_eq!(ts.tps, 15.0);
        assert!(core.turn_token_usage.is_none());
        // A late token_usage outside the turn does not disturb the stats.
        core.on_update(
            2007,
            "sess_1",
            token_usage(json!({ "totalTokens": 10, "inputTokens": 10, "outputTokens": 0 })),
            None,
        );
        assert_eq!(core.turn_stats.map(|t| t.output_tokens), Some(60));
    }

    #[test]
    fn cumulative_usage_replaces_and_never_adds_token_usage() {
        let mut core = connected_core();
        core.on_update(
            2000,
            "sess_1",
            usage_update(json!({
                "cumulativeUsage": { "totalTokens": 300, "inputTokens": 260, "outputTokens": 40 }
            })),
            None,
        );
        assert_eq!(
            core.cumulative_usage
                .as_ref()
                .and_then(|u| u.get("totalTokens").and_then(Value::as_u64)),
            Some(300)
        );
        // A token_usage never adds to the cumulative total.
        running(&mut core, 2001, "sess_1");
        core.on_update(
            2002,
            "sess_1",
            token_usage(json!({ "totalTokens": 150, "inputTokens": 120, "outputTokens": 30 })),
            None,
        );
        assert_eq!(
            core.cumulative_usage
                .as_ref()
                .and_then(|u| u.get("totalTokens").and_then(Value::as_u64)),
            Some(300)
        );
        // The next cumulative snapshot REPLACES the previous one.
        core.on_update(
            2003,
            "sess_1",
            usage_update(json!({
                "cumulativeUsage": { "totalTokens": 450, "inputTokens": 380, "outputTokens": 70 }
            })),
            None,
        );
        assert_eq!(
            core.cumulative_usage
                .as_ref()
                .and_then(|u| u.get("totalTokens").and_then(Value::as_u64)),
            Some(450)
        );
    }

    #[test]
    fn foreground_terminal_frames_reach_the_tool_card_while_background_owned_ones_do_not() {
        let mut core = connected_core();
        // A foreground Bash card.
        core.on_update(
            2000,
            "sess_1",
            SessionUpdate::with_rest(
                "tool_call_update",
                serde_json::Map::from_iter([
                    ("toolCallId".to_owned(), json!("call_fg")),
                    ("title".to_owned(), json!("Bash")),
                    ("status".to_owned(), json!("in_progress")),
                ]),
            ),
            None,
        );
        core.flush_update_batch(2001);
        core.on_update(
            2002,
            "sess_1",
            SessionUpdate::with_rest(
                "terminal_output_chunk",
                serde_json::Map::from_iter([
                    ("terminalId".to_owned(), json!("call_fg")),
                    ("data".to_owned(), json!("aGVsbG8K")),
                ]),
            ),
            None,
        );
        core.on_update(
            2003,
            "sess_1",
            SessionUpdate::with_rest(
                "terminal_update",
                serde_json::Map::from_iter([
                    ("terminalId".to_owned(), json!("call_fg")),
                    ("exitStatus".to_owned(), json!({ "exitCode": 0 })),
                ]),
            ),
            None,
        );
        core.flush_update_batch(2004);
        let card = crate::replay::find_tool_call_part(&core.messages, "call_fg").expect("card");
        assert_eq!(card.detail, "hello\n");
        assert_eq!(card.status, "completed");

        // A background terminal announced by the list owns its frames.
        core.on_update(
            2005,
            "sess_1",
            SessionUpdate::with_rest(
                "terminal_update",
                serde_json::Map::from_iter([
                    ("terminalId".to_owned(), json!("call_bg")),
                    ("output".to_owned(), json!({ "data": "" })),
                    ("capabilities".to_owned(), json!({ "cancel": {} })),
                ]),
            ),
            None,
        );
        core.on_update(
            2006,
            "sess_1",
            SessionUpdate::with_rest(
                "tool_call_update",
                serde_json::Map::from_iter([
                    ("toolCallId".to_owned(), json!("call_bg")),
                    ("title".to_owned(), json!("Bash")),
                    ("status".to_owned(), json!("in_progress")),
                ]),
            ),
            None,
        );
        core.flush_update_batch(2007);
        core.on_update(
            2008,
            "sess_1",
            SessionUpdate::with_rest(
                "terminal_output_chunk",
                serde_json::Map::from_iter([
                    ("terminalId".to_owned(), json!("call_bg")),
                    ("data".to_owned(), json!("YmFja2dyb3VuZAo=")),
                ]),
            ),
            None,
        );
        core.on_update(
            2009,
            "sess_1",
            SessionUpdate::with_rest(
                "terminal_update",
                serde_json::Map::from_iter([
                    ("terminalId".to_owned(), json!("call_bg")),
                    ("exitStatus".to_owned(), json!({})),
                ]),
            ),
            None,
        );
        core.flush_update_batch(2010);
        let bg_card =
            crate::replay::find_tool_call_part(&core.messages, "call_bg").expect("bg card");
        assert_eq!(
            bg_card.detail, "",
            "background terminal bytes stay with the list"
        );
        assert_eq!(bg_card.status, "in_progress");
    }

    #[test]
    fn rewind_prompt_failures_reload_or_retry_text_only() {
        // rewindLost: draft back at the outbox head, pending rewind cleared.
        let mut core = rewound_boot();
        assert!(core.edit_user_message("before:u_new", "edited"));
        let _ = core.take_wire();
        core.on_update(1100, "sess_1", session_rewound("before:u_new"), None);
        core.on_rewind_result(1101, Ok(json!({})));
        let prompt = find_prompt(&mut core);
        let failed = core
            .on_prompt_failed(
                Some(&prompt),
                &AcpRequestError(
                    "rewind lost".to_owned(),
                    Some(json!({ "reasonCode": "rewindLost" })),
                    Some(-32603),
                ),
            )
            .expect("failure");
        assert_eq!(failed, PromptFailure::RewindLost);
        assert_eq!(queue_texts(&core, "sess_1"), vec!["edited"]);
        assert!(core.pending_rewind.is_none());
        assert!(!core.is_running);

        // rewindNeedsText: rewind stays pending, draft text-only in the queue.
        let mut core = rewound_boot();
        assert!(core.edit_user_message("before:u_new", "edited"));
        let rewind = core.take_wire();
        assert!(matches!(rewind.as_slice(), [WireRequest::Rewind { .. }]));
        core.on_rewind_result(1101, Ok(json!({})));
        let prompt = find_prompt(&mut core);
        let failed = core
            .on_prompt_failed(
                Some(&prompt),
                &AcpRequestError(
                    "needs text".to_owned(),
                    Some(json!({ "reasonCode": "rewindNeedsText" })),
                    Some(-32603),
                ),
            )
            .expect("failure");
        assert_eq!(failed, PromptFailure::RewindNeedsText);
        assert_eq!(queue_texts(&core, "sess_1"), vec!["edited"]);
        // The bridge's pending rewind survives (the runtime retries text only).
        assert!(!core.is_running);
    }

    #[test]
    fn settled_attach_requests_and_folds_turn_summaries() {
        let mut core = SessionCore::new();
        core.conn_open = true;
        core.load_session("sess_1");
        let req = expect_load(&mut core);
        core.on_update(
            101,
            "sess_1",
            SessionUpdate::with_rest(
                "user_message",
                serde_json::Map::from_iter([
                    ("messageId".to_owned(), json!("u_1")),
                    (
                        "content".to_owned(),
                        json!([{ "type": "text", "text": "fix it" }]),
                    ),
                ]),
            ),
            None,
        );
        core.on_update(
            102,
            "sess_1",
            SessionUpdate::with_rest(
                "agent_message",
                serde_json::Map::from_iter([
                    ("messageId".to_owned(), json!("a_1")),
                    (
                        "content".to_owned(),
                        json!([{ "type": "text", "text": "done" }]),
                    ),
                ]),
            ),
            None,
        );
        core.on_load_result(
            103,
            &req,
            &resume_result(json!({ "hasMore": false, "totalMessages": 2, "lastMessageId": "a_1" })),
        );
        let wire = core.take_wire();
        assert!(matches!(
            wire.as_slice(),
            [
                WireRequest::QueueGet { session_id: q },
                WireRequest::TurnSummaries { session_id: t }
            ] if q == "sess_1" && t == "sess_1"
        ));

        // Stale session answer is ignored.
        assert!(!core.on_turn_summaries_result(
            104,
            "sess_other",
            &json!({
                "summaries": [{
                    "rowId": 1,
                    "entityId": "u_1",
                    "fileChanges": { "files": 1, "additions": 3, "deletions": 1 }
                }]
            }),
        ));
        assert!(core.messages[0].file_changes.is_none());

        // Active session answer attaches onto the matching user message and
        // updates the cached snapshot.
        assert!(core.on_turn_summaries_result(
            105,
            "sess_1",
            &json!({
                "summaries": [{
                    "rowId": 4,
                    "entityId": "u_1",
                    "fileChanges": { "files": 2, "additions": 9, "deletions": 2 }
                }]
            }),
        ));
        assert_eq!(
            core.messages[0].file_changes.as_ref().and_then(|f| f.files),
            Some(2)
        );
        assert_eq!(
            core.messages[0].turn_ref,
            Some(crate::chat::TurnRef {
                row_id: 4,
                entity_id: "u_1".to_owned(),
            })
        );

        // Re-entering on a cache hit still issues TurnSummaries to catch up on
        // reverts or turns that settled while away.
        core.load_session("sess_1");
        let req2 = expect_load(&mut core);
        assert_eq!(req2.limit, 0);
        core.on_load_result(
            201,
            &req2,
            &resume_result(json!({ "totalMessages": 2, "lastMessageId": "a_1" })),
        );
        let wire2 = core.take_wire();
        assert!(matches!(
            wire2.as_slice(),
            [
                WireRequest::QueueGet { session_id: q },
                WireRequest::TurnSummaries { session_id: t }
            ] if q == "sess_1" && t == "sess_1"
        ));
    }
}
