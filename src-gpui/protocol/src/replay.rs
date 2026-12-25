//! Replay projection helpers — port of `src/store/replay.ts`.
//!
//! Pure `session/update -> chat model` projection, replay pagination
//! metadata, and the per-session replay cache. No I/O lives here: everything
//! operates on the values it is handed. The companion state machine that
//! drives these helpers (load flows, earlier-page collection, pending queue,
//! snapshot racing) is [`crate::session::SessionCore`].
//!
//! Wire doctrine (inherited from the TS app): unknown update kinds and fields
//! are ignored, never rejected. Optional fields stay optional; `_meta` flags
//! (`zcode.collapsed`, `zcode.earlierPage`) ride either on the update itself
//! or on the notification envelope — both placements are accepted.
//!
//! ACP V2 only (app ADR-0011): the kinds below are the V2 spellings — whole
//! `user_message` / `agent_message` / `agent_thought`, `tool_call_update`
//! with upsert semantics (the first update of an unknown card creates it),
//! `plan_update` / `plan_removed`. The bridge's V1 `tool_call` and
//! `current_mode_update` never reach this client.

use serde_json::Value;

use crate::acp::{
    content_diff_blocks, content_text, ConfigOption, ContextUsage, SessionUpdate, SlashCommand,
};
use crate::chat::{
    ChatMessage, ChatPart, ChatRole, CompactionPart, ToolCallPart, TurnFileChanges, TurnRef,
    TurnStats,
};

/// Server-side tail replay (REMOTE-CLIENTS.md "Tail replay and history
/// pagination"): attach ships only the last [`REPLAY_TAIL_LIMIT`] messages;
/// older pages arrive via `_zcode/session/load_earlier`.
pub const REPLAY_TAIL_LIMIT: u32 = 30;
pub const EARLIER_PAGE_LIMIT: u32 = 50;
/// Per-session replay cache bound (LRU): a wake-reconnect or a switch back
/// paints the snapshot instantly and reconciles with a metadata-only attach.
const SESSION_CACHE_LIMIT: usize = 6;

/// One todo/plan entry; `status` is "pending" | "active" | "completed".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEntry {
    pub content: String,
    pub status: Option<String>,
}

/// Cached view of one session, painted instantly on re-entry (the snapshot a
/// metadata-only attach then reconciles against). Counts only refresh on
/// replay, so `total_messages` can trail `last_message_id` after a turn
/// watched live — the tail id is the primary reconcile key.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionSnapshot {
    pub messages: Vec<ChatMessage>,
    pub plan_entries: Option<Vec<PlanEntry>>,
    pub replay_cursor: Option<String>,
    pub has_more: bool,
    pub total_messages: Option<u64>,
    /// Tail message id (see [`snapshot_tail_id`]) — the primary reconcile key.
    pub last_message_id: Option<String>,
    pub config_options: Vec<ConfigOption>,
    pub current_mode_id: Option<String>,
    pub usage: Option<ContextUsage>,
    /// Last turn's readouts ride the snapshot too: without them a switch or
    /// wake-reconnect blanks the title-bar cache/tps segments until the next
    /// locally-run turn.
    pub cache_hit: Option<u32>,
    pub turn_stats: Option<TurnStats>,
}

/// LRU cache of session snapshots (back = most recently used). Reads refresh
/// recency so eviction order reflects use, exactly like the TS `Map`.
#[derive(Debug, Default)]
pub struct SessionCache {
    entries: Vec<(String, SessionSnapshot)>,
}

impl SessionCache {
    pub fn read(&mut self, session_id: &str) -> Option<SessionSnapshot> {
        let idx = self.entries.iter().position(|(k, _)| k == session_id)?;
        let (_, snap) = self.entries.remove(idx);
        self.entries.push((session_id.to_owned(), snap.clone()));
        Some(snap)
    }

    pub fn write(&mut self, session_id: &str, snap: SessionSnapshot) {
        self.entries.retain(|(k, _)| k != session_id);
        self.entries.push((session_id.to_owned(), snap));
        while self.entries.len() > SESSION_CACHE_LIMIT {
            self.entries.remove(0);
        }
    }

    pub fn remove(&mut self, session_id: &str) {
        self.entries.retain(|(k, _)| k != session_id);
    }

    pub fn contains(&self, session_id: &str) -> bool {
        self.entries.iter().any(|(k, _)| k == session_id)
    }

    /// Clears a cached snapshot's resume watermark (`last_message_id`) when
    /// it names a removed message (`matches`).
    pub fn clear_tail_if(&mut self, session_id: &str, matches: impl Fn(&str) -> bool) {
        if let Some((_, snap)) = self.entries.iter_mut().find(|(k, _)| k == session_id) {
            if snap
                .last_message_id
                .as_deref()
                .is_some_and(|id| matches(id))
            {
                snap.last_message_id = None;
            }
        }
    }
}

/// Id of the newest chat message — the snapshot-side reconcile key. Compared
/// VERBATIM against the bridge's `replayMeta.lastMessageId`: that field is
/// the newest journal entry's id as-is, and a thought IS its own journal
/// entry with a `thought_`-prefixed id — so a turn ending on a thought has
/// `thought_x` on both sides. Stripping the prefix here (the old behavior)
/// mismatched exactly that case and forced a redundant full replay on every
/// re-entry of the session.
pub fn snapshot_tail_id(messages: &[ChatMessage]) -> Option<String> {
    messages.last().map(|m| m.id.clone())
}

/// Local optimistic message ids ([`MessageFactory`]'s `m1`, `m2`, … counter).
/// They can never equal a backend/bridge id (bridge-generated ids are UUIDs),
/// so a local tail id carries no reconcile signal — the caller falls back to
/// the count check. Mirrors the TS regex `/^m\d+$/`.
pub fn is_local_message_id(id: Option<&str>) -> bool {
    match id {
        Some(s) => {
            let bytes = s.as_bytes();
            bytes.len() >= 2 && bytes[0] == b'm' && bytes[1..].iter().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

/// Pagination metadata from a `session/resume` answer (where it rides
/// `_meta.zcode.replayMeta`) or an `_zcode/session/load_earlier` answer
/// (top-level `replayMeta`). Field-level Optionals mirror the TS typeof
/// guards at use sites; a missing or wrongly-typed field reads as absent.
/// The running state is owned by the `state_update` snapshot that precedes
/// the resume answer; `turnActive` is the answer's own (fresher) word on it,
/// read when a snapshot went missing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReplayMeta {
    pub cursor: Option<String>,
    pub has_more: Option<bool>,
    pub total_messages: Option<u64>,
    /// Bridge additive: id of the newest message at the slice's end anchor.
    /// Preferred reconcile key over `totalMessages` (which drifts stale after
    /// turns watched live).
    pub last_message_id: Option<String>,
    /// Bridge additive: whether a turn was running when the answer was built.
    pub turn_active: Option<bool>,
}

fn opt_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_owned)
}

/// `tool_call.rawInput` → display text (the TS `rawInputText` and the
/// approval dialog's rule): a string rides verbatim, anything else
/// pretty-prints as JSON.
fn raw_input_text(v: Option<&Value>) -> Option<String> {
    let v = v.filter(|v| !v.is_null())?;
    Some(match v {
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    })
}

fn opt_bool(v: Option<&Value>) -> Option<bool> {
    v.and_then(Value::as_bool)
}

/// The `availableCommands` array as the bridge sends it — top-level on the
/// `session/new` / `session/resume` answers (the only place a V2 attach gets
/// it: the face sends no `available_commands_update`) and inside that V1-shaped
/// notification alike. Entries without a string `name` are dropped; a
/// non-array reads as the empty list.
pub fn parse_slash_commands(v: Option<&Value>) -> Vec<SlashCommand> {
    let arr = match v.and_then(Value::as_array) {
        Some(arr) => arr,
        None => return Vec::new(),
    };
    arr.iter()
        .filter(|c| c.get("name").map(|n| n.is_string()).unwrap_or(false))
        .filter_map(|c| serde_json::from_value::<SlashCommand>(c.clone()).ok())
        .collect()
}

fn opt_u64(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64)
}

fn replay_meta_object(result: &Value) -> Option<&Value> {
    let v2 = result.pointer("/_meta/zcode/replayMeta");
    let meta = v2.or_else(|| result.get("replayMeta"))?;
    meta.is_object().then_some(meta)
}

/// Reads the replay metadata off a result: `_meta.zcode.replayMeta` first
/// (the `session/resume` answer), then a top-level `replayMeta` (the
/// `_zcode/session/load_earlier` answer). None when neither is an object.
pub fn read_replay_meta(result: &Value) -> Option<ReplayMeta> {
    let meta = replay_meta_object(result)?;
    Some(ReplayMeta {
        cursor: opt_str(meta.get("cursor")),
        has_more: opt_bool(meta.get("hasMore")),
        total_messages: opt_u64(meta.get("totalMessages")),
        last_message_id: opt_str(meta.get("lastMessageId")),
        turn_active: opt_bool(meta.get("turnActive")),
    })
}

/// zcode-acp-server version that started marking load_earlier page updates
/// `_meta.zcode.earlierPage` — the floor for the marker-based page routing.
const PAGE_MARKER_BRIDGE_VERSION: (i64, i64, i64) = (0, 44, 1);

/// `Number.parseInt(s, 10)` semantics: skip leading whitespace, optional
/// sign, then digits; anything else (or nothing) is NaN -> None.
fn parse_int_prefix(s: &str) -> Option<i64> {
    let t = s.trim_start();
    let bytes = t.as_bytes();
    let mut i = 0;
    let mut sign = 1i64;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        if bytes[i] == b'-' {
            sign = -1;
        }
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return None;
    }
    t[start..i].parse::<i64>().ok().map(|n| sign * n)
}

