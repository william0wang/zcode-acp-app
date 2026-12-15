//! V2 turn file-change detail and file-rewind payloads (`_zcode/rewind/*`),
//! mirroring `src/store/appStore.ts` (`parseChangeDetail` / `parseRewindPreview`).
//!
//! All parsers follow the crate's permissive wire doctrine: unknown keys are
//! ignored, missing numeric fields default to 0, and nameless rows are dropped.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One recorded patch hunk inside a changed file (`items[].patches[]`).
/// `lines` are the `+` / `-` / space-prefixed hunk body. The start lines are
/// the `structuredPatch` ones: where the hunk sits in the old / new file
/// (1-based; 0 for a side it does not touch, or when the wire omits them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangePatchHunk {
    pub lines: Vec<String>,
    pub old_start: u32,
    pub new_start: u32,
}

/// One changed file in a `_zcode/rewind/file_changes` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeFile {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
    pub write_count: u64,
    pub tool_names: Vec<String>,
    pub patches: Vec<ChangePatchHunk>,
}

/// Top-level aggregate counts of a `_zcode/rewind/file_changes` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSummary {
    pub files: u64,
    pub additions: u64,
    pub deletions: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

/// Parsed `_zcode/rewind/file_changes` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedChangeDetail {
    pub summary: ChangeSummary,
    pub files: Vec<ChangeFile>,
}

/// What a safe file restore does on disk (`restore` original bytes or `delete`
/// a file created during the turn).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RewindSafeAction {
    Restore,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindSafeFile {
    pub path: String,
    pub action: RewindSafeAction,
    pub operation_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindUnsafeFile {
    pub path: String,
    pub reason: String,
    pub operation_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindIgnoredFile {
    pub path: String,
    pub operation_count: u64,
}

/// Parsed `_zcode/rewind/preview` response: what a restore can, cannot, and
/// ignores (files written by shell commands).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindPreview {
    pub can_apply: bool,
    pub safe_files: Vec<RewindSafeFile>,
    pub unsafe_files: Vec<RewindUnsafeFile>,
    pub ignored_files: Vec<RewindIgnoredFile>,
}

fn wire_u64(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            })
            .unwrap_or(0),
        _ => 0,
    }
}

fn wire_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_owned)
}

fn wire_strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn wire_rows(v: Option<&Value>) -> impl Iterator<Item = &serde_json::Map<String, Value>> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

/// Parses a `_zcode/rewind/file_changes` answer.
pub fn parse_change_detail(raw: &Value) -> ParsedChangeDetail {
    let summary = ChangeSummary {
        files: wire_u64(raw.get("files")),
        additions: wire_u64(raw.get("additions")),
        deletions: wire_u64(raw.get("deletions")),
        state: wire_str(raw.get("state")).filter(|s| !s.is_empty()),
    };
    let files = wire_rows(raw.get("items"))
        .filter_map(|item| {
            let path = wire_str(item.get("path")).filter(|p| !p.is_empty())?;
            let patches = wire_rows(item.get("patches"))
                .map(|hunk| ChangePatchHunk {
                    lines: wire_strings(hunk.get("lines")),
                    old_start: wire_u64(hunk.get("oldStart")).min(u32::MAX as u64) as u32,
                    new_start: wire_u64(hunk.get("newStart")).min(u32::MAX as u64) as u32,
                })
                .collect();
            Some(ChangeFile {
                path,
                additions: wire_u64(item.get("additions")),
                deletions: wire_u64(item.get("deletions")),
                write_count: wire_u64(item.get("writeCount")),
                tool_names: wire_strings(item.get("toolNames")),
                patches,
            })
        })
        .collect();
    ParsedChangeDetail { summary, files }
}

/// Parses a `_zcode/rewind/preview` answer. Returns `None` when the wire value
/// is not an object.
pub fn parse_rewind_preview(raw: &Value) -> Option<RewindPreview> {
    let obj = raw.as_object()?;
    let safe_files = wire_rows(obj.get("safeFiles"))
        .filter_map(|row| {
            let path = wire_str(row.get("path")).filter(|p| !p.is_empty())?;
            let action = match row.get("action").and_then(Value::as_str) {
                Some("delete") => RewindSafeAction::Delete,
                _ => RewindSafeAction::Restore,
            };
            Some(RewindSafeFile {
                path,
                action,
                operation_count: wire_u64(row.get("operationCount")),
            })
        })
        .collect();
    let unsafe_files = wire_rows(obj.get("unsafeFiles"))
        .filter_map(|row| {
            let path = wire_str(row.get("path")).filter(|p| !p.is_empty())?;
            Some(RewindUnsafeFile {
                path,
                reason: wire_str(row.get("reason")).unwrap_or_default(),
                operation_count: wire_u64(row.get("operationCount")),
                message: wire_str(row.get("message")).filter(|m| !m.is_empty()),
            })
        })
        .collect();
    let ignored_files = wire_rows(obj.get("ignoredFiles"))
        .filter_map(|row| {
            let path = wire_str(row.get("path")).filter(|p| !p.is_empty())?;
            Some(RewindIgnoredFile {
                path,
                operation_count: wire_u64(row.get("operationCount")),
            })
        })
        .collect();
    Some(RewindPreview {
        can_apply: obj.get("canApply").and_then(Value::as_bool) == Some(true),
        safe_files,
        unsafe_files,
        ignored_files,
    })
}

