//! Background work of a session on the V2 wire (app ADR-0011; server
//! ADR-0039 B6): background shells (terminals), subagents (child sessions)
//! and workflow runs (tool calls). Pure functions over one session's task
//! list — [`crate::session::SessionCore`] owns the per-session maps and the
//! child → parent index. Port of the TS `src/store/background.ts` (its vitest
//! suite is ported below as the equivalence anchor).
//!
//! The session's `state_update` snapshots carry the `background` list — the
//! authority on what is still live — and each item is described by its own
//! update kind: `terminal_update` / `terminal_output_chunk` for a shell,
//! `subagent_update` for a subagent (its transcript arrives as
//! `session/update` frames addressed to the CHILD id), and a
//! `tool_call_update` carrying cancel capabilities for a workflow run (no
//! ordinary tool-card update has them).

use base64::Engine;
use serde_json::Value;

use crate::acp::SessionUpdate;

/// Output kept per terminal: the tail is what a dock pane is seeded with
/// after a resume and what a finished shell shows (the bridge itself keeps
/// 8 KiB).
pub const OUTPUT_TAIL_BYTES: usize = 16_384;

/// Update kinds that can change a session's background view — the store's
/// pre-filter on the update path.
pub const BACKGROUND_KINDS: [&str; 5] = [
    "state_update",
    "terminal_update",
    "terminal_output_chunk",
    "subagent_update",
    "tool_call_update",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    fn of(status: &str) -> Option<Self> {
        match status {
            "in_progress" | "pending" | "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// A background shell (`terminal_update` / `terminal_output_chunk`).
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalTask {
    pub terminal_id: String,
    pub title: String,
    /// Output tail: streamed chunks append; a resume replays the tail the
    /// bridge kept (the launching tool card carries only a reference).
    pub output: String,
    pub status: TaskStatus,
    pub exit_code: Option<i64>,
    pub cancellable: bool,
    /// The listener's task id (`_meta.zcode.taskId`), when the bridge named it.
    pub task_id: Option<String>,
}

/// A subagent (`subagent_update`). `session_id` is the CHILD session: its
/// transcript arrives as `session/update` frames addressed to that id.
#[derive(Debug, Clone, PartialEq)]
pub struct SubagentTask {
    pub session_id: String,
    pub title: String,
    /// `Idle` without a stop reason is a lull between the child's own turns
    /// — still live while the session's `background` list names it.
    pub state: TaskPhase,
    pub stop_reason: Option<String>,
    pub error: Option<String>,
    pub cancellable: bool,
    pub task_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskPhase {
    Running,
    Idle,
}

/// A workflow run (`tool_call_update` carrying cancel capabilities).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowTask {
    pub tool_call_id: String,
    pub status: TaskStatus,
    pub cancellable: bool,
    /// The listener's task id — a workflow run's is its run id — when the
    /// bridge named it on the registration: what a workflow page's Stop
    /// matches when no instance owns the row.
    pub task_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BackgroundTask {
    Terminal(TerminalTask),
    Subagent(SubagentTask),
    Workflow(WorkflowTask),
}

/// One item of a session's `background` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundItem {
    Terminal { terminal_id: String },
    Subagent { session_id: String },
    ToolCall { tool_call_id: String },
}

/// The background view of one session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BackgroundState {
    /// In activation order (oldest first): a new task is appended, and a
    /// finished subagent that resumes moves to the end because it is newly
    /// active work. Finished items linger until dismissed. Views iterate
    /// this backwards to show the newest first.
    pub tasks: Vec<BackgroundTask>,
    /// The latest snapshot's list: what is still live. `None` until the
    /// bridge reported one.
    pub listed: Option<Vec<BackgroundItem>>,
}

fn str_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_owned)
}

fn obj_of(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| v.is_object())
}

/// `capabilities: {cancel: {}}` — the bridge's marker of cancellable work.
fn has_cancel(capabilities: Option<&Value>) -> bool {
    obj_of(capabilities)
        .and_then(|c| c.get("cancel"))
        .is_some_and(|c| c.is_object())
}

