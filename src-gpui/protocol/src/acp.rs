//! ACP wire types: `session/update` payloads and content blocks, ported from
//! `src/lib/types.ts`.
//!
//! Deliberately permissive (same doctrine as the TS app): unknown kinds and
//! fields must be ignored. The SessionUpdate union is discriminated by
//! `sessionUpdate` (per the @agentclientprotocol schema), NOT by `kind`; the
//! rest of the object rides along in [`SessionUpdate::rest`] so unknown
//! fields survive a round trip.
//!
//! Server references: `src/handlers/dispatch.ts` (usage_update,
//! config_option_update), `src/handlers/io.ts` (available_commands_update),
//! `src/config/options.ts` (buildConfigOptions).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A generic `session/update` notification. `sessionUpdate` names the kind;
/// everything else is kind-specific and kept raw.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUpdate {
    pub session_update: String,
    /// All fields besides `sessionUpdate`, verbatim.
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub rest: Map<String, Value>,
}

impl SessionUpdate {
    pub fn new(session_update: impl Into<String>) -> Self {
        Self {
            session_update: session_update.into(),
            rest: Map::new(),
        }
    }

    pub fn with_rest(session_update: impl Into<String>, rest: Map<String, Value>) -> Self {
        Self {
            session_update: session_update.into(),
            rest,
        }
    }
}

/// ACP text content block. `type` is the wire discriminator ("text").
///
/// Note: modeled as a plain field rather than serde's internal tagging —
/// `tag` on a struct does not deserialize (serde only supports it on enums),
/// and the app's TS shape is exactly this interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpTextContent {
    pub r#type: String,
    pub text: String,
}

/// ACP structured-diff content block. Edit/Write results ship old/new line
/// sets reconstructed from the backend's patch — NOT a unified-diff string.
/// `type` is the wire discriminator ("diff").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpDiffContent {
    pub r#type: String,
    pub path: String,
    /// JSON null when the file did not exist before the edit.
    pub old_text: Option<String>,
    pub new_text: String,
}

fn as_text_content(v: &Value) -> Option<&str> {
    v.as_object().and_then(|o| {
        if o.get("type").and_then(Value::as_str) == Some("text") {
            o.get("text").and_then(Value::as_str)
        } else {
            None
        }
    })
}

/// The bridge wraps plain results as `{type:"content", content:{type:"text"}}`
/// (Bash output, plan text, question text); unwrap those too.
fn unwrap_text(v: &Value) -> Option<String> {
    if let Some(text) = as_text_content(v) {
        return Some(text.to_owned());
    }
    if v.as_object()
        .map(|o| o.get("type").and_then(Value::as_str) == Some("content"))
        .unwrap_or(false)
    {
        if let Some(inner) = v.get("content") {
            if let Some(text) = as_text_content(inner) {
                return Some(text.to_owned());
            }
        }
    }
    None
}

/// One diff item in its display form, parsed from the standard V2 carrier:
/// `changes[0]` names the path and operation, `patch.text` is the unified
/// git patch. Inside the hunk `-` lines form the old text and `+` lines the
/// new one; context lines belong to both. `--- /dev/null` (or an `add`
/// operation) marks a new file, whose old text is absent.
fn diff_display_form(v: &Value) -> Option<AcpDiffContent> {
    let o = v.as_object()?;
    if o.get("type").and_then(Value::as_str) != Some("diff") {
        return None;
    }
    let change = o.get("changes")?.as_array()?.first()?.as_object()?;
    let operation = change.get("operation").and_then(Value::as_str)?;
    let path = change.get("path").and_then(Value::as_str)?.to_string();
    let patch = o.get("patch")?.as_object()?;
    if patch.get("format").and_then(Value::as_str) != Some("git_patch") {
        return None;
    }
    let text = patch.get("text").and_then(Value::as_str)?;
    let (old_lines, new_lines, dev_null) = parse_git_patch(text);
    Some(AcpDiffContent {
        r#type: "diff".to_string(),
        path,
        old_text: if dev_null || operation == "add" {
            None
        } else {
            Some(join_hunk_lines(&old_lines))
        },
        new_text: join_hunk_lines(&new_lines),
    })
}

/// Recovery of the old/new line sets from a one-hunk git patch. Returns
/// `(old, new, old_is_dev_null)`.
fn parse_git_patch(text: &str) -> (Vec<String>, Vec<String>, bool) {
    let mut old = Vec::new();
    let mut new = Vec::new();
    let mut dev_null = false;
    let mut in_hunk = false;
    for line in text.lines() {
        if line.starts_with("diff --git ") {
            in_hunk = false;
            continue;
        }
        if line.starts_with("@@ ") {
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            if line == "--- /dev/null" {
                dev_null = true;
            }
            continue;
        }
        if line.starts_with('\\') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('-') {
            old.push(rest.to_string());
        } else if let Some(rest) = line.strip_prefix('+') {
            new.push(rest.to_string());
        } else if let Some(rest) = line.strip_prefix(' ') {
            old.push(rest.to_string());
            new.push(rest.to_string());
        }
    }
    (old, new, dev_null)
}