/// Checks a `_zcode/rewind/apply` answer (`{ ack: { status, message? } }`).
/// Only `status == "accepted"` succeeds; anything else returns the failure
/// message or status string.
pub fn parse_rewind_apply_ack(raw: &Value) -> Result<(), String> {
    let ack = raw.get("ack");
    let status = ack.and_then(|a| a.get("status")).and_then(Value::as_str);
    if status == Some("accepted") {
        return Ok(());
    }
    let detail = ack
        .and_then(|a| a.get("message"))
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
        .or(status)
        .unwrap_or("rewind was not applied");
    Err(detail.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_change_detail_reads_summary_items_and_patches() {
        let parsed = parse_change_detail(&json!({
            "files": 2,
            "additions": 14,
            "deletions": 3,
            "state": "applied",
            "items": [
                {
                    "path": "src/main.rs",
                    "additions": 10,
                    "deletions": 2,
                    "writeCount": 2,
                    "toolNames": ["Edit", "Write"],
                    "patches": [
                        { "lines": ["@@ -1,2 +1,3 @@", "-old", "+new"], "oldStart": 1, "newStart": 1 },
                        { "lines": [" ctx", "+added"] }
                    ]
                },
                {
                    "path": "",
                    "additions": 99
                },
                {
                    "path": "README.md",
                    "additions": 4,
                    "deletions": 1
                }
            ]
        }));
        assert_eq!(
            parsed.summary,
            ChangeSummary {
                files: 2,
                additions: 14,
                deletions: 3,
                state: Some("applied".to_owned()),
            }
        );
        assert_eq!(parsed.files.len(), 2);
        assert_eq!(parsed.files[0].path, "src/main.rs");
        assert_eq!(parsed.files[0].write_count, 2);
        assert_eq!(parsed.files[0].tool_names, vec!["Edit", "Write"]);
        assert_eq!(
            parsed.files[0].patches[0].lines,
            vec!["@@ -1,2 +1,3 @@", "-old", "+new"]
        );
        // The hunk's place in the file rides along; a wire value that is
        // missing (or not a number) reads as 0.
        assert_eq!(parsed.files[0].patches[0].old_start, 1);
        assert_eq!(parsed.files[0].patches[0].new_start, 1);
        assert_eq!(parsed.files[0].patches[1].old_start, 0);
        assert_eq!(parsed.files[0].patches[1].new_start, 0);
        assert_eq!(parsed.files[1].path, "README.md");
        assert_eq!(parsed.files[1].write_count, 0);
        assert!(parsed.files[1].patches.is_empty());
    }

    #[test]
    fn parse_rewind_preview_buckets_safe_unsafe_and_ignored() {
        let preview = parse_rewind_preview(&json!({
            "canApply": true,
            "safeFiles": [
                { "path": "src/a.rs", "action": "restore", "operationCount": 2 },
                { "path": "src/new.rs", "action": "delete", "operationCount": 1 },
                { "path": "", "action": "restore" }
            ],
            "unsafeFiles": [
                {
                    "path": "src/b.rs",
                    "reason": "external_modified",
                    "operationCount": 1,
                    "message": "edited outside session"
                }
            ],
            "ignoredFiles": [
                { "path": "dist/out.js", "operationCount": 3 }
            ]
        }))
        .expect("object parses");

        assert!(preview.can_apply);
        assert_eq!(preview.safe_files.len(), 2);
        assert_eq!(preview.safe_files[0].action, RewindSafeAction::Restore);
        assert_eq!(preview.safe_files[1].action, RewindSafeAction::Delete);
        assert_eq!(preview.unsafe_files.len(), 1);
        assert_eq!(preview.unsafe_files[0].reason, "external_modified");
        assert_eq!(
            preview.unsafe_files[0].message.as_deref(),
            Some("edited outside session")
        );
        assert_eq!(preview.ignored_files.len(), 1);
        assert_eq!(preview.ignored_files[0].operation_count, 3);
        assert!(parse_rewind_preview(&json!(null)).is_none());
    }

    #[test]
    fn parse_rewind_apply_ack_requires_accepted_status() {
        assert_eq!(
            parse_rewind_apply_ack(&json!({ "ack": { "status": "accepted" } })),
            Ok(())
        );
        assert_eq!(
            parse_rewind_apply_ack(&json!({
                "ack": { "status": "rejected", "message": "stale revision" }
            })),
            Err("stale revision".to_owned())
        );
        assert_eq!(
            parse_rewind_apply_ack(&json!({ "ack": { "status": "stale" } })),
            Err("stale".to_owned())
        );
        assert_eq!(
            parse_rewind_apply_ack(&json!({})),
            Err("rewind was not applied".to_owned())
        );
    }
}
