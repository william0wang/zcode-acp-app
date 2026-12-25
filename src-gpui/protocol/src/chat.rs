//! Internal chat model (client-side, persisted in session snapshots), ported
//! from `src/lib/types.ts`. Not a wire contract — but it round-trips through
//! the same JSON storage the TS app uses, so field spellings are frozen.

use serde::{Deserialize, Serialize};

use crate::acp::AcpDiffContent;

/// The tool-call card shape of the chat stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallPart {
    pub tool_call_id: String,
    pub tool_name: String,
    pub detail: String,
    pub status: String,
    /// ACP tool kind (execute/edit/read/search/fetch/switch_mode/other…) for
    /// icon + colour mapping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Raw backend tool name from `_meta.claudeCode.toolName` (e.g. "Bash"),
    /// distinct from `toolName` which holds the wire title "Bash: npm test".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_name: Option<String>,
    /// Pretty-printed `tool_call.rawInput`, filled at creation (updates never
    /// carry it). A live call with no output yet — a sub-agent dispatch
    /// streams nothing until it finishes — shows it as the card body instead
    /// of an empty fold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<String>,
    /// Streaming arguments (V2 `_meta.zcode.partialInput`): the call's input
    /// as the model is still writing it. Stands in for `raw_input` on a live
    /// card; a completed card shows only the real `raw_input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_input: Option<String>,
    /// Replay-only harness fold (`_meta.zcode.kind` on `histfold_`
    /// tool_calls, server 0.6.0): "context-handoff" | "tool-transcript".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fold_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diffs: Option<Vec<AcpDiffContent>>,
}

/// A context compaction in the transcript (V2 `compaction_update`): a
/// spinner row while it runs, a divider once it ended. The summary exists on
/// replayed rows only — the live completion reports the outcome alone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionPart {
    pub id: String,
    /// `in_progress` | `completed` | `failed` | `cancelled`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One rendered part of a chat message (TS `ChatPart` union, tagged by
/// `type`): plain text, thought text, prompt-attachment image, a tool call
/// card, or a compaction row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ChatPart {
    Text {
        text: String,
    },
    Thought {
        text: String,
    },
    /// Prompt attachment echo: `image` holds a display data URL.
    Image {
        image: String,
    },
    ToolCall(ToolCallPart),
    Compaction(CompactionPart),
}

/// A compressed prompt attachment ready for the wire (ADR 0007): base64
/// without the data-url prefix — exactly the ACP image block payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentDraft {
    pub data: String,
    pub mime_type: String,
}

/// A queued prompt: text plus staged attachments (persisted across restarts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptDraft {
    pub text: String,
    pub images: Vec<AttachmentDraft>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    User,
    Assistant,
}

/// A finished turn's file-change counts (`_zcode_turn_summary`, V2), attached
/// to the user message that started the turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnFileChanges {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

/// Handle addressing a turn's file-change detail and rewind queries
/// (`_zcode/rewind/*`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnRef {
    pub row_id: i64,
    pub entity_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub id: String,
    pub role: ChatRole,
    pub parts: Vec<ChatPart>,
    pub created_at: u64,
    /// Replay-only: harness-injected context handoff rendered collapsed
    /// instead of a wall of user text (`_meta.zcode.collapsed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed: Option<bool>,
    /// Rewind handle (bridge spec §4.3): present iff this row carries the
    /// backend's message id — a replayed row through `_meta.zcode.mid`, and
    /// on ACP V2 the locally sent prompt too (the bridge echoes an inserted
    /// user message under the id `session/prompt` answered with, which the
    /// bubble adopts). Presence is the UI's addressable gate next to the
    /// held rewind cursor (`cursor_update`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid: Option<String>,
    /// File-change summary for the turn this user message started (V2
    /// `_zcode_turn_summary`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_changes: Option<TurnFileChanges>,
    /// Handle for `_zcode/rewind/file_changes|preview|apply` on this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_ref: Option<TurnRef>,
}

/// Last completed turn's speed readout (title bar): output tokens, wall
/// seconds, and tps — the rate the bridge publishes, rounded here (bridge
/// ADR-0037's 2026-12-11 amendment); on an older bridge it is output tokens
/// over the LLM-only seconds the bridge reports (`llmMs`; wall seconds when
/// that is absent too). Seeded by a turn's idle state snapshot; persisted in
/// the session snapshot so switches/reconnects keep it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnStats {
    pub tps: f64,
    pub output_tokens: u64,
    pub seconds: f64,
}