/// A terminal's `output.data` / chunk `data` (base64 on the wire) as text.
pub fn decode_terminal_data(data: &str) -> Option<String> {
    if data.is_empty() {
        return Some(String::new());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    String::from_utf8(bytes).ok()
}

pub fn parse_background_items(raw: &[Value]) -> Vec<BackgroundItem> {
    raw.iter()
        .filter_map(|r| {
            let kind = r.get("type")?.as_str()?;
            match kind {
                "terminal" => Some(BackgroundItem::Terminal {
                    terminal_id: r.get("terminalId")?.as_str()?.to_owned(),
                }),
                "subagent" => Some(BackgroundItem::Subagent {
                    session_id: r.get("sessionId")?.as_str()?.to_owned(),
                }),
                "tool_call" => Some(BackgroundItem::ToolCall {
                    tool_call_id: r.get("toolCallId")?.as_str()?.to_owned(),
                }),
                _ => None,
            }
        })
        .collect()
}

impl BackgroundTask {
    /// Stable identity (view state, dismissal, cancel).
    pub fn key(&self) -> String {
        match self {
            Self::Terminal(t) => format!("terminal:{}", t.terminal_id),
            Self::Subagent(s) => format!("subagent:{}", s.session_id),
            Self::Workflow(w) => format!("tool_call:{}", w.tool_call_id),
        }
    }

    /// Still in flight as far as this client knows.
    pub fn is_live(&self) -> bool {
        match self {
            Self::Terminal(t) => t.status == TaskStatus::Running,
            Self::Subagent(s) => s.stop_reason.is_none(),
            Self::Workflow(w) => w.status == TaskStatus::Running,
        }
    }

    /// Whether the cancel control is offered.
    pub fn cancellable(&self) -> bool {
        match self {
            Self::Terminal(t) => t.cancellable,
            Self::Subagent(s) => s.cancellable,
            Self::Workflow(w) => w.cancellable,
        }
    }

    fn same_work(&self, item: &BackgroundItem) -> bool {
        match (self, item) {
            (Self::Terminal(t), BackgroundItem::Terminal { terminal_id }) => {
                t.terminal_id == *terminal_id
            }
            (Self::Subagent(s), BackgroundItem::Subagent { session_id }) => {
                s.session_id == *session_id
            }
            (Self::Workflow(w), BackgroundItem::ToolCall { tool_call_id }) => {
                w.tool_call_id == *tool_call_id
            }
            _ => false,
        }
    }

    pub(crate) fn set_cancellable(&mut self, cancellable: bool) {
        match self {
            Self::Terminal(t) => t.cancellable = cancellable,
            Self::Subagent(s) => s.cancellable = cancellable,
            Self::Workflow(w) => w.cancellable = cancellable,
        }
    }
}

impl BackgroundState {
    pub fn live_count(&self) -> usize {
        self.tasks.iter().filter(|t| t.is_live()).count()
    }

    pub fn task_mut(&mut self, key: &str) -> Option<&mut BackgroundTask> {
        self.tasks.iter_mut().find(|t| t.key() == key)
    }

    /// Take one item off the list (dismissed, or the bridge no longer knows it).
    pub fn remove(&mut self, key: &str) -> Option<BackgroundTask> {
        let at = self.tasks.iter().position(|t| t.key() == key)?;
        Some(self.tasks.remove(at))
    }

    /// The live subagent whose child session is `session_id`.
    pub fn subagent_of(&self, session_id: &str) -> Option<&SubagentTask> {
        self.tasks.iter().find_map(|t| match t {
            BackgroundTask::Subagent(s) if s.session_id == session_id => Some(s),
            _ => None,
        })
    }
}

fn exit_status_of(reported: Option<&str>, exit_code: Option<i64>) -> TaskStatus {
    match reported {
        Some("completed") => TaskStatus::Completed,
        Some("failed") => TaskStatus::Failed,
        Some("cancelled") => TaskStatus::Cancelled,
        _ => {
            if exit_code.is_some_and(|code| code != 0) {
                TaskStatus::Failed
            } else {
                TaskStatus::Completed
            }
        }
    }
}

fn same_list(a: &[BackgroundItem], b: Option<&Vec<BackgroundItem>>) -> bool {
    match b {
        Some(b) => a == b.as_slice(),
        None => false,
    }
}

/// Fold one V2 update into a session's background view. Returns `None` when
/// the update changes nothing (the caller skips the write).
pub fn apply_background_update(
    state: &BackgroundState,
    update: &SessionUpdate,
) -> Option<BackgroundState> {
    let kind = update.session_update.as_str();
    let rest = &update.rest;
    let tasks = &state.tasks;

    if kind == "state_update" {
        // The field rides every snapshot once any work was ever listed.
        let raw = rest.get("background")?.as_array()?;
        let listed = parse_background_items(raw);
        // The list is the authority on what is still live: a live item it no
        // longer names ended while its final update was missed. Finished
        // items are not listed either — they linger until dismissed.
        let kept: Vec<BackgroundTask> = tasks
            .iter()
            .filter(|t| !t.is_live() || listed.iter().any(|i| t.same_work(i)))
            .cloned()
            .collect();
        if kept.len() == tasks.len() && same_list(&listed, state.listed.as_ref()) {
            return None;
        }
        return Some(BackgroundState {
            tasks: kept,
            listed: Some(listed),
        });
    }

    if kind == "terminal_update" {
        let terminal_id = rest.get("terminalId").and_then(Value::as_str)?;
        let meta = rest.get("_meta").and_then(|m| m.get("zcode"));
        let at = tasks
            .iter()
            .position(|t| matches!(t, BackgroundTask::Terminal(x) if x.terminal_id == terminal_id));
        let exit = obj_of(rest.get("exitStatus"));
        if let Some(exit) = exit {
            // The end of a shell this client saw start (the final update comes
            // once, before the item leaves the list).
            let Some(prev) = at.map(|i| &tasks[i]) else {
                return None;
            };
            let BackgroundTask::Terminal(prev) = prev else {
                return None;
            };
            let exit_code = exit
                .get("exitCode")
                .and_then(Value::as_i64)
                .or(prev.exit_code);
            let status = exit_status_of(
                meta.and_then(|m| m.get("status")).and_then(Value::as_str),
                exit_code,
            );
            if prev.status == status && prev.exit_code == exit_code && !prev.cancellable {
                return None;
            }
            let mut next = state.clone();
            next.tasks[at.unwrap_or(0)] = BackgroundTask::Terminal(TerminalTask {
                status,
                exit_code,
                cancellable: false,
                task_id: str_of(meta.and_then(|m| m.get("taskId"))).or(prev.task_id.clone()),
                ..prev.clone()
            });
            return Some(next);
        }
        // Registration — live, or a resume's replay of a live one (its output
        // is the tail kept so far, replacing whatever an earlier connection
        // showed).
        let data = obj_of(rest.get("output")).and_then(|o| o.get("data"));
        let output = data.and_then(Value::as_str).and_then(decode_terminal_data);
        let title = str_of(meta.and_then(|m| m.get("title")));
        let task_id = str_of(meta.and_then(|m| m.get("taskId")));
        let cancellable = has_cancel(rest.get("capabilities"));
        let mut next = state.clone();
        match at {
            Some(i) => {
                let BackgroundTask::Terminal(prev) = &tasks[i] else {
                    return None;
                };
                let restarted = prev.status != TaskStatus::Running;
                let task = BackgroundTask::Terminal(TerminalTask {
                    title: title.unwrap_or_else(|| prev.title.clone()),
                    output: output.unwrap_or_else(|| prev.output.clone()),
                    status: TaskStatus::Running,
                    cancellable,
                    task_id: task_id.or(prev.task_id.clone()),
                    ..prev.clone()
                });
                if restarted {
                    // Back in flight: newly active work, so newest.
                    next.tasks.remove(i);
                    next.tasks.push(task);
                } else {
                    next.tasks[i] = task;
                }
            }
            None => next.tasks.push(BackgroundTask::Terminal(TerminalTask {
                terminal_id: terminal_id.to_owned(),
                title: title.unwrap_or_default(),
                output: output.unwrap_or_default(),
                status: TaskStatus::Running,
                exit_code: None,
                cancellable,
                task_id,
            })),
        }
        return Some(next);
    }

    if kind == "terminal_output_chunk" {
        let terminal_id = rest.get("terminalId").and_then(Value::as_str)?;
        let data = decode_terminal_data(rest.get("data").and_then(Value::as_str)?)?;
        let at = tasks.iter().position(
            |t| matches!(t, BackgroundTask::Terminal(x) if x.terminal_id == terminal_id),
        )?;
        let BackgroundTask::Terminal(prev) = &tasks[at] else {
            return None;
        };
        let mut output = prev.output.clone();
        output.push_str(&data);
        if output.len() > OUTPUT_TAIL_BYTES {
            let cut = output.len() - OUTPUT_TAIL_BYTES;
            // Cut on a char boundary.
            let mut at_byte = cut;
            while !output.is_char_boundary(at_byte) {
                at_byte += 1;
            }
            output = output[at_byte..].to_owned();
        }
        let mut next = state.clone();
        next.tasks[at] = BackgroundTask::Terminal(TerminalTask {
            output,
            ..prev.clone()
        });
        return Some(next);
    }

    if kind == "subagent_update" {
        let session_id = rest.get("sessionId").and_then(Value::as_str)?;
        let at = tasks
            .iter()
            .position(|t| matches!(t, BackgroundTask::Subagent(x) if x.session_id == session_id));
        let prev = at.map(|i| &tasks[i]);
        let st = obj_of(rest.get("state"));
        let stop_reason = str_of(st.and_then(|s| s.get("stopReason")));
        let meta = rest.get("_meta").and_then(|m| m.get("zcode"));
        // The bridge's announcement of a registration or a resume replay
        // carries capabilities; a mirror update carries only the state. A
        // subagent that SendMessage resumed is announced again with
        // `_meta.zcode.resumed: true` — newly active work, not a late mirror
        // flip of the finished run.
        let capabilities = rest.get("capabilities").filter(|c| !c.is_null());
        let announced = capabilities.is_some()
            || meta
                .and_then(|m| m.get("resumed"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let revived = matches!(
            prev,
            Some(BackgroundTask::Subagent(p)) if p.stop_reason.is_some()
        ) && stop_reason.is_none()
            && announced;
        // Finished is final: the mirror stops a moment after the task's end
        // and a late phase flip must not read as the subagent working again.
        if let Some(BackgroundTask::Subagent(prev)) = prev {
            if prev.stop_reason.is_some() && stop_reason.is_none() && !revived {
                return None;
            }
        }
        let title = str_of(rest.get("title"))
            .or_else(|| prev.map(|p| p.title().to_owned()))
            .unwrap_or_default();
        let phase = match st.and_then(|s| s.get("state")).and_then(Value::as_str) {
            Some("idle") => Some(TaskPhase::Idle),
            Some("running") => Some(TaskPhase::Running),
            _ => None,
        }
        .or_else(|| prev.and_then(|p| p.phase()))
        .unwrap_or(TaskPhase::Running);
        let error = str_of(
            st.and_then(|s| s.get("error"))
                .and_then(|e| e.get("message")),
        );
        // The end's update carries no capabilities field: a finished subagent
        // is not cancellable. Otherwise only a registration speaks about it; a
        // mirror update (the state alone) keeps what the card had.
        let cancellable = if stop_reason.is_some() {
            false
        } else if capabilities.is_some() {
            has_cancel(capabilities)
        } else {
            prev.and_then(|p| p.subagent())
                .map(|s| s.cancellable)
                .unwrap_or(false)
        };
        let task = BackgroundTask::Subagent(SubagentTask {
            session_id: session_id.to_owned(),
            title,
            state: phase,
            stop_reason,
            error,
            cancellable,
            task_id: str_of(meta.and_then(|m| m.get("taskId"))).or_else(|| {
                prev.and_then(|p| p.subagent())
                    .and_then(|s| s.task_id.clone())
            }),
        });
        let mut next = state.clone();
        match at {
            Some(i) if revived => {
                // Newly active work: move to the newest end of the
                // activation-order list so reverse iteration shows it first.
                next.tasks.remove(i);
                next.tasks.push(task);
            }
            Some(i) => next.tasks[i] = task,
            None => next.tasks.push(task),
        }
        return Some(next);
    }

    if kind == "tool_call_update" {
        let tool_call_id = rest.get("toolCallId").and_then(Value::as_str)?;
        let at = tasks.iter().position(
            |t| matches!(t, BackgroundTask::Workflow(x) if x.tool_call_id == tool_call_id),
        );
        let status = rest.get("status").and_then(Value::as_str);
        let meta = rest.get("_meta").and_then(|m| m.get("zcode"));
        let capabilities = rest.get("capabilities");
        if at.is_none() {
            // Only the bridge's background marker tells a workflow run from the
            // stream's ordinary tool cards: its registration carries cancel
            // capabilities, which no ordinary tool_call_update has.
            if !has_cancel(capabilities) {
                return None;
            }
            let mut next = state.clone();
            next.tasks.push(BackgroundTask::Workflow(WorkflowTask {
                tool_call_id: tool_call_id.to_owned(),
                status: status
                    .and_then(TaskStatus::of)
                    .unwrap_or(TaskStatus::Running),
                cancellable: true,
                task_id: str_of(meta.and_then(|m| m.get("taskId"))),
            }));
            return Some(next);
        }
        let i = at.unwrap_or(0);
        let BackgroundTask::Workflow(prev) = &tasks[i] else {
            return None;
        };
        // Likewise, only the bridge's own updates (they always carry the field
        // — `{cancel: {}}` while live, `null` at the end) drive a workflow's
        // status; the model's launch call completing is not the run ending.
        if capabilities.is_none() {
            return None;
        }
        let cancellable = has_cancel(capabilities);
        let next_status = status.and_then(TaskStatus::of).unwrap_or(prev.status);
        if next_status == prev.status && cancellable == prev.cancellable {
            return None;
        }
        let restarted = prev.status != TaskStatus::Running && next_status == TaskStatus::Running;
        let mut next = state.clone();
        let task = BackgroundTask::Workflow(WorkflowTask {
            status: next_status,
            cancellable,
            task_id: str_of(meta.and_then(|m| m.get("taskId"))).or(prev.task_id.clone()),
            ..prev.clone()
        });
        if restarted {
            // Back in flight: newly active work, so newest.
            next.tasks.remove(i);
            next.tasks.push(task);
        } else {
            next.tasks[i] = task;
        }
        return Some(next);
    }

    None
}

impl BackgroundTask {
    /// What the item is (a workflow run is named by its tool card).
    pub fn title(&self) -> &str {
        match self {
            Self::Terminal(t) => &t.title,
            Self::Subagent(s) => &s.title,
            Self::Workflow(_) => "",
        }
    }

    fn phase(&self) -> Option<TaskPhase> {
        match self {
            Self::Subagent(s) => Some(s.state),
            _ => None,
        }
    }

    fn subagent(&self) -> Option<&SubagentTask> {
        match self {
            Self::Subagent(s) => Some(s),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
    }

    fn update(v: Value) -> SessionUpdate {
        let mut rest = v.as_object().cloned().expect("an object");
        let kind = rest
            .remove("sessionUpdate")
            .and_then(|v| v.as_str().map(str::to_owned))
            .expect("kind");
        SessionUpdate::with_rest(kind, rest)
    }

    fn terminal<'a>(s: &'a BackgroundState, id: &str) -> &'a TerminalTask {
        s.tasks
            .iter()
            .find_map(|t| match t {
                BackgroundTask::Terminal(x) if x.terminal_id == id => Some(x),
                _ => None,
            })
            .expect("a terminal task")
    }

    fn workflow<'a>(s: &'a BackgroundState, id: &str) -> &'a WorkflowTask {
        s.tasks
            .iter()
            .find_map(|t| match t {
                BackgroundTask::Workflow(x) if x.tool_call_id == id => Some(x),
                _ => None,
            })
            .expect("a workflow task")
    }

    fn subagent<'a>(s: &'a BackgroundState, id: &str) -> &'a SubagentTask {
        s.tasks
            .iter()
            .find_map(|t| match t {
                BackgroundTask::Subagent(x) if x.session_id == id => Some(x),
                _ => None,
            })
            .expect("a subagent task")
    }

    /// Apply, asserting the update changed something.
    fn apply(s: &BackgroundState, v: Value) -> BackgroundState {
        apply_background_update(s, &update(v)).expect("the update changes the view")
    }

    #[test]
    fn a_shell_registers_streams_its_output_and_retires_with_its_exit_code() {
        let empty = BackgroundState::default();
        let mut s = apply(
            &empty,
            json!({
                "sessionUpdate": "terminal_update",
                "terminalId": "call_b",
                "output": { "data": "" },
                "capabilities": { "cancel": {} },
                "_meta": { "zcode": { "taskId": "exec_1", "title": "npm test" } },
            }),
        );
        assert_eq!(
            s.tasks,
            vec![BackgroundTask::Terminal(TerminalTask {
                terminal_id: "call_b".into(),
                title: "npm test".into(),
                output: String::new(),
                status: TaskStatus::Running,
                exit_code: None,
                cancellable: true,
                task_id: Some("exec_1".into()),
            })]
        );

        s = apply(
            &s,
            json!({ "sessionUpdate": "terminal_output_chunk", "terminalId": "call_b", "data": b64("line 1\n") }),
        );
        s = apply(
            &s,
            json!({ "sessionUpdate": "terminal_output_chunk", "terminalId": "call_b", "data": b64("中文输出\n") }),
        );
        // A chunk for an unknown terminal, or undecodable data, changes nothing.
        assert!(apply_background_update(&s, &update(json!({ "sessionUpdate": "terminal_output_chunk", "terminalId": "nope", "data": b64("x") }))).is_none());
        assert!(apply_background_update(&s, &update(json!({ "sessionUpdate": "terminal_output_chunk", "terminalId": "call_b", "data": "%%%" }))).is_none());
        assert_eq!(terminal(&s, "call_b").output, "line 1\n中文输出\n");

        // Unrelated kinds change nothing.
        assert!(apply_background_update(
            &s,
            &update(json!({ "sessionUpdate": "agent_message_chunk" }))
        )
        .is_none());

        s = apply(
            &s,
            json!({
                "sessionUpdate": "terminal_update",
                "terminalId": "call_b",
                "exitStatus": { "exitCode": 0 },
                "capabilities": null,
                "_meta": { "zcode": { "taskId": "exec_1", "status": "completed" } },
            }),
        );
        let done = terminal(&s, "call_b");
        assert_eq!(
            (done.status, done.exit_code, done.cancellable),
            (TaskStatus::Completed, Some(0), false)
        );
        assert!(!s.tasks[0].is_live());

        // The snapshot that drops it from the list leaves the finished card alone.
        s = apply(
            &s,
            json!({ "sessionUpdate": "state_update", "state": "idle", "background": [] }),
        );
        assert_eq!(s.tasks.len(), 1);
        assert_eq!(s.listed, Some(Vec::new()));
        assert_eq!(decode_terminal_data("not base64 !!"), None);
    }

    #[test]
    fn a_shells_failure_and_cancellation_spell_out_of_the_final_update_when_the_exit_code_is_missing(
    ) {
        let empty = BackgroundState::default();
        let mut s = apply(
            &empty,
            json!({ "sessionUpdate": "terminal_update", "terminalId": "t1", "output": { "data": "" } }),
        );
        s = apply(
            &s,
            json!({ "sessionUpdate": "terminal_update", "terminalId": "t2", "output": { "data": "" } }),
        );
        s = apply(
            &s,
            json!({ "sessionUpdate": "terminal_update", "terminalId": "t1", "exitStatus": {}, "_meta": { "zcode": { "status": "failed" } } }),
        );
        s = apply(
            &s,
            json!({ "sessionUpdate": "terminal_update", "terminalId": "t2", "exitStatus": { "exitCode": 137 }, "_meta": { "zcode": { "status": "cancelled" } } }),
        );
        assert_eq!(terminal(&s, "t1").status, TaskStatus::Failed);
        // A cancellation keeps its status even with a non-zero code.
        assert_eq!(
            (terminal(&s, "t2").status, terminal(&s, "t2").exit_code),
            (TaskStatus::Cancelled, Some(137))
        );
        // A final for a terminal this client never saw start creates nothing.
        assert!(apply_background_update(&s, &update(json!({ "sessionUpdate": "terminal_update", "terminalId": "t9", "exitStatus": { "exitCode": 0 } }))).is_none());
    }

    #[test]
    fn a_resumes_replay_restores_a_live_shell_with_the_tail_it_kept_so_far() {
        let empty = BackgroundState::default();
        let mut s = apply(
            &empty,
            json!({ "sessionUpdate": "terminal_update", "terminalId": "t1", "output": { "data": b64("old life") } }),
        );
        s = apply(
            &s,
            json!({
                "sessionUpdate": "terminal_update",
                "terminalId": "t1",
                "output": { "data": b64("line 1\nline 2\n") },
                "capabilities": { "cancel": {} },
                "_meta": { "zcode": { "taskId": "exec_1", "title": "npm test", "replayed": true } },
            }),
        );
        assert_eq!(
            s.tasks,
            vec![BackgroundTask::Terminal(TerminalTask {
                terminal_id: "t1".into(),
                title: "npm test".into(),
                output: "line 1\nline 2\n".into(),
                status: TaskStatus::Running,
                exit_code: None,
                cancellable: true,
                task_id: Some("exec_1".into()),
            })]
        );
    }

    #[test]
    fn a_subagent_mirrors_its_childs_phase_is_finished_once_and_ignores_later_phase_flips() {
        let empty = BackgroundState::default();
        let mut s = apply(
            &empty,
            json!({
                "sessionUpdate": "subagent_update",
                "sessionId": "child_1",
                "title": "research the parser",
                "capabilities": { "cancel": {} },
                "state": { "state": "running" },
                "_meta": { "zcode": { "taskId": "agent_1" } },
            }),
        );
        assert_eq!(
            s.tasks,
            vec![BackgroundTask::Subagent(SubagentTask {
                session_id: "child_1".into(),
                title: "research the parser".into(),
                state: TaskPhase::Running,
                stop_reason: None,
                error: None,
                cancellable: true,
                task_id: Some("agent_1".into()),
            })]
        );
        // idle without a stop reason is a lull between the child's own turns.
        s = apply(
            &s,
            json!({ "sessionUpdate": "subagent_update", "sessionId": "child_1", "state": { "state": "idle" } }),
        );
        assert_eq!(
            (
                subagent(&s, "child_1").state,
                subagent(&s, "child_1").cancellable
            ),
            (TaskPhase::Idle, true)
        );
        assert!(s.tasks[0].is_live());

        s = apply(
            &s,
            json!({ "sessionUpdate": "subagent_update", "sessionId": "child_1", "state": { "state": "idle", "stopReason": "error", "error": { "message": "boom" } } }),
        );
        let done = subagent(&s, "child_1");
        assert_eq!(
            (
                done.stop_reason.as_deref(),
                done.error.as_deref(),
                done.cancellable
            ),
            (Some("error"), Some("boom"), false)
        );
        assert!(apply_background_update(&s, &update(json!({ "sessionUpdate": "subagent_update", "sessionId": "child_1", "state": { "state": "running" } }))).is_none());
    }

    #[test]
    fn a_resumed_subagent_announcement_revives_it_as_the_newest_live_task() {
        let empty = BackgroundState::default();
        let mut s = apply(
            &empty,
            json!({ "sessionUpdate": "terminal_update", "terminalId": "t1", "output": { "data": "" } }),
        );
        s = apply(
            &s,
            json!({
                "sessionUpdate": "subagent_update",
                "sessionId": "child_1",
                "title": "research the parser",
                "capabilities": { "cancel": {} },
                "state": { "state": "running" },
                "_meta": { "zcode": { "taskId": "agent_1" } },
            }),
        );
        s = apply(
            &s,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_wf",
                "status": "in_progress",
                "capabilities": { "cancel": {} },
                "_meta": { "zcode": { "taskId": "run_42" } },
            }),
        );
        s = apply(
            &s,
            json!({
                "sessionUpdate": "subagent_update",
                "sessionId": "child_1",
                "capabilities": null,
                "state": { "state": "idle", "stopReason": "end_turn" },
            }),
        );
        assert!(!subagent(&s, "child_1").stop_reason.is_none());
        let done_keys: Vec<String> = s.tasks.iter().map(BackgroundTask::key).collect();
        assert_eq!(
            done_keys,
            vec!["terminal:t1", "subagent:child_1", "tool_call:call_wf"]
        );

        // SendMessage resumed the subagent: the bridge announces it again
        // with `resumed` and a running state, no stopReason. The finished
        // run becomes live again and moves to the newest end of the list.
        s = apply(
            &s,
            json!({
                "sessionUpdate": "subagent_update",
                "sessionId": "child_1",
                "title": "research the parser again",
                "capabilities": { "cancel": {} },
                "state": { "state": "running" },
                "_meta": { "zcode": { "taskId": "agent_1", "resumed": true } },
            }),
        );
        let back = subagent(&s, "child_1");
        assert_eq!(
            (
                back.stop_reason.as_deref(),
                back.error.as_deref(),
                back.cancellable,
                back.state,
                back.title.as_str()
            ),
            (
                None,
                None,
                true,
                TaskPhase::Running,
                "research the parser again"
            )
        );
        assert!(s.tasks.iter().all(BackgroundTask::is_live));
        let keys: Vec<String> = s.tasks.iter().map(BackgroundTask::key).collect();
        assert_eq!(
            keys,
            vec!["terminal:t1", "tool_call:call_wf", "subagent:child_1"],
            "the revived subagent is the newest active task"
        );
    }

    #[test]
    fn a_workflow_run_is_told_from_ordinary_tool_cards_by_the_bridges_cancel_marker_and_only_the_bridge_ends_it(
    ) {
        let empty = BackgroundState::default();
        // The stream's ordinary updates — the model's launch call included —
        // are not background work.
        assert!(apply_background_update(&empty, &update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call_wf", "title": "Workflow", "status": "in_progress" }))).is_none());
        let mut s = apply(
            &empty,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_wf",
                "status": "in_progress",
                "capabilities": { "cancel": {} },
                "_meta": { "zcode": { "taskId": "run_42", "title": "nightly build" } },
            }),
        );
        assert_eq!(
            s.tasks,
            vec![BackgroundTask::Workflow(WorkflowTask {
                tool_call_id: "call_wf".into(),
                status: TaskStatus::Running,
                cancellable: true,
                task_id: Some("run_42".into()),
            })]
        );
        // The launch call completing is not the run ending.
        assert!(apply_background_update(&s, &update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call_wf", "status": "completed" }))).is_none());
        assert_eq!(workflow(&s, "call_wf").status, TaskStatus::Running);
        s = apply(
            &s,
            json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call_wf", "status": "completed", "capabilities": null }),
        );
        assert_eq!(
            (
                workflow(&s, "call_wf").status,
                workflow(&s, "call_wf").cancellable
            ),
            (TaskStatus::Completed, false)
        );
    }

    #[test]
    fn the_sessions_background_list_is_the_authority_on_what_is_still_live() {
        let empty = BackgroundState::default();
        let mut s = apply(
            &empty,
            json!({ "sessionUpdate": "terminal_update", "terminalId": "t1", "output": { "data": "" } }),
        );
        s = apply(
            &s,
            json!({ "sessionUpdate": "terminal_update", "terminalId": "t2", "output": { "data": "" } }),
        );
        s = apply(
            &s,
            json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call_wf", "status": "in_progress", "capabilities": { "cancel": {} } }),
        );
        let listed = vec![
            BackgroundItem::ToolCall {
                tool_call_id: "call_wf".into(),
            },
            BackgroundItem::Terminal {
                terminal_id: "t2".into(),
            },
        ];
        // Listed in another order than the tasks were registered.
        s = apply(
            &s,
            json!({ "sessionUpdate": "state_update", "state": "idle", "background": [
                { "type": "tool_call", "toolCallId": "call_wf" },
                { "type": "terminal", "terminalId": "t2" },
            ] }),
        );
        // t1 ended while its final update was missed: gone. The others stay.
        let keys: Vec<String> = s.tasks.iter().map(BackgroundTask::key).collect();
        assert_eq!(keys, vec!["terminal:t2", "tool_call:call_wf"]);
        assert_eq!(s.listed, Some(listed.clone()));
        assert_eq!(s.live_count(), 2);
        // The same snapshot again is a no-op.
        assert!(apply_background_update(
            &s,
            &update(
                json!({ "sessionUpdate": "state_update", "state": "idle", "background": [
            { "type": "tool_call", "toolCallId": "call_wf" },
            { "type": "terminal", "terminalId": "t2" },
        ] })
            )
        )
        .is_none());

        // A finished item is not listed either, and lingers.
        s = apply(
            &s,
            json!({ "sessionUpdate": "terminal_update", "terminalId": "t2", "exitStatus": { "exitCode": 0 }, "capabilities": null }),
        );
        s = apply(
            &s,
            json!({ "sessionUpdate": "state_update", "state": "idle", "background": [{ "type": "tool_call", "toolCallId": "call_wf" }] }),
        );
        assert_eq!(s.live_count(), 1);
        assert_eq!(s.tasks.len(), 2);
    }

    #[test]
    fn the_output_tail_is_capped_on_a_character_boundary() {
        let empty = BackgroundState::default();
        // Filled to the cap with 3-byte characters, then pushed 7 bytes past it.
        let full = "中".repeat(OUTPUT_TAIL_BYTES / 3);
        let mut s = apply(
            &empty,
            json!({ "sessionUpdate": "terminal_update", "terminalId": "t1", "output": { "data": b64(&full) } }),
        );
        let burst = format!("ab{}", "中文");
        s = apply(
            &s,
            json!({ "sessionUpdate": "terminal_output_chunk", "terminalId": "t1", "data": b64(&burst) }),
        );
        let output = &terminal(&s, "t1").output;
        // 7 bytes over: the cut lands one byte into the third character and
        // moves to that character's end instead.
        assert_eq!(output.len(), OUTPUT_TAIL_BYTES - 2);
        // (three whole characters, then the fourth onward)
        assert!(output.starts_with(&full[9..]));
        assert!(output.ends_with(&burst));
    }
}