fn join_hunk_lines(lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn blocks_of(content: &Value) -> Vec<&Value> {
    match content {
        Value::Array(items) => items.iter().collect(),
        Value::Null => Vec::new(),
        other => vec![other],
    }
}

/// Chunk content is a SINGLE ContentBlock on the wire; tool_call_update
/// content is an ARRAY of blocks. Accept both, concatenating every text
/// fragment (the TS `contentText` helper).
pub fn content_text(content: &Value) -> String {
    let mut out = String::new();
    for block in blocks_of(content) {
        if let Some(text) = unwrap_text(block) {
            out.push_str(&text);
        }
    }
    out
}

/// Extract every structured-diff block (the TS `contentDiffBlocks` helper).
pub fn content_diff_blocks(content: &Value) -> Vec<AcpDiffContent> {
    blocks_of(content)
        .into_iter()
        .filter_map(diff_display_form)
        .collect()
}

/// One entry of a `config_option_update` / session-load `configOptions`
/// array. Shape matches the bridge's buildConfigOptions output
/// (id: model | mode | thought).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigOption {
    /// `id` on the V1 wire, `configId` on V2 — the same option either way.
    #[serde(alias = "configId")]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<ConfigOptionChoice>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigOptionChoice {
    pub value: String,
    pub name: String,
}

/// usage_update session/update payload — the editor's context bar data.
/// Server: `{used, size}` (handlers/dispatch.ts dispatchUsageDelta).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    pub used: u64,
    pub size: u64,
}

/// available_commands_update entry (ACP AvailableCommand shape): the bridge's
/// slash commands, advertised per session after load (overwrite semantics).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlashCommand {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<SlashCommandInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommandInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn content_text_accepts_single_block_and_array() {
        assert_eq!(content_text(&json!({ "type": "text", "text": "hi" })), "hi");
        assert_eq!(
            content_text(&json!([
                { "type": "text", "text": "a" },
                { "type": "content", "content": { "type": "text", "text": "b" } },
                { "type": "diff", "path": "x", "newText": "n" }
            ])),
            "ab"
        );
        assert_eq!(content_text(&Value::Null), "");
    }

    fn diff_block(path: &str, operation: &str, patch: &str) -> Value {
        json!({
            "type": "diff",
            "changes": [{ "operation": operation, "path": path }],
            "patch": { "format": "git_patch", "text": patch }
        })
    }

    #[test]
    fn content_diff_blocks_filters_non_diff() {
        let blocks = content_diff_blocks(&json!([
            { "type": "text", "text": "no" },
            diff_block(
                "/a",
                "modify",
                "diff --git /a /a\n--- /a\n+++ /a\n@@ -1,1 +1,1 @@\n-x\n+y\n"
            ),
            { "type": "diff", "path": "/legacy", "oldText": "o", "newText": "n" },
            { "type": "diff", "changes": [{ "path": "/c" }], "patch": { "format": "git_patch", "text": "" } }
        ]));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].path, "/a");
        assert_eq!(blocks[0].old_text.as_deref(), Some("x\n"));
        assert_eq!(blocks[0].new_text, "y\n");
    }

    #[test]
    fn content_diff_blocks_reads_changes_and_the_git_patch() {
        let blocks = content_diff_blocks(&json!([
            diff_block(
                "/a",
                "modify",
                "diff --git /a /a\n--- /a\n+++ /a\n@@ -1,2 +1,2 @@\n-one\n-two\n+uno\n+dos\n"
            ),
            diff_block(
                "/b",
                "add",
                "diff --git /b /b\n--- /dev/null\n+++ /b\n@@ -0,0 +1,1 @@\n+new\n"
            ),
            diff_block(
                "/c",
                "modify",
                "diff --git /c /c\n--- /c\n+++ /c\n@@ -1,2 +1,2 @@\n same\n-old\n+new\n"
            ),
            {
                "type": "diff",
                "changes": [{ "operation": "modify", "path": "/d" }],
                "_meta": { "zcode": { "diff": { "path": "/d", "oldText": "o", "newText": "n" } } }
            }
        ]));
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].path, "/a");
        assert_eq!(blocks[0].old_text.as_deref(), Some("one\ntwo\n"));
        assert_eq!(blocks[0].new_text, "uno\ndos\n");
        assert_eq!(blocks[1].path, "/b");
        assert_eq!(blocks[1].old_text, None);
        assert_eq!(blocks[1].new_text, "new\n");
        assert_eq!(blocks[2].path, "/c");
        assert_eq!(blocks[2].old_text.as_deref(), Some("same\nold\n"));
        assert_eq!(blocks[2].new_text, "same\nnew\n");
    }

    #[test]
    fn config_option_accepts_the_v2_config_id() {
        let v2: ConfigOption = serde_json::from_value(json!({
            "configId": "model", "category": "model", "currentValue": "gpt"
        }))
        .unwrap();
        assert_eq!(v2.id, "model");
        assert_eq!(v2.category.as_deref(), Some("model"));
        let v1: ConfigOption = serde_json::from_value(json!({ "id": "mode" })).unwrap();
        assert_eq!(v1.id, "mode");
    }
}