/// Semver-ish floor check on the bridge's advertised agentInfo.version.
/// Unparseable versions read as NOT capable: the fallback (pre-marker
/// buffer-everything collection) is the safe behavior on any bridge.
pub fn bridge_supports_page_marker(version: Option<&str>) -> bool {
    let version = match version {
        Some(v) => v,
        None => return false,
    };
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() < 3 {
        return false;
    }
    let mut nums = [0i64; 3];
    for (i, p) in parts.iter().take(3).enumerate() {
        match parse_int_prefix(p) {
            Some(n) => nums[i] = n,
            None => return false,
        }
    }
    let floor = PAGE_MARKER_BRIDGE_VERSION;
    for i in 0..3 {
        let (n, f) = match i {
            0 => (nums[0], floor.0),
            1 => (nums[1], floor.1),
            _ => (nums[2], floor.2),
        };
        if n != f {
            return n > f;
        }
    }
    true
}

/// Optimistic message ids for locally inserted bubbles. The counter is shared
/// between replay and live insertion so the two id spaces never collide.
#[derive(Debug, Default)]
pub struct MessageFactory {
    counter: u64,
}

impl MessageFactory {
    pub fn new_message(&mut self, role: ChatRole, now_ms: u64) -> ChatMessage {
        self.counter += 1;
        ChatMessage {
            id: format!("m{}", self.counter),
            role,
            parts: Vec::new(),
            created_at: now_ms,
            collapsed: None,
            mid: None,
            file_changes: None,
            turn_ref: None,
        }
    }
}

/// Which trailing part kind [`append_text_part`] merges into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextPartKind {
    Text,
    Thought,
}

/// Fresh bottom message sharing the counter with replay, so live and replayed
/// ids never collide. Returns the id of the trailing same-role message when
/// one exists (the TS `ensureMessage` merge), inserting a new message
/// otherwise.
pub fn ensure_message(
    msgs: &mut Vec<ChatMessage>,
    role: ChatRole,
    ids: &mut MessageFactory,
    now_ms: u64,
) -> String {
    if let Some(last) = msgs.last() {
        if last.role == role {
            return last.id.clone();
        }
    }
    let message = ids.new_message(role, now_ms);
    let id = message.id.clone();
    msgs.push(message);
    id
}

/// Appends text to the message, merging into the trailing part when it is the
/// same kind, pushing a new part otherwise.
pub fn append_text_part(message: &mut ChatMessage, text: &str, part_kind: TextPartKind) {
    let merges = match (message.parts.last(), part_kind) {
        (Some(ChatPart::Text { .. }), TextPartKind::Text)
        | (Some(ChatPart::Thought { .. }), TextPartKind::Thought) => true,
        _ => false,
    };
    if merges {
        match message.parts.last_mut().expect("checked above") {
            ChatPart::Text { text: t } => t.push_str(text),
            ChatPart::Thought { text: t } => t.push_str(text),
            _ => unreachable!(),
        }
        return;
    }
    let part = match part_kind {
        TextPartKind::Text => ChatPart::Text {
            text: text.to_owned(),
        },
        TextPartKind::Thought => ChatPart::Thought {
            text: text.to_owned(),
        },
    };
    message.parts.push(part);
}

/// With a messageId, chunks group into that exact message (backend ids are
/// stable and dedupe across replay pages; thought ids carry a `thought_`
/// prefix and form their own stream). Without one, fall back to merging into
/// the trailing same-role message.
pub fn append_chunk_message(
    msgs: &mut Vec<ChatMessage>,
    u: &SessionUpdate,
    role: ChatRole,
    text: &str,
    part_kind: TextPartKind,
    ids: &mut MessageFactory,
    now_ms: u64,
) {
    let mid = u
        .rest
        .get("messageId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(mid) = mid {
        if let Some(i) = msgs.iter().position(|m| m.id == mid) {
            append_text_part(&mut msgs[i], text, part_kind);
            return;
        }
        let part = match part_kind {
            TextPartKind::Text => ChatPart::Text {
                text: text.to_owned(),
            },
            TextPartKind::Thought => ChatPart::Thought {
                text: text.to_owned(),
            },
        };
        msgs.push(ChatMessage {
            id: mid.to_owned(),
            role,
            parts: vec![part],
            created_at: now_ms,
            collapsed: None,
            mid: None,
            file_changes: None,
            turn_ref: None,
        });
        return;
    }
    let target = ensure_message(msgs, role, ids, now_ms);
    if let Some(m) = msgs.iter_mut().find(|m| m.id == target) {
        append_text_part(m, text, part_kind);
    }
}

/// `_meta.zcode.collapsed` on a replayed user chunk (context handoff and
/// similar harness blocks) — the UI renders those behind an expand control.
/// Accepts the notification-level meta envelope.
pub fn is_collapsed_meta(meta: Option<&Value>) -> bool {
    meta.and_then(|m| m.get("zcode"))
        .map(|z| z.get("collapsed") == Some(&Value::Bool(true)))
        .unwrap_or(false)
}

/// `_meta.zcode.mid` on a replayed chunk (rewind spec §4.3): the backend's
/// stable handle for the row the chunk belongs to. Either placement is read
/// — the notification-level meta envelope first, then the update-level
/// `_meta` — mirroring the TS `zcodeMid`. Meaningful only when the chunk's
/// own `messageId` also groups it (the pair names the same row).
pub fn zcode_mid(u: &SessionUpdate, meta: Option<&Value>) -> Option<String> {
    fn read(v: &Value) -> Option<String> {
        v.get("zcode")
            .and_then(|z| z.get("mid"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }
    meta.and_then(read)
        .or_else(|| u.rest.get("_meta").and_then(read))
}

/// `_meta.zcode.earlierPage` on session/load_earlier paged updates — the
/// bridge marks page replays so live-turn updates streaming while the page
/// request is in flight can be told apart (they must append, not ride the
/// prepend). Accepts either the update-level or the notification-level meta.
pub fn is_earlier_page_meta(meta: Option<&Value>) -> bool {
    meta.and_then(|m| m.get("zcode"))
        .map(|z| z.get("earlierPage") == Some(&Value::Bool(true)))
        .unwrap_or(false)
}

/// JS `String(v)` for the primitives these wire fields carry; missing/null
/// maps to the caller's default.
fn js_string_or(v: Option<&Value>, default: &str) -> String {
    match v {
        None | Some(Value::Null) => default.to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => default.to_owned(),
    }
}

/// Locates the tool_call part the bridge emits right before an interaction
/// request; its content holds the plan/question text (ADR 0003). Newest
/// assistant message wins.
pub fn find_tool_call_part(msgs: &[ChatMessage], tool_call_id: &str) -> Option<ToolCallPart> {
    let (mi, pi) = find_tool_call_part_index(msgs, tool_call_id)?;
    match &msgs[mi].parts[pi] {
        ChatPart::ToolCall(t) => Some(t.clone()),
        _ => None,
    }
}

/// Mutable reference to the tool card addressed by `tool_call_id`.
fn find_tool_call_part_mut<'a>(
    msgs: &'a mut [ChatMessage],
    tool_call_id: &str,
) -> Option<&'a mut ToolCallPart> {
    for m in msgs.iter_mut().rev() {
        for p in m.parts.iter_mut() {
            if let ChatPart::ToolCall(t) = p {
                if t.tool_call_id == tool_call_id {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// Same lookup, but returns message/part indices so the caller can replace
/// the part in place (tool_call dedupe on insert). Empty ids never match.
pub fn find_tool_call_part_index(
    msgs: &[ChatMessage],
    tool_call_id: &str,
) -> Option<(usize, usize)> {
    if tool_call_id.is_empty() {
        return None;
    }
    for (i, m) in msgs.iter().enumerate().rev() {
        if m.role != ChatRole::Assistant {
            continue;
        }
        for (j, p) in m.parts.iter().enumerate().rev() {
            if let ChatPart::ToolCall(t) = p {
                if t.tool_call_id == tool_call_id {
                    return Some((i, j));
                }
            }
        }
    }
    None
}

/// One V2 `notice` update: `severity` (info | warning | error), the required
/// `title`, an optional `description`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeInfo {
    pub severity: String,
    pub title: String,
    pub description: Option<String>,
}

/// What one applied update changed. Each [`apply_one`] branch produces at
/// most one of these (exactly the TS single-key patch objects); `Nothing` is
/// the TS `null` return.
#[derive(Debug, Clone, PartialEq)]
pub enum ApplyPatch {
    /// `msgs` was mutated in place (message kinds).
    Messages,
    /// Plan is a full snapshot; `None` payload clears it (empty entry list).
    Plan(Option<Vec<PlanEntry>>),
    ConfigOptions(Vec<ConfigOption>),
    Usage(ContextUsage),
    /// Full snapshot, overwrite semantics (the bridge re-sends after each
    /// session/resume).
    AvailableCommands(Vec<SlashCommand>),
    /// A session-level notice — not a transcript part; the session routes it
    /// to its transient or standing notice by severity.
    Notice(NoticeInfo),
    Nothing,
}

/// Applies one update to the message list in place; returns what else
/// changed. Message kinds operate on `msgs`; session-level kinds carry their
/// own values. Unknown kinds (additive-only contract) are ignored.
pub fn apply_one(
    msgs: &mut Vec<ChatMessage>,
    u: &SessionUpdate,
    meta: Option<&Value>,
    ids: &mut MessageFactory,
    now_ms: u64,
) -> ApplyPatch {
    let kind = u.session_update.as_str();
    let rest = &u.rest;

    if kind == "user_message" || kind == "agent_message" || kind == "agent_thought" {
        // A whole message (V2): the bridge echoes an inserted user message
        // under the backend's id — the sender's optimistic bubble already
        // shows that text under the id it adopted from the prompt answer, so
        // an identical text part means "already rendered".
        let role = if kind == "user_message" {
            ChatRole::User
        } else {
            ChatRole::Assistant
        };
        let content = rest.get("content").cloned().unwrap_or(Value::Null);
        let text = content_text(&content);
        if text.is_empty() {
            return ApplyPatch::Nothing;
        }
        let wire_id = rest
            .get("messageId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(m) = wire_id.and_then(|id| msgs.iter().find(|m| m.id == id)) {
            let already_rendered = m
                .parts
                .iter()
                .any(|p| matches!(p, ChatPart::Text { text: t } if *t == text));
            if already_rendered {
                return ApplyPatch::Nothing;
            }
        }
        let part_kind = if kind == "agent_thought" {
            TextPartKind::Thought
        } else {
            TextPartKind::Text
        };
        append_chunk_message(msgs, u, role, &text, part_kind, ids, now_ms);
        if role == ChatRole::User {
            if let Some(m) = msgs
                .iter_mut()
                .find(|m| Some(m.id.as_str()) == wire_id && m.mid.is_none())
            {
                // A live user message is addressable too (V2: the wire id IS
                // the backend's message id) — the rewind gate reads `mid`.
                m.mid = Some(m.id.clone());
            }
        }
        return ApplyPatch::Messages;
    }
    if kind == "user_message_chunk" || kind == "agent_message_chunk" {
        let role = if kind == "user_message_chunk" {
            ChatRole::User
        } else {
            ChatRole::Assistant
        };
        let content = rest.get("content").cloned().unwrap_or(Value::Null);
        let text = content_text(&content);
        if text.is_empty() {
            return ApplyPatch::Nothing;
        }
        append_chunk_message(msgs, u, role, &text, TextPartKind::Text, ids, now_ms);
        // Rewind addressing: stamp the handle onto the grouped message, only
        // when the chunk pairs its own messageId with the meta mid (the pair
        // names the same row). Live echoes carry no meta mid, so they stay
        // address-free.
        let wire_mid = rest
            .get("messageId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let (Some(wire), Some(mid)) = (wire_mid, zcode_mid(u, meta)) {
            if let Some(m) = msgs.iter_mut().find(|m| m.id == wire && m.mid.is_none()) {
                m.mid = Some(mid);
            }
        }
        if role == ChatRole::User && is_collapsed_meta(meta) {
            let mid = rest.get("messageId").and_then(Value::as_str).unwrap_or("");
            if let Some(m) = msgs
                .iter_mut()
                .find(|m| m.id == mid && m.collapsed != Some(true))
            {
                m.collapsed = Some(true);
            }
        }
        return ApplyPatch::Messages;
    }
    if kind == "agent_thought_chunk" {
        let content = rest.get("content").cloned().unwrap_or(Value::Null);
        let text = content_text(&content);
        if text.is_empty() {
            return ApplyPatch::Nothing;
        }
        append_chunk_message(
            msgs,
            u,
            ChatRole::Assistant,
            &text,
            TextPartKind::Thought,
            ids,
            now_ms,
        );
        return ApplyPatch::Messages;
    }
    // V2 has only `tool_call_update` (upsert semantics): an update for a card
    // nobody created yet is the creation — streaming arguments arrive this
    // way. A card that exists is patched in place.
    if kind == "tool_call_update" {
        let tool_call_id = js_string_or(rest.get("toolCallId"), "");
        let update_meta = rest.get("_meta");
        let claude_meta = update_meta.and_then(|m| m.get("claudeCode"));
        let zcode_meta = update_meta.and_then(|m| m.get("zcode"));

        if find_tool_call_part_index(msgs, &tool_call_id).is_none() {
            // Replay harness folds (server 0.6.0): rewritten tool transcripts
            // arrive as completed cards flagged in _meta.zcode.
            let fold = match zcode_meta {
                Some(z) if z.get("collapsed") == Some(&Value::Bool(true)) => opt_str(z.get("kind")),
                _ => None,
            };
            let content = rest.get("content").cloned().unwrap_or(Value::Null);
            let diffs = content_diff_blocks(&content);
            // The bridge ships the plan/question text as the card's initial
            // content — keep it in detail so approval cards can show it.
            let part = ToolCallPart {
                tool_call_id: tool_call_id.clone(),
                tool_name: js_string_or(rest.get("title").or_else(|| rest.get("name")), "tool"),
                detail: content_text(&content),
                status: js_string_or(rest.get("status"), "pending"),
                kind: opt_str(rest.get("kind")),
                raw_name: opt_str(claude_meta.and_then(|c| c.get("toolName")))
                    .or_else(|| opt_str(rest.get("name"))),
                raw_input: raw_input_text(rest.get("rawInput")),
                partial_input: opt_str(zcode_meta.and_then(|z| z.get("partialInput"))),
                fold_kind: fold,
                diffs: if diffs.is_empty() { None } else { Some(diffs) },
            };
            let mid = rest
                .get("messageId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            if let Some(mid) = mid {
                if let Some(i) = msgs.iter().position(|m| m.id == mid) {
                    msgs[i].parts.push(ChatPart::ToolCall(part));
                } else {
                    msgs.push(ChatMessage {
                        id: mid.to_owned(),
                        role: ChatRole::Assistant,
                        parts: vec![ChatPart::ToolCall(part)],
                        created_at: now_ms,
                        collapsed: None,
                        mid: zcode_mid(u, meta),
                        file_changes: None,
                        turn_ref: None,
                    });
                }
                return ApplyPatch::Messages;
            }
            // A message-id-less tool_call is a live-stream card: the model's own
            // call, or sub-agent/background activity the backend rolls up into
            // this session's event stream (those arrive at arbitrary points of
            // the host's streaming text). Splicing a trailing message that is
            // mid-text splits the sentence in two — the next chunk of that
            // message would open a new part AFTER the card. A dedicated card
            // message keeps the text whole: id'd chunks keep appending to their
            // own message, which sits above the cards.
            let target = match msgs.last().filter(|m| m.role == ChatRole::Assistant) {
                Some(m)
                    if !matches!(
                        m.parts.last(),
                        Some(ChatPart::Text { .. }) | Some(ChatPart::Thought { .. })
                    ) =>
                {
                    m.id.clone()
                }
                _ => {
                    let message = ids.new_message(ChatRole::Assistant, now_ms);
                    let id = message.id.clone();
                    msgs.push(message);
                    id
                }
            };
            if let Some(m) = msgs.iter_mut().find(|m| m.id == target) {
                m.parts.push(ChatPart::ToolCall(part));
            }
            return ApplyPatch::Messages;
        }

        // The card exists: patch it in place.
        let content = rest.get("content");
        let owned = content.cloned().unwrap_or(Value::Null);
        let chunk = content_text(&owned);
        let diff_blocks = content_diff_blocks(&owned);
        // Non-terminal tools may carry a rawOutput string without content
        // blocks.
        let raw_out = rest.get("rawOutput").and_then(Value::as_str);
        // V2 upserts: a later update may complete the card's identity (the
        // first update of a streaming call carries only the id).
        let title = opt_str(rest.get("title"));
        let name = opt_str(rest.get("name"));
        let kind_patch = opt_str(rest.get("kind"));
        let raw_input_patch = raw_input_text(rest.get("rawInput"));
        // An update carrying content blocks REPLACES the whole collection
        // (text and diffs); a status-only update leaves them untouched.
        let has_content = content
            .map(|c| {
                !c.is_null()
                    && (!c.is_array() || c.as_array().map(|a| !a.is_empty()).unwrap_or(false))
            })
            .unwrap_or(false);
        let status = opt_str(rest.get("status"));
        // Search backwards: the tool call may live in an earlier assistant
        // message when other clients' turns interleaved.
        for i in (0..msgs.len()).rev() {
            if msgs[i].role != ChatRole::Assistant {
                continue;
            }
            let has_part = msgs[i].parts.iter().any(|p| match p {
                ChatPart::ToolCall(t) => t.tool_call_id == tool_call_id,
                _ => false,
            });
            if !has_part {
                continue;
            }
            for p in msgs[i].parts.iter_mut() {
                if let ChatPart::ToolCall(t) = p {
                    // The update addresses ONE call (TS maps parts and patches
                    // only `p.toolCallId === toolCallId`): a message holding
                    // several — the merged tool-run card — must not have every
                    // card rewritten by the newest update.
                    if t.tool_call_id != tool_call_id {
                        continue;
                    }
                    // JS `chunk || rawOut || p.detail`: empty strings fall
                    // through, so each fallback only applies when non-empty.
                    t.detail = if !chunk.is_empty() {
                        chunk.clone()
                    } else if raw_out.map(|r| !r.is_empty()).unwrap_or(false) {
                        raw_out.unwrap_or("").to_owned()
                    } else {
                        t.detail.clone()
                    };
                    if let Some(s) = &status {
                        t.status = s.clone();
                    }
                    if let Some(title) = &title {
                        t.tool_name = title.clone();
                    }
                    if kind_patch.is_some() {
                        t.kind = kind_patch.clone();
                    }
                    if name.is_some() {
                        t.raw_name = name.clone();
                    }
                    // Filled at creation only: a card that never got its
                    // rawInput (created by a bare id update) takes the first
                    // one an update brings.
                    if t.raw_input.is_none() {
                        if let Some(raw_input) = &raw_input_patch {
                            t.raw_input = Some(raw_input.clone());
                        }
                    }
                    // The streaming arguments follow the model's own output:
                    // the key present means set (to the string, or to none).
                    if let Some(partial) = zcode_meta.and_then(|z| z.get("partialInput")) {
                        t.partial_input = partial.as_str().map(str::to_owned);
                    }
                    if has_content {
                        t.diffs = if diff_blocks.is_empty() {
                            None
                        } else {
                            Some(diff_blocks.clone())
                        };
                    }
                }
            }
            return ApplyPatch::Messages;
        }
        return ApplyPatch::Nothing;
    }
    // Foreground shell output arrives on the standard terminal frames
    // (`terminalId` = the Bash tool call's `toolCallId`): bytes are base64
    // UTF-8 appended to that card, and `exitStatus` (any object, even `{}`)
    // closes it. A terminal owned by a background task is left to the
    // background list (SessionCore does not queue its frames here).
    if kind == "terminal_output_chunk" {
        let Some(terminal_id) = rest.get("terminalId").and_then(Value::as_str) else {
            return ApplyPatch::Nothing;
        };
        let Some(chunk) = rest
            .get("data")
            .and_then(Value::as_str)
            .and_then(crate::background::decode_terminal_data)
        else {
            return ApplyPatch::Nothing;
        };
        if let Some(t) = find_tool_call_part_mut(msgs, terminal_id) {
            t.detail.push_str(&chunk);
            return ApplyPatch::Messages;
        }
        return ApplyPatch::Nothing;
    }
    if kind == "terminal_update" {
        let Some(terminal_id) = rest.get("terminalId").and_then(Value::as_str) else {
            return ApplyPatch::Nothing;
        };
        let Some(exit) = rest.get("exitStatus").and_then(Value::as_object) else {
            return ApplyPatch::Nothing;
        };
        if let Some(t) = find_tool_call_part_mut(msgs, terminal_id) {
            let failed = exit
                .get("exitCode")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
                || exit
                    .get("signal")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
            t.status = if failed { "failed" } else { "completed" }.to_owned();
            return ApplyPatch::Messages;
        }
        return ApplyPatch::Nothing;
    }
    if kind == "plan_update" {
        // Plan updates are full snapshots; render the latest one as a live
        // status area outside the message stream. V2 nests the entries under
        // `plan`.
        let raw = rest.get("entries").and_then(Value::as_array).or_else(|| {
            rest.get("plan")
                .and_then(|p| p.get("entries"))
                .and_then(Value::as_array)
        });
        let entries: Vec<PlanEntry> = raw
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| {
                        let content = e.get("content").and_then(Value::as_str).unwrap_or("");
                        if content.is_empty() {
                            return None;
                        }
                        Some(PlanEntry {
                            content: content.to_owned(),
                            status: opt_str(e.get("status")),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        return ApplyPatch::Plan(if entries.is_empty() {
            None
        } else {
            Some(entries)
        });
    }
    if kind == "plan_removed" {
        return ApplyPatch::Plan(None);
    }
    if kind == "config_option_update" {
        let opts = rest
            .get("configOptions")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| serde_json::from_value::<ConfigOption>(v.clone()).ok())
                    .collect::<Vec<_>>()
            });
        return match opts {
            Some(opts) => ApplyPatch::ConfigOptions(opts),
            None => ApplyPatch::Nothing,
        };
    }
    if kind == "usage_update" {
        let used = opt_u64(rest.get("used"));
        let size = opt_u64(rest.get("size"));
        return match (used, size) {
            (Some(used), Some(size)) => ApplyPatch::Usage(ContextUsage { used, size }),
            _ => ApplyPatch::Nothing,
        };
    }
    if kind == "available_commands_update" {
        return match rest.get("availableCommands") {
            None => ApplyPatch::Nothing,
            Some(list) => ApplyPatch::AvailableCommands(parse_slash_commands(Some(list))),
        };
    }
    if kind == "_zcode_turn_summary" {
        // The turn header's file-change summary, on the user message that
        // started the turn; `rowId` + `entityId` address the detail and rewind
        // queries. The entity is the message's backend id — replayed messages
        // carry it as `mid` too, so both spellings match.
        let Some(entity_id) = rest
            .get("entityId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return ApplyPatch::Nothing;
        };
        let turn_ref = rest
            .get("rowId")
            .and_then(Value::as_i64)
            .map(|row_id| TurnRef {
                row_id,
                entity_id: entity_id.to_owned(),
            });
        let file_changes = rest
            .get("fileChanges")
            .and_then(Value::as_object)
            .map(|fc| {
                let num = |k: &str| {
                    fc.get(k).and_then(|v| {
                        v.as_u64().or_else(|| {
                            v.as_f64()
                                .filter(|f| f.is_finite() && *f >= 0.0)
                                .map(|f| f as u64)
                        })
                    })
                };
                TurnFileChanges {
                    files: num("files"),
                    additions: num("additions"),
                    deletions: num("deletions"),
                    state: fc
                        .get("state")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                }
            });
        let mut changed = false;
        for m in msgs.iter_mut() {
            if m.id != entity_id && m.mid.as_deref() != Some(entity_id) {
                continue;
            }
            let next_ref = turn_ref.as_ref().or(m.turn_ref.as_ref()).cloned();
            if m.file_changes == file_changes && m.turn_ref == next_ref {
                continue;
            }
            m.file_changes = file_changes.clone();
            if turn_ref.is_some() {
                m.turn_ref = turn_ref.clone();
            }
            changed = true;
        }
        return if changed {
            ApplyPatch::Messages
        } else {
            ApplyPatch::Nothing
        };
    }
    if kind == "compaction_update" {
        // A compaction's lifecycle row: created when it starts, patched in
        // place when it ends. A completion that arrives without a start (the
        // client joined mid-compaction, or a replayed row) still leaves a
        // divider.
        let status = rest
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !matches!(
            status.as_str(),
            "in_progress" | "completed" | "failed" | "cancelled"
        ) {
            return ApplyPatch::Nothing;
        }
        let id = rest
            .get("compactionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("compact")
            .to_owned();
        // Search backwards: the running row sits near the end.
        let existing = msgs.iter().enumerate().rev().find_map(|(i, m)| {
            m.parts
                .iter()
                .position(|p| matches!(p, ChatPart::Compaction(c) if c.id == id))
                .map(|at| (i, at))
        });
        let summary = rest
            .get("summary")
            .map(content_text)
            .filter(|s| !s.is_empty());
        let error = rest
            .get("error")
            .and_then(|e| {
                e.get("message")
                    .and_then(Value::as_str)
                    .or_else(|| e.as_str())
            })
            .map(str::to_owned);
        let part = ChatPart::Compaction(CompactionPart {
            id,
            status,
            summary,
            error,
        });
        match existing {
            Some((i, at)) => msgs[i].parts[at] = part,
            None => {
                let mut fresh = ids.new_message(ChatRole::Assistant, now_ms);
                fresh.parts.push(part);
                msgs.push(fresh);
            }
        }
        return ApplyPatch::Messages;
    }
    if kind == "notice" {
        let title = opt_str(rest.get("title")).unwrap_or_default();
        let description = opt_str(rest.get("description")).filter(|d| !d.is_empty());
        if title.is_empty() && description.is_none() {
            return ApplyPatch::Nothing;
        }
        return ApplyPatch::Notice(NoticeInfo {
            severity: rest
                .get("severity")
                .and_then(Value::as_str)
                .unwrap_or("info")
                .to_owned(),
            title,
            description,
        });
    }
    // Unknown kinds (additive-only contract): ignore.
    ApplyPatch::Nothing
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn factory() -> MessageFactory {
        MessageFactory::default()
    }

    fn chunk(kind: &str, mid: Option<&str>, text: &str) -> SessionUpdate {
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

    // Port anchor: tests/rewind-mid.test.ts — replayed addressable chunks
    // carry `_meta.zcode.mid` (either placement); live echoes and local
    // optimistic bubbles never do.
    #[test]
    fn rewind_mid_stamping() {
        let note_meta = json!({ "zcode": { "mid": "m-1" } });
        let mut msgs = Vec::new();
        let mut ids = factory();
        // Notification-level placement.
        apply_one(
            &mut msgs,
            &chunk("user_message_chunk", Some("u-1"), "hi"),
            Some(&note_meta),
            &mut ids,
            1,
        );
        assert_eq!(msgs[0].mid.as_deref(), Some("m-1"));
        // Update-level placement, and a second chunk stamps nothing new
        // (the handle is already on the grouped message).
        let mut update = chunk("agent_message_chunk", Some("a-1"), "yo");
        update
            .rest
            .insert("_meta".to_owned(), json!({ "zcode": { "mid": "m-2" } }));
        apply_one(&mut msgs, &update, None, &mut ids, 2);
        assert_eq!(msgs[1].mid.as_deref(), Some("m-2"));
        apply_one(
            &mut msgs,
            &chunk("agent_message_chunk", Some("a-1"), " again"),
            Some(&json!({ "zcode": { "mid": "m-2" } })),
            &mut ids,
            3,
        );
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].mid.as_deref(), Some("m-2"));
        // Live echo (no meta mid anywhere) stays address-free.
        apply_one(
            &mut msgs,
            &chunk("agent_message_chunk", Some("a-2"), "live"),
            None,
            &mut ids,
            4,
        );
        assert_eq!(msgs[2].mid, None);
        // A mid without the chunk's own messageId groups nowhere — nothing
        // is stamped (never invent an address).
        apply_one(
            &mut msgs,
            &chunk("agent_message_chunk", None, "loose"),
            Some(&json!({ "zcode": { "mid": "m-3" } })),
            &mut ids,
            5,
        );
        assert!(msgs.iter().all(|m| m.mid != Some("m-3".to_string())));
    }

    #[test]
    fn bridge_page_marker_floor() {
        // Port anchor: the 0.44.1 floor from tests/earlier-*.test.ts drivers.
        assert!(bridge_supports_page_marker(Some("0.44.1")));
        assert!(bridge_supports_page_marker(Some("0.44.2")));
        assert!(bridge_supports_page_marker(Some("0.45.0")));
        assert!(bridge_supports_page_marker(Some("1.0.0")));
        assert!(!bridge_supports_page_marker(Some("0.44.0")));
        assert!(!bridge_supports_page_marker(Some("0.43.9")));
        // parseInt prefix semantics: pre-release suffixes parse their digits.
        assert!(bridge_supports_page_marker(Some("0.44.1-beta.2")));
        // Unparseable versions read as NOT capable (safe fallback).
        assert!(!bridge_supports_page_marker(Some("0.44")));
        assert!(!bridge_supports_page_marker(Some("abc")));
        assert!(!bridge_supports_page_marker(None));
    }

    #[test]
    fn local_message_id_shape() {
        assert!(is_local_message_id(Some("m1")));
        assert!(is_local_message_id(Some("m42")));
        assert!(!is_local_message_id(Some("m")));
        assert!(!is_local_message_id(Some("m1a")));
        assert!(!is_local_message_id(Some("1")));
        assert!(!is_local_message_id(Some("thought_m1")));
        assert!(!is_local_message_id(None));
    }

    #[test]
    fn snapshot_tail_id_is_verbatim() {
        assert_eq!(snapshot_tail_id(&[]), None);
        let mut ids = factory();
        let a = ids.new_message(ChatRole::User, 0);
        let b = ids.new_message(ChatRole::Assistant, 0);
        assert_eq!(snapshot_tail_id(&[a, b.clone()]).as_deref(), Some("m2"));
        // A thought id passes through verbatim (no prefix stripping).
        let thought = ChatMessage {
            id: "thought_m9".to_owned(),
            role: ChatRole::Assistant,
            parts: vec![ChatPart::Thought { text: "t".into() }],
            created_at: 0,
            collapsed: None,
            mid: None,
            file_changes: None,
            turn_ref: None,
        };
        assert_eq!(snapshot_tail_id(&[thought]).as_deref(), Some("thought_m9"));
    }

    #[test]
    fn session_cache_is_lru_bounded() {
        let mut cache = SessionCache::default();
        for i in 0..8 {
            let mut snap = SessionSnapshot::default();
            snap.total_messages = Some(i);
            cache.write(&format!("s{i}"), snap);
        }
        // Only the 6 most recent survive.
        assert!(!cache.contains("s0"));
        assert!(!cache.contains("s1"));
        assert!(cache.contains("s2"));
        assert!(cache.contains("s7"));
        // A read refreshes recency: s2 becomes most recent, s3 is now oldest.
        assert_eq!(cache.read("s2").and_then(|s| s.total_messages), Some(2));
        cache.write("s8", SessionSnapshot::default());
        assert!(cache.contains("s2"));
        assert!(!cache.contains("s3"));
        cache.remove("s8");
        assert!(!cache.contains("s8"));
    }

    #[test]
    fn chunks_group_by_message_id_and_part_kind() {
        let mut msgs = Vec::new();
        let mut ids = factory();
        // Same messageId: one message, consecutive same-kind parts merge.
        apply_one(
            &mut msgs,
            &chunk("agent_message_chunk", Some("m_a"), "hello "),
            None,
            &mut ids,
            1,
        );
        apply_one(
            &mut msgs,
            &chunk("agent_message_chunk", Some("m_a"), "world"),
            None,
            &mut ids,
            2,
        );
        apply_one(
            &mut msgs,
            &chunk("agent_thought_chunk", Some("m_a"), "thinking"),
            None,
            &mut ids,
            3,
        );
        apply_one(
            &mut msgs,
            &chunk("agent_message_chunk", Some("m_a"), "more"),
            None,
            &mut ids,
            4,
        );
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].id, "m_a");
        assert_eq!(msgs[0].parts.len(), 3);
        assert_eq!(
            msgs[0].parts[0],
            ChatPart::Text {
                text: "hello world".into()
            }
        );
        assert_eq!(
            msgs[0].parts[1],
            ChatPart::Thought {
                text: "thinking".into()
            }
        );
        assert_eq!(
            msgs[0].parts[2],
            ChatPart::Text {
                text: "more".into()
            }
        );
        // No messageId: merges into the trailing same-role message.
        apply_one(
            &mut msgs,
            &chunk("agent_message_chunk", None, " tail"),
            None,
            &mut ids,
            5,
        );
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].parts[2],
            ChatPart::Text {
                text: "more tail".into()
            }
        );
    }

    #[test]
    fn collapsed_user_meta_marks_the_message() {
        let mut msgs = Vec::new();
        let mut ids = factory();
        let u = chunk("user_message_chunk", Some("m_u"), "context handoff text");
        let meta = json!({ "zcode": { "collapsed": true } });
        let patch = apply_one(&mut msgs, &u, Some(&meta), &mut ids, 1);
        assert_eq!(patch, ApplyPatch::Messages);
        assert_eq!(msgs[0].collapsed, Some(true));
        // Without the flag the message stays expanded.
        let mut msgs2 = Vec::new();
        apply_one(&mut msgs2, &u, None, &mut ids, 2);
        assert_eq!(msgs2[0].collapsed, None);
    }

    #[test]
    fn id_less_tool_cards_never_split_a_streaming_text_message() {
        // The live stream rolls sub-agent/background tool cards into this
        // session at arbitrary points of the host's streaming text. An
        // id-less card must take its own message, and the id'd text chunks
        // keep appending to THEIR message — the sentence stays whole.
        let mut msgs = Vec::new();
        let mut ids = factory();
        apply_one(
            &mut msgs,
            &chunk("agent_message_chunk", Some("m_a"), "we can "),
            None,
            &mut ids,
            1,
        );
        let card = |id: &str| {
            let mut rest = serde_json::Map::new();
            rest.insert("toolCallId".to_owned(), json!(id));
            rest.insert("title".to_owned(), json!("Bash: research"));
            SessionUpdate::with_rest("tool_call_update", rest)
        };
        apply_one(&mut msgs, &card("tc_1"), None, &mut ids, 2);
        apply_one(&mut msgs, &card("tc_2"), None, &mut ids, 3);
        // Two messages: the text message, then a cards-only message holding
        // BOTH cards (a card-run continues in the same card message).
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].id, "m_a");
        assert_eq!(msgs[0].parts.len(), 1);
        assert!(matches!(&msgs[0].parts[0], ChatPart::Text { text } if text == "we can "));
        assert_eq!(msgs[1].parts.len(), 2);
        assert!(msgs[1]
            .parts
            .iter()
            .all(|p| matches!(p, ChatPart::ToolCall(_))));
        // The text continues into its own message — healed, one part.
        apply_one(
            &mut msgs,
            &chunk("agent_message_chunk", Some("m_a"), "identify"),
            None,
            &mut ids,
            4,
        );
        assert_eq!(msgs.len(), 2);
        assert!(matches!(
            &msgs[0].parts[0],
            ChatPart::Text { text } if text == "we can identify"
        ));
    }

    #[test]
    fn id_less_tool_cards_join_a_trailing_card_run() {
        // Turn start: cards first (no text yet) — one card message, and the
        // text that follows lands in its own message above nothing, i.e. the
        // order cards→text stays.
        let mut msgs = Vec::new();
        let mut ids = factory();
        let card = |id: &str| {
            let mut rest = serde_json::Map::new();
            rest.insert("toolCallId".to_owned(), json!(id));
            rest.insert("title".to_owned(), json!("Read"));
            SessionUpdate::with_rest("tool_call_update", rest)
        };
        apply_one(&mut msgs, &card("tc_1"), None, &mut ids, 1);
        apply_one(&mut msgs, &card("tc_2"), None, &mut ids, 2);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[1 - 1].parts.len(), 2);
        apply_one(
            &mut msgs,
            &chunk("agent_message_chunk", Some("m_1"), "done"),
            None,
            &mut ids,
            3,
        );
        assert_eq!(msgs.len(), 2);
        assert!(matches!(&msgs[1].parts[0], ChatPart::Text { text } if text == "done"));
    }

    #[test]
    fn a_tool_card_keeps_its_pretty_printed_raw_input() {
        // A sub-agent dispatch streams nothing until it finishes — its prompt
        // rides `rawInput` at creation, and the card body leans on it while
        // the call is in flight.
        let mut msgs = Vec::new();
        let mut ids = factory();
        let mut rest = serde_json::Map::new();
        rest.insert("toolCallId".to_owned(), json!("tc_task"));
        rest.insert("title".to_owned(), json!("Task: research"));
        rest.insert("status".to_owned(), json!("in_progress"));
        rest.insert(
            "rawInput".to_owned(),
            json!({ "prompt": "find the ADR", "subagent_type": "Explore" }),
        );
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", rest),
            None,
            &mut ids,
            1,
        );
        let ChatPart::ToolCall(tc) = &msgs[0].parts[0] else {
            panic!("tool card");
        };
        assert_eq!(tc.detail, "");
        assert_eq!(tc.status, "in_progress");
        assert_eq!(
            tc.raw_input.as_deref(),
            serde_json::to_string_pretty(&json!({
                "prompt": "find the ADR",
                "subagent_type": "Explore"
            }))
            .ok()
            .as_deref()
        );
        // A later update without rawInput leaves the creation copy in place.
        let mut upd = serde_json::Map::new();
        upd.insert("toolCallId".to_owned(), json!("tc_task"));
        upd.insert("status".to_owned(), json!("completed"));
        upd.insert(
            "content".to_owned(),
            json!([{ "type": "text", "text": "result" }]),
        );
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", upd),
            None,
            &mut ids,
            2,
        );
        let ChatPart::ToolCall(tc) = &msgs[0].parts[0] else {
            panic!("tool card");
        };
        assert_eq!(tc.detail, "result");
        assert!(tc.raw_input.is_some());
    }

    /// Streaming arguments (V2 `_meta.zcode.partialInput`): the card takes
    /// the JSON received so far at creation and on every later update that
    /// carries the key; the real `rawInput` fills in independently when it
    /// lands (ports of the r7 `partialInput` cases).
    #[test]
    fn a_live_tool_card_follows_its_streaming_arguments() {
        let mut msgs = Vec::new();
        let mut ids = factory();
        let update = |tool_call_id: &str, rest: &[(&str, Value)]| {
            let mut map = serde_json::Map::new();
            map.insert("toolCallId".to_owned(), json!(tool_call_id));
            for (k, v) in rest {
                map.insert((*k).to_owned(), v.clone());
            }
            SessionUpdate::with_rest("tool_call_update", map)
        };
        let zcode = |v: Value| json!({ "zcode": v });

        // Created by the first streaming frame: only an id and a prefix.
        apply_one(
            &mut msgs,
            &update(
                "tc_stream",
                &[
                    ("title", json!("Bash")),
                    ("status", json!("in_progress")),
                    ("_meta", zcode(json!({ "partialInput": "{\"com" }))),
                ],
            ),
            None,
            &mut ids,
            1,
        );
        let ChatPart::ToolCall(tc) = &msgs[0].parts[0] else {
            panic!("tool card");
        };
        assert_eq!(tc.partial_input.as_deref(), Some("{\"com"));
        assert!(tc.raw_input.is_none());

        // A later frame grows it…
        apply_one(
            &mut msgs,
            &update(
                "tc_stream",
                &[(
                    "_meta",
                    zcode(json!({ "partialInput": "{\"command\": \"ls\"}" })),
                )],
            ),
            None,
            &mut ids,
            2,
        );
        let ChatPart::ToolCall(tc) = &msgs[0].parts[0] else {
            panic!("tool card");
        };
        assert_eq!(tc.partial_input.as_deref(), Some("{\"command\": \"ls\"}"));

        // …and the complete input fills `rawInput` beside it.
        apply_one(
            &mut msgs,
            &update(
                "tc_stream",
                &[
                    ("status", json!("completed")),
                    ("rawInput", json!({ "command": "ls" })),
                ],
            ),
            None,
            &mut ids,
            3,
        );
        let ChatPart::ToolCall(tc) = &msgs[0].parts[0] else {
            panic!("tool card");
        };
        assert!(tc.raw_input.is_some());
        // The key present but not a string clears the streaming copy.
        apply_one(
            &mut msgs,
            &update(
                "tc_stream",
                &[("_meta", zcode(json!({ "partialInput": null })))],
            ),
            None,
            &mut ids,
            4,
        );
        let ChatPart::ToolCall(tc) = &msgs[0].parts[0] else {
            panic!("tool card");
        };
        assert_eq!(tc.partial_input, None);
    }

    #[test]
    fn a_readvertised_call_patches_the_one_card() {
        let mut msgs = Vec::new();
        let mut ids = factory();
        let mut rest = serde_json::Map::new();
        rest.insert("toolCallId".to_owned(), json!("tc_1"));
        rest.insert("title".to_owned(), json!("Bash: npm test"));
        rest.insert(
            "content".to_owned(),
            json!({ "type": "text", "text": "output v1" }),
        );
        rest.insert("kind".to_owned(), json!("execute"));
        rest.insert(
            "_meta".to_owned(),
            json!({ "claudeCode": { "toolName": "Bash" } }),
        );
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", rest.clone()),
            None,
            &mut ids,
            1,
        );
        // Same toolCallId readvertised (a still-pending interaction, or a
        // replay re-delivery): patched in place, never a second card. Fields
        // the update does not carry keep the creation copy.
        rest.insert(
            "content".to_owned(),
            json!({ "type": "text", "text": "output v2" }),
        );
        rest.insert("status".to_owned(), json!("completed"));
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", rest),
            None,
            &mut ids,
            2,
        );
        let tool_calls: Vec<&ToolCallPart> = msgs
            .iter()
            .flat_map(|m| m.parts.iter())
            .filter_map(|p| match p {
                ChatPart::ToolCall(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].tool_name, "Bash: npm test");
        assert_eq!(tool_calls[0].detail, "output v2");
        assert_eq!(tool_calls[0].status, "completed");
        assert_eq!(tool_calls[0].raw_name.as_deref(), Some("Bash"));
        assert_eq!(tool_calls[0].kind.as_deref(), Some("execute"));
        // ADR 0003 lookup: the part is findable by toolCallId.
        let found = find_tool_call_part(&msgs, "tc_1").expect("part findable");
        assert_eq!(found.detail, "output v2");
        assert!(find_tool_call_part(&msgs, "tc_missing").is_none());
    }

    #[test]
    fn tool_call_update_replaces_content_and_appends_terminal_output() {
        let mut msgs = Vec::new();
        let mut ids = factory();
        let mut call = serde_json::Map::new();
        call.insert("toolCallId".to_owned(), json!("tc_1"));
        call.insert("title".to_owned(), json!("Bash"));
        call.insert(
            "content".to_owned(),
            json!({ "type": "text", "text": "v1" }),
        );
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", call),
            None,
            &mut ids,
            1,
        );

        // Content blocks REPLACE the whole collection (text and diffs).
        let mut upd = serde_json::Map::new();
        upd.insert("toolCallId".to_owned(), json!("tc_1"));
        upd.insert(
            "content".to_owned(),
            json!([{ "type": "text", "text": "replaced" }]),
        );
        upd.insert("status".to_owned(), json!("in_progress"));
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", upd),
            None,
            &mut ids,
            2,
        );
        let part = find_tool_call_part(&msgs, "tc_1").unwrap();
        assert_eq!(part.detail, "replaced");
        assert_eq!(part.status, "in_progress");

        // Status-only update leaves content untouched.
        let mut status_only = serde_json::Map::new();
        status_only.insert("toolCallId".to_owned(), json!("tc_1"));
        status_only.insert("status".to_owned(), json!("completed"));
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", status_only),
            None,
            &mut ids,
            3,
        );
        let part = find_tool_call_part(&msgs, "tc_1").unwrap();
        assert_eq!(part.detail, "replaced");
        assert_eq!(part.status, "completed");

        // Foreground shell bytes arrive on the standard terminal frames and
        // append to the card; the exit frame (an object, even empty) closes it.
        let mut chunk = serde_json::Map::new();
        chunk.insert("terminalId".to_owned(), json!("tc_1"));
        chunk.insert("data".to_owned(), json!("bGluZTEK"));
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("terminal_output_chunk", chunk),
            None,
            &mut ids,
            4,
        );
        let part = find_tool_call_part(&msgs, "tc_1").unwrap();
        assert_eq!(part.detail, "replacedline1\n");
        let mut exit = serde_json::Map::new();
        exit.insert("terminalId".to_owned(), json!("tc_1"));
        exit.insert("exitStatus".to_owned(), json!({ "exitCode": 2 }));
        exit.insert("capabilities".to_owned(), json!(null));
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("terminal_update", exit),
            None,
            &mut ids,
            4,
        );
        let part = find_tool_call_part(&msgs, "tc_1").unwrap();
        assert_eq!(part.status, "failed");
        // An announce with no exitStatus is a no-op in the transcript.
        let mut announce = serde_json::Map::new();
        announce.insert("terminalId".to_owned(), json!("tc_1"));
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("terminal_update", announce),
            None,
            &mut ids,
            4,
        );
        assert_eq!(find_tool_call_part(&msgs, "tc_1").unwrap().status, "failed");
        // A legacy `_meta.zcode.terminalOutput` carrier is not read on V2.
        let mut legacy = serde_json::Map::new();
        legacy.insert("toolCallId".to_owned(), json!("tc_1"));
        legacy.insert(
            "_meta".to_owned(),
            json!({ "zcode": { "terminalOutput": { "terminalId": "t_1", "data": "legacy\n" } } }),
        );
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", legacy),
            None,
            &mut ids,
            4,
        );
        assert_eq!(
            find_tool_call_part(&msgs, "tc_1").unwrap().detail,
            "replacedline1\n"
        );

        // An update with NO content blocks and a rawOutput string: the empty
        // chunk falls through to the raw output (JS `chunk || rawOut`).
        let mut raw = serde_json::Map::new();
        raw.insert("toolCallId".to_owned(), json!("tc_1"));
        raw.insert("rawOutput".to_owned(), json!("raw fallback"));
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", raw),
            None,
            &mut ids,
            5,
        );
        let part = find_tool_call_part(&msgs, "tc_1").unwrap();
        assert_eq!(part.detail, "raw fallback");

        let mut with_diff = serde_json::Map::new();
        with_diff.insert("toolCallId".to_owned(), json!("tc_1"));
        with_diff.insert(
            "content".to_owned(),
            json!([{
                "type": "diff",
                "changes": [{ "operation": "add", "path": "/a" }],
                "patch": {
                    "format": "git_patch",
                    "text": "diff --git /a /a\n--- /dev/null\n+++ /a\n@@ -0,0 +1,1 @@\n+n\n"
                }
            }]),
        );
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", with_diff),
            None,
            &mut ids,
            6,
        );
        let part = find_tool_call_part(&msgs, "tc_1").unwrap();
        assert_eq!(part.diffs.as_ref().map(|d| d.len()), Some(1));

        let mut text_only = serde_json::Map::new();
        text_only.insert("toolCallId".to_owned(), json!("tc_1"));
        text_only.insert(
            "content".to_owned(),
            json!([{ "type": "text", "text": "final" }]),
        );
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", text_only),
            None,
            &mut ids,
            7,
        );
        let part = find_tool_call_part(&msgs, "tc_1").unwrap();
        assert_eq!(part.diffs, None);
        assert_eq!(part.detail, "final");
    }

    #[test]
    fn tool_call_update_targets_only_the_matching_call_in_a_merged_run() {
        // Adjacent calls without message ids merge into ONE assistant message
        // (the collapsed tool-run card). An update for the last call rewrote
        // EVERY card's detail/status before the toolCallId filter — the
        // "merged messages all become the last one" bug (2026-10-22).
        let mut msgs = Vec::new();
        let mut ids = factory();
        for (cid, name) in [("tc_1", "Bash: one"), ("tc_2", "Bash: two")] {
            let mut call = serde_json::Map::new();
            call.insert("toolCallId".to_owned(), json!(cid));
            call.insert("title".to_owned(), json!(name));
            call.insert("status".to_owned(), json!("pending"));
            apply_one(
                &mut msgs,
                &SessionUpdate::with_rest("tool_call_update", call),
                None,
                &mut ids,
                1,
            );
        }
        assert_eq!(msgs.len(), 1, "both calls merge into one message");

        let mut upd = serde_json::Map::new();
        upd.insert("toolCallId".to_owned(), json!("tc_2"));
        upd.insert(
            "content".to_owned(),
            json!([{ "type": "text", "text": "second output" }]),
        );
        upd.insert("status".to_owned(), json!("completed"));
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", upd),
            None,
            &mut ids,
            2,
        );
        let first = find_tool_call_part(&msgs, "tc_1").unwrap();
        let second = find_tool_call_part(&msgs, "tc_2").unwrap();
        assert_eq!(first.detail, "");
        assert_eq!(first.status, "pending");
        assert_eq!(second.detail, "second output");
        assert_eq!(second.status, "completed");
    }

    #[test]
    fn a_compaction_is_a_lifecycle_row() {
        let mut msgs = Vec::new();
        let mut ids = factory();
        let row = |id: &str, status: &str| {
            SessionUpdate::with_rest(
                "compaction_update",
                serde_json::Map::from_iter([
                    ("compactionId".to_owned(), json!(id)),
                    ("status".to_owned(), json!(status)),
                ]),
            )
        };
        fn compaction(m: &ChatMessage) -> &CompactionPart {
            match m.parts.first() {
                Some(ChatPart::Compaction(c)) => c,
                other => panic!("expected a compaction row, got {other:?}"),
            }
        }

        // Live: the start creates a spinner row; the end patches it in place
        // and carries no summary.
        assert_eq!(
            apply_one(
                &mut msgs,
                &row("compact_a", "in_progress"),
                None,
                &mut ids,
                1
            ),
            ApplyPatch::Messages
        );
        assert_eq!(msgs.len(), 1);
        assert_eq!(compaction(&msgs[0]).status, "in_progress");
        assert_eq!(
            apply_one(&mut msgs, &row("compact_a", "completed"), None, &mut ids, 2),
            ApplyPatch::Messages
        );
        assert_eq!(msgs.len(), 1);
        let done = compaction(&msgs[0]);
        assert_eq!(done.status, "completed");
        assert_eq!((done.summary.clone(), done.error.clone()), (None, None));

        // Replay: a completed row with its summary; the fold flags ride `_meta`.
        let replayed = SessionUpdate::with_rest(
            "compaction_update",
            serde_json::Map::from_iter([
                ("compactionId".to_owned(), json!("histfold_1")),
                ("status".to_owned(), json!("completed")),
                (
                    "summary".to_owned(),
                    json!([{ "type": "text", "text": "Earlier work, summarized." }]),
                ),
                (
                    "_meta".to_owned(),
                    json!({ "zcode": { "title": "Compact summary", "collapsed": "compact" } }),
                ),
            ]),
        );
        assert_eq!(
            apply_one(&mut msgs, &replayed, None, &mut ids, 3),
            ApplyPatch::Messages
        );
        assert_eq!(msgs.len(), 2);
        assert_eq!(
            compaction(&msgs[1]).summary.as_deref(),
            Some("Earlier work, summarized.")
        );

        // A failure that lands without a start still leaves its divider.
        let failed = SessionUpdate::with_rest(
            "compaction_update",
            serde_json::Map::from_iter([
                ("compactionId".to_owned(), json!("compact_b")),
                ("status".to_owned(), json!("failed")),
                (
                    "error".to_owned(),
                    json!({ "message": "context was not compressed" }),
                ),
            ]),
        );
        assert_eq!(
            apply_one(&mut msgs, &failed, None, &mut ids, 4),
            ApplyPatch::Messages
        );
        assert_eq!(msgs.len(), 3);
        assert_eq!(
            compaction(&msgs[2]).error.as_deref(),
            Some("context was not compressed")
        );

        // Anything else is not a lifecycle (additive-only contract).
        let odd = row("compact_c", "paused");
        assert_eq!(
            apply_one(&mut msgs, &odd, None, &mut ids, 5),
            ApplyPatch::Nothing
        );
        assert_eq!(msgs.len(), 3);

        // The row survives the snapshot cache round-trip.
        let back: Vec<ChatMessage> =
            serde_json::from_str(&serde_json::to_string(&msgs).unwrap()).expect("serializable");
        assert_eq!(back, msgs);
    }

    #[test]
    fn session_level_kinds_carry_their_own_values() {
        let mut msgs = Vec::new();
        let mut ids = factory();

        // V2 nests the entries under `plan`.
        let plan = SessionUpdate::with_rest(
            "plan_update",
            serde_json::Map::from_iter([(
                "plan".to_owned(),
                json!({
                    "type": "items",
                    "planId": "plan",
                    "entries": [
                        { "content": "step one", "status": "completed" },
                        { "content": "step two", "status": "pending" },
                        { "status": "no content dropped" },
                    ]
                }),
            )]),
        );
        assert_eq!(
            apply_one(&mut msgs, &plan, None, &mut ids, 1),
            ApplyPatch::Plan(Some(vec![
                PlanEntry {
                    content: "step one".into(),
                    status: Some("completed".into()),
                },
                PlanEntry {
                    content: "step two".into(),
                    status: Some("pending".into()),
                },
            ]))
        );
        // The bridge's spelling of an emptied plan clears the snapshot.
        let removed = SessionUpdate::with_rest(
            "plan_removed",
            serde_json::Map::from_iter([("planId".to_owned(), json!("plan"))]),
        );
        assert_eq!(
            apply_one(&mut msgs, &removed, None, &mut ids, 2),
            ApplyPatch::Plan(None)
        );

        let usage = SessionUpdate::with_rest(
            "usage_update",
            serde_json::Map::from_iter([
                ("used".to_owned(), json!(120)),
                ("size".to_owned(), json!(200)),
            ]),
        );
        assert_eq!(
            apply_one(&mut msgs, &usage, None, &mut ids, 3),
            ApplyPatch::Usage(ContextUsage {
                used: 120,
                size: 200
            })
        );
        // Missing size -> no patch (both numbers required).
        let half = SessionUpdate::with_rest(
            "usage_update",
            serde_json::Map::from_iter([("used".to_owned(), json!(1))]),
        );
        assert_eq!(
            apply_one(&mut msgs, &half, None, &mut ids, 4),
            ApplyPatch::Nothing
        );

        // The mode rides the option list on V2; the V1 spelling is dropped by
        // the bridge and ignored here too.
        let mode = SessionUpdate::with_rest(
            "current_mode_update",
            serde_json::Map::from_iter([("currentModeId".to_owned(), json!("code"))]),
        );
        assert_eq!(
            apply_one(&mut msgs, &mode, None, &mut ids, 5),
            ApplyPatch::Nothing
        );

        let commands = SessionUpdate::with_rest(
            "available_commands_update",
            serde_json::Map::from_iter([(
                "availableCommands".to_owned(),
                json!([{ "name": "init" }, { "description": "no name dropped" }]),
            )]),
        );
        assert_eq!(
            apply_one(&mut msgs, &commands, None, &mut ids, 6),
            ApplyPatch::AvailableCommands(vec![SlashCommand {
                name: "init".into(),
                description: None,
                input: None,
            }])
        );

        // Unknown kinds are ignored (additive-only contract).
        let future = SessionUpdate::new("future_update_kind");
        assert_eq!(
            apply_one(&mut msgs, &future, None, &mut ids, 7),
            ApplyPatch::Nothing
        );

        // A notice is a session-level value, never a transcript part.
        let notice = SessionUpdate::with_rest(
            "notice",
            serde_json::Map::from_iter([
                ("severity".to_owned(), json!("warning")),
                ("title".to_owned(), json!("Plugins degraded")),
                ("description".to_owned(), json!("2 plugins failed to load")),
            ]),
        );
        assert_eq!(
            apply_one(&mut msgs, &notice, None, &mut ids, 9),
            ApplyPatch::Notice(NoticeInfo {
                severity: "warning".into(),
                title: "Plugins degraded".into(),
                description: Some("2 plugins failed to load".into()),
            })
        );
        // An empty notice carries nothing; severity defaults to info.
        let bare = SessionUpdate::new("notice");
        assert_eq!(
            apply_one(&mut msgs, &bare, None, &mut ids, 10),
            ApplyPatch::Nothing
        );
        let untitled = SessionUpdate::with_rest(
            "notice",
            serde_json::Map::from_iter([("description".to_owned(), json!("just a line"))]),
        );
        assert_eq!(
            apply_one(&mut msgs, &untitled, None, &mut ids, 11),
            ApplyPatch::Notice(NoticeInfo {
                severity: "info".into(),
                title: String::new(),
                description: Some("just a line".into()),
            })
        );

        // Empty chunk text is a no-op.
        let empty_chunk = chunk("agent_message_chunk", Some("m_x"), "");
        assert_eq!(
            apply_one(&mut msgs, &empty_chunk, None, &mut ids, 12),
            ApplyPatch::Nothing
        );
    }

    #[test]
    fn whole_messages_render_once() {
        let mut msgs = Vec::new();
        let mut ids = factory();
        let whole = |kind: &str, mid: &str, text: &str| {
            let mut rest = serde_json::Map::new();
            rest.insert(
                "content".to_owned(),
                json!([{ "type": "text", "text": text }]),
            );
            rest.insert("messageId".to_owned(), json!(mid));
            SessionUpdate::with_rest(kind, rest)
        };
        // The optimistic bubble adopted the backend's id from the prompt
        // answer and already shows the text: the bridge's whole-message echo
        // under that id is already rendered.
        apply_one(
            &mut msgs,
            &chunk("user_message_chunk", Some("u-1"), "hi"),
            None,
            &mut ids,
            1,
        );
        assert_eq!(
            apply_one(
                &mut msgs,
                &whole("user_message", "u-1", "hi"),
                None,
                &mut ids,
                2
            ),
            ApplyPatch::Nothing
        );
        assert_eq!(msgs.len(), 1);
        // A whole message nobody rendered yet lands as one message under its
        // id; a user message is addressable (mid = the wire id).
        assert_eq!(
            apply_one(
                &mut msgs,
                &whole("agent_message", "a-1", "hello"),
                None,
                &mut ids,
                3
            ),
            ApplyPatch::Messages
        );
        assert_eq!(msgs[1].id, "a-1");
        assert_eq!(msgs[1].role, ChatRole::Assistant);
        assert_eq!(
            msgs[1].parts,
            vec![ChatPart::Text {
                text: "hello".into()
            }]
        );
        assert_eq!(
            apply_one(
                &mut msgs,
                &whole("user_message", "u-2", "next"),
                None,
                &mut ids,
                4
            ),
            ApplyPatch::Messages
        );
        assert_eq!(msgs[2].mid.as_deref(), Some("u-2"));
        // A thought is a whole message too, as a thought part.
        apply_one(
            &mut msgs,
            &whole("agent_thought", "thought_a2", "hmm"),
            None,
            &mut ids,
            5,
        );
        assert_eq!(
            msgs[3].parts,
            vec![ChatPart::Thought { text: "hmm".into() }]
        );
        // Different text under a known id is a new part of that message, not
        // a duplicate echo.
        apply_one(
            &mut msgs,
            &whole("user_message", "u-2", " and more"),
            None,
            &mut ids,
            6,
        );
        assert_eq!(
            msgs[2].parts,
            vec![ChatPart::Text {
                text: "next and more".into()
            }]
        );
    }

    #[test]
    fn replay_meta_is_read_from_both_placements() {
        // The session/resume answer nests it under _meta.zcode.
        let resume = json!({
            "configOptions": [],
            "_meta": { "zcode": { "replayMeta": {
                "cursor": "c", "hasMore": true, "totalMessages": 99, "lastMessageId": "m_1"
            } } }
        });
        let meta = read_replay_meta(&resume).expect("resume meta");
        assert_eq!(meta.cursor.as_deref(), Some("c"));
        assert_eq!(meta.has_more, Some(true));
        assert_eq!(meta.total_messages, Some(99));
        assert_eq!(meta.last_message_id.as_deref(), Some("m_1"));
        // The _zcode/session/load_earlier answer keeps it top-level.
        let page = json!({ "replayMeta": { "cursor": "p", "hasMore": false } });
        let meta = read_replay_meta(&page).expect("page meta");
        assert_eq!(meta.cursor.as_deref(), Some("p"));
        assert_eq!(meta.has_more, Some(false));
        assert_eq!(meta.total_messages, None);
        assert!(read_replay_meta(&json!({ "replayMeta": "bad" })).is_none());
        assert!(read_replay_meta(&json!({})).is_none());
        assert!(read_replay_meta(&Value::Null).is_none());
    }

    #[test]
    fn a_bare_id_update_creates_and_a_later_one_completes_the_card() {
        // Streaming calls arrive as a bare id first (V2 upsert); the title
        // and the arguments follow in later updates.
        let mut msgs = Vec::new();
        let mut ids = factory();
        let mut bare = serde_json::Map::new();
        bare.insert("toolCallId".to_owned(), json!("tc_stream"));
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", bare),
            None,
            &mut ids,
            1,
        );
        let part = find_tool_call_part(&msgs, "tc_stream").expect("card created");
        assert_eq!(part.tool_name, "tool");
        assert_eq!(part.status, "pending");
        assert_eq!(part.raw_name, None);
        let mut named = serde_json::Map::new();
        named.insert("toolCallId".to_owned(), json!("tc_stream"));
        named.insert("title".to_owned(), json!("Read: src/main.rs"));
        named.insert("name".to_owned(), json!("Read"));
        named.insert("kind".to_owned(), json!("read"));
        named.insert("status".to_owned(), json!("in_progress"));
        named.insert("rawInput".to_owned(), json!({ "file_path": "src/main.rs" }));
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", named),
            None,
            &mut ids,
            2,
        );
        let part = find_tool_call_part(&msgs, "tc_stream").expect("card");
        assert_eq!(part.tool_name, "Read: src/main.rs");
        assert_eq!(part.raw_name.as_deref(), Some("Read"));
        assert_eq!(part.kind.as_deref(), Some("read"));
        assert_eq!(part.status, "in_progress");
        assert_eq!(
            part.raw_input.as_deref(),
            Some("{\n  \"file_path\": \"src/main.rs\"\n}")
        );
        // A title-less creation falls back to the raw name.
        let mut name_only = serde_json::Map::new();
        name_only.insert("toolCallId".to_owned(), json!("tc_name"));
        name_only.insert("name".to_owned(), json!("Grep"));
        apply_one(
            &mut msgs,
            &SessionUpdate::with_rest("tool_call_update", name_only),
            None,
            &mut ids,
            3,
        );
        let part = find_tool_call_part(&msgs, "tc_name").expect("card");
        assert_eq!(part.tool_name, "Grep");
        assert_eq!(part.raw_name.as_deref(), Some("Grep"));
    }

    #[test]
    fn turn_summary_attaches_file_changes_by_id_or_mid_idempotently() {
        let mut msgs = Vec::new();
        let mut ids = factory();
        // One message addressed by id, one addressed by mid.
        let mut u1 = ids.new_message(ChatRole::User, 1);
        u1.id = "u_entity_1".to_owned();
        msgs.push(u1);
        let mut u2 = ids.new_message(ChatRole::User, 2);
        u2.mid = Some("u_entity_2".to_owned());
        msgs.push(u2);

        let summary_update = |row_id: i64, entity_id: &str, files: u64, state: Option<&str>| {
            let mut fc = json!({ "files": files, "additions": 12, "deletions": 4 });
            if let Some(s) = state {
                fc["state"] = json!(s);
            }
            SessionUpdate::with_rest(
                "_zcode_turn_summary",
                serde_json::Map::from_iter([
                    ("rowId".to_owned(), json!(row_id)),
                    ("entityId".to_owned(), json!(entity_id)),
                    ("fileChanges".to_owned(), fc),
                ]),
            )
        };

        let s1 = summary_update(7, "u_entity_1", 2, None);
        assert_eq!(
            apply_one(&mut msgs, &s1, None, &mut ids, 3),
            ApplyPatch::Messages
        );
        assert_eq!(
            msgs[0].file_changes,
            Some(TurnFileChanges {
                files: Some(2),
                additions: Some(12),
                deletions: Some(4),
                state: None,
            })
        );
        assert_eq!(
            msgs[0].turn_ref,
            Some(TurnRef {
                row_id: 7,
                entity_id: "u_entity_1".to_owned(),
            })
        );
        // Re-applying an identical summary is a no-op.
        assert_eq!(
            apply_one(&mut msgs, &s1, None, &mut ids, 4),
            ApplyPatch::Nothing
        );

        // Matches by `mid` as well, and updates state when reverted.
        let s2 = summary_update(9, "u_entity_2", 1, Some("reverted"));
        assert_eq!(
            apply_one(&mut msgs, &s2, None, &mut ids, 5),
            ApplyPatch::Messages
        );
        assert_eq!(
            msgs[1]
                .file_changes
                .as_ref()
                .and_then(|f| f.state.as_deref()),
            Some("reverted")
        );
        assert_eq!(
            msgs[1].turn_ref,
            Some(TurnRef {
                row_id: 9,
                entity_id: "u_entity_2".to_owned(),
            })
        );

        // Missing entityId is ignored.
        let bad = SessionUpdate::new("_zcode_turn_summary");
        assert_eq!(
            apply_one(&mut msgs, &bad, None, &mut ids, 6),
            ApplyPatch::Nothing
        );
    }
}
