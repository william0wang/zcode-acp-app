//! The protocol driver: a dedicated tokio runtime thread that owns the hub
//! bootstrap, the discovery list, the Session History browser, and ONE TAB
//! PER SESSION — each tab with its own WebSocket connection and its own
//! [`SessionCore`] state machine (requirements §4: "Multi-session = one
//! WebSocket connection per tab, each with its own `session/resume`; hub
//! clients are independent ACP contexts").
//!
//! Composition (requirements §5): every wire shape and semantic lives in the
//! `protocol` crate — Hub Bootstrap (`protocol::bootstrap`), the ACP
//! WebSocket connection with the Desktop Presence identity
//! (`protocol::acp_client`), discovery + history (`protocol::hub_client`),
//! and the session semantics (`protocol::session::SessionCore`, the ported
//! appStore session slice). This layer only ORCHESTRATES those pieces and
//! mirrors their state into [`RuntimeEvent::Snapshot`] for the view — it
//! invents no protocol behavior of its own.
//!
//! ACP V2 only (app ADR-0011): the handshake asks for protocol 2, and a
//! bridge answering anything else parks its tab in [`TabPhase::Unsupported`]
//! — never a reconnect loop (it will not become V2 by retrying). The attach
//! is `session/resume`; the bridge's private surface rides `_zcode/*`
//! (`_zcode/session/load_earlier`, `_zcode/queue/*`, `_zcode/ping`); the
//! running state comes off the `state_update` snapshots; `session/prompt`
//! answers at insertion.
//!
//! Session semantics follow `src/store/appStore.ts`:
//! - openSession (discovery row) → attach that session (`session/resume`) on
//!   its instance — here as a new tab with a fresh connection.
//! - resumeProjectSession (history row) → `POST /api/instances` with the
//!   session id so the hub incubates a resume bridge, then attach the same
//!   id on the returned instance.
//! - loadEarlier → the stored replay cursor passed back VERBATIM
//!   (`_zcode/session/load_earlier`, SessionCore::load_earlier).
//! The history browser's pagination is the ProjectHistoryDialog port:
//! accumulated pages + the server's composite `nextCursor` passed back
//! verbatim (`hub_client::project_sessions`).
//!
//! Deliberately NOT reused: `protocol::reconnect::Supervisor` (the
//! connection-slice supervisor). It owns the attach with its own
//! always-full-tail semantics, which would bypass `SessionCore`'s
//! cache-reconcile replay — and it models ONE connection, while the
//! workbench runs one per tab. Tabs keep a plain connect-again-on-close loop
//! instead (the per-tab reconnect below).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::config_notice::{classify_failure, ConfigNotice, NoticeKind};
use crate::remote_terminal;
use crate::terminal_panel;

// The gpui engine surfaces only through the kit here (the app never adds a
// direct gpui dependency); Image/ImageFormat ride the kit's re-export.
use gpui_kit::{Image, ImageFormat};

use protocol::acp::SessionUpdate;
use protocol::acp_client::{
    load_result_session_closed, parse_session_new_result, session_new_params,
    session_resume_params, set_config_params, AcpConnection, AcpConnectionState, AcpHandlers,
    AcpInitializeResult, AcpRequestError, ConnectError, ServerRequest, ServerResponder,
    SessionAttachInfo, StateInfo,
};
use protocol::approval::{ApprovalCore, ElicitAnswers, IncomingAsk, PendingAsk};
use protocol::bootstrap::{
    assess_local_hub, dial_host, ensure_hub, BootstrapEnv, EnsureOptions, LocalHubConfig,
};
use protocol::chat::{ChatMessage, PromptDraft};
use protocol::clock::{Clock, TokioClock};
use protocol::config_decode::ModelsPayload;
use protocol::config_store::{
    NOTICE_NEEDS_RESTART, NOTICE_RESET_SPEND_FAILED, NOTICE_RESET_SPENT, NOTICE_RESET_STALE,
    NOTICE_RESTARTED, NOTICE_RESTART_FAILED, new_idempotency_key,
};
use protocol::engines::DEFAULT_ENGINE;
use protocol::engines::{
    engine_label, instance_caps_of, is_default_engine, offered_engines, session_ops,
    AnnouncedEngine, InstanceCaps, SessionOps,
};
use protocol::quota::{AccountUsageStats, QuotaItem, QuotaPool};
use protocol::settings::{
    AgentUpsert, Effect, HookEntryPatch, HookUpsert, McpServerUpsert, McpStatusSnapshot,
    ModelUpsert, PendingRestartStatus, ResetCardInventory, ResetCardStatus, ResetCardType,
    SettingsAll, SettingsPlatformUsage, SettingsUsage, SkillDetail, SkillDetailSnapshot,
    SpendResetCard, WriteEffect, WorkflowGateBlock, WorkflowGateModeSetting,
    WorkflowGateSetResponse,
};
use protocol::hub::{
    EngineProbe, FsBrowseResult, FsEntryKind, FsListing, HubBackendsResponse,
    HubCreateInstanceResult, HubHistoryCursor, HubHistoryPage, HubHistorySession, HubInstance,
    HubProject, HubUpgradeResult, InstanceOrigin,
};
use protocol::hub_client::{HubApiError, HubClient};
use protocol::replay::NoticeInfo;
use protocol::rewind::{
    parse_change_detail, parse_rewind_apply_ack, parse_rewind_preview, ChangeFile, ChangeSummary,
    RewindPreview,
};
use protocol::session::{
    ForceSendOutcome, ForceSendRefusal, HeldQueueDisposition, LoadEarlierRequest, LoadIntent,
    PromptFailure, PromptRequest, QueueFailure, SendOutcome, SessionCore, WireRequest,
};
use protocol::settings::BackendRestartResult;
use protocol::settings_client::{HubApiError as SettingsApiError, HubHttpClient};
use rust_i18n::t;
use protocol::system_stats::SystemStatsResponse;
use protocol::toast::{Toast, ToastState};
use protocol::ws::{TungsteniteWsFactory, WsFactory, WsEvent, WsStream};
use protocol::workflow::{
    AmendRunSettingsBody, AmendRunSettingsResponse, ConversationRunSummary, ConversationRunsResponse,
    DismissRunResponse, DismissRunsResponse, RunArtifactsResponse, WorkflowArtifact,
    WorkflowArtifactItemsResponse,
    WorkflowArtifactReadResponse, WorkflowCreatePromptResponse, WorkflowDetailResponse,
    WorkflowNodeResultResponse, WorkflowOverviewResponse, WorkflowRunEvent,
    WorkflowRunEventsResponse, WorkflowRunRow, WorkflowRunsHistoryResponse, WorkflowScope,
    WorkflowStartResponse, WorkflowWorkspaceNode, WorkflowWorkspaceResponse,
};
use protocol::workflow_run_detail::{
    artifact_is_preset, binary_verdict, decode_base64, latest_version, map_artifact_items,
    merge_artifact_items, ArtifactDataItem, READ_CHUNK,
};
use serde_json::{json, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::file_browser::{file_kind_of, viewer_next_window, viewer_window, FileKind};
use crate::http_transport::{LocalHttpTransport, SettingsApiTransport};
use crate::pending_store::{merge_pending_queues, pending_path, PendingStore};
use crate::readout_store::{readouts_path, ReadoutStore, SessionReadout};
use crate::workflow_launches::{launches_path, WorkflowLaunchStore};

/// The 120ms update-coalescing batch the TS store runs (appStore.ts
/// `updateQueue`); the driver's tick is its timer.
const UPDATE_BATCH_MS: u64 = 120;
/// Plain reconnect retry while a tab's socket is down.
const RECONNECT_DELAY_MS: u64 = 1_000;

/// Exponential reconnect backoff, mirroring appStore.ts `scheduleReconnect`:
/// 1s, 2s, 4s… capped at 30s. The shift is clamped so large attempt counts
/// cannot overflow; the cap makes the clamp's ceiling irrelevant.
fn reconnect_delay_ms(attempts: u32) -> u64 {
    RECONNECT_DELAY_MS
        .saturating_mul(1u64 << attempts.min(5))
        .min(30_000)
}
/// Sidebar discovery refresh cadence once the hub answers. Also the hub's
/// Desktop Presence heartbeat (ADR-0010 amendment): every poll carries the
/// desktop identity header and the hub keeps the app "present" for 45s past
/// the last one (server DESKTOP_PRESENCE_TTL_MS) — raising this past ~40s
/// would let presence lapse between polls and reopen terminal windows for
/// phone-originated sessions while the app runs.
const DISCOVERY_REFRESH_MS: u64 = 15_000;
/// How long a closed session stays hidden from incoming discovery lists —
/// long enough to cover the hub's ≤10s heartbeat staleness plus a bridge
/// re-advertising a retired conversation, short enough that a session
/// genuinely reused elsewhere (ADR-0006's re-arm) comes back promptly.
const CLOSE_TOMBSTONE_MS: u64 = 60_000;
/// How long a session id must be ABSENT from discovery before its return
/// counts as a remote open again — the resume cycle: the serve bridge
/// idle-exits (~10min after the last client leaves), a phone resumes the
/// conversation, the row re-appears, and the desktop must attach. Above the
/// hub-restart churn window (bridges re-register within ~30s carrying the
/// same ids — partial snapshots there must not pop tabs), comfortably below
/// the idle death it exists to catch.
const REMOTE_OPEN_REAPPEAR_MS: u64 = 2 * 60_000;
/// Failed reconnects after which a tab whose instance has left discovery is
/// re-incubated (POST /api/instances, the resume form). Three honest retries
/// first: a hub restart's ≤10s bridge re-registration window must not
/// re-spawn bridges that are coming back on their own.
const TAB_REINCUBATE_ATTEMPTS: u32 = 3;
/// Minimum spacing between one tab's auto re-incubations — a backend that
/// dies on arrival must not loop the spawn.
const TAB_REINCUBATE_COOLDOWN_MS: u64 = 60_000;
/// Re-probe cadence while the hub is up but no bridge instance exists yet.
const NO_INSTANCE_RETRY_MS: u64 = 5_000;
/// Consecutive network-level discovery failures (each spaced
/// [`RECONNECT_DELAY_MS`]) after which the local hub is presumed GONE —
/// idle-exited once its last client left, killed, or dead with the machine's
/// session — and the driver re-runs the Hub Bootstrap to bring it back. Two
/// honest retries first: the hub's own self-upgrade restart also lands here
/// (it closes, respawns within ~2s), and re-running the bootstrap on a hub
/// that is coming right back merely joins the EADDRINUSE singleton race and
/// loses politely — but skipping the window avoids a pointless daemon spawn.
const HUB_RESPAWN_AFTER_STREAK: u32 = 2;
/// Minimum spacing between hub respawn attempts — a hub that dies on arrival
/// (bad token, refused port) must not loop the spawn every discovery retry.
const HUB_RESPAWN_MIN_INTERVAL_MS: u64 = 15_000;
/// System-status poll cadence while the page is open (TS SystemStatusPage
/// `POLL_MS`): a live dashboard — and the hub caches one collect for 1s, so
/// clients must not cache.
const SYSTEM_STATS_POLL_MS: u64 = 5_000;
/// Workflows overview poll cadence (TS WorkflowsPage POLL_LIVE_MS /
/// POLL_IDLE_MS): fast while anything is live anywhere (a journal row can
/// be terminal-and-wrong — bridge-side correction happens per read), slow
/// once everything is settled.
const WORKFLOWS_POLL_LIVE_MS: u64 = 5_000;
const WORKFLOWS_POLL_IDLE_MS: u64 = 30_000;
/// Run-detail journal poll cadence while the run is unsettled (TS
/// WorkflowRunDetail's 3s tick): live-ness is polling, not push.
const WORKFLOW_RUN_POLL_MS: u64 = 3_000;
/// One workflow's runs-history poll cadence while its newest run flies (TS
/// WorkflowDetail's 5s tick, `skipDetail` mode: meta is static between
/// runs, only history + summaries refresh).
const WORKFLOW_DETAIL_POLL_MS: u64 = 5_000;
/// The active-session conversationRuns poll cadence (TS ActiveRunsBlock's
/// 5s interval): the third session-resolution ladder's map refresh.
const WORKFLOW_SESSION_RUNS_POLL_MS: u64 = 5_000;
/// App Update progress poll cadence while the hub downloads (TS
/// AppUpdatePage's 2s `pollAppUpdate`): the download runs in the hub, and
/// the only channel back is the same GET that reports the check.
const APP_UPDATE_POLL_MS: u64 = 2_000;
/// The status bar's quota dock line background refresh (bridge parity: the
/// Martty TUI's dock refresher runs the same 60s cadence, bridge
/// `quota/live.ts` QUOTA_REFRESH_INTERVAL_MS). The desktop otherwise re-reads
/// the line only at turn end, so an idle session's quota sat frozen
/// (user, 2026-11-06); the hub caches /api/quota/dock for 15s, so one cheap
/// GET per minute is the freshness floor.
const QUOTA_DOCK_POLL_MS: u64 = 60_000;
/// How long the hub-upgrade verdict note stays (TS SidePanel's 5s
/// `setTimeout(() => setUpgradeNote(null))`).
const HUB_UPGRADE_NOTE_MS: u64 = 5_000;
/// A Saved notice's on-screen window (ADR-0014 §2: immediate writes
/// confirm briefly; the deadline is checked on tick, like the toast).
const NOTICE_SAVED_MS: u64 = 3_000;
/// A Connected tab silent past this gets a `_zcode/ping` probe — a dead
/// link (sleep, NAT expiry, network switch, wedged hub) delivers no WS
/// event, so without the probe the tab sits deaf while the backend keeps
/// running (mobile parity: appStore.ts `WIRE_ACTIVITY_FRESH_MS` plus the
/// 20s visibility interval).
const TAB_PROBE_AFTER_MS: u64 = 30_000;
/// The probe's round-trip budget (mobile parity: `probeAlive`'s 5s). Any
/// settle proves the pipe — the bridge's SDK answers unknown methods with
/// an immediate -32601; only silence (or a locally-refused send) means
/// zombie.
const TAB_PROBE_TIMEOUT_MS: u64 = 5_000;
/// Auto-retry a failed `session/resume` after this delay: the failure leaves
/// a cleared (or stale-snapshot) view and nothing else re-issues the load
/// while the socket stays up — the user used to have to close and reopen
/// the tab.
const LOAD_RETRY_DELAY_MS: u64 = 2_000;
/// How many times a load failure auto-retries before giving up; the next
/// reconnect's auto-attach is the further catch-up (the budget resets on
/// each successful connect).
const LOAD_RETRY_MAX: u32 = 2;

/// Env-gated stderr trace for the driver lifecycle — the slice's connection
/// story, observable without a debugger. Rides the product family's one debug
/// switch (`ZCODE_ACP_DEBUG=1`, the bridge's `log()` gate); `ZCODE_ACP_TRACE=1`
/// stays accepted as the desktop's older spelling.
fn trace() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| {
        ["ZCODE_ACP_DEBUG", "ZCODE_ACP_TRACE"]
            .iter()
            .any(|key| std::env::var(key).ok().as_deref() == Some("1"))
    })
}

macro_rules! traceln {
    ($($arg:tt)*) => {
        if trace() {
            eprintln!($($arg)*);
        }
    };
}

// ---------------------------------------------------------------------------
// UI surface types
// ---------------------------------------------------------------------------

/// Commands from the window (composer, buttons, tab/session management).
/// Dropping the runtime handle (process exit) stands in for an explicit
/// shutdown.
#[derive(Clone, Debug)]
pub enum UiCommand {
    SendPrompt {
        text: String,
        /// Staged attachments (ADR 0007 pipeline, `protocol::image`); empty
        /// for plain text prompts.
        images: Vec<protocol::chat::AttachmentDraft>,
    },
    /// The composer's stop control: `session/cancel` on the active tab.
    CancelTurn,
    /// Stop one background item of the active tab's session (V2): a shell
    /// through `terminal/cancel`, a workflow run through `tool_call/cancel`,
    /// a subagent through its own `session/cancel`
    /// (`SessionCore::cancel_background`).
    CancelBackground {
        task: protocol::background::BackgroundTask,
    },
    /// Take a finished background item off the active tab's list (the row's
    /// dismiss control).
    DismissBackground {
        task: protocol::background::BackgroundTask,
    },
    /// The tab toolbar's model/mode/thought pick (appStore `setConfigOption`):
    /// `session/set_config_option` on the active tab's session; the answer's
    /// `configOptions` plus the bridge's broadcasts refresh the chips.
    SetConfigOption { config_id: String, value: String },
    /// Rewind (ACP 2.16.0): edit-and-resend over `session/rewind`.
    /// `cursor_id` is the held rewind cursor's opaque id; the UI offers this
    /// only while such a cursor is held on the latest user message.
    EditUserMessage {
        cursor_id: String,
        new_text: String,
    },
    /// Regenerate the anchored user message (`session/rewind` + the original
    /// text as the replacement prompt).
    RetryTurn {
        cursor_id: String,
    },
    /// Open the per-turn file-change detail dialog (`_zcode/rewind/file_changes`).
    OpenChangeDetail {
        session_id: String,
        turn_ref: protocol::chat::TurnRef,
    },
    /// Close the change-detail dialog (ignored while a restore is applying).
    CloseChangeDetail,
    /// Preview restoring the files of the open change-detail turn
    /// (`_zcode/rewind/preview`).
    PreviewFileRewind,
    /// Apply the previewed file restore (`_zcode/rewind/apply`).
    ApplyFileRewind,
    /// Pin/unpin a session row (req 0.4): local display order, persisted.
    ToggleSessionPin { session_id: String },
    /// Reopen the last closed tab (req 2.5 — ⌘⇧T / the File menu).
    ReopenClosedTab,
    /// The composer's @-mention listing read (req 0.7): one directory of
    /// the active session, cached driver-side.
    MentionList { path: String },
    /// Manual retry from the status bar (re-runs the whole bootstrap).
    Retry,
    /// Confirms the guided token setup's previewed write (Phase::TokenGuide):
    /// persist the plan, then re-run the bootstrap.
    ConfirmTokenWrite,
    /// Connection Profile switch (CONTEXT.md): activate a saved remote
    /// server by id, or `None` for the implicit local hub.
    SwitchProfile { id: Option<String> },
    /// Save a remote server (upsert by id) and activate it (the TS upsert
    /// semantics: saving means switching to it).
    AddServer {
        name: String,
        hub_url: String,
        token: String,
    },
    /// Remove a saved server; removing the active one falls back to local.
    RemoveServer { id: String },
    /// Edit a saved server in place (TS `saveServer`, appStore.ts:1696):
    /// keep the active id; editing the ACTIVE server restarts the dial so
    /// the new URL/token takes effect immediately.
    UpdateServer {
        id: String,
        name: String,
        hub_url: String,
        token: String,
    },
    /// Edit the LOCAL hub's dial parameters: writes `remote.hubHost` /
    /// `hubPort` / `token` in `~/.config/zcode-acp/config.json` (preserving
    /// everything else); restarting the dial when local is the active target
    /// so the edit takes effect now.
    UpdateLocalHub {
        host: String,
        port: u16,
        token: String,
    },
    /// The settings drawer's hub staleness check (TS SettingsPanel
    /// `checkHubUpgrade`, POST /api/upgrade): the hub alone decides whether
    /// to restart onto newer on-disk code; discovery's poll and the tabs'
    /// reconnect ride out the respawn.
    UpgradeHub,
    /// The App Update page's channel segment (TS `setUpdateChannel`):
    /// persisted (the TS `saveUpdateChannel`), and while the page is open
    /// the check re-runs for the new stream — the stored verdict was read
    /// for the OTHER channel, and an install must name the stream the
    /// offered version came from.
    SetUpdateChannel { channel: String },
    /// The App Update page's confirmed install (TS `installAppUpdate`, ADR
    /// 0009): the hub downloads + verifies the artifact itself; this app
    /// only watches the outcome. The channel travels with the request — the
    /// route refuses a version that is not the latest on the channel it is
    /// told.
    InstallAppUpdate {
        version: String,
        url: String,
        channel: String,
    },
    /// Empty-composer Enter with a queued follow-up: interrupt the running
    /// turn and send the queue head (ChatView.tsx `forceSendPending`).
    ForceSendPending,
    /// The pending bubble's Send now (ChatView.tsx:934): interrupt the
    /// running turn and send THAT draft first, not the queue head.
    ForceSendPendingAt { index: usize },
    /// The pending bubble's discard (ChatView.tsx:949).
    DiscardPending { index: usize },
    /// The pending bubble's edit (ChatView.tsx:942): the draft leaves the
    /// queue and returns to the composer as a prefill (text + staged images).
    EditPending { index: usize },
    /// "Send now" on an item of the SERVER queue (upstream's prompt queue,
    /// `_zcode/queue/sendNow`): the item starts a turn at once.
    QueueSendNow { queue_item_id: String },
    /// Drop an item of the server queue (`_zcode/queue/delete`).
    QueueDiscard { queue_item_id: String },
    /// Acquire the in-place edit lock on a server queue item
    /// (`_zcode/queue/lockEdit`) and prefill the composer with its text so
    /// Send rewrites it in place (`_zcode/queue/edit`).
    QueueEdit { queue_item_id: String },
    /// Cancel an active in-place queue edit and release its upstream lock
    /// (`_zcode/queue/releaseEdit`).
    QueueCancelEdit,
    /// Release an in-place edit lock held on a queued item (ours or another
    /// device's) via `_zcode/queue/releaseEdit`.
    QueueReleaseEdit { queue_item_id: String },
    /// Move a server queue item one slot earlier (`direction < 0`) or later
    /// (`direction > 0`) via `_zcode/queue/reorder`.
    QueueReorder { queue_item_id: String, direction: i8 },
    /// Toggle automatic draining of the server queue (`_zcode/queue/setAutoDrain`).
    QueueSetAutoDrain { auto_drain: bool },
    /// Toggle how prompts sent during a turn are delivered: `true` = guide
    /// into the running turn, `false` = queue (`_zcode/queue/setMode`).
    QueueSetFollowupMode { guide: bool },
    /// Answer the held-queue choice dialog: `Some(disposition)` sends the held
    /// draft carrying `heldQueueDisposition` + `expectedHeldQueueItemIds`;
    /// `None` cancels the dialog and returns the draft to the composer.
    AnswerHeldQueueChoice {
        disposition: Option<HeldQueueDisposition>,
    },
    /// Re-handshake an Unsupported tab (its bridge was updated since).
    RetryTab { id: u64 },
    /// The load-earlier control: one page of older history for the active
    /// tab (cursor verbatim, SessionCore::load_earlier).
    LoadEarlier,
    SelectTab { id: u64 },
    CloseTab { id: u64 },
    /// Drag-reorder (the tab strip): move `id` in front of `before_id`, or
    /// to the strip's end when `None`. Pure strip order — no connection
    /// moves with it.
    MoveTab {
        id: u64,
        before_id: Option<u64>,
    },
    /// Tab context menu: close every tab except `id`.
    CloseOtherTabs { id: u64 },
    /// Tab context menu: close every tab to the right of `id`.
    CloseRightTabs { id: u64 },
    /// A discovery session row: attach it — a new tab with its own
    /// connection unless one already holds it (appStore `openSession`).
    OpenSession {
        instance_id: String,
        session_id: String,
    },
    /// The tab strip's `+` opens the new-session chooser (the TS
    /// ProjectCreateDialog): known projects plus the fs/browse mode. The
    /// picked directory incubates a serve bridge (`createInstance`) and a
    /// fresh `session/new` tab attaches to it — the user always sees WHICH
    /// directory a new session belongs to.
    NewSessionToggle,
    /// Walk one directory level of the hub machine (the dialog's browse
    /// mode): `None` lists HOME, `Some(path)` uses the RESOLVED path from a
    /// previous answer.
    NewSessionBrowse { path: Option<String> },
    /// Leave browse mode back to the known-projects list.
    NewSessionCloseBrowse,
    /// Pick a workspace: `POST /api/instances` (re)incubates its serve
    /// bridge, then a fresh session/new tab opens in it (appStore
    /// `createProjectSession`).
    NewSessionCreate { workspace_path: String },
    /// A history row: `POST /api/instances` carrying the session id, then
    /// attach on the returned instance (appStore `resumeProjectSession`).
    OpenHistorySession {
        workspace_path: String,
        session_id: String,
    },
    /// Sidebar session-history browser: open/close the panel.
    HistoryToggle,
    /// Drill into one project's paged history.
    HistoryOpenProject { workspace_path: String },
    /// List another engine's history for the open project (server ADR-0040):
    /// the same project under the engine named, default engine when `None`.
    HistorySwitchEngine {
        workspace_path: String,
        engine: Option<String>,
    },
    /// Back to the project chooser.
    HistoryBack,
    /// Next page of the selected project (cursor verbatim).
    HistoryLoadMore,
    /// Pick the engine a new session will run on (server ADR-0040); `None`
    /// is the default engine.
    NewSessionPickEngine {
        engine: Option<String>,
    },
    /// Ask the hub to probe every engine again (the pickers' re-check).
    EnginesRefresh,
    /// Manual sidebar refresh (probe=1 — an honest list).
    RefreshSessions,
    // ---- session row actions (batch G-light) ----
    /// A sidebar session row's Rename (appStore `renameSession`): the hub's
    /// HTTP rename — the bridge pins the title and broadcasts
    /// session_info_update so attached editors update live. The driver
    /// applies the TS action's trim + 80-char cap before sending.
    RenameSession {
        instance_id: String,
        session_id: String,
        title: String,
    },
    /// A sidebar session row's End session (appStore `closeRemoteSession`):
    /// retire the conversation from remote discovery (ADR-0006 — close, not
    /// delete). Refused with 409 while a turn is running.
    CloseSession {
        instance_id: String,
        session_id: String,
    },
    /// A history row's Delete from history (ADR-0031 tombstone): hides the
    /// conversation from every listing; nothing is purged. The driver
    /// resolves the serving instance from the selected history page — the
    /// same `page.instance.id` the TS dialog keeps for its deletes.
    DeleteHistorySession { session_id: String },
    /// A sidebar session row's Delete from history: closes the live session on
    /// its hosting bridge first so the tombstone route does not reject it with
    /// 409, then writes the ADR-0031 tombstone and retires any local tab.
    DeleteSession {
        instance_id: String,
        session_id: String,
        workspace_path: String,
    },
    /// Delete a project (`POST /api/projects/delete`): hides the project and
    /// all of its conversations from every listing (reversible when a new
    /// session starts in the workspace).
    DeleteProject { workspace_path: String },
    /// Archive or unarchive a sidebar session (`POST …/archive|unarchive`,
    /// bridge V2 face ADR-0039 B9).
    ArchiveSession {
        instance_id: String,
        session_id: String,
        archived: bool,
    },
    /// Archive or unarchive a history row using the serving instance captured
    /// from the first history page.
    ArchiveHistorySession { session_id: String, archived: bool },
    /// The approval card's answer to a `session/request_permission` ask
    /// (Permission Race: the first answer wins).
    AnswerPermission {
        request_id: u64,
        option_id: String,
    },
    /// The approval card's answer to an `elicitation/create` form:
    /// `Some(answers)` accepts with content, `None` declines (Cancel).
    AnswerElicitation {
        request_id: u64,
        answers: Option<ElicitAnswers>,
    },
    /// Dismiss the ephemeral toast.
    DismissToast,
    /// Dismiss the ACTIVE TAB's standing notice (a rejected prompt's
    /// reason, [`TabNotice`]).
    DismissNotice,
    /// Open the System Status config page. Seeds one read (the TS
    /// ZCodeConfigScreen mount effect: loadConfigSection("system") →
    /// loadSystemStats); the driver keeps polling every 5s while open.
    OpenSystemStatus,
    /// The page's back gesture — stop polling. The dashboard state survives
    /// (TS keeps `configSystemStats` in the store), so a reopen paints
    /// instantly and re-seeds.
    CloseSystemStatus,
    /// The page header's refresh control (TS `loadSystemStats`).
    RefreshSystemStatus,
    /// Dismiss the config notice banner (TS `dismissNotice`).
    DismissConfigNotice,
    /// The restart affordance (TS `restartConfigBackend`): POST
    /// `backend/restart` on the ACTIVE TAB's bridge — the desktop's
    /// "connected session" instance.
    RestartBackend,
    /// Open the Models config page. Every open re-runs the TS mount pair:
    /// the /settings/all capability probe (the config entry list) and the
    /// section read (ModelsPage's `loadConfigSection("models")`).
    OpenModels,
    /// The Models page's back gesture — close it.
    CloseModels,
    /// The Models page header's refresh control (the section read again).
    RefreshModels,
    /// The add/edit form's Save: POST /settings/models — an UPSERT — through
    /// the applyConfigWrite path (effect class surfaced, section reloaded).
    UpsertModel {
        body: ModelUpsert,
    },
    /// DELETE /settings/models/{providerId}/{modelId} — removes the model's
    /// rule and its entry in the provider's model list, so it stops being
    /// offered anywhere. Two-gesture confirmed in the view.
    RemoveModel {
        provider_id: String,
        model_id: String,
    },
    /// PUT /settings/providers/{id} — a provider's endpoint (base URL / API
    /// type / key) and its enabled flag. `apiKey: None` keeps the stored key
    /// (the server never sends it back, so a blank box cannot mean "clear").
    UpdateProvider {
        provider_id: String,
        enabled: Option<bool>,
        provider_name: Option<String>,
        base_url: Option<String>,
        api_type: Option<String>,
        api_key: Option<String>,
    },
    /// POST /settings/providers (settings parity: provider create). The id
    /// is DERIVED server-side from the name and returned — the section
    /// reload lands the new row.
    CreateProvider {
        provider_name: String,
        api_type: Option<String>,
        base_url: Option<String>,
        api_key: Option<String>,
    },
    /// DELETE /settings/providers/{id} — only a rule this machine's
    /// provider_config.json declares; the provider's model rules and order
    /// entry go with it. Two-gesture confirmed in the edit form's footer.
    RemoveProvider {
        provider_id: String,
    },
    /// POST /settings/providers/reorder — the desired sequence; the server
    /// normalizes (unknown ids ignored, unmentioned ones keep file order).
    ReorderProviders {
        provider_ids: Vec<String>,
    },
    /// Open the Usage config page. Every open is a fresh mount
    /// (UsagePage.tsx): the platform tab first — the account-level view the
    /// page leads with — then the mount loads (capability probe once, the
    /// active tab's section read).
    OpenUsage,
    /// The Usage page's back gesture — close it. Payloads survive (the TS
    /// store keeps them), so a reopen paints instantly and re-reads.
    CloseUsage,
    /// Switch the Usage page's tab: the TS tab switch REMOUNTS the tab
    /// component, whose effect refetches that tab's section.
    UsageTab { platform: bool },
    /// A Usage range pill: the range controls the upstream query, not a
    /// client-side filter — a tap refetches.
    UsageRange { platform: bool, range: String },
    /// Open the plan-quota drawer. Every open re-runs the TS mount pair: the
    /// /settings/all snapshot (capability + card eligibility) and the quota
    /// read (QuotaPage's `loadConfigSection("quota")` →
    /// `refreshUsageStats`).
    OpenQuota,
    /// The drawer's close gesture (X, Esc, the rail toggle) — close it. The
    /// payloads survive (the TS store keeps them), so a reopen paints
    /// instantly and re-seeds.
    CloseQuota,
    /// The drawer header's refresh control (TS `refreshUsageStats`).
    RefreshQuota,
    /// The provider picker: read that provider's card inventory (TS
    /// `loadResetCards`).
    QuotaPickProvider { provider_id: String },
    /// The spend confirmation's commit. Provider + nonce were captured at
    /// the gesture (TS `spend`) — re-reading them at send time would let a
    /// provider switch redirect the spend at another plan's card.
    QuotaSpendCard {
        provider_id: String,
        nonce: String,
        reset_type: ResetCardType,
    },
    // ---- Session Files (batch F) ----
    /// List one directory of the ACTIVE session's root (CONTEXT.md "Session
    /// Files"): `""` is the root itself. Every dock of the files panel sends
    /// one (the TS FileBrowser's mount effect); breadcrumb jumps, entering a
    /// subdirectory, and refresh land here too.
    FilesNavigate { path: String },
    /// Open the simplified text viewer for one file (F3). The driver resolves
    /// name/size/kind from the current listing — the row the view clicked.
    FilesView { path: String },
    /// Close the viewer, back to the file list.
    FilesCloseView,
    // ---- ZCode config sections (batch I: skills / mcp / hooks / agents /
    // backups) ----
    /// Open one config-section page. Every open re-runs the TS mount pair:
    /// the capability probe (while the verdict is unknown) and the section
    /// read; the Agents page additionally seeds the models read its picker
    /// needs (TS AgentsPage's `loadConfigSection("models")` effect).
    OpenConfigPage { page: ConfigPageKind },
    /// The page's back gesture — close it. Payloads survive (the TS store
    /// keeps them), so a reopen paints instantly and re-reads.
    CloseConfigPage { page: ConfigPageKind },
    /// The page header's refresh control (the section read again).
    RefreshConfigPage { page: ConfigPageKind },
    /// POST /settings/skills/enable (TS `setSkillEnabled`) — immediate.
    SetSkillEnabled { path: String, enable: bool },
    /// POST /settings/skills/copy-to-user (TS `copySkillToUser`).
    CopySkillToUser { path: String },
    /// DELETE /settings/skills/{path} (TS `deleteSkill`) — removes the skill
    /// directory; the view confirms first (unrecoverable). Only rows the
    /// server marks `deletable` offer the control.
    DeleteSkill { path: String },
    /// GET /settings/skills/{path} — open one skill's detail view (the row →
    /// detail; skills parity). The load replaces the list in the same page.
    OpenSkillDetail { path: String },
    /// The skill detail view's back gesture — return to the skills list.
    CloseSkillDetail,
    /// PUT /settings/mcp/{name} (TS `upsertMcp`): add or edit one server;
    /// the body carries only its transport's fields (config_decode's
    /// `mcp_upsert_body`).
    UpsertMcpServer {
        name: String,
        body: McpServerUpsert,
    },
    /// POST /settings/mcp/enable (TS `setMcpEnabled`) — the row switch,
    /// without opening the form. The route reads `enabled`, not `enable`.
    SetMcpEnabled { name: String, enable: bool },
    /// DELETE /settings/mcp/{name} (TS `removeMcp`). The view confirms
    /// first — the entry is gone from the config file with no undo.
    DeleteMcpServer { name: String },
    /// POST /settings/hooks/enabled (TS `setHooksEnabled`) — the whole
    /// tree's switch.
    SetHooksEnabled { enabled: bool },
    /// PUT /settings/hooks/{event}/{matcherIndex} + body `hookIndex`
    /// (TS `updateHookEntry`) — edit ONE existing entry.
    UpdateHookEntry {
        event: String,
        matcher_index: usize,
        hook_index: usize,
        patch: HookEntryPatch,
    },
    /// POST /settings/hooks/{event} — append one hook entry. The matcher
    /// STRING names the target group (append-only, so concurrent edits of
    /// existing entries by index stay valid).
    AddHookEntry {
        event: String,
        matcher: String,
        body: HookUpsert,
    },
    /// POST /settings/hooks/{event}/remove — remove one entry; `command` is
    /// the fingerprint a stale read must match or the bridge refuses.
    RemoveHookEntry {
        event: String,
        matcher_index: usize,
        hook_index: usize,
        command: String,
    },
    /// POST /settings/agents/{name}/enable (TS `setAgentEnabled`).
    SetAgentEnabled { name: String, enable: bool },
    /// PUT /settings/agents/{name} (TS `upsertAgent`): a personal agent's
    /// frontmatter patch; the model/thought-level keys travel only when the
    /// user actually picked (the modelTouched gate, TS PersonalAgentForm).
    UpsertAgent { name: String, body: AgentUpsert },
    /// DELETE /settings/agents/{name} (TS `deleteAgent`). The view confirms
    /// first — deleting an agent loses its prompt body, which is not
    /// recoverable from the app.
    DeleteAgent { name: String },
    /// A built-in agent's model override (PUT on a built-in name). `None`
    /// clears the override, restoring inheritance from the workspace default.
    SetBuiltInAgentModel {
        name: String,
        selection: Option<BuiltInAgentSelection>,
    },
    /// POST /settings/models/test — one minimal request against a provider,
    /// to answer "does this model work" without spending a real turn. The
    /// answer is reported inline on the model row, never as a form error.
    TestModelConnectivity { provider_id: String, model_id: String },
    /// POST /settings/backups/restore (TS `restoreBackup`) — two-gesture
    /// confirmed in the view before it ever reaches here.
    RestoreBackup { file: String, path: String },
    // ---- Workflows page + gate (batch J) ----
    /// Open the workflows page (TS WorkflowsPage mount): the overview read
    /// plus the gate probe while its verdict is unknown. Stays open with a
    /// poll (5s live / 30s idle) until closed.
    OpenWorkflows,
    /// The page's back gesture — close it. Payloads survive (the TS store
    /// keeps them), so a reopen paints instantly and re-reads.
    CloseWorkflows,
    /// The page header's refresh control (the overview read again).
    RefreshWorkflows,
    /// A group card: open one workflow (TS WorkflowDetail) — the detail read
    /// plus the journal history on the group's instance.
    OpenWorkflowDetail {
        scope: WorkflowScope,
        name: String,
        instance_id: String,
    },
    /// The workflow page's back gesture — close it and re-read the overview
    /// (badges follow whatever the run just did).
    CloseWorkflowDetail,
    /// POST …/start (TS `startWorkflow`): on success the page closes and the
    /// returned `acpSessionId` opens as a tab (the TS closeConfig +
    /// openSession pair).
    StartWorkflow {
        scope: WorkflowScope,
        name: String,
        instance_id: String,
        /// The validated args object; `None` = no args.
        args: Option<Value>,
    },
    /// Promote a project workflow to the global scope (TS `promoteViaChat`):
    /// no dedicated REST — the bridge's own chat-prefill doctrine. The
    /// driver stages the prompt into the composer and closes the page.
    WorkflowPromoteGlobal { name: String },
    /// PUT …/meta (TS `saveMeta`): the whole-meta REPLACE with the rest of
    /// the loaded meta merged back in — description required, an empty
    /// whenToUse drops the key (never sent as "").
    UpdateWorkflowMeta {
        scope: WorkflowScope,
        name: String,
        instance_id: String,
        /// The complete next meta object (the form already merged).
        meta: Value,
    },
    /// POST …/move (TS `moveToProject`): global → this project; on success
    /// the page backs out to the overview.
    MoveWorkflowToProject {
        scope: WorkflowScope,
        name: String,
        instance_id: String,
    },
    /// DELETE …/workflows/{scope}/{name} (TS `remove`): the armed two-step
    /// confirm's fire; on success the page backs out to the overview.
    DeleteWorkflow {
        scope: WorkflowScope,
        name: String,
        instance_id: String,
    },
    /// GET …/workflow-create-prompt (TS `createViaChat`): stage the bridge's
    /// prefilled "create via conversation" prompt, never auto-send it.
    WorkflowCreateViaChat { instance_id: String },
    /// POST …/resume (TS `resumeWorkflowRun`): on success open the run's
    /// session and refresh whatever list the row lives in.
    WorkflowResumeRun {
        run_id: String,
        session_id: String,
        name: Option<String>,
        instance_id: String,
    },
    /// POST …/stop (TS `stopWorkflowRun`): the hub route — it reaches ANY
    /// instance and stops the run inside the owner bridge. 409 = already
    /// settled. With no owning instance the run must be one a tab already
    /// lists as background work: its cancel then rides that tab's socket
    /// (`tool_call/cancel`; V2 has no `session/cancelBackgroundTask`).
    WorkflowStopRun {
        run_id: String,
        session_id: String,
        /// The resolved owner (hub annotation → launch memory → connected
        /// instance).
        instance_id: Option<String>,
    },
    /// POST …/dismiss (TS `dismissWorkflowRun`): hide one settled journal
    /// row; the reloads make it leave every list.
    DismissWorkflowRun {
        instance_id: String,
        run_id: String,
    },
    /// POST …/dismiss-batch (TS `clearFinished`): hide every settled row of
    /// the open workflow's history at once; still-flying ids are skipped
    /// hub-side.
    DismissWorkflowRuns {
        instance_id: String,
        run_ids: Vec<String>,
    },
    /// A run row's Details (TS `runDetail`): the conversation summary plus
    /// the journal's head on that row's address.
    OpenWorkflowRun {
        instance_id: String,
        session_id: String,
        run_id: String,
        name: Option<String>,
    },
    /// The run page's "Load more" — the next journal page past the highest
    /// sequence held (`afterSequence` cursor, `hasMore` gate).
    WorkflowRunLoadMore,
    /// The run page's Retry (TS: the explicit button when the first pull
    /// failed and the run is settled) — the head read again.
    WorkflowRunRetryEvents,
    /// The run page's tab strip (TS `setTab`, batch L): the artifacts and
    /// workspace tabs load lazily on their first open — one fetch per tab.
    WorkflowRunSelectTab { tab: WorkflowRunTab },
    /// A workspace row (TS `loadNode`): expand its result (one GET on the
    /// node's site/ordinal), or collapse it when it is the open one.
    WorkflowRunToggleNode {
        key: String,
        site_id: String,
        ordinal: u64,
    },
    /// An artifact row (TS `setOpenArtifact`): open the viewer and start its
    /// first read (text chunk or data page, by kind).
    WorkflowRunOpenArtifact { artifact_id: String },
    /// The viewer's back.
    WorkflowRunCloseArtifact,
    /// The viewer's "Load more": the next text chunk (`nextOffset`) or the
    /// next data page (`afterSequence`), by kind.
    WorkflowRunArtifactLoadMore,
    /// The run page's back gesture.
    CloseWorkflowRun,
    /// POST …/settings (TS `amendWorkflowRun`): three-state body; a supersede
    /// re-points the open run view to the returned run id.
    AmendWorkflowRun {
        instance_id: String,
        session_id: String,
        run_id: String,
        body: AmendRunSettingsBody,
    },
    /// PUT /settings/workflow-gate (TS `setWorkflowGate`): the machine-level
    /// switch — auto / always-on / disabled, read live by every bridge.
    SetWorkflowGate {
        instance_id: String,
        mode: WorkflowGateModeSetting,
    },
    /// Read the gate verdict off the active tab's bridge (the switch row's
    /// lazy seed — TS `loadWorkflowGate` on config-screen mount).
    ProbeWorkflowGate,
    // ---- Remote Terminal (ADR-0011) ----
    /// The workbench's answer to `RuntimeEvent::TerminalSpawnPane` (and to a
    /// REMOTE pane restart): the pane's tap on Ok, or why none was created.
    TerminalPaneResult {
        session_id: String,
        result: Result<terminal_panel::RemotePaneTap, TerminalPaneError>,
    },
    /// A bound remote pane is gone (× button, shell exit, its tab closed).
    TerminalPaneGone { session_id: String },
    /// The workbench's live pane inventory (Terminal Mirror, 2026-11-20):
    /// one fact per open dock — the driver diffs it into the mirror and
    /// keeps every pane's tap for busy-marker polling and interrupts.
    TerminalPaneInventory(Vec<PaneFact>),
}

/// Why a remote pane could not be created (ADR-0011).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalPaneError {
    /// The tab's pane row is at `MAX_TERMINAL_PANES`.
    Cap,
    /// The PTY spawn itself failed.
    Failed(String),
}

/// One open workbench pane as the inventory reports it (Terminal Mirror).
#[derive(Debug, Clone)]
pub struct PaneFact {
    /// The dock view's entity id — the wire's paneId (`p_<id>`, stable and
    /// never reused within a workbench process).
    pub pane: u64,
    /// The owning session tab.
    pub tab: u64,
    /// Set when this pane is a v1 Remote Terminal pane.
    pub remote_session: Option<String>,
    /// The pane's side-channel: busy markers read here, interrupts write
    /// here.
    pub tap: terminal_panel::RemotePaneTap,
}

/// What the driver surfaces to the window. One shape: a full snapshot —
/// cheap (a few dozen messages in the active tab) and impossible to
/// desynchronize — plus the per-write results a form needs to close
/// itself (TS `if (ok) onClose()`).
pub enum RuntimeEvent {
    Snapshot(WorkbenchSnapshot),
    /// One model upsert settled: `ok` closes the add/edit form; a failure
    /// keeps it open with the notice banner carrying the reason.
    ModelWriteResult { ok: bool },
    /// One config-section write settled (batch I). `ok` closes the open
    /// MCP/hook/agent form — the same TS `if (ok) onClose()` contract;
    /// switches and restores have no form and simply ignore it.
    ConfigWriteResult { ok: bool },
    /// A queued draft returned to the composer (ChatView `editPending`):
    /// prefill the text and re-stage the images. One-shot — never part of
    /// the snapshot, so it cannot re-fire on a fingerprint change.
    ComposerPrefill(protocol::chat::PromptDraft),
    /// Remote Terminal (ADR-0011): spawn-or-replace the remote pane for the
    /// session's tab (cwd given — the tab may be brand new) and answer via
    /// `UiCommand::TerminalPaneResult`.
    TerminalSpawnPane { session_id: String, tab: u64, cwd: String },
    /// Remote Terminal: close the remote pane bound to the tab (the phone
    /// asked; the pane-gone report rides the close path).
    TerminalClosePane { tab: u64 },
}

/// A built-in agent's model override (server `AgentModelSelection`): the
/// provider/model pair plus the reasoning level, which is part of the override
/// rather than a separate setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltInAgentSelection {
    pub provider_id: String,
    pub model_id: String,
    pub reasoning_level: Option<String>,
}

/// The six ZCode-config section pages (batch I, requirements §7): one
/// shared panel shape — every one is a section read plus writes through the
/// applyConfigWrite path (effect class surfaced, section reloaded). App
/// Update (ADR-0009) rides the same shape: its "write" is the install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigPageKind {
    Skills,
    Mcp,
    Hooks,
    Agents,
    Backups,
    AppUpdate,
}

impl ConfigPageKind {
    pub const ALL: [Self; 6] = [
        Self::Skills,
        Self::Mcp,
        Self::Hooks,
        Self::Agents,
        Self::Backups,
        Self::AppUpdate,
    ];

    fn index(self) -> usize {
        match self {
            Self::Skills => 0,
            Self::Mcp => 1,
            Self::Hooks => 2,
            Self::Agents => 3,
            Self::Backups => 4,
            Self::AppUpdate => 5,
        }
    }

    /// The section's i18n title (the page header).
    pub fn title(self) -> &'static str {
        match self {
            Self::Skills => "zconfig.skills",
            Self::Mcp => "zconfig.mcp",
            Self::Hooks => "zconfig.hooks",
            Self::Agents => "zconfig.agents",
            Self::Backups => "zconfig.backups",
            Self::AppUpdate => "zconfig.appUpdate",
        }
    }
}

/// Hub-level connection/bootstrap phase for the status bar (per-tab
/// connection state lives in [`TabPhase`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// Reading config / probing the port / spawning the daemon.
    Bootstrapping,
    /// Hub is up; listing bridge instances.
    Discovering,
    Connected,
    /// Hub REST unreachable; retrying.
    Reconnecting,
    /// Terminal for now: hub bootstrap failed.
    Failed(String),
    /// Guided remote-access setup (requirements §3.1): no hub is listening
    /// and the config carries no token — the preview below is the exact
    /// write a confirmation performs, after which the lifecycle restarts.
    TokenGuide {
        /// Absolute config path the confirmed write targets.
        path: String,
        /// Byte-exact file body the confirmation writes.
        preview: String,
        /// Last apply failure, if any (the card stays up for another try).
        error: Option<String>,
    },
}

impl Phase {
    pub fn label(&self) -> &'static str {
        match self {
            Phase::Bootstrapping => "bootstrapping hub",
            Phase::Discovering => "discovering bridges",
            Phase::Connected => "connected",
            Phase::Reconnecting => "hub unreachable; retrying",
            Phase::Failed(_) => "error",
            Phase::TokenGuide { .. } => "remote setup",
        }
    }
}

/// One tab's own connection lifecycle (each tab owns its WebSocket).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabPhase {
    Connecting,
    Connected,
    /// Socket died or the handshake failed; retrying on the tick.
    Reconnecting,
    /// The bridge answered a pre-V2 handshake: this client speaks ACP V2
    /// only (app ADR-0011), so the tab is NOT retried — the bridge will not
    /// change its answer. Re-handshake it once the bridge is updated
    /// ([`UiCommand::RetryTab`]) or close it.
    Unsupported,
    /// Terminal for the tab (e.g. session/new refused); close or retry it.
    Failed(String),
}

impl TabPhase {
    pub fn label(&self) -> &'static str {
        match self {
            TabPhase::Connecting => "connecting",
            TabPhase::Connected => "connected",
            TabPhase::Reconnecting => "reconnecting",
            TabPhase::Unsupported => "unsupported",
            TabPhase::Failed(_) => "error",
        }
    }
}

/// A live session row in the sidebar — discovery's flat list, joined with
/// the Session Activity the tabs' connections last saw (CONTEXT.md; on V2
/// each connection's `state_update` snapshots — unknown until one lands).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub instance_id: String,
    pub workspace: String,
    pub session_id: String,
    pub title: Option<String>,
    pub updated_at: Option<u64>,
    /// Session Activity `running` badge.
    pub running: bool,
    /// Session Activity `awaiting confirmation` badge (a pending
    /// permission/elicitation ask on one of the tabs).
    pub awaiting: bool,
    /// Session Activity `finishedAt` (ms) — the TS badge's just-finished
    /// window is a 60s freshness check at paint time.
    pub finished_at: Option<u64>,
    /// The discovery row's REST `status == "running"` — the heartbeat
    /// fallback (ADR-0005), shown only when NO broadcast activity entry
    /// exists for the row.
    pub rest_running: bool,
    /// Whether any tab's Session Activity map holds this session (the TS
    /// `!activity` gate in front of the restRunning fallback).
    pub activity_known: bool,
    /// The tab already holding this session, if any.
    pub open_tab: Option<u64>,
    /// Unread turns accrued while this session was not the viewed one (req
    /// 0.4): a turn end for a non-active session counts +1; entering
    /// clears.
    pub unread: u32,
    /// Locally pinned (req 0.4): the row floats to the top of its
    /// workspace group.
    pub pinned: bool,
    /// The engine behind the row's instance (server ADR-0040) — its display
    /// name, and only for another engine than the default one (untagged).
    pub engine: Option<String>,
    /// Which of the session ops the row's menu may offer (server ADR-0040):
    /// the default engine keeps them all, another engine only what its
    /// bridge advertised.
    pub ops: SessionOps,
}

/// Tab-strip entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabSummary {
    pub id: u64,
    pub session_id: Option<String>,
    /// The tab's workspace path — the tab strip's project identity: the
    /// leaf name prefixes the session title (the CLI composer-cap shape)
    /// and the hover carries the full path.
    pub workspace: Option<String>,
    /// The session's display name (discovery's title — the rename target,
    /// or whatever the bridge titled it). The tab strip shows this, falling
    /// back to the short id while discovery has not named it yet.
    pub session_title: Option<String>,
    pub phase: TabPhase,
    pub running: bool,
    pub pending: usize,
    /// The tab's session has a pending approval ask (tab badge).
    pub awaiting: bool,
    /// Background items of the tab's session still in flight (tab badge).
    pub background: usize,
}

/// One queued draft of the active tab's pending queue (ChatView's pending
/// bubbles): what the composer strip paints per draft — the text and the
/// attachment count (thumbnails live only while editing, re-staged from the
/// drafts themselves).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDraftView {
    pub text: String,
    pub images: usize,
}

/// The new-session chooser sheet (the TS ProjectCreateDialog): the hub's
/// known-projects list, with the fs/browse mode alongside it. `None`
/// payloads mean loading; errors keep the last list (the TS dialog keeps
/// painting the cached list under the banner).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NewSessionView {
    pub projects: Option<Vec<HistoryProjectRow>>,
    pub error: Option<String>,
    /// `None` = the known-projects list (no browse mode active).
    pub browse: Option<FsBrowseView>,
    /// The workspace a create is incubating for (row/busy state; navigates
    /// are swallowed while set — the TS `creating` guard).
    pub creating: Option<String>,
    /// The engine a create will ask for (server ADR-0040); `None` is the
    /// default engine.
    pub engine: Option<String>,
    /// The engines this release offers and may pick — the picker shows only
    /// while there is more than one.
    pub offered: Vec<EngineProbe>,
    /// A catalog read is in flight (the re-check control's spinner).
    pub engines_loading: bool,
}

impl NewSessionView {
    /// The kind a create will ask for: the picked engine, or the default one.
    pub fn picked_kind(&self) -> &str {
        self.engine.as_deref().unwrap_or(DEFAULT_ENGINE)
    }
}

/// One walked directory of the browse mode (`GET /api/fs/list`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FsBrowseView {
    /// The RESOLVED path — navigate by this, not by what was sent.
    pub path: String,
    pub parent: Option<String>,
    /// Subdirectory names, hidden (`.`-prefixed) filtered client-side.
    pub entries: Vec<String>,
    /// A NEW session may start in the listed directory itself (known
    /// project, or under a remote.projectRoots root).
    pub creatable: bool,
    pub truncated: bool,
    pub loading: bool,
    pub error: Option<String>,
}

/// A tab's standing notice: why a server-rejected prompt never ran, or why
/// the last turn failed (the TS store's `notice` on those paths — a banner,
/// not a toast). It has NO timer: the user may not be looking when it lands,
/// so it stays until dismissed, replaced by a newer one, or retired by a
/// later prompt going out for the same session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabNotice {
    /// The session the notice is about. The banner paints only while that
    /// session is the tab's active one, and comes back with it.
    pub session_id: String,
    /// The server's verbatim reason — the `{{reason}}` of
    /// `notice.promptRejected`, resolved at paint so a locale switch
    /// re-renders it.
    pub reason: String,
    /// A ready line that needs no template (a V2 error notice, a failed
    /// turn's reason): `None` paints the prompt-rejection wording.
    pub text: Option<String>,
}

/// The active tab's session state (the old M1 `SessionSnapshot`).
#[derive(Debug, Clone)]
pub struct TabView {
    pub instance_id: Option<String>,
    pub session_id: Option<String>,
    pub phase: TabPhase,
    pub running: bool,
    pub loading_session: bool,
    pub messages: Vec<ChatMessage>,
    /// The pending queue's drafts, in send order (ChatView's pending
    /// bubbles render one row each) — the outbox for what cannot reach the
    /// server queue yet.
    pub pending: Vec<PendingDraftView>,
    /// Prompts of ours on the wire that were sent behind a running turn: they
    /// wait here as sending rows (no controls) until the bridge's answer
    /// queues them or starts their turn — never in the transcript.
    pub sending: Vec<PendingDraftView>,
    /// Upstream's prompt queue for the active session (ACP V2: the view the
    /// bridge pushes), in queue order. The tray lists these after the
    /// outbox rows, each with send-now / edit / reorder / discard.
    pub server_queue: Vec<protocol::session::ServerQueueItem>,
    /// Session-wide server queue settings and action availability for the
    /// active session (auto-drain, pause reason, follow-up mode, permissions).
    pub server_queue_meta: ServerQueueMetaView,
    /// Active in-place queue edit state for the active session, if any.
    pub queue_editing: Option<QueueEditingView>,
    /// Open held-queue choice modal when a send landed on a paused queue with
    /// waiting items (`InputRouting::Choice` / `heldQueueDispositionRequired`).
    pub held_queue_choice: Option<HeldQueueChoiceView>,
    /// The active session's background work (ACP V2): shells, subagents and
    /// workflow runs in activation order (oldest first) — finished ones
    /// linger until dismissed, and newly active work (a resumed subagent)
    /// moves to the end. Views iterate backwards to show the newest first.
    /// Each names what stops it.
    pub background: Vec<protocol::background::BackgroundTask>,
    /// Mirrored child transcripts for the active session's subagents, keyed by
    /// child session id (`SubagentTask::session_id`).
    pub child_transcripts: std::collections::HashMap<String, Vec<ChatMessage>>,
    /// Pagination from the attach response's replayMeta — drives the
    /// load-earlier control (ChatView's "Show N earlier messages").
    pub has_more: bool,
    pub total_messages: Option<u64>,
    pub loading_earlier: bool,
    /// The session's pending approval ask — the inline Approval Card
    /// (CONTEXT.md; shown ONLY in the session that raised it).
    pub approval: Option<PendingAsk>,
    /// The bridge's configOptions (model / mode / thought) — the tab
    /// toolbar's chips and their dropdown lists.
    pub config_options: Vec<protocol::acp::ConfigOption>,
    /// Last-reported context window usage (`usage_update`) — the status
    /// bar's readout and progress hairline (ChatScreen.tsx `usage`).
    pub usage: Option<protocol::acp::ContextUsage>,
    /// Last turn's prompt-cache hit rate in percent (SessionCore
    /// `apply_turn_usage`) — the `cache {n}%` segment.
    pub cache_hit: Option<u32>,
    /// Last completed turn's speed readout — the `tok/s` segment.
    pub turn_stats: Option<protocol::chat::TurnStats>,
    /// The rate of the turn under way, once the bridge has one (SessionCore
    /// `live_tps`, bridge ADR-0037's 2026-12-11 amendment): it stands in for
    /// the last turn's in the `tok/s` segment until that turn ends.
    pub live_tps: Option<f64>,
    /// The session's current plan/todo entries (`plan` session/update) —
    /// the collapsible strip above the chat (ChatScreen PlanPanel).
    pub plan_entries: Option<Vec<protocol::replay::PlanEntry>>,
    /// The bridge advertised the zcode fs capability (Session Files gating,
    /// TS `fsCapable`): per-session `/fs/list` exists on this bridge.
    pub fs_capable: bool,
    /// The held rewind cursor (ACP 2.16.0 `cursor_update` with
    /// `capabilities.rewind`): the edit/regenerate actions are offered on
    /// the latest user message only while this is held.
    pub rewind_cursor: Option<protocol::session::RewindCursor>,
    /// ADR-0012 boundary chip: which rewind cut the tail and at which
    /// message index (SessionCore `rewind_mark`).
    pub rewind_mark: Option<(protocol::session::RewindKind, usize)>,
    /// Pending approval/elicitation asks on OTHER sessions (req 2.16) —
    /// the footer line behind the active card.
    pub approval_queue: usize,
    /// Slash commands from `available_commands_update` — the composer's "/"
    /// completion menu (ChatView.tsx `commands`).
    pub available_commands: Vec<protocol::acp::SlashCommand>,
    /// The tab's standing notice (a rejected prompt's reason) while its
    /// session is the active one — see [`TabNotice`].
    pub notice: Option<TabNotice>,
    /// The open per-turn file-change detail & file-rewind dialog (V2
    /// `_zcode/rewind/*`) for the active session, if any.
    pub change_detail: Option<ChangeDetailView>,
}

/// Session-wide server queue settings and action permissions for the active tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerQueueMetaView {
    pub auto_drain: bool,
    pub pause_reason: Option<String>,
    pub followup_guide: bool,
    pub can_send_now: bool,
    pub can_edit: bool,
    pub can_set_followup_mode: bool,
}

impl Default for ServerQueueMetaView {
    fn default() -> Self {
        Self {
            auto_drain: true,
            pause_reason: None,
            followup_guide: false,
            can_send_now: true,
            can_edit: true,
            can_set_followup_mode: true,
        }
    }
}

/// Lifecycle phase of an in-place server queue item edit (`lockEdit` → `edit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueEditPhase {
    Locking,
    Editing,
    Saving,
}

/// Snapshot view of the active tab's in-place queue edit session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEditingView {
    pub session_id: String,
    pub queue_item_id: String,
    pub phase: QueueEditPhase,
    /// True once the item disappeared from the queue or its lock was taken
    /// by another editor — Send will post the text as a new message instead.
    pub target_gone: bool,
}

/// Snapshot view of an open held-queue choice modal for the active session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldQueueChoiceView {
    pub session_id: String,
    pub draft_text: String,
    pub draft_images: usize,
    pub queue_item_ids: Vec<String>,
}

/// Lifecycle state of `_zcode/rewind/file_changes` inside [`ChangeDetailView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeDetailStatus {
    Loading,
    Ready,
    Error(String),
}

/// Lifecycle state of `_zcode/rewind/preview` inside [`ChangeDetailView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewindPreviewState {
    Idle,
    Loading,
    Ready(RewindPreview),
    Failed(String),
}

/// Snapshot of the open per-turn file-change detail and restore flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeDetailView {
    pub session_id: String,
    pub turn_ref: protocol::chat::TurnRef,
    pub status: ChangeDetailStatus,
    pub summary: Option<ChangeSummary>,
    pub files: Vec<ChangeFile>,
    pub preview: RewindPreviewState,
    pub applying: bool,
}

/// One project row of the history chooser (`GET /api/projects`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryProjectRow {
    pub workspace_path: String,
    pub sessions: u64,
    pub last_active: u64,
}

/// One history-listing row (ISO `updated_at`, not discovery's epoch-ms).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRow {
    pub session_id: String,
    pub title: Option<String>,
    pub updated_at: Option<String>,
    pub live: bool,
    pub archived: bool,
}

/// The selected project's accumulated pages plus pagination state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HistorySelected {
    pub workspace_path: String,
    pub rows: Vec<HistoryRow>,
    /// The server's composite cursor — passed back VERBATIM on load-more;
    /// `None` = last page ("Beginning of history").
    pub next_cursor: Option<HubHistoryCursor>,
    pub loading_page: bool,
    pub loading_more: bool,
    pub error: Option<String>,
    /// The row whose resume POST is in flight.
    pub resuming: Option<String>,
    /// The row whose tombstone DELETE is in flight (batch G-light).
    pub deleting: Option<String>,
    /// The row whose archive/unarchive POST is in flight.
    pub archiving: Option<String>,
    /// The engine whose history the open project is listing (server
    /// ADR-0040); `None` is the default engine.
    pub engine: Option<String>,
    /// Which of the session ops a row may offer: the listing holds no
    /// connection, so another engine than the default one offers nothing
    /// but what the default keeps.
    pub ops: SessionOps,
}

impl HistorySelected {
    /// The kind whose history the open project is listing.
    pub fn picked_kind(&self) -> &str {
        self.engine.as_deref().unwrap_or(DEFAULT_ENGINE)
    }
}

/// The engine catalog as the pickers read it (server ADR-0040).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnginesView {
    /// The engines this release offers and may pick, the default engine
    /// first. Empty (or the default engine alone) = no picker anywhere.
    pub offered: Vec<EngineProbe>,
    /// A catalog read is in flight (the re-check control's spinner).
    pub loading: bool,
}

/// The sidebar's Session History browser (ProjectHistoryDialog port).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HistoryPanelView {
    pub open: bool,
    /// `None` = projects still loading.
    pub projects: Option<Vec<HistoryProjectRow>>,
    pub projects_error: Option<String>,
    pub deleting_project: Option<String>,
    pub selected: Option<HistorySelected>,
}

/// The System Status config page's dashboard state (the TS configSlice
/// `configSystemStats*` slice). Rendered only while the page is open.
#[derive(Debug, Clone, Default)]
pub struct SystemStatusPageView {
    /// The last snapshot that landed (survives transient failures — the TS
    /// policy: never paint an error over working content).
    pub stats: Option<SystemStatsResponse>,
    /// First-load failure story (set only while no snapshot exists).
    pub error: Option<String>,
    /// `false` once a 404 retired this page alone (bridge < 0.62.0) — the
    /// standard "hub too old" note, never the global config verdict.
    pub supported: bool,
    /// A read is in flight (the refresh control's spinner).
    pub loading: bool,
}

/// The Models config page state (the TS configSlice fields ModelsPage
/// reads: `configModels`, `configSupported`, `configLoading`,
/// `configError` + the form's busy). Rendered only while the page is open.
#[derive(Debug, Clone, Default)]
pub struct ModelsPageView {
    /// `None` = not probed yet; `Some(false)` = an older hub (the
    /// /settings/all probe answered 404) — the capability card, not an
    /// error.
    pub supported: Option<bool>,
    pub loading: bool,
    pub error: Option<String>,
    /// GET /settings/models, decoded permissively through
    /// `protocol::config_decode` (the module the TS rule says the screens
    /// must call, never fork): an OBJECT with `available` + `modelRules`.
    pub models: Option<ModelsPayload>,
    /// A model write is in flight (the form's busy: Save disabled, label
    /// "Saving…").
    pub busy: bool,
}

/// The Usage page's two tabs (TS `UsageTab`): Platform — the account-level
/// monitor data the desktop app's Coding Plan usage tab shows; Local — what
/// this machine's agent database recorded. Platform is the default, the
/// account-level view the page leads with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UsageTab {
    #[default]
    Platform,
    Local,
}

/// The Usage page state (the TS configSlice fields UsagePage.tsx reads:
/// `configUsage`, `configUsageRange`, `configPlatformUsage`,
/// `configPlatformUsageRange`, `configPlatformUsageSupported`,
/// `configSupported`, `configLoading`). Rendered only while the page is
/// open.
#[derive(Debug, Clone)]
pub struct UsagePageView {
    pub tab: UsageTab,
    /// TS `configSupported`: `None` = not probed yet; `Some(false)` = an
    /// older hub — the whole-page capability card.
    pub supported: Option<bool>,
    /// The shared section-loading flag (TS `configLoading`): the frame's
    /// first-load spinner runs while it is set AND nothing has landed.
    pub loading: bool,
    /// TS `configUsage` (the Local tab's payload; seeded from the
    /// /settings/all snapshot like the TS entry-list load).
    pub local: Option<SettingsUsage>,
    /// TS `configUsageRange` — the LAST range asked for. The pills highlight
    /// from it (the store's record is the authority, not a local mirror).
    pub local_range: String,
    /// TS `configPlatformUsage` (the Platform tab's payload, decoded).
    pub platform: Option<SettingsPlatformUsage>,
    /// TS `configPlatformUsageRange`.
    pub platform_range: String,
    /// `false` = this hub predates the platform route (a 404) — the platform
    /// tab's own upgrade note, never the whole-page verdict.
    pub platform_supported: bool,
    /// A platform payload that failed to decode. No TS counterpart (the
    /// untyped cast cannot fail) — surfaced instead of hidden.
    pub platform_error: Option<String>,
}

/// The plan-quota config page state (the TS configSlice fields QuotaPage
/// reads). Rendered only while the page is open.
#[derive(Debug, Clone, Default)]
pub struct QuotaPageView {
    /// `None` = not probed yet; `Some(false)` = an older hub (the
    /// /settings/all snapshot answered 404) — the capability card, not an
    /// error.
    pub supported: Option<bool>,
    /// The /settings/all snapshot read is in flight.
    pub loading: bool,
    pub error: Option<String>,
    pub quota_unavailable: bool,
    /// The standard `quota/status` pools (`Some` = the connection answered
    /// over ACP; the GLM pool replaces the legacy GLM section on this page).
    pub pools: Option<Vec<QuotaPool>>,
    /// The GLM section of the combined quota — the coding-plan surface this
    /// page is (kind + items; the other platforms' windows stay with the
    /// side panels' card). Legacy REST fallback only.
    pub glm_kind: Option<String>,
    pub glm_items: Vec<QuotaItem>,
    /// Epoch-ms of the last successful quota refresh (the footer stamp).
    pub usage_stats_at: Option<u64>,
    /// The provider ids the hub says COULD own cards (a picker is the norm —
    /// the hub does not know which one this account has).
    pub eligible: Vec<String>,
    /// Whether the machine's credential store could be decrypted at all.
    pub credentials: bool,
    /// The user's provider choice; nothing is pre-selected.
    pub provider_id: Option<String>,
    pub cards: Option<ResetCardInventory>,
    /// The nonce a spend gesture captures alongside the provider — tied to
    /// the status read that minted it.
    pub nonce: Option<String>,
    /// A card read or spend is in flight.
    pub busy: bool,
    /// When a denied reset opportunity said to try again. TS parity: the
    /// store field exists, nothing arms it (the page spends straight off
    /// the status inventory — availability in /status is the only gate).
    pub next_try_at: Option<u64>,
    /// The driver clock at emit (the retry countdown's "future" test).
    pub now_ms: u64,
}

/// The side panels' account quota card (TS QuotaSection): the combined
/// multi-provider allowance, shared by the settings drawer and the session
/// panel. The same driver state the plan-quota page reads (TS keeps ONE
/// `usageStats` store field for all three surfaces), so the card repaints
/// whenever a refresh lands from any of them.
#[derive(Debug, Clone, Default)]
pub struct QuotaCardView {
    pub usage: Option<AccountUsageStats>,
    /// Standard `quota/status` pools when the read came over ACP; `None` on
    /// the hub REST fallback (legacy `usage` renders there).
    pub pools: Option<Vec<QuotaPool>>,
    pub quota_unavailable: bool,
    pub usage_stats_at: Option<u64>,
}

/// The Session Files browser's view (batch F, TS FileBrowser): one loaded
/// directory of the ACTIVE session, plus the open viewer. The listing
/// survives a panel close; a session switch resets it driver-side.
#[derive(Debug, Clone, Default)]
pub struct FilesPanelView {
    /// The relative directory the listing belongs to; `""` = session root.
    pub path: String,
    /// `None` while loading (the TS dialog drops the previous directory so
    /// stale rows cannot join against the new path on tap).
    pub listing: Option<FsListing>,
    pub loading: bool,
    pub error: Option<String>,
    /// The open simplified viewer (F3); `None` = closed.
    pub viewing: Option<FileViewerView>,
}

/// The simplified file viewer's view (F3): read-only, whole-file load.
#[derive(Debug, Clone)]
pub struct FileViewerView {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub kind: FileKind,
    /// The X-Zcode-First-Line the server reported for the loaded window.
    pub first_line: Option<u64>,
    /// The loaded text (None while loading; always None for the deferred
    /// image/binary kinds).
    pub text: Option<String>,
    /// The decoded raster for the image kind (batch K): `None` while the
    /// fetch is in flight, after a failure, or for kinds that never load.
    pub image: Option<Arc<Image>>,
    pub loading: bool,
    pub error: Option<String>,
}

/// One open ZCode-config section page (batch I): the section payload stays
/// a raw `Value` — every screen decodes through `protocol::config_decode`
/// at paint time (the module the TS rule says the screens must call, never
/// fork). Rendered only while the page is open.
#[derive(Debug, Clone)]
pub struct ConfigSectionPageView {
    pub kind: ConfigPageKind,
    /// `None` = not probed; `Some(false)` = an older hub — the capability
    /// card, not an error.
    pub supported: Option<bool>,
    pub loading: bool,
    pub error: Option<String>,
    /// GET /settings/{section}, permissive-wire doctrine.
    pub payload: Option<Value>,
    /// A write from this page is in flight (the form's busy / switch
    /// disable).
    pub busy: bool,
    /// Agents only: the model picker's data (the models section payload),
    /// seeded on open because the agents section does not carry it. `None`
    /// for every other kind.
    pub models: Option<ModelsPayload>,
    /// App Update only: the release channel the page's check names (TS
    /// `updateChannel`).
    pub update_channel: String,
    /// App Update only (TS `appUpdateInstall`): the install block the
    /// progress poll adopts; `None` until a poll carries one or an install
    /// POST fails.
    pub install: Option<Value>,
    /// MCP only: the per-instance health read behind the rows' status dots.
    /// `None` = not fetched; `available: false` inside means "unknown".
    pub mcp_status: Option<McpStatusSnapshot>,
    /// Skills only: the open detail's path (`None` = the list). The detail
    /// body / its load error ride along; both are meaningful only while the
    /// path is set.
    pub skill_detail_path: Option<String>,
    pub skill_detail: Option<SkillDetail>,
    pub skill_detail_error: Option<String>,
}

/// The Workflows page (batch J): the hub's machine-level overview rendered
/// as-is (groups + active + recent), with the two drill-downs the mobile
/// page owns — one workflow (detail + journal history) and one run (the
/// journal events themselves).
#[derive(Debug, Clone)]
pub struct WorkflowsPageView {
    pub loading: bool,
    pub error: Option<String>,
    pub overview: Option<WorkflowOverviewResponse>,
    /// The open workflow sub-page; `None` = the overview list.
    pub detail: Option<WorkflowDetailView>,
    /// The open run sub-page; `None` = no run open.
    pub run: Option<WorkflowRunView>,
    /// A workflow-level write (start / resume / dismiss) is in flight.
    pub busy: bool,
    /// The active tab's instance — the LAST-RESORT action address (TS
    /// `instanceId`): rows the hub could not place fall back to it.
    pub action_instance: Option<String>,
    /// The launch-memory joins for the run rows this page paints (batch M,
    /// TS `lookupLaunch`): run id → the session/instance the app's own
    /// start minted. Rows without an `acpSessionId` resolve through this
    /// table into actionable rows; a stale entry just fails its open.
    pub launches: HashMap<String, WorkflowLaunchRef>,
    /// The third session ladder's join (TS ActiveRunsBlock `sessionRuns`):
    /// run id → the CURRENT attached session, filled by the 5s poll while
    /// live rows are on screen. Active-zone rows the first two rungs
    /// missed resolve through this map; entries are run-id-exact, so a
    /// stale one can only act on a run that WAS in this session.
    pub session_runs: HashMap<String, String>,
}

/// One launch-memory resolution carried to the view (the two fields the
/// row ladders read off a launch).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowLaunchRef {
    pub instance_id: String,
    pub acp_session_id: String,
}

/// One open workflow sub-page (TS `WorkflowDetail`).
#[derive(Debug, Clone)]
pub struct WorkflowDetailView {
    pub scope: WorkflowScope,
    pub name: String,
    /// The instance whose group opened this page — actions address it.
    pub instance_id: String,
    pub loading: bool,
    pub detail: Option<WorkflowDetailResponse>,
    /// `None` = never landed (loading or failed — the empty state must not
    /// dress a failure up as "no runs recorded yet").
    pub runs: Option<Vec<WorkflowRunRow>>,
    /// The resumable-verdict join: acp session id → run summaries.
    pub summaries: HashMap<String, Vec<ConversationRunSummary>>,
}

/// The run page's three tabs (TS `Tab`): the journal is the default view,
/// artifacts and the workspace only cost a request once opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowRunTab {
    Events,
    Artifacts,
    Workspace,
}

/// One expanded workspace node's result (TS `nodeResult`): `body` is the
/// error when the backend sent one, else the result.
#[derive(Debug, Clone)]
pub struct WorkflowNodeResultView {
    pub key: String,
    pub status: Option<String>,
    pub body: Value,
    pub truncated: bool,
}

/// The open artifact viewer (TS `ArtifactViewer` locals). Text kinds
/// (markdown / file) stream through `text`; the preset kinds (board / table
/// / metrics / chart) through `items`; anything else renders its metadata.
#[derive(Debug, Clone)]
pub struct WorkflowArtifactViewerView {
    pub artifact: WorkflowArtifact,
    pub busy: bool,
    /// The lossy UTF-8 decode of every byte held so far (shared so the
    /// snapshot clone stays cheap); `None` until the first chunk lands, or
    /// after an undecodable chunk.
    pub text: Option<Arc<str>>,
    /// The binary verdict (>1% U+FFFD once the chunks stop, or an
    /// undecodable base64 payload).
    pub binary: bool,
    pub total_bytes: Option<u64>,
    /// `Some` = another chunk follows (the "Load more" gate).
    pub next_offset: Option<u64>,
    /// The preset kinds' paginated inventory; `None` until the first page.
    pub items: Option<Vec<ArtifactDataItem>>,
    pub items_has_more: bool,
}

/// One open run sub-page (TS `WorkflowRunDetail`): the journal events
/// (default tab), the artifacts, and the workspace nodes.
#[derive(Debug, Clone)]
pub struct WorkflowRunView {
    pub instance_id: String,
    pub session_id: String,
    /// Re-pointed on supersede (the amendment returned a NEW run id).
    pub run_id: String,
    pub name: Option<String>,
    pub summary: Option<ConversationRunSummary>,
    /// `None` = the head read has not landed.
    pub events: Option<Vec<WorkflowRunEvent>>,
    pub events_busy: bool,
    pub has_more: bool,
    /// The polls stopped believing the session is reachable — the read-only
    /// degradation (TS `sessionDead`).
    pub session_dead: bool,
    /// The summary says the run is unsettled (or is still unknown).
    pub active: bool,
    pub amend_busy: bool,
    pub tab: WorkflowRunTab,
    /// `None` = never landed (loading or failed — the empty state must not
    /// dress a failure up as "no artifacts produced").
    pub artifacts: Option<Vec<WorkflowArtifact>>,
    pub artifacts_busy: bool,
    pub nodes: Option<Vec<WorkflowWorkspaceNode>>,
    pub nodes_busy: bool,
    /// The one expanded workspace row.
    pub node_result: Option<WorkflowNodeResultView>,
    /// The row key whose result read is in flight.
    pub node_busy: Option<String>,
    /// The open artifact viewer (replaces the tabs while open).
    pub artifact: Option<WorkflowArtifactViewerView>,
}

/// The whole workbench state the view renders.
#[derive(Debug, Clone)]
pub struct WorkbenchSnapshot {
    pub phase: Phase,
    /// Dial address, e.g. `http://127.0.0.1:8377`.
    pub hub_addr: Option<String>,
    /// How the hub came to serve (already listening / spawned / race lost),
    /// or the guided-flow hint when remote access is not configured.
    pub bootstrap_note: Option<String>,
    /// Live discovery rows for the sidebar.
    pub sessions: Vec<SessionRow>,
    /// @-mention listings (req 0.7) for the ACTIVE instance+session, keyed
    /// by directory path — the composer's completion cache.
    pub mention_listings: HashMap<String, FsListing>,
    /// The in-flight @-mention listing request for the ACTIVE
    /// instance+session (directory path), if any — the composer's
    /// one-request guard. A FAILED read clears it without caching, which
    /// is exactly what lets the next keystroke retry.
    pub mention_pending: Option<String>,
    pub tabs: Vec<TabSummary>,
    pub active_tab: Option<u64>,
    pub active: Option<TabView>,
    pub history: HistoryPanelView,
    pub engines: EnginesView,
    /// Distinct sessions whose Session Activity reads `running` across all
    /// tabs — the status bar's number.
    pub running_session_count: usize,
    /// Tabs with a running turn this app started (`SessionCore::own_turns`,
    /// from the prompt's insertion until the session goes idle) — turns
    /// other clients started keep running untouched.
    pub own_running_session_count: usize,
    /// Background items still in flight across the tabs' sessions (ACP V2:
    /// shells, subagents, workflow runs) — the status bar's second number.
    pub background_count: usize,
    /// Ephemeral workbench toast (notify-toast semantics; e.g. an approval
    /// requested in a non-active session).
    pub toast: Option<Toast>,
    /// The System Status config page; `None` = closed (the page replaces the
    /// workbench content below the status bar).
    pub system_status: Option<SystemStatusPageView>,
    /// The Models config page; `None` = closed (a full page of its own, like
    /// every config section — ADR-0009).
    pub models_page: Option<ModelsPageView>,
    /// The Usage config page; `None` = closed (a full page of its own, like
    /// every config section — ADR-0009).
    pub usage_page: Option<UsagePageView>,
    /// The plan-quota drawer; `None` = closed. The drawer floats above the
    /// workbench (the only config surface that does NOT replace it — the
    /// rail gauge and the settings entry both open it).
    pub quota_page: Option<QuotaPageView>,
    /// The side panels' quota card (TS QuotaSection): always present — the
    /// settings drawer and the session panel both render it while they are
    /// up.
    pub quota_card: QuotaCardView,
    /// The hub's preformatted quota dock line (ADR-0021) — the top status
    /// bar's rightmost segment. `None` = no quota data (hide, not an error).
    pub quota_dock: Option<String>,
    /// The hub's own version (`/api/system-stats` `hub.version`) — the
    /// status bar's global `hub {version}` chip. `None` hides it (no read
    /// yet, or a hub predating the route).
    pub hub_version: Option<String>,
    /// Config-screen notice (TS `notice`, ADR-0014 §2): typed and
    /// localized — rendered by every config page's frame through the one
    /// shared banner.
    pub config_notice: Option<ConfigNotice>,
    /// A needs-restart write has not been applied yet (TS `pendingRestart`)
    /// — drives the Backend Restart affordance on the config pages.
    pub pending_restart: bool,
    /// The last connectivity verdict per `(providerId, modelId)`, painted on
    /// the model row. Not cleared on reload: the verdict describes a request
    /// that already happened, and a section refresh does not make it stale.
    pub model_tests:
        std::collections::HashMap<(String, String), protocol::settings::ConnectivityResult>,
    /// The probe currently in flight, if any — one at a time, so the row's
    /// spinner names a specific target.
    pub model_test_pending: Option<(String, String)>,
    /// Connection Profile book (CONTEXT.md): saved remote hubs plus the
    /// active id; `None` active = the local hub (Hub Bootstrap path).
    pub servers: Vec<protocol::hub::SavedServer>,
    pub active_server_id: Option<String>,
    /// The local hub's dial parameters as last bootstrapped — the local-row
    /// Edit form's prefill. `None` while a remote profile is active (the
    /// form then live-reads the config file).
    pub local_hub: Option<LocalHubConfig>,
    /// The new-session chooser (TS ProjectCreateDialog); `None` = closed.
    pub new_session: Option<NewSessionView>,
    /// The Session Files browser (batch F). Always present — the dock
    /// panel's visibility is view-local, like every dock panel.
    pub files: FilesPanelView,
    /// The open ZCode-config section page (batch I); `None` = closed (a
    /// full page of its own, like every config section — ADR-0009).
    pub config_section_page: Option<ConfigSectionPageView>,
    /// The Workflows page (batch J); `None` = closed (a full page of its
    /// own, like every config section — ADR-0009).
    pub workflows_page: Option<WorkflowsPageView>,
    /// The workflow-gate verdict (batch J, per-instance probe): drives the
    /// config panel's switch row (position label). `None` = not probed.
    pub workflow_gate: Option<WorkflowGateBlock>,
    /// A workflow-gate write is in flight.
    pub workflow_gate_busy: bool,
    /// The active tab's bridge instance — the write target the gate sheet
    /// addresses. Snapshot-level on purpose: the sheet's entry lives in the
    /// CONFIG panel, which only renders with the workflows page CLOSED, so
    /// the page's own `action_instance` is `None` on every real open (the
    /// TS store writes the active session's instance, page-independent).
    pub active_instance: Option<String>,
    /// The settings drawer's hub-upgrade check (TS SettingsPanel): in flight, and
    /// the last verdict's display text.
    pub hub_upgrade_busy: bool,
    pub hub_upgrade_note: Option<String>,
}

impl WorkbenchSnapshot {
    /// What the window paints before the driver's first snapshot lands.
    pub fn initial() -> Self {
        Self {
            phase: Phase::Bootstrapping,
            hub_addr: None,
            bootstrap_note: None,
            sessions: Vec::new(),
            mention_listings: HashMap::new(),
            mention_pending: None,
            tabs: Vec::new(),
            active_tab: None,
            active: None,
            history: HistoryPanelView::default(),
            engines: EnginesView::default(),
            running_session_count: 0,
            own_running_session_count: 0,
            background_count: 0,
            toast: None,
            system_status: None,
            models_page: None,
            usage_page: None,
            quota_page: None,
            quota_card: QuotaCardView::default(),
            config_notice: None,
            pending_restart: false,
            model_tests: std::collections::HashMap::new(),
            model_test_pending: None,
            servers: Vec::new(),
            active_server_id: None,
            local_hub: None,
            new_session: None,
            files: FilesPanelView::default(),
            config_section_page: None,
            workflows_page: None,
            workflow_gate: None,
            workflow_gate_busy: false,
            active_instance: None,
            hub_upgrade_busy: false,
            hub_upgrade_note: None,
            quota_dock: None,
            hub_version: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Loop plumbing
// ---------------------------------------------------------------------------

/// Events from the tabs' pump tasks, the tabs' connect tasks, and the hub
/// REST tasks back into the driver loop. Everything `SessionCore` consumes
/// arrives here, tagged with the owning tab.
enum LoopEvent {
    ConnHandle { tab: u64, conn: AcpConnection },
    /// One model-connectivity probe settled (POST /settings/models/test). The
    /// answer is painted on the row the probe was started from, so the
    /// provider/model pair travels back with it.
    ModelTestSettled {
        provider_id: String,
        model_id: String,
        result: Result<protocol::settings::ConnectivityResult, SettingsApiError>,
    },
    /// A tab's connect + initialize settled. The typed error matters for one
    /// arm: [`ConnectError::TooOld`] parks the tab as Unsupported instead of
    /// retrying (every other failure takes the reconnect ladder).
    ConnectResult {
        tab: u64,
        result: Result<AcpInitializeResult, ConnectError>,
    },
    /// A dead tab's re-incubation settled (POST /api/instances, the resume
    /// form): `Ok` carries the (new or reused) instance the tab re-points at
    /// and reconnects to; `Err` parks the tab in Failed — its backend could
    /// not be brought back.
    TabReincubated {
        tab: u64,
        result: Result<HubCreateInstanceResult, HubApiError>,
    },
    /// An engine-catalog read settled (`GET /api/settings/backends`, server
    /// ADR-0040). `gen` names the hub lifecycle it was started in; `Ok(None)`
    /// = the hub predates the route.
    EnginesLoaded {
        gen: u64,
        result: Result<Option<HubBackendsResponse>, HubApiError>,
    },
    Update {
        tab: u64,
        session_id: String,
        update: SessionUpdate,
        meta: Option<Value>,
    },
    /// A V2 `state_update` snapshot: the session's running state (an open
    /// ask and the bridge's loading state read as running), with the last
    /// foreground work's usage and clocks on the idle one.
    StateUpdate {
        tab: u64,
        session_id: String,
        running: bool,
        turn: Option<StateInfo>,
    },
    /// `_zcode/queue_changed`: upstream's prompt-queue view for the session
    /// (the whole params object — items, autoDrain, inputRouting,
    /// availability).
    QueueChanged {
        tab: u64,
        session_id: String,
        view: Value,
    },
    /// A `_zcode/queue/get` or a `_zcode/queue/*` command settled on a tab.
    /// `command` marks the user-driven ones: their refusal is said out loud,
    /// a re-read's is not.
    QueueResult {
        tab: u64,
        session_id: String,
        result: Result<Value, AcpRequestError>,
        command: bool,
    },
    /// `_zcode/queue/lockEdit` settled for an in-place edit attempt.
    QueueLockEditResult {
        tab: u64,
        seq: u64,
        session_id: String,
        queue_item_id: String,
        result: Result<Value, AcpRequestError>,
    },
    /// `_zcode/queue/edit` settled for an in-place edit submission.
    QueueSaveEditResult {
        tab: u64,
        seq: u64,
        session_id: String,
        queue_item_id: String,
        text: String,
        result: Result<Value, AcpRequestError>,
    },
    /// A background cancel settled on a tab: the request hands the item back
    /// for the answer (`SessionCore::on_background_cancel_result`).
    BackgroundCancelResult {
        tab: u64,
        task: protocol::background::BackgroundTask,
        result: Result<Value, AcpRequestError>,
    },
    /// The tab's socket died. Only meaningful while the tab is Connected —
    /// handshake failures also fire it (via close_core) but own their
    /// retry through [`LoopEvent::ConnectResult`].
    Closed { tab: u64 },
    /// The tab liveness probe settled (`_zcode/ping`): `alive=false` tears a
    /// silent Connected tab down exactly like an unexpected close — a
    /// half-open link never announces itself, so the probe is the only
    /// thing that catches it (mobile parity: `wakeProbe`).
    ProbeResult { tab: u64, alive: bool },
    NewSession { tab: u64, result: Result<SessionAttachInfo, String> },
    LoadResult {
        tab: u64,
        req: protocol::session::LoadRequest,
        result: Result<Value, String>,
    },
    LoadEarlierResult {
        tab: u64,
        session_id: String,
        result: Result<Value, String>,
    },
    /// `session/prompt` settled — on ACP V2 the INSERTION ack (the turn
    /// itself reports through [`LoopEvent::StateUpdate`]). The error keeps
    /// its `data`: the bridge names its reasons there (`reasonCode`).
    PromptResult {
        tab: u64,
        req: PromptRequest,
        result: Result<Value, AcpRequestError>,
    },
    /// A `session/rewind` request settled on a tab. The `session_rewound`
    /// update normally arrived first; Ok sends the pending replacement
    /// prompt, -32602 drops the stale cursor and refreshes the view.
    RewindResult {
        tab: u64,
        result: Result<Value, AcpRequestError>,
    },
    /// `session/set_title` settled on the holding tab (the hub REST answer
    /// keeps [`Self::SessionRenamed`]).
    SetTitleResult {
        instance_id: String,
        session_id: String,
        title: String,
        result: Result<Value, AcpRequestError>,
    },
    /// `_zcode/turn_summaries` settled on a tab: attaches finished-turn file
    /// change summaries onto the active transcript.
    TurnSummariesResult {
        tab: u64,
        session_id: String,
        result: Result<Value, String>,
    },
    /// `_zcode/rewind/file_changes` settled on a tab.
    ChangeDetailResult {
        tab: u64,
        seq: u64,
        session_id: String,
        turn_ref: protocol::chat::TurnRef,
        result: Result<Value, String>,
    },
    /// `_zcode/rewind/preview` settled on a tab.
    RewindPreviewResult {
        tab: u64,
        seq: u64,
        session_id: String,
        turn_ref: protocol::chat::TurnRef,
        result: Result<Value, String>,
    },
    /// `_zcode/rewind/apply` settled on a tab.
    RewindApplyResult {
        tab: u64,
        seq: u64,
        session_id: String,
        turn_ref: protocol::chat::TurnRef,
        result: Result<Value, String>,
    },
    /// `session/set_config_option` settled on a tab.
    SetConfigResult {
        tab: u64,
        result: Result<Value, String>,
    },
    /// A server -> client interaction request (permission / elicitation) on
    /// a tab's connection, with its answer channel.
    ServerRequest {
        tab: u64,
        request: ServerRequest,
        responder: ServerResponder,
    },
    /// `$/cancel_request`: this tab lost the Permission Race for that id —
    /// on ACP V2 the only cross-client settle signal (a losing card's copy
    /// is dismissed by it; the V1 `$/zcode/ask_settled` is gone).
    CancelRequest { tab: u64, id: u64 },
    // ---- hub REST (no tab) ----
    Discovery(Result<Vec<HubInstance>, HubApiError>),
    /// The hub-respawn supervisor's bootstrap settled (see
    /// [`Driver::on_hub_respawn`]): `Ok` says the hub is listening (spawned
    /// by us, or it came back on its own), `Err` carries why the re-spawn
    /// could not bring it back.
    HubRespawn(Result<protocol::bootstrap::EnsureHubOutcome, String>),
    // ---- Remote Terminal (ADR-0011, hub relay, no tab) ----
    /// The control connection's handshake completed (ADR-0011): `stream` is
    /// the writer side; a pump task feeds [`LoopEvent::TerminalWs`] until
    /// the socket dies.
    TerminalControlUp { stream: Arc<dyn WsStream> },
    /// One event off the control socket: `Text` is a relayed phone frame or
    /// a hub-generated `subs` count; `Closed` is the link dying (connect
    /// failures land here too — the pump reports them the same way).
    TerminalWs(WsEvent),
    HistoryProjects {
        seq: u64,
        result: Result<Vec<HubProject>, HubApiError>,
    },
    HistoryPage {
        seq: u64,
        more: bool,
        result: Result<HubHistoryPage, HubApiError>,
    },
    ResumeReady {
        workspace_path: String,
        session_id: String,
        result: Result<HubCreateInstanceResult, HubApiError>,
    },
    // ---- session row actions (batch G-light, hub REST, no tab) ----
    SessionRenamed {
        instance_id: String,
        session_id: String,
        title: String,
        result: Result<(), HubApiError>,
    },
    SessionClosed {
        instance_id: String,
        session_id: String,
        result: Result<(), HubApiError>,
    },
    /// The bridge's `_zcode/session_closed` broadcast on `tab`'s socket:
    /// another client retired `session_id` through the hub. Tagged with the
    /// tab because every tab dialing that bridge receives its own copy.
    SessionClosedRemotely {
        tab: u64,
        session_id: String,
    },
    HistorySessionDeleted {
        session_id: String,
        result: Result<(), HubApiError>,
    },
    SessionDeleted {
        instance_id: String,
        session_id: String,
        result: Result<(), HubApiError>,
    },
    ProjectDeleted {
        workspace_path: String,
        result: Result<(), HubApiError>,
    },
    SessionArchived {
        instance_id: String,
        session_id: String,
        archived: bool,
        from_history: bool,
        result: Result<(), HubApiError>,
    },
    // ---- new-session chooser (no tab) ----
    NewSessionProjects {
        seq: u64,
        result: Result<Vec<HubProject>, HubApiError>,
    },
    NewSessionBrowse {
        seq: u64,
        result: Result<FsBrowseResult, HubApiError>,
    },
    NewSessionCreated {
        result: Result<(String, HubCreateInstanceResult), HubApiError>,
    },
    // ---- config pages (no tab) ----
    SystemStats(Result<SystemStatsResponse, HubApiError>),
    /// The status bar's hub-version read (same route as `SystemStats`,
    /// fired once per connect cycle instead of polled).
    HubVersion(Result<SystemStatsResponse, HubApiError>),
    BackendRestart(Result<BackendRestartResult, HubApiError>),
    /// The /settings/all capability probe settled (the verdict half of TS
    /// `loadConfigAll`).
    ConfigProbe(Result<(), SettingsApiError>),
    /// GET /settings/models settled (TS `loadConfigSection("models")`).
    ModelsLoaded(Result<Value, SettingsApiError>),
    /// POST /settings/models settled (the applyConfigWrite outcome).
    ModelUpsert {
        result: Result<WriteEffect, SettingsApiError>,
    },
    /// GET /settings/all settled for the Usage page (the loadConfigAll
    /// verdict + the local-usage seed the TS entry-list load carries).
    UsageAll(Result<SettingsAll, SettingsApiError>),
    /// One usage section read settled (TS `loadConfigSection("usage"` /
    /// `"usagePlatform")`); `requested` is the range the ask carried (the
    /// stale-response guard's fallback when the answer omits its range).
    UsageSection {
        platform: bool,
        requested: String,
        result: Result<Value, SettingsApiError>,
    },
    /// GET /settings/all settled for the quota page (TS `loadConfigAll`:
    /// capability verdict + reset-card eligibility).
    QuotaSettingsAll(Result<SettingsAll, SettingsApiError>),
    /// The quota read settled (TS `refreshUsageStats`): standard
    /// `quota/status` pools over ACP when the connection declared it, else
    /// the hub REST `/api/quota` combined payload.
    QuotaUsage {
        result: Result<QuotaUsageSnapshot, SettingsApiError>,
    },
    /// GET /api/quota/dock settled (ADR-0021): the hub's preformatted
    /// one-line dock string; `Ok(None)` = no quota data (hide, not an error).
    /// Carries the lifecycle generation it was minted under — a hub switch
    /// drops results from the OLD hub mid-flight (the TS `profile` guard).
    QuotaDock {
        gen: u64,
        result: Result<Option<String>, HubApiError>,
    },
    /// GET /settings/reset-cards settled for one provider (TS
    /// `loadResetCards`).
    QuotaCards {
        provider_id: String,
        result: Result<ResetCardStatus, SettingsApiError>,
    },
    /// POST /settings/reset-cards/use settled (TS `spendResetCard`).
    QuotaSpent { result: Result<Value, SettingsApiError> },
    /// POST /settings/reset-cards/history-read settled (the unread-badge
    /// clear — cosmetic).
    QuotaHistoryRead {
        provider_id: String,
        result: Result<(), SettingsApiError>,
    },
    // ---- Session Files (batch F, hub REST like the browse mode) ----
    /// `/fs/list` settled for the files panel's current directory.
    FilesList {
        seq: u64,
        result: Result<FsListing, HubApiError>,
    },
    /// `/fs/list` settled for the composer's @-mention cache (req 0.7);
    /// `key` is the cache key the request rode.
    MentionListSettled {
        key: String,
        result: Result<FsListing, HubApiError>,
    },
    /// `/fs/file` settled for the open viewer's single line window.
    FilesText {
        seq: u64,
        result: Result<(u64, String), HubApiError>,
    },
    /// `/fs/file` (token-in-query, binary body) settled for the open image
    /// viewer's whole-file fetch (batch K).
    FilesImage {
        seq: u64,
        result: Result<Vec<u8>, HubApiError>,
    },
    // ---- ZCode config sections (batch I) ----
    /// The capability probe settled for one config-section page (the verdict
    /// half of the TS mount pair).
    ConfigSectionProbe {
        page: ConfigPageKind,
        result: Result<(), SettingsApiError>,
    },
    /// One section read settled (TS `loadConfigSection(section)`).
    ConfigSectionLoaded {
        page: ConfigPageKind,
        result: Result<Value, SettingsApiError>,
    },
    /// One config-section write settled (the applyConfigWrite outcome):
    /// `reload` names the sections the write's success must re-read.
    ConfigWriteSettled {
        page: ConfigPageKind,
        reload: &'static [ConfigPageKind],
        result: Result<WriteEffect, SettingsApiError>,
    },
    /// GET /api/instances/{id}/settings/mcp-status settled — the MCP rows'
    /// status dots. Failure keeps the previous snapshot (dots degrade
    /// gracefully; an error card would crowd the section's own story).
    McpStatusLoaded {
        instance_id: String,
        result: Result<McpStatusSnapshot, SettingsApiError>,
    },
    /// GET /api/settings/skills/{path} settled — the skills page's detail
    /// view. The event carries its asking path; a late answer for a
    /// different (or closed) detail must not repaint the view.
    SkillDetailLoaded {
        path: String,
        result: Result<SkillDetailSnapshot, SettingsApiError>,
    },
    /// GET /api/instances/{id}/settings/pending-restart settled — a
    /// cross-client needs-restart the driver never saw (another client's
    /// write on the active bridge). Only ever ARMS the flag; the restart
    /// flow and a hub switch own clearing it.
    PendingRestartChecked(Result<PendingRestartStatus, SettingsApiError>),
    /// POST /api/upgrade settled — the hub's own staleness verdict.
    HubUpgraded(Result<HubUpgradeResult, SettingsApiError>),
    /// POST …/app-update/install settled: the POST's body is discarded (TS
    /// does the same), so this only signals completion vs transport failure.
    AppUpdateInstalled(Result<(), SettingsApiError>),
    /// The install progress poll settled (TS `pollAppUpdate`): the check
    /// GET's answer, whose `appUpdate.install` block is the only install
    /// state there is.
    AppUpdatePolled(Result<Value, SettingsApiError>),
    // ---- Workflows page + gate (batch J) ----
    /// The overview read settled (the page's poll and manual refresh).
    WorkflowOverview(Result<WorkflowOverviewResponse, SettingsApiError>),
    /// The gate probe settled (`/settings/all`'s workflow block, per the
    /// asking instance). `Ok(None)` = an older bridge without the block.
    /// Carries the instance so a probe from before an instance switch can't
    /// answer for the current one.
    WorkflowGateProbed {
        instance_id: String,
        result: Result<Option<WorkflowGateBlock>, SettingsApiError>,
    },
    /// PUT /settings/workflow-gate settled.
    WorkflowGateSet(Result<WorkflowGateSetResponse, SettingsApiError>),
    /// GET …/workflows/{scope}/{name} settled for the open detail page.
    WorkflowDetailLoaded {
        seq: u64,
        result: Result<WorkflowDetailResponse, SettingsApiError>,
    },
    /// GET …/workflows/runs settled for the open detail page.
    WorkflowRunsLoaded {
        seq: u64,
        result: Result<WorkflowRunsHistoryResponse, SettingsApiError>,
    },
    /// The detail page's resumable-verdict join settled: per session, the
    /// conversation run summaries (TS `loadRunSummaries`) — silent by
    /// design, so dead sessions simply leave their rows without a resume
    /// button.
    WorkflowDetailSummaries {
        seq: u64,
        result: Result<Vec<(String, Vec<ConversationRunSummary>)>, SettingsApiError>,
    },
    /// POST …/start settled.
    WorkflowStarted {
        scope: WorkflowScope,
        name: String,
        instance_id: String,
        result: Result<WorkflowStartResponse, SettingsApiError>,
    },
    /// PUT …/workflows/{scope}/{name}/meta settled for the open detail page.
    WorkflowMetaUpdated {
        seq: u64,
        result: Result<Value, SettingsApiError>,
    },
    /// POST …/workflows/{scope}/{name}/move settled.
    WorkflowMoved {
        seq: u64,
        result: Result<Value, SettingsApiError>,
    },
    /// DELETE …/workflows/{scope}/{name} settled.
    WorkflowDeleted {
        seq: u64,
        result: Result<Value, SettingsApiError>,
    },
    /// GET …/workflow-create-prompt settled.
    WorkflowCreatePrompt(Result<WorkflowCreatePromptResponse, SettingsApiError>),
    /// POST …/resume settled.
    WorkflowRunResumed {
        session_id: String,
        instance_id: String,
        result: Result<Value, SettingsApiError>,
    },
    /// POST …/stop settled.
    WorkflowRunStopped(Result<Value, SettingsApiError>),
    /// POST …/dismiss settled.
    WorkflowRunDismissed {
        run_id: String,
        result: Result<DismissRunResponse, SettingsApiError>,
    },
    /// POST …/dismiss-batch settled (the detail page's clear-finished).
    WorkflowRunsDismissed(Result<DismissRunsResponse, SettingsApiError>),
    /// The third ladder's conversationRuns read settled (the pair is the
    /// epoch — an answer from a previous instance/session drops).
    WorkflowSessionRuns {
        pair: (String, String),
        result: Result<ConversationRunsResponse, SettingsApiError>,
    },
    /// The run page's conversation-runs read settled.
    WorkflowRunSummary {
        seq: u64,
        result: Result<ConversationRunsResponse, SettingsApiError>,
    },
    /// The run page's journal read settled (`initial` = the head, else the
    /// `afterSequence` append page).
    WorkflowRunEvents {
        seq: u64,
        initial: bool,
        result: Result<WorkflowRunEventsResponse, SettingsApiError>,
    },
    /// POST …/settings (the amendment) settled.
    WorkflowRunAmended {
        seq: u64,
        result: Result<AmendRunSettingsResponse, SettingsApiError>,
    },
    /// GET …/artifacts settled for the open run (the artifacts tab's lazy
    /// read, batch L).
    WorkflowRunArtifacts {
        seq: u64,
        result: Result<RunArtifactsResponse, SettingsApiError>,
    },
    /// GET …/workspace settled for the open run (the workspace tab's lazy
    /// read).
    WorkflowRunWorkspace {
        seq: u64,
        result: Result<WorkflowWorkspaceResponse, SettingsApiError>,
    },
    /// GET …/nodes/{site}/{ordinal} settled: one expanded workspace row.
    WorkflowRunNodeResult {
        seq: u64,
        key: String,
        result: Result<WorkflowNodeResultResponse, SettingsApiError>,
    },
    /// GET …/artifacts/{id}/read settled: one text chunk of the open
    /// viewer (`seq` is the VIEWER's — a late chunk for a closed or
    /// re-opened viewer must not land).
    WorkflowRunArtifactChunk {
        seq: u64,
        append: bool,
        result: Result<WorkflowArtifactReadResponse, SettingsApiError>,
    },
    /// GET …/artifacts/{id}/data settled: one page of the open viewer's
    /// inventory (same viewer-seq contract).
    WorkflowRunArtifactItems {
        seq: u64,
        initial: bool,
        result: Result<WorkflowArtifactItemsResponse, SettingsApiError>,
    },
}

/// The tab a loop event belongs to, when it carries one. Wire-inbound
/// events stamp the tab's `last_wire_activity` — the liveness probe's
/// freshness signal. Hub-REST and UI events either carry no tab or prove
/// nothing about the socket (a REST answer can arrive while the WS is
/// dead), so they read as None.
fn loop_event_tab(ev: &LoopEvent) -> Option<u64> {
    match ev {
        LoopEvent::ConnHandle { tab, .. }
        | LoopEvent::ConnectResult { tab, .. }
        | LoopEvent::Update { tab, .. }
        | LoopEvent::StateUpdate { tab, .. }
        | LoopEvent::QueueChanged { tab, .. }
        | LoopEvent::QueueResult { tab, .. }
        | LoopEvent::QueueLockEditResult { tab, .. }
        | LoopEvent::QueueSaveEditResult { tab, .. }
        | LoopEvent::Closed { tab }
        | LoopEvent::ProbeResult { tab, .. }
        | LoopEvent::NewSession { tab, .. }
        | LoopEvent::LoadResult { tab, .. }
        | LoopEvent::LoadEarlierResult { tab, .. }
        | LoopEvent::BackgroundCancelResult { tab, .. }
        | LoopEvent::PromptResult { tab, .. }
        | LoopEvent::RewindResult { tab, .. }
        | LoopEvent::TurnSummariesResult { tab, .. }
        | LoopEvent::ChangeDetailResult { tab, .. }
        | LoopEvent::RewindPreviewResult { tab, .. }
        | LoopEvent::RewindApplyResult { tab, .. }
        | LoopEvent::SetConfigResult { tab, .. }
        | LoopEvent::ServerRequest { tab, .. }
        | LoopEvent::CancelRequest { tab, .. }
        | LoopEvent::SessionClosedRemotely { tab, .. } => Some(*tab),
        _ => None,
    }
}

/// `AcpHandlers` forwarding into the driver loop's channel, tagged with the
/// tab — including the interaction requests the approval cards answer.
struct DriverHandlers {
    tab: u64,
    tx: UnboundedSender<LoopEvent>,
}

impl AcpHandlers for DriverHandlers {
    fn on_state(&self, state: AcpConnectionState) {
        if state == AcpConnectionState::Closed {
            let _ = self.tx.send(LoopEvent::Closed { tab: self.tab });
        }
    }

    fn on_update(&self, session_id: &str, update: &SessionUpdate, meta: Option<&Value>) {
        let _ = self.tx.send(LoopEvent::Update {
            tab: self.tab,
            session_id: session_id.to_string(),
            update: update.clone(),
            meta: meta.cloned(),
        });
    }

    fn on_server_request(&self, req: ServerRequest, respond: ServerResponder) {
        let _ = self.tx.send(LoopEvent::ServerRequest {
            tab: self.tab,
            request: req,
            responder: respond,
        });
    }

    fn on_cancel_request(&self, id: u64) {
        let _ = self.tx.send(LoopEvent::CancelRequest { tab: self.tab, id });
    }

    fn on_state_update(&self, session_id: &str, running: bool, turn: Option<StateInfo>) {
        let _ = self.tx.send(LoopEvent::StateUpdate {
            tab: self.tab,
            session_id: session_id.to_string(),
            running,
            turn,
        });
    }

    fn on_queue_changed(&self, session_id: &str, view: &Value) {
        let _ = self.tx.send(LoopEvent::QueueChanged {
            tab: self.tab,
            session_id: session_id.to_string(),
            view: view.clone(),
        });
    }

    fn on_session_closed(&self, session_id: &str) {
        let _ = self.tx.send(LoopEvent::SessionClosedRemotely {
            tab: self.tab,
            session_id: session_id.to_string(),
        });
    }
}

/// Handle for the window side; the driver thread keeps the other halves.
#[derive(Clone)]
pub struct ProtocolRuntime {
    cmd_tx: UnboundedSender<UiCommand>,
    /// Test-only echo of everything `send` accepted — the inert handle has
    /// no driver, so UI tests assert their picks landed here.
    #[cfg(test)]
    recorded: std::sync::Arc<std::sync::Mutex<Vec<UiCommand>>>,
}

impl ProtocolRuntime {
    /// Spawn the driver thread. Returns the handle plus the event stream the
    /// window pumps into its entity.
    pub fn start() -> (ProtocolRuntime, UnboundedReceiver<RuntimeEvent>) {
        let (cmd_tx, cmd_rx) = unbounded_channel();
        let (ev_tx, ev_rx) = unbounded_channel();
        std::thread::Builder::new()
            .name("protocol-driver".to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("build tokio runtime for the protocol driver");
                rt.block_on(driver(cmd_rx, ev_tx));
            })
            .expect("spawn protocol driver thread");
        (ProtocolRuntime {
            cmd_tx,
            #[cfg(test)]
            recorded: Default::default(),
        }, ev_rx)
    }

    pub fn send(&self, cmd: UiCommand) {
        #[cfg(test)]
        self.recorded.lock().expect("recorded lock").push(cmd.clone());
        let _ = self.cmd_tx.send(cmd);
    }

    /// An inert handle with no driver thread (window-layer tests): `send`
    /// still works but nothing consumes it, and `recorded_commands`
    /// (tests only) still shows every `send`.
    #[cfg(test)]
    pub fn inert() -> Self {
        let (cmd_tx, _rx) = unbounded_channel();
        Self {
            cmd_tx,
            #[cfg(test)]
            recorded: Default::default(),
        }
    }

    /// Everything sent through this handle (tests only).
    #[cfg(test)]
    pub fn recorded_commands(&self) -> Vec<UiCommand> {
        self.recorded.lock().expect("recorded lock").clone()
    }
}

// ---------------------------------------------------------------------------
// Driver state
// ---------------------------------------------------------------------------

/// One tab: its own connection + its own SessionCore + its own pending
/// approval asks (the card shows ONLY in the session that raised it — bridge
/// 0.17.0 per-session semantics, CONTEXT.md "Approval Card"). The attach
/// target is remembered so a reconnect re-attaches the same session (replay
/// is the catch-up); `None` means the tab boots a fresh `session/new`.
/// Driver-internal state for an in-place queue item edit (`lockEdit` → `edit`).
#[derive(Debug, Clone)]
struct QueueEditingState {
    session_id: String,
    queue_item_id: String,
    phase: QueueEditPhase,
    /// Set once a queue view confirms upstream recorded our `editor_id` lock.
    lock_seen: bool,
    seq: u64,
    original_text: String,
}

/// Driver-internal state for a pending held-queue confirmation dialog.
#[derive(Debug, Clone)]
struct HeldQueueChoiceState {
    session_id: String,
    draft: PromptDraft,
    queue_item_ids: Vec<String>,
    /// True when opened from a server rejection (`Held` / `HeldStale`) before
    /// the accompanying `refresh_server_queue` response landed; the next fresh
    /// queue view replaces `queue_item_ids` once so the dialog displays and
    /// confirms against the real waiting items instead of a stale/empty cache.
    awaiting_queue_refresh: bool,
}

struct Tab {
    id: u64,
    instance_id: String,
    target: Option<String>,
    cwd: String,
    core: SessionCore,
    /// Pending permission/elicitation asks for this tab's connection, plus
    /// the Permission Race state machine.
    approvals: ApprovalCore,
    /// Answer channels for the pending asks (the TS `pendingResponds` maps).
    responders: HashMap<u64, ServerResponder>,
    conn: Option<AcpConnection>,
    state: TabPhase,
    /// Epoch-ms when a Reconnecting tab reconnects.
    retry_at: Option<u64>,
    /// Consecutive failed reconnect attempts; drives the exponential backoff
    /// (mirrors appStore.ts `reconnectAttempt`) and resets on a live connect.
    reconnect_attempts: u32,
    /// Epoch-ms of the last auto re-incubation (dead-backend revival);
    /// another within TAB_REINCUBATE_COOLDOWN_MS is refused.
    reincubated_at: Option<u64>,
    /// The bridge advertised the zcode fs capability on the last
    /// `initialize` (Session Files gating, TS `fsCapable`).
    fs_capable: bool,
    /// The bridge advertised the standard `quota/status` capability on the
    /// last `initialize` (TS `quotaCapable`).
    quota_capable: bool,
    /// What the tab's bridge advertised on the last `initialize` (server
    /// ADR-0040): the session ops its rows may offer, and the engine it runs.
    /// Seeded with the engine a create/resume asked for, so a bridge that
    /// announces none keeps it.
    caps: InstanceCaps,
    /// Epoch-ms of the last inbound wire event for this tab (stamped in
    /// `handle_loop_event` for every tab-tagged event) — the freshness the
    /// liveness probe reads.
    last_wire_activity: u64,
    /// A `_zcode/ping` liveness probe is in flight (one at a time per tab).
    probe_in_flight: bool,
    /// The failed `session/resume` awaiting its auto-retry: the request plus
    /// the epoch-ms it fires at. Kept as one slot so the schedule and its
    /// target never drift apart.
    load_retry: Option<(protocol::session::LoadRequest, u64)>,
    /// Retries this tab already spent on load failures; reset on a live
    /// connect, bounded by [`LOAD_RETRY_MAX`].
    load_retries: u32,
    /// The tab's standing notice — a rejected prompt's reason. Unlike the
    /// driver-level toast it never expires (see [`TabNotice`]).
    notice: Option<TabNotice>,
    /// The open per-turn file-change detail / rewind modal for this tab.
    change_detail: Option<ChangeDetailView>,
    /// Generation counter bumped on every open/close/disconnect so stale
    /// in-flight `_zcode/rewind/*` answers for the same turn cannot clobber a
    /// newer open or retry.
    change_detail_seq: u64,
    /// Active in-place queue edit lock/save session on this tab.
    queue_editing: Option<QueueEditingState>,
    /// Monotonic generation for in-place queue edit lock/save requests.
    queue_edit_seq: u64,
    /// Copy of the driver's stable editor id (for view projection without
    /// needing `&Driver`).
    queue_editor_id: String,
    /// Item ids for which we already fired an orphan `releaseEdit`, cleared
    /// once the item no longer carries our lock or the socket drops.
    orphan_releases_sent: std::collections::HashSet<String>,
    /// Pending held-queue clear-or-keep choice on this tab.
    held_choice: Option<HeldQueueChoiceState>,
}

impl Tab {
    /// The open change-detail view, if it belongs to the tab's active session.
    fn active_change_detail(&self) -> Option<&ChangeDetailView> {
        self.change_detail
            .as_ref()
            .filter(|d| Some(d.session_id.as_str()) == self.core.active_session_id.as_deref())
    }

    /// The active in-place queue edit view for the tab's active session.
    fn active_queue_editing(&self, editor_id: &str) -> Option<QueueEditingView> {
        let editing = self.queue_editing.as_ref()?;
        if Some(editing.session_id.as_str()) != self.core.active_session_id.as_deref() {
            return None;
        }
        let item = self
            .core
            .server_queues
            .get(&editing.session_id)
            .and_then(|v| {
                v.items
                    .iter()
                    .find(|i| i.queue_item_id == editing.queue_item_id)
            });
        let lock_theirs = item.is_some_and(|i| i.edit_locked && !i.locked_by(editor_id));
        let lock_lost = editing.lock_seen && item.is_some_and(|i| !i.edit_locked);
        let target_gone = item.is_none() || lock_theirs || lock_lost;
        Some(QueueEditingView {
            session_id: editing.session_id.clone(),
            queue_item_id: editing.queue_item_id.clone(),
            phase: editing.phase,
            target_gone,
        })
    }

    /// The open held-queue choice view for the tab's active session.
    fn active_held_choice(&self) -> Option<HeldQueueChoiceView> {
        let choice = self.held_choice.as_ref()?;
        if Some(choice.session_id.as_str()) != self.core.active_session_id.as_deref() {
            return None;
        }
        Some(HeldQueueChoiceView {
            session_id: choice.session_id.clone(),
            draft_text: choice.draft.text.clone(),
            draft_images: choice.draft.images.len(),
            queue_item_ids: choice.queue_item_ids.clone(),
        })
    }

    /// The notice the chat column paints, if any: only while the rejected
    /// prompt's session is the tab's active one.
    fn standing_notice(&self) -> Option<&TabNotice> {
        self.notice
            .as_ref()
            .filter(|n| Some(n.session_id.as_str()) == self.core.active_session_id.as_deref())
    }

    /// A prompt leaving the tab retires its own session's standing notice:
    /// the notice describes the session's LAST prompt attempt, and this one
    /// supersedes it (a fresh rejection raises it again). Another session's
    /// notice in the same tab is not touched.
    fn retire_notice(&mut self, outbox: &[WireRequest]) {
        let noticed = self.notice.as_ref().map(|n| n.session_id.as_str());
        if let Some(sid) = noticed {
            let resent = outbox.iter().any(|wire| {
                matches!(wire, WireRequest::Prompt(req) if req.session_id == sid)
            });
            if resent {
                self.notice = None;
            }
        }
    }
}

/// The sidebar's history browser state (driver-owned — all wire I/O lives
/// here; `seq` invalidates in-flight listing responses across open/back,
/// the ProjectHistoryDialog `listSeq` port). The cached project list
/// survives a close for instant paint, but EVERY open re-reads it, and the
/// selected project's page dies with the close (the TS dialog unmounts) —
/// history rows churn, and a stale row is exactly the un-resumable click.
#[derive(Default)]
struct HistoryPanel {
    open: bool,
    projects: Option<Vec<HubProject>>,
    projects_error: Option<String>,
    deleting_project: Option<String>,
    selected: Option<HistorySelectedInner>,
    seq: u64,
}

/// Pinned session ids (req 0.4): persisted display order (ui-prefs.json);
/// pinned rows float to the top of their workspace group.
#[derive(Default)]
struct PinnedSessions(std::collections::HashSet<String>);

/// One closed tab's reopen identity (req 2.5) — the stack behind ⌘⇧T.
#[derive(Debug, Clone)]
struct ClosedTab {
    instance_id: String,
    session_id: Option<String>,
    cwd: String,
}

#[derive(Default)]
struct HistorySelectedInner {
    workspace_path: String,
    /// The instance that served the FIRST page (`page.instance.id`) — the
    /// delete target for every row of the view (the TS dialog captures the
    /// same id; load-more pages never re-capture it).
    instance_id: String,
    rows: Vec<HubHistorySession>,
    next_cursor: Option<HubHistoryCursor>,
    loading_page: bool,
    loading_more: bool,
    error: Option<String>,
    resuming: Option<String>,
    /// The row whose tombstone DELETE is in flight (TS dialog `deleting`).
    deleting: Option<String>,
    /// The row whose archive/unarchive POST is in flight.
    archiving: Option<String>,
    /// The engine whose history the open project is listing (server
    /// ADR-0040); `None` is the default engine.
    engine: Option<String>,
}

/// The new-session chooser state (TS ProjectCreateDialog): driver-owned
/// because all wire I/O lives here. The DATA survives a close (the dialog
/// paints the cached project list instantly on reopen — the TS localStorage
/// cache's in-memory equivalent) and re-fetches on open.
#[derive(Default)]
struct NewSessionPanel {
    open: bool,
    projects: Option<Vec<HubProject>>,
    projects_error: Option<String>,
    browse: Option<FsBrowseView>,
    /// The workspace a create is incubating for (dialog `creating`).
    creating: Option<String>,
    /// The engine a create will ask for (server ADR-0040); `None` is the
    /// default engine.
    engine: Option<String>,
    /// Invalidates in-flight project reads across close/reopen; browse
    /// reads carry their own staleness via `browse.loading` (a late
    /// directory answers into the field the user navigated to, keyed by
    /// the resolved path — a stale one just paints and is navigated away).
    seq: u64,
}

/// The hub machine's engine catalog (server ADR-0040) with each engine's
/// probe verdict — what the engine pickers are built from. Driver-owned
/// because the read is wire I/O; the data survives until the next hub
/// lifecycle (a repeat read refreshes it, a failed one leaves it standing).
#[derive(Default)]
struct EnginesState {
    /// `None` until the hub answered.
    catalog: Option<Vec<EngineProbe>>,
    /// The hub predates the engine routes: no engine UI anywhere.
    unsupported: bool,
    loading: bool,
    /// Identifies the read that owns `loading` — dropped on a hub switch,
    /// so the previous hub's read landing late clears nothing.
    gen: u64,
}

impl EnginesState {
    /// The connection-reset patch (TS `connectionResetPatch`): the catalog
    /// describes ONE machine — the next hub's discovery re-reads it.
    fn reset_data(&mut self) {
        self.catalog = None;
        self.unsupported = false;
        self.loading = false;
        self.gen += 1;
    }
}

/// The System Status page state (the TS configSlice `configSystemStats*`
/// slice): driver-owned because all wire I/O lives here. The DATA survives a
/// page close (the TS store keeps it) and is re-probed on the next open; a
/// full re-bootstrap (Retry) resets it alongside the connection (the TS
/// `connectionResetPatch`: configuration state describes ONE machine).
#[derive(Default)]
struct SystemStatusPanel {
    open: bool,
    stats: Option<SystemStatsResponse>,
    /// First-load failure story only — a transient failure over an existing
    /// snapshot keeps the dashboard (no error paint over working content).
    error: Option<String>,
    /// 404 once — retires the page alone, never the global config verdict.
    supported: bool,
    /// A read in flight (the refresh control's spinner).
    loading: bool,
    /// Epoch-ms when the 5s poll fires next (set when a read spawns).
    next_poll_at: u64,
}

impl SystemStatusPanel {
    /// The connection-reset patch (a new hub may support the route, and the
    /// old machine's snapshot must not flash over the new one's).
    fn reset_data(&mut self) {
        self.stats = None;
        self.error = None;
        // `supported` defaults true in TS; keep `open` — the page re-seeds
        // itself on the next tick after the new hub connects.
        self.supported = true;
        self.loading = false;
        self.next_poll_at = 0;
    }
}

/// The Models config page state (the TS configSlice `configModels*`
/// fields): driver-owned because all wire I/O lives here. The payload
/// survives a page close (the TS store keeps it) and re-probes on the next
/// open; a full re-bootstrap resets it alongside the connection (the TS
/// `connectionResetPatch`: configuration state describes ONE machine).
#[derive(Default)]
struct ModelsPanel {
    open: bool,
    /// `None` = not probed; `Some(false)` = an older hub (bridge < 0.47.0).
    supported: Option<bool>,
    loading: bool,
    error: Option<String>,
    models: Option<ModelsPayload>,
    /// A model write is in flight (the form's busy).
    busy: bool,
}

impl ModelsPanel {
    /// The connection-reset patch — same doctrine as
    /// [`SystemStatusPanel::reset_data`]: the capability verdict and the
    /// machine's payloads never travel across a hub switch. `open`
    /// survives; the steady-state entry re-seeds the reads.
    fn reset_data(&mut self) {
        self.supported = None;
        self.loading = false;
        self.error = None;
        self.models = None;
        self.busy = false;
    }
}

/// The Usage config page state (the TS configSlice `configUsage*` /
/// `configPlatformUsage*` fields): driver-owned because all wire I/O lives
/// here. The payloads survive a page close (the TS store keeps them) and
/// re-read on the next open; a full re-bootstrap resets them alongside the
/// connection (the TS `connectionResetPatch`: configuration state describes
/// ONE machine).
struct UsagePanel {
    open: bool,
    /// The page's tab (TS `UsageTab`); chrome, not machine data — it
    /// survives the connection-reset patch like `open` does.
    tab: UsageTab,
    /// TS `configSupported` (the /settings/all verdict): `None` = not
    /// probed; `Some(false)` = an older hub (bridge < 0.47.0).
    supported: Option<bool>,
    /// TS `configLoading` — the store's shared section-loading flag.
    loading: bool,
    /// TS `configUsage` (the Local tab's payload).
    local: Option<SettingsUsage>,
    /// TS `configUsageRange` — the LAST range asked for. The ask is recorded
    /// BEFORE the await, so an answer landing out of order is recognised as
    /// stale and dropped rather than shown under the wrong pill.
    local_range: String,
    /// TS `configPlatformUsage` (the Platform tab's payload, decoded).
    platform: Option<SettingsPlatformUsage>,
    /// TS `configPlatformUsageRange` — same ask-record discipline.
    platform_range: String,
    /// TS `configPlatformUsageSupported`: `false` = THIS hub predates the
    /// platform route (404) — degrades the platform tab alone.
    platform_supported: bool,
    /// A platform payload that failed to decode (no TS counterpart — the
    /// untyped cast cannot fail); surfaced, never hidden.
    platform_error: Option<String>,
}

impl UsagePanel {
    fn new() -> Self {
        Self {
            open: false,
            tab: UsageTab::default(),
            supported: None,
            loading: false,
            local: None,
            // The TS store's default ranges are "7d".
            local_range: "7d".to_string(),
            platform: None,
            platform_range: "7d".to_string(),
            platform_supported: true,
            platform_error: None,
        }
    }

    /// The connection-reset patch — same doctrine as
    /// [`ModelsPanel::reset_data`]: the capability verdicts, the ranges, and
    /// the machine's payloads never travel across a hub switch. `open` and
    /// `tab` survive; the steady-state entry re-runs the page's mount loads.
    fn reset_data(&mut self) {
        let (open, tab) = (self.open, self.tab);
        *self = Self::new();
        self.open = open;
        self.tab = tab;
    }
}

/// The plan-quota config page state (the TS configSlice reset-card +
/// usage-stats slices QuotaPage reads): driver-owned because all wire I/O
/// lives here. The payloads survive a page close (the TS store keeps them)
/// and re-probe on the next open; a full re-bootstrap resets them alongside
/// the connection (the TS `connectionResetPatch`: configuration state
/// describes ONE machine).
/// One settled quota read, one source per lane: the standard pools when it
/// came over ACP (`pools` set, `usage` empty — the answer's
/// `_meta.zcode.usageStats` is the private form of values the standard
/// carries and is not read), the legacy combined payload on the hub REST
/// route alone (`pools` empty).
#[derive(Debug, Clone, Default)]
struct QuotaUsageSnapshot {
    pools: Option<Vec<QuotaPool>>,
    usage: Option<AccountUsageStats>,
}

#[derive(Default)]
struct QuotaPanel {
    open: bool,
    /// `None` = not probed; `Some(false)` = an older hub (bridge < 0.47.0).
    supported: Option<bool>,
    /// The /settings/all snapshot read is in flight (the eligibility half of
    /// TS `loadConfigAll`).
    loading: bool,
    error: Option<String>,
    // ---- the allowance (TS `refreshUsageStats`) ----
    pools: Option<Vec<QuotaPool>>,
    usage: Option<AccountUsageStats>,
    quota_unavailable: bool,
    /// Epoch-ms of the last successful quota refresh (TS `usageStatsAt` —
    /// the footer stamp).
    usage_stats_at: Option<u64>,
    // ---- reset cards ----
    /// The provider ids the hub says COULD own cards (a picker is the norm —
    /// the hub does not know which one this account has).
    eligible: Vec<String>,
    /// Whether the machine's credential store could be decrypted at all.
    credentials: bool,
    /// The user's provider choice; nothing is pre-selected.
    provider_id: Option<String>,
    cards: Option<ResetCardInventory>,
    /// What a spend must send back — tied to the read that minted it.
    nonce: Option<String>,
    /// One key per GESTURE, minted alongside the nonce so every retry of
    /// that spend sends the same value.
    idempotency_key: Option<String>,
    busy: bool,
    /// A denied reset opportunity's "try again" moment. Nothing arms it
    /// today — TS parity: the store field exists, the page spends straight
    /// off the status inventory.
    next_try_at: Option<u64>,
}

impl QuotaPanel {
    /// The connection-reset patch — same doctrine as
    /// [`ModelsPanel::reset_data`]: the machine's payloads and the provider
    /// session (the nonce included) never travel across a hub switch. `open`
    /// survives; the steady-state entry re-seeds the reads.
    fn reset_data(&mut self) {
        self.supported = None;
        self.loading = false;
        self.error = None;
        self.pools = None;
        self.usage = None;
        self.quota_unavailable = false;
        self.usage_stats_at = None;
        self.eligible.clear();
        self.credentials = true;
        self.provider_id = None;
        self.cards = None;
        self.nonce = None;
        self.idempotency_key = None;
        self.busy = false;
        self.next_try_at = None;
    }
}

/// The Session Files browser state (TS FileBrowser): driver-owned because
/// all wire I/O lives here. A listing belongs to the (instance, session)
/// that served it — a session switch resets the whole panel (the TS dialog
/// is per-mount), and `seq` invalidates reads still in flight for the
/// previous owner. No cross-directory cache: dockings re-read (the TS mount
/// effect) and up-navigation re-fetches.
#[derive(Default)]
struct FilesPanel {
    /// The (instance_id, session_id) the current state belongs to.
    owner: Option<(String, String)>,
    /// The relative directory being listed; `""` = session root.
    path: String,
    listing: Option<FsListing>,
    loading: bool,
    error: Option<String>,
    viewing: Option<FileViewing>,
    seq: u64,
}

impl FilesPanel {
    fn reset(&mut self) {
        // Everything but nothing — bump seq so in-flight reads from the
        // previous owner/session are dropped on arrival.
        *self = Self {
            seq: self.seq + 1,
            ..Default::default()
        };
    }

    fn view(&self) -> FilesPanelView {
        FilesPanelView {
            path: self.path.clone(),
            listing: self.listing.clone(),
            loading: self.loading,
            error: self.error.clone(),
            viewing: self.viewing.as_ref().map(|v| FileViewerView {
                path: v.path.clone(),
                name: v.name.clone(),
                size: v.size,
                kind: v.kind,
                first_line: v.first_line,
                text: v.text.clone(),
                image: v.image.clone(),
                loading: v.loading,
                error: v.error.clone(),
            }),
        }
    }
}

/// The open viewer's driver half (F3).
#[derive(Debug, Clone)]
struct FileViewing {
    path: String,
    name: String,
    size: u64,
    kind: FileKind,
    first_line: Option<u64>,
    text: Option<String>,
    /// Decoded raster for the image kind (batch K).
    image: Option<Arc<Image>>,
    loading: bool,
    error: Option<String>,
}

/// One ZCode-config section page's driver state (batch I — the TS configSlice
/// fields the five screens read: `config{Section}`, `configSupported`,
/// `configLoading`, `configError` + the write busy). The payload survives a
/// page close (the TS store keeps it) and re-reads on the next open; a full
/// re-bootstrap resets it alongside the connection (the TS
/// `connectionResetPatch`: configuration state describes ONE machine).
#[derive(Default)]
struct ConfigSectionPanel {
    open: bool,
    /// `None` = not probed; `Some(false)` = an older hub (bridge < 0.47.0).
    supported: Option<bool>,
    loading: bool,
    error: Option<String>,
    payload: Option<Value>,
    /// A write from this page is in flight.
    busy: bool,
    /// App Update only (TS `appUpdateInstall`): the install POST's outcome
    /// block. Wins over the payload's in-flight `install` block while set;
    /// cleared when a new install starts so the poll's progress shows.
    install: Option<Value>,
    /// MCP only: the per-instance health read (`GET /settings/mcp-status`)
    /// behind the rows' status dots. `None` = not fetched; a landed body with
    /// `available: false` means "unknown" (older backend / timed-out RPC).
    mcp_status: Option<McpStatusSnapshot>,
    /// The instance the in-flight (or landed) status read belongs to — an
    /// answer from a pre-switch instance must not relabel the rows (the
    /// gate-probe guard, same doctrine).
    mcp_status_instance: Option<String>,
    /// Skills only: the detail sub-view (`GET /settings/skills/{path}`).
    /// `Some` replaces the list in the page body; the trio clears together
    /// (open/close/reopen), and a reopen of the page always re-enters the
    /// list.
    skill_detail_path: Option<String>,
    skill_detail: Option<SkillDetail>,
    skill_detail_error: Option<String>,
}

impl ConfigSectionPanel {
    /// The connection-reset patch — same doctrine as
    /// [`ModelsPanel::reset_data`]. `open` survives; the steady-state entry
    /// re-seeds the reads.
    fn reset_data(&mut self) {
        self.supported = None;
        self.loading = false;
        self.error = None;
        self.payload = None;
        self.busy = false;
        self.install = None;
        self.mcp_status = None;
        self.mcp_status_instance = None;
        self.skill_detail_path = None;
        self.skill_detail = None;
        self.skill_detail_error = None;
    }
}

/// The Workflows page's driver state (batch J — the TS workflowSlice fields
/// the page reads). Payloads survive a page close and re-read on the next
/// open; a full re-bootstrap resets them alongside the connection.
#[derive(Default)]
struct WorkflowsPanel {
    open: bool,
    loading: bool,
    error: Option<String>,
    overview: Option<WorkflowOverviewResponse>,
    /// The gate verdict (per-instance probe; also updated by a successful
    /// gate write). Lives OUTSIDE `open` — the config panel's switch row
    /// reads it while the page is closed.
    gate: Option<WorkflowGateBlock>,
    gate_busy: bool,
    /// The instance the last gate probe addressed (`None` = nothing probed
    /// yet — the first live instance triggers one). While the verdict is
    /// unknown, a CHANGE of the active instance re-probes (TS
    /// ZCodeConfigScreen's `instanceId` effect dep); a probe that failed for
    /// THIS instance waits for the next config-dock / page open instead of
    /// being hammered on a timer.
    gate_probe_instance: Option<String>,
    /// Epoch-ms when the overview poll fires next while open.
    next_poll_at: u64,
    /// The third session-resolution ladder (TS ActiveRunsBlock's
    /// `sessionRuns`): run id → the CURRENT attached session, filled by the
    /// 5s conversationRuns poll. Only consulted for ACTIVE-zone rows the
    /// first two rungs (launch memory, the bridge-joined alias) missed.
    session_runs: HashMap<String, String>,
    /// The (instance, session) pair the map and its in-flight poll are
    /// scoped to — TS's epoch ref: an answer from a previous instance or
    /// session must not land, and a pair switch drops the map first.
    session_runs_pair: Option<(String, String)>,
    /// Epoch-ms when the sessionRuns poll fires next (armed only while the
    /// page is open, live rows are on screen, and a session is attached).
    next_session_runs_poll_at: u64,
    /// The open workflow sub-page; `seq` invalidates in-flight reads on
    /// close/reopen (a late answer must not land in a NEW page's state).
    detail: Option<WorkflowDetailPanel>,
    /// The open run sub-page; same seq contract (a supersede re-point bumps
    /// it too — the old run's journal cursor must not append into the new).
    run: Option<WorkflowRunPanel>,
    /// A workflow-level write (start / resume / dismiss) is in flight.
    busy: bool,
    /// Monotone seq for the detail/run sub-pages' in-flight reads.
    workflow_seq: u64,
}

/// One workflow sub-page's driver state (TS `WorkflowDetail` locals).
struct WorkflowDetailPanel {
    seq: u64,
    scope: WorkflowScope,
    name: String,
    instance_id: String,
    loading: bool,
    detail: Option<WorkflowDetailResponse>,
    runs: Option<Vec<WorkflowRunRow>>,
    /// The resumable-verdict join: acp session id → that session's run
    /// summaries (the resume button's source of truth).
    summaries: HashMap<String, Vec<ConversationRunSummary>>,
    busy: bool,
    /// Epoch-ms when the 5s history poll fires next (armed only while this
    /// workflow's newest run flies — TS WorkflowDetail's `runActive` tick).
    next_runs_poll_at: u64,
}

/// One run sub-page's driver state (TS `WorkflowRunDetail` locals). The 3s
/// poll appends via the `afterSequence` cursor; `fail` counts consecutive
/// failed summary reads (two retire the poll → `session_dead`, the
/// read-only degradation). The artifacts/workspace tabs hold their lazy
/// reads; the open artifact viewer and the one expanded node ride along —
/// a supersede re-point resets all of it (the TS `key={runId}` remount).
#[derive(Default)]
struct WorkflowRunPanel {
    seq: u64,
    instance_id: String,
    session_id: String,
    run_id: String,
    name: Option<String>,
    summary: Option<ConversationRunSummary>,
    events: Option<Vec<WorkflowRunEvent>>,
    events_busy: bool,
    has_more: bool,
    next_poll_at: u64,
    fail: u32,
    session_dead: bool,
    amend_busy: bool,
    tab: WorkflowRunTab,
    artifacts: Option<Vec<WorkflowArtifact>>,
    artifacts_busy: bool,
    nodes: Option<Vec<WorkflowWorkspaceNode>>,
    nodes_busy: bool,
    node_result: Option<WorkflowNodeResultView>,
    node_busy: Option<String>,
    artifact: Option<WorkflowArtifactViewer>,
}

impl Default for WorkflowRunTab {
    fn default() -> Self {
        WorkflowRunTab::Events
    }
}

/// The open artifact viewer's driver state (TS `ArtifactViewer` locals).
/// `seq` is the viewer's own read guard (bumped per open). Text kinds keep
/// the RAW bytes across chunks and re-decode the whole buffer (the TS
/// streaming TextDecoder's guarantee: a chunk boundary splitting a
/// multi-byte character never becomes U+FFFD).
struct WorkflowArtifactViewer {
    seq: u64,
    artifact: WorkflowArtifact,
    busy: bool,
    bytes: Vec<u8>,
    text: Option<Arc<str>>,
    binary: bool,
    total_bytes: Option<u64>,
    next_offset: Option<u64>,
    items: Option<Vec<ArtifactDataItem>>,
    items_has_more: bool,
    /// The last item sequence received (the `afterSequence` cursor).
    items_cursor: Option<u64>,
}

impl WorkflowArtifactViewer {
    fn view(&self) -> WorkflowArtifactViewerView {
        WorkflowArtifactViewerView {
            artifact: self.artifact.clone(),
            busy: self.busy,
            text: self.text.clone(),
            binary: self.binary,
            total_bytes: self.total_bytes,
            next_offset: self.next_offset,
            items: self.items.clone(),
            items_has_more: self.items_has_more,
        }
    }
}

impl WorkflowRunPanel {
    /// The supersede re-point / fresh-open reset of everything the TS
    /// `key={runId}` remount drops: tabs, lazy payloads, the viewer.
    fn reset_tabs(&mut self) {
        self.tab = WorkflowRunTab::Events;
        self.artifacts = None;
        self.artifacts_busy = false;
        self.nodes = None;
        self.nodes_busy = false;
        self.node_result = None;
        self.node_busy = None;
        self.artifact = None;
    }
}

impl WorkflowsPanel {
    /// The connection-reset patch (the TS `connectionResetPatch`: the
    /// workflow payloads describe ONE machine). `open` survives.
    fn reset_data(&mut self) {
        self.loading = false;
        self.error = None;
        self.overview = None;
        self.gate = None;
        self.gate_busy = false;
        self.gate_probe_instance = None;
        self.next_poll_at = 0;
        self.session_runs.clear();
        self.session_runs_pair = None;
        self.next_session_runs_poll_at = 0;
        self.detail = None;
        self.run = None;
        self.busy = false;
        self.workflow_seq += 1;
    }
}

/// Journal pages drained per run-events call (TS `DRAIN_PAGES`).
const RUN_EVENT_DRAIN_PAGES: usize = 8;

/// The third ladder's map fold (TS `new Map(conv.runs.map((r) => [r.runId,
/// sid]))`): every run the CURRENT session reports, keyed by run id. A
/// REPLACE, not a merge — a run that left the session must leave the map
/// too, or its stale entry could pin a phantom session onto a later row.
fn fold_session_runs(
    runs: &[ConversationRunSummary],
    session_id: &str,
) -> HashMap<String, String> {
    runs.iter()
        .map(|r| (r.run_id.clone(), session_id.to_string()))
        .collect()
}

/// Highest journal sequence held — the safe `afterSequence` cursor. NOT the
/// last element's sequence: a clipped journal page can end on an event
/// without one, and a degenerate cursor makes the server replay the whole
/// journal (TS `maxSequence`).
fn max_run_sequence(events: &[WorkflowRunEvent]) -> u64 {
    events.iter().map(|e| e.sequence).max().unwrap_or(0)
}

/// The journal append (TS `fetchEvents`'s non-initial branch): an append
/// page is sequence-filtered REGARDLESS — a cursor the server could not
/// honor answers with the FULL journal, which must never re-append onto the
/// list. Keeps only incoming sequences past the highest one held.
fn merge_run_events(
    held: Vec<WorkflowRunEvent>,
    incoming: Vec<WorkflowRunEvent>,
) -> Vec<WorkflowRunEvent> {
    let floor = max_run_sequence(&held);
    let mut merged = held;
    merged.extend(incoming.into_iter().filter(|e| e.sequence > floor));
    merged
}

struct Driver {
    factory: Arc<dyn WsFactory>,
    clock: Arc<dyn Clock>,
    ev_tx: UnboundedSender<RuntimeEvent>,
    cmd_rx: UnboundedReceiver<UiCommand>,
    loop_tx: UnboundedSender<LoopEvent>,

    phase: Phase,
    hub_url: String,
    token: String,
    note: Option<String>,
    /// Saved Connection Profiles (CONTEXT.md): an active remote entry dials
    /// its hub directly; the local hub is the implicit no-book default.
    book: protocol::profiles::ServerBook,
    /// The persisted pending-prompt queues (batch H1): session id → drafts,
    /// restored into a tab's core when it attaches that session and folded
    /// back on every queue change (the TS localStorage map's port —
    /// `pending_prompts` in `SessionCore` stays the in-memory truth).
    pending: PendingStore,
    /// The persisted per-session turn readouts (batch T): the first-open
    /// seed for ctx/cache/tps — the in-memory snapshot LRU dies with the
    /// process, this map does not.
    readouts: ReadoutStore,
    /// The persisted workflow-launch memory (batch M): run id → the
    /// session/instance `POST …/start` minted — the TS
    /// `zcode.workflowLaunches` table's port. The driver is the single
    /// writer; the view reads the per-row joins off the snapshot.
    launches: WorkflowLaunchStore,

    instances: Vec<HubInstance>,
    /// Discovery failure note (sidebar hint) — the hub REST call failing.
    discovery_note: Option<String>,
    next_discovery_at: u64,
    discovery_probe: bool,
    /// Sessions THIS client closed, with the close time. A discovery refresh
    /// must not resurrect them inside the window: the hub serves the last
    /// heartbeat's list (up to ~10s stale, and a bridge that re-advertises a
    /// retired conversation — a turn settling after the force-close — keeps
    /// it for good). Bounded so a session genuinely reused elsewhere
    /// reappears once the window lapses (ADR-0006's re-arm).
    closed_sessions: HashMap<(String, String), u64>,

    /// Session id → the last discovery snapshot that advertised it — the
    /// remote-open watch's memory. An id a snapshot carries that was never
    /// seen, or has been ABSENT for [`REMOTE_OPEN_REAPPEAR_MS`] (a bridge
    /// idle-death followed by a remote resume), is a remote open and pops an
    /// attaching tab. Recent sightings suppress the pop, so hub-restart
    /// churn and a tombstone-lapsed re-advertisement are reappearances, not
    /// openings.
    seen_at: HashMap<String, u64>,
    /// Discovery's cold-start baseline has landed (one successful
    /// snapshot): tabs may pop for mid-run arrivals only — the boot
    /// snapshot registers every already-advertised session without opening
    /// anything (the 2026-10-22 quiet-cold-start half).
    discovery_baselined: bool,

    /// True while THIS lifecycle's dial target came from the local Hub
    /// Bootstrap (never a remote Connection Profile): only then may the
    /// steady-state supervisor re-spawn the hub — a remote hub is dialed,
    /// never spawned (CONTEXT.md).
    local_hub: bool,
    /// The local dial parameters of the last local bootstrap (mirrored into
    /// the snapshot for the local-row Edit form's prefill); `None` while a
    /// remote profile is the target.
    local_hub_config: Option<LocalHubConfig>,
    /// Consecutive discovery failures whose error is NETWORK-level (the hub
    /// answered nothing): the hub-dark signal the respawn supervisor counts.
    /// Any answered error or successful poll resets it — the hub is alive.
    hub_down_streak: u32,
    /// A hub respawn bootstrap is in flight (one at a time; the result
    /// clears it).
    hub_respawn_busy: bool,
    /// Next tick that may START a respawn attempt
    /// ([`HUB_RESPAWN_MIN_INTERVAL_MS`] spacing).
    hub_respawn_next_at: u64,

    /// Remote Terminal carrier state (ADR-0011): the registry (terminal
    /// records, event logs, turn machines), the pane taps keyed by session,
    /// the outbound control link, and the hub-reported remote subscriber
    /// count (the turn-done push gate — zero subscribers means nobody is
    /// watching). The link is never exec-gated: the hub is the gate.
    terminals: remote_terminal::TerminalRegistry,
    terminal_handles: HashMap<String, terminal_panel::RemotePaneTap>,
    terminal_wire: Option<Arc<dyn WsStream>>,
    /// Terminal Mirror (2026-11-20): every open pane's tap keyed by paneId
    /// (the workbench's inventory supplies them), and the mirrored pane
    /// registry the phone's `panes`/`pane` frames read.
    pane_taps: HashMap<String, terminal_panel::RemotePaneTap>,
    panes: remote_terminal::PaneMirror,
    /// A control connect is in flight (dedupes the tick's retry).
    terminal_connecting: bool,
    terminal_attempts: u32,
    terminal_retry_at: Option<u64>,
    terminal_subs: u32,

    tabs: Vec<Tab>,
    active_tab: Option<u64>,
    /// Tabs whose connection WE closed (tab close / Retry) — their Closed
    /// events are expected, not reconnect triggers.
    closing: HashSet<u64>,
    next_tab_id: u64,

    history: HistoryPanel,

    /// Pinned session ids (req 0.4) — persisted via ui-prefs.json.
    pinned: PinnedSessions,

    /// Recently closed tabs (req 2.5), newest last — ⌘⇧T pops one back.
    recently_closed: Vec<ClosedTab>,

    /// @-mention listings (req 0.7): a bounded cache of /fs/list answers
    /// for the composer's completion menu, keyed `instance|session|path` —
    /// separate from the files panel's single listing so the two surfaces
    /// never fight over one request slot.
    mentions: HashMap<String, FsListing>,
    /// The mention listing currently in flight (one at a time).
    mention_pending: Option<String>,

    /// One-shot for the cold-start attach (req 2.6): only the FIRST
    /// discovery may auto-open a tab.
    cold_attach_done: bool,

    /// The new-session chooser (TS ProjectCreateDialog state). `seq`
    /// invalidates in-flight project reads on close, the same contract the
    /// history panel's seq plays for its listings.
    new_session: NewSessionPanel,

    /// The hub machine's engine catalog (server ADR-0040, see
    /// [`EnginesState`]).
    engines: EnginesState,

    /// The Session Files browser (batch F, see [`FilesPanel`]).
    files: FilesPanel,

    /// The System Status config page (see [`SystemStatusPanel`]).
    system: SystemStatusPanel,
    /// The Models config page (see [`ModelsPanel`]).
    models: ModelsPanel,
    /// The plan-quota config page (see [`QuotaPanel`]).
    quota: QuotaPanel,
    /// The hub's preformatted quota dock line (ADR-0021) — the status bar's
    /// rightmost segment. Sticky last-known on failure (the TUI's refresher
    /// keeps it the same way); only a successful `None` clears it.
    quota_dock: Option<String>,
    /// A dock read is in flight — dedupes the discovery-tick + turn-end
    /// triggers piling onto the hub (which caches 15s anyway).
    quota_dock_loading: bool,
    /// Lifecycle generation (the `history.seq` pattern): bumped on every hub
    /// switch so a dock read minted for the OLD hub drops on arrival instead
    /// of painting the wrong account's line over the new hub's.
    quota_dock_gen: u64,
    /// Next tick that may kick the idle dock poll (`QUOTA_DOCK_POLL_MS`
    /// cadence). Advance-then-spawn: the cadence moves even while a phase
    /// blocks the read, so a reconnect doesn't hot-loop the hub.
    next_quota_dock_poll_at: u64,
    /// The hub's own version (`/api/system-stats` `hub.version`) — the status
    /// bar's global chip. Refetched on every (re)connect: a hub self-upgrade
    /// restarts the hub (phase dips to Reconnecting and climbs back), so the
    /// chip follows upgrades without a poll. A failed read keeps the last
    /// value; hubs predating the route never set it.
    hub_version: Option<String>,
    /// The Usage config page (see [`UsagePanel`]).
    usage: UsagePanel,
    /// The six ZCode-config section pages (batch I, see
    /// [`ConfigSectionPanel`]), indexed by [`ConfigPageKind::index`]).
    sections: [ConfigSectionPanel; 6],
    /// The App Update page's release channel (TS `updateChannel`): the
    /// persisted pick (ui-prefs), stable by default — the check names it.
    update_channel: String,
    /// POST /api/upgrade in flight (the settings drawer's check button).
    hub_upgrade_busy: bool,
    /// The last hub-upgrade verdict as display text (TS `upgradeNote`);
    /// cleared by the next check or by its 5s timer (the TS effect).
    hub_upgrade_note: Option<String>,
    /// Epoch-ms when the hub-upgrade note auto-clears.
    hub_upgrade_note_until: u64,
    /// Epoch-ms when the App Update progress poll fires next while an
    /// install runs (TS AppUpdatePage's 2s `pollAppUpdate` interval).
    next_app_update_poll_at: u64,
    /// The Workflows page + gate (batch J, see [`WorkflowsPanel`]).
    workflows: WorkflowsPanel,
    /// Config-screen notice (ADR-0014 §2 — see [`ConfigNotice`]).
    config_notice: Option<ConfigNotice>,
    /// The next notice's monotonic id (the auto-expire guard's token).
    notice_seq: u64,
    /// A Saved notice's expiry: (its id, deadline epoch-ms), checked on
    /// tick. Only a notice whose id still matches clears — a replaced
    /// banner survives its predecessor's timer.
    notice_deadline: Option<(u64, u64)>,
    /// A needs-restart write is pending on the connected bridge — drives the
    /// Backend Restart affordance (armed by config writes; M3 pages).
    pending_restart: bool,
    /// The last connectivity verdict per `(providerId, modelId)`.
    model_tests: std::collections::HashMap<(String, String), protocol::settings::ConnectivityResult>,
    /// The probe in flight, if any — one at a time.
    model_test_pending: Option<(String, String)>,

    /// Workbench-level ephemeral toast (notify-toast semantics).
    toast: ToastState,
    /// Stable editor id this desktop instance sends with
    /// `_zcode/queue/lockEdit` and `_zcode/queue/edit` so upstream and this
    /// UI can distinguish our edit lock from another device's.
    queue_editor_id: String,

    last_fingerprint: u64,
}

/// What handling a command asked the driver loop to do.
enum Flow {
    Continue,
    Restart,
    /// Shut the driver down (window closing / confirmed quit).
    Quit,
}

impl Driver {
    fn new(
        cmd_rx: UnboundedReceiver<UiCommand>,
        ev_tx: UnboundedSender<RuntimeEvent>,
        factory: Arc<dyn WsFactory>,
        clock: Arc<dyn Clock>,
        loop_tx: UnboundedSender<LoopEvent>,
    ) -> Self {
        let queue_editor_id = format!("gpui-{}-{}", std::process::id(), clock.now_ms());
        Self {
            factory,
            clock,
            ev_tx,
            cmd_rx,
            loop_tx,
            phase: Phase::Bootstrapping,
            hub_url: String::new(),
            token: String::new(),
            note: None,
            book: protocol::profiles::ServerBook::load(
                &protocol::profiles::servers_path(),
            )
            .unwrap_or_default(),
            pending: PendingStore::load(&pending_path()),
            readouts: ReadoutStore::load(&readouts_path()),
            launches: WorkflowLaunchStore::load(&launches_path()),
            instances: Vec::new(),
            discovery_note: None,
            next_discovery_at: 0,
            discovery_probe: true,
            closed_sessions: HashMap::new(),
            seen_at: HashMap::new(),
            discovery_baselined: false,
            local_hub: false,
            local_hub_config: None,
            hub_down_streak: 0,
            hub_respawn_busy: false,
            hub_respawn_next_at: 0,
            terminals: remote_terminal::TerminalRegistry::new(),
            terminal_handles: HashMap::new(),
            pane_taps: HashMap::new(),
            panes: remote_terminal::PaneMirror::default(),
            terminal_wire: None,
            terminal_connecting: false,
            terminal_attempts: 0,
            terminal_retry_at: None,
            terminal_subs: 0,
            tabs: Vec::new(),
            active_tab: None,
            closing: HashSet::new(),
            next_tab_id: 1,
            history: HistoryPanel::default(),
            pinned: PinnedSessions(crate::ui_prefs::load_pinned_sessions()),
            recently_closed: Vec::new(),
            cold_attach_done: false,
            mentions: HashMap::new(),
            mention_pending: None,
            new_session: NewSessionPanel::default(),
            engines: EnginesState::default(),
            files: FilesPanel::default(),
            system: SystemStatusPanel {
                supported: true,
                ..Default::default()
            },
            models: ModelsPanel::default(),
            // TS `resetCredentials` defaults true — an unreadable store is
            // discovered, not assumed.
            quota: QuotaPanel {
                credentials: true,
                ..Default::default()
            },
            quota_dock: None,
            quota_dock_loading: false,
            quota_dock_gen: 0,
            next_quota_dock_poll_at: 0,
            hub_version: None,
            usage: UsagePanel::new(),
            sections: Default::default(),
            update_channel: crate::ui_prefs::load_update_channel()
                .unwrap_or(crate::ui_prefs::CHANNEL_STABLE)
                .to_string(),
            hub_upgrade_busy: false,
            hub_upgrade_note: None,
            hub_upgrade_note_until: 0,
            next_app_update_poll_at: 0,
            workflows: WorkflowsPanel::default(),
            config_notice: None,
            notice_seq: 0,
            notice_deadline: None,
            pending_restart: false,
            model_tests: std::collections::HashMap::new(),
            model_test_pending: None,
            toast: ToastState::new(),
            queue_editor_id,
            last_fingerprint: 0,
        }
    }

    fn hub_client(&self) -> HubClient {
        HubClient::new(
            self.hub_url.clone(),
            self.token.clone(),
            Arc::new(LocalHttpTransport),
            Arc::clone(&self.clock),
        )
    }

    fn tab(&self, id: u64) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        let id = self.active_tab?;
        self.tab_mut(id)
    }

    // ---- tab lifecycle ----

    /// Open a tab on `instance_id`, attaching `target` (or booting a fresh
    /// `session/new` when `None`). The tab becomes active.
    fn open_tab(&mut self, instance_id: String, target: Option<String>, cwd: String) -> u64 {
        // One tab per session: a second open of the same target — a
        // discovery row, a history resume, a workflow's "open session" —
        // activates the tab that already holds it instead of stacking a
        // duplicate. An attaching tab counts (its target IS the session);
        // the instance is deliberately NOT part of the key, so a session
        // that moved bridges keeps one tab too.
        if let Some(sid) = target.as_deref() {
            if let Some(existing) = self.tabs.iter().find(|t| {
                t.target.as_deref() == Some(sid)
                    || t.core.active_session_id.as_deref() == Some(sid)
            }) {
                traceln!(
                    "[driver] session {sid} already has tab {}; activating",
                    existing.id
                );
                self.active_tab = Some(existing.id);
                return existing.id;
            }
        }
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        // The tab knows its bridge's engine from the start (server ADR-0040):
        // a re-incubation before the first handshake must still ask for the
        // same one, whatever gesture opened the tab. An instance not in
        // discovery yet (a create or resume answer) seeds nothing here —
        // `open_tab_as` names it.
        let caps = self
            .instances
            .iter()
            .find(|i| i.id == instance_id)
            .and_then(|i| i.backend_kind.clone())
            .map(|kind| InstanceCaps {
                ops: SessionOps::NONE,
                engine: Some(AnnouncedEngine {
                    kind,
                    label: String::new(),
                }),
            })
            .unwrap_or(InstanceCaps::UNKNOWN);
        self.tabs.push(Tab {
            id,
            instance_id,
            target,
            cwd,
            core: SessionCore::new(),
            approvals: ApprovalCore::new(),
            responders: HashMap::new(),
            conn: None,
            state: TabPhase::Connecting,
            retry_at: None,
            reconnect_attempts: 0,
            reincubated_at: None,
            fs_capable: false,
            quota_capable: false,
            caps,
            // 0 is safe: the probe arms only while Connected, and reaching
            // Connected means a loop event already stamped a real timestamp.
            last_wire_activity: 0,
            probe_in_flight: false,
            load_retry: None,
            load_retries: 0,
            notice: None,
            change_detail: None,
            change_detail_seq: 0,
            queue_editing: None,
            queue_edit_seq: 0,
            queue_editor_id: self.queue_editor_id.clone(),
            orphan_releases_sent: std::collections::HashSet::new(),
            held_choice: None,
        });
        self.active_tab = Some(id);
        traceln!("[driver] tab {id} opened (instance {})", self.tabs.last().unwrap().instance_id);
        self.spawn_connect(id);
        id
    }

    /// [`Self::open_tab`] for a bridge that was asked for as another engine
    /// than the default one (server ADR-0040). The tab knows that engine from
    /// the start — a re-incubation before the first handshake must still ask
    /// for the same one — and the handshake confirms or corrects it.
    fn open_tab_as(
        &mut self,
        instance_id: String,
        target: Option<String>,
        cwd: String,
        engine: Option<String>,
    ) -> u64 {
        let id = self.open_tab(instance_id, target, cwd);
        if let Some(kind) = engine {
            if let Some(t) = self.tab_mut(id) {
                if t.caps.engine.is_none() {
                    t.caps.engine = Some(AnnouncedEngine {
                        kind,
                        label: String::new(),
                    });
                }
            }
        }
        id
    }

    fn close_tab(&mut self, id: u64, now: u64) {
        // Mark + close without holding the tab borrow across the mutations.
        // A closed TAB is not a remote open: stamp its session ids freshly
        // seen so the remote-open watch never pops a tab back for a
        // conversation whose id has not reached discovery yet (our own
        // new/resumed session inside the heartbeat + poll lag, up to ~25s).
        let (conn, held, closed, edit_lock): (
            Option<_>,
            Vec<String>,
            Option<ClosedTab>,
            Option<(String, String)>,
        ) = match self.tab(id) {
            Some(t) => {
                let closed = ClosedTab {
                    instance_id: t.instance_id.clone(),
                    session_id: t
                        .target
                        .clone()
                        .or_else(|| t.core.active_session_id.clone()),
                    cwd: t.cwd.clone(),
                };
                let edit_lock = t
                    .queue_editing
                    .as_ref()
                    .map(|e| (e.session_id.clone(), e.queue_item_id.clone()));
                (
                    t.conn.clone(),
                    [t.target.clone(), t.core.active_session_id.clone()]
                        .into_iter()
                        .flatten()
                        .collect(),
                    Some(closed),
                    edit_lock,
                )
            }
            None => (None, Vec::new(), None, None),
        };
        for sid in held {
            self.seen_at.insert(sid, now);
        }
        if let Some(conn) = conn {
            // Best-effort release if this tab was holding an in-place edit lock
            // so the queued item is not left frozen after the tab closes.
            if let Some((session_id, queue_item_id)) = edit_lock {
                let release_conn = conn.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        release_conn.request(
                            "_zcode/queue/releaseEdit",
                            json!({
                                "sessionId": session_id,
                                "queueItemId": queue_item_id,
                            }),
                        ),
                    )
                    .await;
                    release_conn.close();
                });
                self.closing.insert(id);
            } else {
                self.closing.insert(id);
                conn.close();
            }
        }
        // The reopen stack (req 2.5): bounded, newest last.
        if let Some(closed) = closed {
            self.recently_closed.push(closed);
            let overflow = self.recently_closed.len().saturating_sub(8);
            self.recently_closed.drain(0..overflow);
        }
        self.tabs.retain(|t| t.id != id);
        if self.active_tab == Some(id) {
            self.active_tab = self.tabs.last().map(|t| t.id);
        }
    }

    /// A batch close's anchor tab takes over focus when the tab that WAS
    /// active got closed along the way — `close_tab`'s own fallback picks
    /// the last survivor, which a right-close can make the wrong pick.
    fn refocus_batch_close(&mut self, anchor: u64, was_active: Option<u64>) {
        let active_gone =
            was_active.is_some_and(|a| !self.tabs.iter().any(|t| t.id == a));
        if active_gone && self.tabs.iter().any(|t| t.id == anchor) {
            self.active_tab = Some(anchor);
        }
    }

    /// (Re)connect a tab: handshake + `initialize`, results via the loop
    /// channel. The connection handle travels ahead of the result so a
    /// teardown racing the handshake can still close the socket.
    fn spawn_connect(&mut self, tab_id: u64) {
        let Some(instance_id) = self.tab(tab_id).map(|t| t.instance_id.clone()) else {
            return;
        };
        if let Some(t) = self.tab_mut(tab_id) {
            t.state = TabPhase::Connecting;
            t.retry_at = None;
            t.core.conn_open = false;
        }
        let handlers = Arc::new(DriverHandlers {
            tab: tab_id,
            tx: self.loop_tx.clone(),
        });
        let (conn, fut) = AcpConnection::start(
            &self.hub_url,
            &self.token,
            &instance_id,
            handlers,
            Arc::clone(&self.factory),
            Arc::clone(&self.clock),
        );
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(LoopEvent::ConnHandle { tab: tab_id, conn });
            let result = fut.await;
            let _ = tx.send(LoopEvent::ConnectResult { tab: tab_id, result });
        });
    }

    /// Close every tab and reset the session surfaces (manual Retry).
    fn close_all_tabs(&mut self) {
        for tab in &self.tabs {
            self.closing.insert(tab.id);
            if let Some(conn) = tab.conn.clone() {
                conn.close();
            }
        }
        self.tabs.clear();
        self.active_tab = None;
    }

    /// Re-incubate a dead tab's backend (POST /api/instances, the resume
    /// form): the desktop-stamped call reuses the workspace's live serve
    /// bridge or headless-spawns one (server ADR-0010 amendment), and
    /// [`LoopEvent::TabReincubated`] re-points the tab at the answer. A
    /// session-bearing revive rides `intent: "auto"` — the hub's close
    /// tombstone may answer 409 (session closed remotely).
    fn spawn_reincubate(&mut self, tab: u64, workspace_path: String, session_id: Option<String>) {
        // The respawn must run the SAME engine (server ADR-0040): the store
        // id belongs to the engine the dead bridge announced at attach — a
        // default bridge could not load it.
        let backend_kind = self
            .tab(tab)
            .and_then(|t| t.caps.engine.as_ref().map(|e| e.kind.clone()));
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            // No client-side deadline: incubation is slow by design (the
            // resume flow's contract).
            let result = match session_id.as_deref() {
                Some(sid) => {
                    hub.reincubate_instance(&workspace_path, sid, backend_kind.as_deref())
                        .await
                }
                None => {
                    hub.create_instance(&workspace_path, None, backend_kind.as_deref())
                        .await
                }
            };
            let _ = tx.send(LoopEvent::TabReincubated { tab, result });
        });
    }

    // ---- discovery ----

    fn spawn_discovery(&mut self, probe: bool) {
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.instances(probe).await;
            let _ = tx.send(LoopEvent::Discovery(result));
        });
    }

    /// The shared retirement of one conversation — the hub answered our own
    /// close, or the bridge broadcast `_zcode/session_closed` (another
    /// client retired it). Tombstone the row against discovery, drop it from
    /// the instance list, close every tab holding it, and drop a serve
    /// bridge whose LAST advertised session just closed (self-exit,
    /// ADR-0006/0016). Without the tombstone the row vanished and
    /// RESURRECTED on the next 15s poll, then lingered (2026-10-22); without
    /// the tab close the reconnect ladder would try to resume a
    /// deliberately-closed session (2026-10-23).
    fn retire_session_locally(&mut self, instance_id: &str, session_id: &str, now: u64) {
        self.closed_sessions
            .insert((instance_id.to_string(), session_id.to_string()), now);
        for inst in &mut self.instances {
            if inst.id == instance_id {
                inst.sessions.retain(|s| s.session_id != session_id);
            }
        }
        let holders: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| {
                t.core.active_session_id.as_deref() == Some(session_id)
                    || t.target.as_deref() == Some(session_id)
            })
            .map(|t| t.id)
            .collect();
        for id in holders {
            self.close_tab(id, now);
        }
        let last_session_gone = self.instances.iter().any(|i| {
            i.id == instance_id && i.origin == InstanceOrigin::Serve && i.sessions.is_empty()
        });
        if last_session_gone {
            self.instances.retain(|i| i.id != instance_id);
        }
    }

    fn retire_closed_session(&mut self, instance_id: &str, session_id: &str, now: u64) {
        self.retire_session_locally(instance_id, session_id, now);
        self.toast.notify(
            now,
            // The TS store sets the notice KEY (appStore.ts:2011) and the UI
            // localizes; resolving here covers the desktop's raw-string
            // toast/error slots equally.
            &rust_i18n::t!("notice.sessionClosed"),
        );
    }

    /// Hide tombstoned closes from an incoming discovery list (see
    /// [`Self::closed_sessions`]). Rows the hub no longer carries stay gone;
    /// a tombstone's window lapsing lets the row back in.
    fn filter_closed_sessions(&self, mut list: Vec<HubInstance>, now: u64) -> Vec<HubInstance> {
        if self.closed_sessions.is_empty() {
            return list;
        }
        for inst in &mut list {
            if !self.closed_sessions.keys().any(|(i, _)| i == &inst.id) {
                continue;
            }
            inst.sessions.retain(|s| {
                !self
                    .closed_sessions
                    .get(&(inst.id.clone(), s.session_id.clone()))
                    .is_some_and(|at| now.saturating_sub(*at) < CLOSE_TOMBSTONE_MS)
            });
        }
        list
    }

    fn on_discovery(&mut self, result: Result<Vec<HubInstance>, HubApiError>, now: u64) {
        match result {
            Ok(list) => {
                traceln!("[driver] discovery: {} instance(s)", list.len());
                // Expired close-tombstones go first, then hide the rest from
                // the incoming list — the hub's answer is the last heartbeat's
                // snapshot and may still carry rows this client retired.
                self.closed_sessions
                    .retain(|_, at| now.saturating_sub(*at) < CLOSE_TOMBSTONE_MS);
                let list = self.filter_closed_sessions(list, now);
                // Remote-open watch (2026-10-24, amending the 2026-10-22
                // quiet rule): a session a snapshot carries that was never
                // seen or has been absent past REMOTE_OPEN_REAPPEAR_MS — a
                // phone create, a resume after the bridge's idle death —
                // pops an ATTACHING tab. The attached client is what keeps
                // the hosting serve bridge alive: its idle self-exit only
                // counts idle time with zero clients attached, so without a
                // tab a remotely-opened session died ~10min after the remote
                // client walked away. Serve-origin instances only (2026-10-29):
                // that liveness rationale is serve-specific — an editor (Zed)
                // conversation's home is the editor's own window, its closes
                // never broadcast cross-client (the serve-only fan-out in the
                // close endpoint), and mirroring it re-popped a tab on every
                // reappearance while its lifecycle stayed the editor's. Cold
                // start stays quiet (the 2026-10-22 half): the first snapshot
                // is the baseline. Sessions a tab already holds (our own
                // attach/resume in flight) are not remote opens.
                let arrivals: Vec<(String, String, String)> = if self.discovery_baselined {
                    list.iter()
                        .flat_map(|inst| inst.sessions.iter().map(move |s| (inst, s)))
                        .filter(|(inst, _)| inst.origin == InstanceOrigin::Serve)
                        .filter(|(_, s)| {
                            self.seen_at.get(&s.session_id).is_none_or(|at| {
                                now.saturating_sub(*at) >= REMOTE_OPEN_REAPPEAR_MS
                            })
                        })
                        .filter(|(_, s)| {
                            !self.tabs.iter().any(|t| {
                                t.target.as_deref() == Some(s.session_id.as_str())
                                    || t.core.active_session_id.as_deref()
                                        == Some(s.session_id.as_str())
                            })
                        })
                        .map(|(inst, s)| {
                            (
                                inst.id.clone(),
                                s.session_id.clone(),
                                inst.workspace
                                    .clone()
                                    .filter(|w| !w.is_empty())
                                    .unwrap_or_else(|| "/".to_string()),
                            )
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                for inst in &list {
                    for s in &inst.sessions {
                        self.seen_at.insert(s.session_id.clone(), now);
                    }
                }
                let was_baselined = self.discovery_baselined;
                self.discovery_baselined = true;
                self.instances = list;
                // Cold-start restore (req 2.6, amending the 2026-10-22
                // quiet rule): the FIRST snapshot with no tabs opens ONE tab
                // on the most recently updated live session — the desktop
                // reopens where it left off. First snapshot only: later
                // quiet cycles keep the explicit-gesture rule.
                if !was_baselined
                    && !self.cold_attach_done
                    && self.tabs.is_empty()
                {
                    self.cold_attach_done = true;
                    let newest = self
                        .instances
                        .iter()
                        .flat_map(|inst| inst.sessions.iter().map(move |s| (inst, s)))
                        .max_by_key(|(_, s)| s.updated_at.unwrap_or(0));
                    if let Some((inst, s)) = newest {
                        let cwd = inst
                            .workspace
                            .clone()
                            .filter(|w| !w.is_empty())
                            .unwrap_or_else(|| "/".to_string());
                        traceln!(
                            "[driver] cold start: attaching the newest session {}",
                            s.session_id
                        );
                        self.open_tab(inst.id.clone(), Some(s.session_id.clone()), cwd);
                    }
                }
                for (instance_id, sid, cwd) in arrivals {
                    traceln!(
                        "[driver] remote-opened session {sid} — attaching a tab (holds the serve bridge open)"
                    );
                    self.open_tab(instance_id, Some(sid), cwd);
                }
                self.discovery_note = None;
                self.next_discovery_at = now + DISCOVERY_REFRESH_MS;
                self.discovery_probe = false;
                // The hub answered — the dark-streak the respawn supervisor
                // counts is over.
                self.hub_down_streak = 0;
                if self.phase == Phase::Discovering || self.phase == Phase::Reconnecting {
                    self.phase = Phase::Connected;
                    // Fresh connect cycle — the one moment the hub's version
                    // may have changed (a self-upgrade restarts the hub and
                    // drops every socket through here).
                    self.spawn_hub_version();
                }
                // The hub just answered — seed the status bar's quota dock
                // line. Refires on later ticks only while nothing has landed
                // (a sticky line needs no poll; turn ends refresh it).
                if self.quota_dock.is_none() {
                    self.spawn_quota_dock();
                }
                // …and read the engine catalog (server ADR-0040) once per
                // hub, before any picker asks for it. One that answered 404
                // is not asked again by this tick.
                if self.engines.catalog.is_none() && !self.engines.unsupported {
                    self.spawn_engines_load(false);
                }
                // Tabs otherwise come only from explicit gestures (+,
                // sidebar row, history) — the 2026-10-22 rule minus the
                // remote-open exception above. The landing note still covers
                // the truly empty hub: no tab open and no session row
                // anywhere to click.
                if self.tabs.is_empty() && !self.instances.iter().any(|i| !i.sessions.is_empty()) {
                    self.discovery_note = Some(
                        "no open session on the hub yet — start one from the editor, the \
                          + button, or pick one from history below"
                            .to_string(),
                    );
                }
            }
            Err(e) => {
                traceln!("[driver] discovery failed: {e}");
                self.discovery_note = Some(format!("discovery failed: {e}"));
                self.next_discovery_at = now + RECONNECT_DELAY_MS;
                if self.phase == Phase::Connected {
                    self.phase = Phase::Reconnecting;
                }
                // Only a network-level miss (the hub answered NOTHING) is a
                // hub-dark signal; an answered error means a live hub. The
                // streak decides whether the supervisor re-spawns the daemon.
                if e.network {
                    self.hub_down_streak = self.hub_down_streak.saturating_add(1);
                    self.maybe_respawn_hub(now);
                } else {
                    self.hub_down_streak = 0;
                }
            }
        }
    }

    /// Pure decision half of the hub respawn supervisor: every condition that
    /// gates actually re-running the Hub Bootstrap, split out so the gating
    /// itself is testable without spawning a real daemon task.
    fn hub_respawn_due(&self, now: u64) -> bool {
        self.local_hub
            && self.hub_down_streak >= HUB_RESPAWN_AFTER_STREAK
            && !self.hub_respawn_busy
            && now >= self.hub_respawn_next_at
    }

    /// The hub went dark mid-session (idle-exit once its last client left, a
    /// kill, a crash): re-run the local Hub Bootstrap so the app — the
    /// presenting surface, ADR-0010 — brings its own backend back instead of
    /// retrying a dead port forever. The tabs' reconnect ladders and the next
    /// discovery poll recover on their own once the port answers again: the
    /// dial target (host/port/token) is the same config the lifecycle already
    /// resolved, so nothing else needs re-pointing.
    fn maybe_respawn_hub(&mut self, now: u64) {
        if !self.hub_respawn_due(now) {
            return;
        }
        self.hub_respawn_busy = true;
        self.hub_respawn_next_at = now + HUB_RESPAWN_MIN_INTERVAL_MS;
        let streak = self.hub_down_streak;
        traceln!("[driver] hub dark for {streak} polls — re-running the local bootstrap");
        let env = BootstrapEnv::from_env();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = ensure_hub(&env, &EnsureOptions::default()).await;
            let _ = tx.send(LoopEvent::HubRespawn(
                result
                    .map(|(outcome, _)| outcome)
                    .map_err(|e| e.to_string()),
            ));
        });
    }

    /// The respawn bootstrap settled. Success (however the singleton race
    /// went) clears the streak and lets the next discovery poll — already
    /// re-armed at [`RECONNECT_DELAY_MS`] — paint the recovery; a failure
    /// surfaces in the sidebar so an un-startable hub is not silent.
    fn on_hub_respawn(&mut self, result: Result<protocol::bootstrap::EnsureHubOutcome, String>) {
        self.hub_respawn_busy = false;
        match result {
            Ok(outcome) => {
                traceln!("[driver] hub respawn bootstrap: {outcome:?}");
                self.hub_down_streak = 0;
            }
            Err(e) => {
                traceln!("[driver] hub respawn failed: {e}");
                self.discovery_note = Some(format!("hub restart failed: {e}"));
            }
        }
    }

    // ---- history browser ----

    fn spawn_history_projects(&mut self) {
        let seq = self.history.seq;
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.projects().await;
            let _ = tx.send(LoopEvent::HistoryProjects { seq, result });
        });
    }

    fn spawn_history_page(
        &mut self,
        workspace_path: String,
        cursor: Option<HubHistoryCursor>,
        backend_kind: Option<String>,
    ) {
        let seq = self.history.seq;
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        let more = cursor.is_some();
        tokio::spawn(async move {
            let result = hub
                .project_sessions(&workspace_path, cursor.as_ref(), backend_kind.as_deref())
                .await;
            let _ = tx.send(LoopEvent::HistoryPage { seq, more, result });
        });
    }

    fn spawn_resume(
        &mut self,
        workspace_path: String,
        session_id: String,
        unarchive_instance: Option<String>,
        backend_kind: Option<String>,
    ) {
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            // Opening an archived conversation takes it out of the archive
            // first (TS ProjectHistoryDialog:199): an archived conversation
            // stays out of discovery until unarchived.
            if let Some(inst_id) = unarchive_instance {
                if let Err(err) = hub.archive_session(&inst_id, &session_id, false).await {
                    let _ = tx.send(LoopEvent::ResumeReady {
                        workspace_path,
                        session_id,
                        result: Err(err),
                    });
                    return;
                }
            }
            // No client-side deadline: instance incubation is slow by design
            // (~12-20s); the resuming row state owns the wait. The engine is
            // the one the listing was read from (server ADR-0040).
            let result = hub
                .create_instance(&workspace_path, Some(&session_id), backend_kind.as_deref())
                .await;
            let _ = tx.send(LoopEvent::ResumeReady {
                workspace_path,
                session_id,
                result,
            });
        });
    }

    // ---- session row actions (batch G-light) ----

    /// appStore `renameSession`: the hub's HTTP rename. Default 10s deadline
    /// like every TS hub call.
    fn spawn_session_rename(&mut self, instance_id: String, session_id: String, title: String) {
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.rename_session(&instance_id, &session_id, &title).await;
            let _ = tx.send(LoopEvent::SessionRenamed {
                instance_id,
                session_id,
                title,
                result,
            });
        });
    }

    /// `session/set_title` on the tab holding the session (ACP 2.16.0):
    /// returns false when no open tab holds it (the caller keeps the hub
    /// REST rename).
    fn spawn_session_set_title(
        &mut self,
        instance_id: String,
        session_id: String,
        title: String,
    ) -> bool {
        let conn = self
            .tabs
            .iter()
            .find(|t| {
                t.conn.as_ref().is_some_and(|c| c.is_open())
                    && (t.core.active_session_id.as_deref() == Some(session_id.as_str())
                        || t.target.as_deref() == Some(session_id.as_str()))
            })
            .and_then(|t| t.conn.clone());
        let Some(conn) = conn else {
            return false;
        };
        let tx = self.loop_tx.clone();
        let sid = session_id.clone();
        tokio::spawn(async move {
            let result = conn
                .request(
                    "session/set_title",
                    json!({ "sessionId": sid, "title": title }),
                )
                .await;
            let _ = tx.send(LoopEvent::SetTitleResult {
                instance_id,
                session_id,
                title,
                result,
            });
        });
        true
    }

    /// appStore `closeRemoteSession`: retire one conversation from discovery.
    /// The desktop's End session is an explicit terminate gesture, so the
    /// close is forced — a running turn is cancelled (stop pair + bounded
    /// settle) instead of refusing with 409 (ADR-0006 amendment; the TS
    /// client's plain close keeps the refuse-when-running contract).
    fn spawn_session_close(&mut self, instance_id: String, session_id: String) {
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.close_session(&instance_id, &session_id, true).await;
            let _ = tx.send(LoopEvent::SessionClosed {
                instance_id,
                session_id,
                result,
            });
        });
    }

    /// The history row's tombstone delete, addressed to the instance that
    /// served the listing (TS `removeRow` → `deleteSession`).
    fn spawn_history_delete(&mut self, instance_id: String, session_id: String) {
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.delete_session(&instance_id, &session_id).await;
            let _ = tx.send(LoopEvent::HistorySessionDeleted { session_id, result });
        });
    }

    /// Sidebar session delete: retire the live copy on its bridge first
    /// (`force: true`) so the tombstone endpoint does not reject it with 409,
    /// then tombstone it. If a serve bridge self-exited right after closing
    /// its last session, incubate a workspace bridge and finish the delete.
    fn spawn_session_delete(
        &mut self,
        instance_id: String,
        session_id: String,
        workspace_path: String,
    ) {
        // The finishing bridge must be the session's own engine (server
        // ADR-0040): another engine's tombstone route cannot serve it.
        let backend_kind = self
            .instances
            .iter()
            .find(|i| i.id == instance_id)
            .and_then(|i| i.backend_kind.clone());
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let close_res = hub.close_session(&instance_id, &session_id, true).await;
            if let Err(err) = close_res {
                // 404 = already closed / bridge exited — proceed to delete.
                if err.status != Some(404) && !err.instance_dead {
                    let _ = tx.send(LoopEvent::SessionDeleted {
                        instance_id,
                        session_id,
                        result: Err(err),
                    });
                    return;
                }
            }
            let result = match hub.delete_session(&instance_id, &session_id).await {
                Ok(()) => Ok(()),
                Err(err)
                    if (err.status == Some(404) || err.status == Some(502) || err.instance_dead)
                        && !workspace_path.is_empty() =>
                {
                    match hub
                        .create_instance(&workspace_path, None, backend_kind.as_deref())
                        .await
                    {
                        Ok(created) => hub.delete_session(&created.id, &session_id).await,
                        Err(spawn_err) => Err(spawn_err),
                    }
                }
                Err(err) => Err(err),
            };
            let _ = tx.send(LoopEvent::SessionDeleted {
                instance_id,
                session_id,
                result,
            });
        });
    }

    /// Hide a project and all of its conversations (`POST /api/projects/delete`).
    fn spawn_project_delete(&mut self, workspace_path: String) {
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.delete_project(&workspace_path).await;
            let _ = tx.send(LoopEvent::ProjectDeleted {
                workspace_path,
                result,
            });
        });
    }

    /// Archive or unarchive a session (`POST /api/instances/{id}/sessions/{sid}/archive|unarchive`).
    fn spawn_session_archive(
        &mut self,
        instance_id: String,
        session_id: String,
        archived: bool,
        from_history: bool,
    ) {
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub
                .archive_session(&instance_id, &session_id, archived)
                .await;
            let _ = tx.send(LoopEvent::SessionArchived {
                instance_id,
                session_id,
                archived,
                from_history,
                result,
            });
        });
    }

    // ---- new-session chooser ----

    fn spawn_new_session_projects(&mut self) {
        let seq = self.new_session.seq;
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.projects().await;
            let _ = tx.send(LoopEvent::NewSessionProjects { seq, result });
        });
    }

    fn spawn_new_session_browse(&mut self, path: Option<String>) {
        if let Some(b) = self.new_session.browse.as_mut() {
            b.loading = true;
            b.error = None;
        }
        let seq = self.new_session.seq;
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.fs_browse(path.as_deref()).await;
            let _ = tx.send(LoopEvent::NewSessionBrowse { seq, result });
        });
    }

    fn spawn_new_session_create(&mut self, workspace_path: String) {
        self.new_session.creating = Some(workspace_path.clone());
        // The engine picked in the chooser (server ADR-0040).
        let backend_kind = self.new_session.engine.clone();
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            // No client-side deadline: incubation is slow by design (the
            // resume flow's contract); the creating row owns the wait.
            let result = hub
                .create_instance(&workspace_path, None, backend_kind.as_deref())
                .await
                .map(|created| (workspace_path, created));
            let _ = tx.send(LoopEvent::NewSessionCreated { result });
        });
    }

    // ---- engines (server ADR-0040) ----

    /// Read the engine catalog; `force` asks the hub to probe every engine
    /// again. One read at a time — a picker opening over a running read
    /// simply misses it and asks again on its next open. The read is bounded
    /// (hub_client's catalog deadline): a cold probe spawns the real agent,
    /// and a read that hangs must not hold the single slot forever.
    fn spawn_engines_load(&mut self, force: bool) {
        // The quota-dock read's gate (below): nothing is asked of a hub the
        // lifecycle is still booting or has given up on — the first discovery
        // answer reads the catalog instead.
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        if self.engines.loading {
            return;
        }
        self.engines.loading = true;
        let gen = self.engines.gen;
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.settings_backends(force).await;
            let _ = tx.send(LoopEvent::EnginesLoaded { gen, result });
        });
    }

    fn on_engines_loaded(
        &mut self,
        gen: u64,
        result: Result<Option<HubBackendsResponse>, HubApiError>,
    ) {
        // A read of the previous hub lifecycle clears nothing (the switch
        // reset the flag and may have started its own).
        if gen != self.engines.gen {
            return;
        }
        self.engines.loading = false;
        match result {
            // The hub predates the route: no engine UI anywhere.
            Ok(None) => {
                self.engines.unsupported = true;
                self.engines.catalog = None;
            }
            Ok(Some(catalog)) => {
                self.engines.catalog = Some(catalog.engines);
                self.engines.unsupported = false;
                // A refresh can withdraw the engine the chooser had picked
                // (its agent was uninstalled): fall back to the default one
                // instead of creating on a kind that is gone.
                let picked = self.new_session.engine.clone();
                if !self.engine_offered(picked.as_deref()) {
                    self.new_session.engine = None;
                }
            }
            // Offline or timed out: unknown, not unsupported — the last
            // catalog stands and the next open asks again.
            Err(_) => {}
        }
    }

    /// The engines this release offers and may pick, the default engine first.
    fn offered_engines(&self) -> Vec<EngineProbe> {
        offered_engines(self.engines.catalog.as_deref().unwrap_or(&[]))
    }

    /// Whether `kind` may be picked right now; the default engine always may.
    fn engine_offered(&self, kind: Option<&str>) -> bool {
        match kind {
            None => true,
            Some(kind) => self.offered_engines().iter().any(|e| e.kind == kind),
        }
    }

    // ---- Session Files (batch F) ----

    /// The (instance, session) pair the per-session fs calls address — the
    /// ACTIVE TAB's, exactly like the restart affordance.
    fn active_fs_target(&self) -> Option<(String, String)> {
        self.active_tab
            .and_then(|id| self.tab(id))
            .and_then(|t| Some((t.instance_id.clone(), t.core.active_session_id.clone()?)))
    }

    /// A listing belongs to the (instance, session) that served it; the
    /// active tab showing anything else resets the browser — the TS dialog's
    /// per-mount state (every open starts at the new session's root).
    /// Runs on every command and loop event, so the compare borrows only.
    fn files_reconcile(&mut self) {
        let target = self
            .active_tab
            .and_then(|id| self.tab(id))
            .and_then(|t| t.core.active_session_id.as_deref().map(|sid| (t.instance_id.as_str(), sid)));
        let dirty = self.files.owner.is_some()
            || self.files.loading
            || self.files.error.is_some()
            || self.files.listing.is_some()
            || self.files.viewing.is_some();
        let stale = match (&self.files.owner, target) {
            (Some((owner_inst, owner_sess)), Some((inst, sess))) => {
                owner_inst != inst || owner_sess != sess
            }
            // Had an owner, no session anymore — the state names a session
            // the workbench no longer shows.
            (Some(_), None) => true,
            // The only owner-less state is the no-session error; a session
            // existing now makes it stale.
            (None, Some(_)) => dirty,
            (None, None) => false,
        };
        if stale {
            traceln!("[driver] files: session changed; resetting browser");
            self.files.reset();
        }
    }

    /// One `/fs/list` read (TS fsList): the ACTIVE session's root-relative
    /// `path`. Every read bumps `seq`, so a late response from a superseded
    /// navigation (the transport is socket-per-request; completion order is
    /// unbounded) is dropped instead of painting rows under the NEW path.
    fn spawn_files_list(&mut self, path: String) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let Some((instance_id, session_id)) = self.active_fs_target() else {
            self.files.owner = None;
            self.files.path = path;
            self.files.listing = None;
            self.files.viewing = None;
            self.files.loading = false;
            self.files.error =
                Some("no active session — open one first".to_string());
            return;
        };
        self.files.owner = Some((instance_id.clone(), session_id.clone()));
        self.files.path = path.clone();
        // Navigation supersedes the viewer (the TS overlay unmounts).
        self.files.viewing = None;
        self.files.loading = true;
        self.files.error = None;
        self.files.listing = None;
        self.files.seq += 1;
        let seq = self.files.seq;
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.fs_list(&instance_id, &session_id, &path).await;
            let _ = tx.send(LoopEvent::FilesList { seq, result });
        });
    }

    /// The listing settled: success replaces it whole; a failure keeps the
    /// error card (the previous listing is already gone per the drop above).
    fn on_files_list(&mut self, seq: u64, result: Result<FsListing, HubApiError>) {
        if seq != self.files.seq {
            return; // a reset invalidated this read
        }
        self.files.loading = false;
        match result {
            Ok(listing) => {
                self.files.listing = Some(listing);
                self.files.error = None;
            }
            Err(e) => {
                self.files.error = Some(describe_files_error(&e));
            }
        }
    }

    /// Open the viewer for one file of the CURRENT listing (TS setViewing):
    /// name/size/kind resolve from the entry the view clicked; the text kind
    /// loads immediately, the deferred kinds explain themselves without a
    /// fetch. A path the listing no longer knows is a stale click — ignored.
    fn spawn_files_view(&mut self, path: String) {
        let name = path.rsplit('/').next().unwrap_or(&path).to_string();
        let Some(entry) = self
            .files
            .listing
            .as_ref()
            .and_then(|l| l.entries.iter().find(|e| e.name == name))
        else {
            return;
        };
        if entry.kind == FsEntryKind::Dir {
            return; // directories navigate, never view
        }
        let kind = file_kind_of(&entry.name);
        self.files.viewing = Some(FileViewing {
            path,
            name,
            size: entry.size,
            kind,
            first_line: None,
            text: None,
            image: None,
            loading: kind != FileKind::Binary,
            error: None,
        });
        match kind {
            FileKind::Text => self.spawn_files_text(),
            // Batch K: the image preview loads whole-file via the token-query
            // URL (fs_file_url shape); a failure leaves the placeholder.
            FileKind::Image => self.spawn_files_image(),
            FileKind::Binary => {}
        }
    }

    /// The viewer's whole-file load (F3): stitch consecutive server line
    /// windows from line 1 until the TS viewer's MAX_LINES budget is full
    /// or the file ends. The bridge clamps each window silently
    /// (SERVER_LINE_WINDOW), so one shot at the full budget would quietly
    /// stop at the cap.
    fn spawn_files_text(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        if let Some(v) = self.files.viewing.as_mut() {
            v.loading = true;
            v.error = None;
            v.first_line = None;
            v.text = None;
        }
        // One generation per view: a navigation or a newer view bumps seq,
        // so only windows of THIS load append.
        self.files.seq += 1;
        self.spawn_files_text_window(1);
    }

    /// Request one window of the current viewer load, starting at `start`.
    fn spawn_files_text_window(&mut self, start: u64) {
        let Some((instance_id, session_id)) = self.files.owner.clone() else {
            if let Some(v) = self.files.viewing.as_mut() {
                v.error = Some("no active session — open one first".to_string());
            }
            return;
        };
        let Some(path) = self.files.viewing.as_ref().map(|v| v.path.clone()) else {
            return;
        };
        let seq = self.files.seq;
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub
                .fs_file_text(
                    &instance_id,
                    &session_id,
                    &path,
                    start,
                    viewer_window(start),
                )
                .await;
            let _ = tx.send(LoopEvent::FilesText { seq, result });
        });
    }

    /// A viewer window settled: append it to the accumulated text and keep
    /// loading while another full window fits the budget. The pair is
    /// (first_line, text) with the server's trailing newline already
    /// stripped (protocol::hub_client), so stitching re-adds the join.
    fn on_files_text(&mut self, seq: u64, result: Result<(u64, String), HubApiError>) {
        if seq != self.files.seq {
            return;
        }
        let Some(v) = self.files.viewing.as_mut() else {
            return;
        };
        let mut next_window: Option<u64> = None;
        match result {
            Ok((first_line, text)) => {
                if v.first_line.is_none() {
                    v.first_line = Some(first_line);
                }
                let received = if text.is_empty() {
                    0
                } else {
                    text.split('\n').count() as u64
                };
                if received > 0 {
                    match v.text.as_mut() {
                        Some(prev) => {
                            prev.push('\n');
                            prev.push_str(&text);
                        }
                        None => v.text = Some(text),
                    }
                }
                v.error = None;
                match viewer_next_window(first_line, received) {
                    Some(next) => next_window = Some(next),
                    None => v.loading = false,
                }
            }
            Err(e) => {
                v.loading = false;
                v.error = Some(format!("file: {e}"));
            }
        }
        if let Some(next) = next_window {
            self.spawn_files_text_window(next);
        }
    }

    /// The image viewer's whole-file fetch (batch K): one generation per
    /// view, like the text stitcher — a navigation or a newer view bumps seq
    /// so only THIS load's bytes land.
    fn spawn_files_image(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        if let Some(v) = self.files.viewing.as_mut() {
            v.loading = true;
            v.error = None;
            v.image = None;
        }
        let Some((instance_id, session_id)) = self.files.owner.clone() else {
            if let Some(v) = self.files.viewing.as_mut() {
                v.loading = false;
                v.error = Some("no active session — open one first".to_string());
            }
            return;
        };
        let Some(path) = self.files.viewing.as_ref().map(|v| v.path.clone()) else {
            return;
        };
        self.files.seq += 1;
        let seq = self.files.seq;
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub
                .fs_file_bytes(&instance_id, &session_id, &path)
                .await;
            let _ = tx.send(LoopEvent::FilesImage { seq, result });
        });
    }

    /// The image fetch settled: decode into a gpui raster on success; a
    /// transport error OR an unrasterizable payload (svg, broken bytes)
    /// becomes the viewer's placeholder story.
    fn on_files_image(&mut self, seq: u64, result: Result<Vec<u8>, HubApiError>) {
        if seq != self.files.seq {
            return;
        }
        let Some(v) = self.files.viewing.as_mut() else {
            return;
        };
        v.loading = false;
        match result {
            Ok(bytes) => match decode_preview_image(&bytes) {
                Some(image) => {
                    v.image = Some(Arc::new(image));
                    v.error = None;
                }
                None => {
                    v.error =
                        Some("cannot display this image format (svg and exotic rasters unsupported)"
                            .to_string());
                }
            },
            Err(e) => {
                v.error = Some(describe_files_error(&e));
            }
        }
    }

    // ---- system status (config page "system") ----

    /// One `/api/system-stats` read (TS `loadSystemStats`): sets the spinner,
    /// schedules the NEXT poll (the 5s interval's tick lands here), and fires.
    /// No-op before a hub is dialable — the TS guard `if (!client) return`.
    fn spawn_system_stats(&mut self, now: u64) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        self.system.loading = true;
        self.system.next_poll_at = now + SYSTEM_STATS_POLL_MS;
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.system_stats().await;
            let _ = tx.send(LoopEvent::SystemStats(result));
        });
    }

    /// One `/api/system-stats` read for the status bar's global version chip.
    /// Fired only on the Discovering/Reconnecting → Connected transition —
    /// exactly the moments the hub's version may have changed — so there is
    /// no poll and no dedup state.
    fn spawn_hub_version(&mut self) {
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(LoopEvent::HubVersion(hub.system_stats().await));
        });
    }

    /// The version read landed: Ok replaces the chip's number; any failure
    /// keeps the last one (a 404 hub predates the route and never sets it).
    fn on_hub_version(&mut self, result: Result<SystemStatsResponse, HubApiError>) {
        if let Ok(stats) = result {
            self.hub_version = Some(stats.hub.version);
        }
    }

    /// The read landed (TS loadSystemStats's error doctrine): success
    /// replaces the snapshot; a 404 retires THIS page alone; anything else
    /// is a blip that keeps the last snapshot, except the FIRST load of a
    /// broken connection, which still needs a story.
    fn on_system_stats(&mut self, result: Result<SystemStatsResponse, HubApiError>) {
        self.system.loading = false;
        match result {
            Ok(stats) => {
                // The page's 5s poll keeps the status-bar chip fresh for free
                // while it is open.
                self.hub_version = Some(stats.hub.version.clone());
                self.system.stats = Some(stats);
                self.system.error = None;
            }
            Err(e) if e.status == Some(404) => {
                // This hub predates the route (bridge < 0.62.0) — a version
                // gap, not a failure.
                self.system.supported = false;
            }
            Err(e) => {
                if self.system.stats.is_none() {
                    self.system.error = Some(e.to_string());
                }
            }
        }
    }

    /// The restart affordance's POST (TS `restartConfigBackend`): addressed
    /// to the ACTIVE TAB's bridge — the desktop's connected-session instance.
    /// With no tab open there is nothing to name; the view shows the
    /// no-instance hint instead of the button, so the command never fires.
    fn spawn_backend_restart(&mut self) {
        let Some(instance_id) = self
            .active_tab
            .and_then(|id| self.tab(id))
            .map(|t| t.instance_id.clone())
        else {
            return;
        };
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.restart_backend(&instance_id).await;
            let _ = tx.send(LoopEvent::BackendRestart(result));
        });
    }

    // ---- config notices (ADR-0014 §2) ----

    /// Post a notice; the id it returns is the auto-expire token.
    fn post_notice(
        &mut self,
        kind: NoticeKind,
        key: &'static str,
        detail: Option<String>,
    ) -> u64 {
        self.notice_seq += 1;
        let id = self.notice_seq;
        // Only a Saved notice carries a deadline; every other kind clears
        // by dismissal, replacement, or a hub switch.
        self.notice_deadline = match kind {
            NoticeKind::Saved => Some((id, self.clock.now_ms() + NOTICE_SAVED_MS)),
            _ => None,
        };
        self.config_notice = Some(ConfigNotice { id, kind, key, detail });
        id
    }

    /// An immediate write landed — the short "Saved" confirmation.
    fn notice_saved(&mut self, key: &'static str) {
        self.post_notice(NoticeKind::Saved, key, None);
    }

    /// A needs-restart write armed the restart affordance; the notice
    /// stays until a restart (or hub switch) retires the pair.
    fn notice_needs_restart(&mut self) {
        self.pending_restart = true;
        self.post_notice(NoticeKind::NeedsRestart, NOTICE_NEEDS_RESTART, None);
    }

    /// A write/load failure, classified before render (ADR-0014 §2):
    /// [`classify_failure`] picks the i18n key by kind and the server's
    /// own message rides as the detail line under it.
    fn notice_failed(&mut self, err: &SettingsApiError, load: bool) {
        let (key, detail) = classify_failure(err, load);
        self.post_notice(NoticeKind::Error, key, detail);
    }

    /// [`Self::notice_failed`] with a caller-supplied context prefix on
    /// the detail line (the workflow's name, a run id — data the generic
    /// key cannot know).
    fn notice_failed_ctx(&mut self, err: &SettingsApiError, load: bool, ctx: &str) {
        let (key, detail) = classify_failure(err, load);
        let detail = Some(match detail {
            Some(detail) => format!("{ctx} — {detail}"),
            None => ctx.to_string(),
        });
        self.post_notice(NoticeKind::Error, key, detail);
    }

    /// A refused write that still answered 2xx (`ok: false` + the body's
    /// reason) — the detail IS the message the user can act on.
    fn notice_refused(&mut self, error: Option<String>) {
        self.post_notice(
            NoticeKind::Error,
            "notice.writeFailed",
            Some(error.unwrap_or_else(|| "refused".to_string())),
        );
    }

    /// The restart settled. `closed: false` means the old subprocess
    /// survived — the writes this restart existed to apply did NOT take
    /// effect, so the pending flag stays armed (the affordance remains).
    fn on_backend_restart(&mut self, result: Result<BackendRestartResult, HubApiError>) {
        match result {
            Ok(res) if res.closed => {
                self.pending_restart = false;
                self.notice_saved(NOTICE_RESTARTED);
            }
            Ok(_) => {
                self.post_notice(NoticeKind::Error, NOTICE_RESTART_FAILED, None);
            }
            Err(e) => {
                let (key, detail) = crate::config_notice::classify_hub_failure(&e);
                self.post_notice(NoticeKind::Error, key, detail);
            }
        }
    }

    // ---- models (config page "models") ----

    /// The Settings API client (`protocol::settings_client` — the Rust port
    /// of hub.ts's settings section) over the settings-shaped transport.
    /// Stateless, so one per call like [`Self::hub_client`].
    fn settings_client(&self) -> HubHttpClient<SettingsApiTransport> {
        HubHttpClient::new(
            self.hub_url.clone(),
            self.token.clone(),
            SettingsApiTransport,
        )
    }

    /// The /settings/all capability probe (the verdict half of TS
    /// `loadConfigAll`): 404 marks an OLDER hub — a capability gap the page
    /// explains, never an error. No-op before a hub is dialable (the TS
    /// `if (!client) return` guard).
    fn spawn_config_probe(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.settings_all().await.map(|_| ());
            let _ = tx.send(LoopEvent::ConfigProbe(result));
        });
    }

    /// GET /settings/models (TS `loadConfigSection("models")`): the section
    /// read that runs on every page open and after every write.
    fn spawn_models_load(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        self.models.loading = true;
        self.models.error = None;
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.settings_models().await;
            let _ = tx.send(LoopEvent::ModelsLoaded(result));
        });
    }

    /// The probe settled. Only the verdict is read here — the snapshot's
    /// sections are the section reads' business.
    fn on_config_probe(&mut self, result: Result<(), SettingsApiError>) {
        match result {
            Ok(()) => self.models.supported = Some(true),
            Err(SettingsApiError::Http { status: 404, .. }) => {
                // Bridge < 0.47.0: the "hub too old" card, and the section
                // read behind it cannot work either.
                self.models.supported = Some(false);
                self.models.loading = false;
            }
            Err(_) => {
                // A real failure belongs to the section read's error story;
                // the verdict stays unknown so a later probe can still run
                // (TS: the probe only re-runs while configSupported is null).
            }
        }
    }

    /// The section read settled (TS loadConfigSection's configSlice arms):
    /// Ok decodes permissively through config_decode and clears the error; a
    /// 404 retires the capability verdict; anything else is the error card.
    fn on_models_loaded(&mut self, result: Result<Value, SettingsApiError>) {
        self.models.loading = false;
        match result {
            Ok(v) => {
                // Permissive-wire doctrine: an undecodable shape paints as
                // the empty list, never a failure.
                self.models.models = Some(serde_json::from_value(v).unwrap_or_default());
                self.models.error = None;
            }
            Err(SettingsApiError::Http { status: 404, .. }) => {
                self.models.supported = Some(false);
            }
            Err(e) => {
                self.models.error = Some(e.to_string());
            }
        }
    }

    /// The form's Save (TS `upsertModel` through `applyConfigWrite`): POST
    /// /settings/models, then the Effect Class decides the outcome surface —
    /// `immediate` is applied, `needs-restart` ARMS the Backend Restart
    /// affordance with its notice (never auto-restarted; CONTEXT.md) — and
    /// the models section reloads either way.
    fn spawn_model_upsert(&mut self, body: ModelUpsert) {
        self.models.busy = true;
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.add_model(body).await;
            let _ = tx.send(LoopEvent::ModelUpsert { result });
        });
    }

    /// The write settled — the applyConfigWrite outcome port (configSlice):
    /// ok reloads the section and closes the form; a needs-restart effect
    /// arms the restart affordance; a refusal surfaces its BODY (the reason
    /// the user can act on), never a bare status.
    fn on_model_upsert(&mut self, result: Result<WriteEffect, SettingsApiError>) {
        self.models.busy = false;
        let ok = match result {
            Ok(w) if w.ok => {
                // The Effect Class (CONTEXT.md): the models route is
                // `immediate` (the backend polls the provider table), but the
                // outcome is surfaced, not assumed — a needs-restart
                // answer arms the affordance.
                if w.effect == Some(Effect::NeedsRestart) {
                    self.notice_needs_restart();
                } else {
                    self.notice_saved("notice.saved");
                }
                self.spawn_models_load();
                true
            }
            Ok(w) => {
                self.notice_refused(w.error);
                false
            }
            Err(e) => {
                self.notice_failed(&e, false);
                false
            }
        };
        let _ = self.ev_tx.send(RuntimeEvent::ModelWriteResult { ok });
    }

    // ---- ZCode config sections (batch I: skills / mcp / hooks / agents /
    // backups) ----

    /// The capability probe for one section page (the verdict half of its
    /// TS mount pair). No-op before a hub is dialable.
    fn spawn_config_section_probe(&mut self, page: ConfigPageKind) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.settings_all().await.map(|_| ());
            let _ = tx.send(LoopEvent::ConfigSectionProbe { page, result });
        });
    }

    /// One section read (TS `loadConfigSection(section)`): runs on every
    /// page open and after every write from the section.
    fn spawn_config_section_load(&mut self, page: ConfigPageKind) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let panel = &mut self.sections[page.index()];
        panel.loading = true;
        panel.error = None;
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        let channel = self.update_channel.clone();
        tokio::spawn(async move {
            let result = match page {
                ConfigPageKind::Skills => hub.settings_skills().await,
                ConfigPageKind::Mcp => hub.settings_mcp().await,
                ConfigPageKind::Hooks => hub.settings_hooks().await,
                ConfigPageKind::Agents => hub.settings_agents().await,
                ConfigPageKind::Backups => hub.settings_backups().await,
                // The check names the channel (TS `settingsAppUpdate(
                // updateChannel)`).
                ConfigPageKind::AppUpdate => hub.settings_app_update(Some(&channel)).await,
            };
            let _ = tx.send(LoopEvent::ConfigSectionLoaded { page, result });
        });
    }

    /// The MCP page's health read (GET /settings/mcp-status on the active
    /// tab's instance — the machine-level mount has no backend and answers
    /// 409). Best-effort: with no instance the rows simply render without
    /// dots, and a landed `available: false` reads as "unknown".
    fn spawn_mcp_status_load(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let Some(instance_id) = self.active_instance_id() else {
            return;
        };
        self.sections[ConfigPageKind::Mcp.index()].mcp_status_instance = Some(instance_id.clone());
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.settings_mcp_status(&instance_id).await;
            let _ = tx.send(LoopEvent::McpStatusLoaded { instance_id, result });
        });
    }

    /// The health read settled: guarded by the asking instance (an in-flight
    /// read from a pre-switch instance drops). Success replaces the snapshot
    /// — including `available: false` bodies, which are the honest "unknown"
    /// — a failure keeps the previous dots rather than blanking them.
    fn on_mcp_status_loaded(
        &mut self,
        instance_id: &str,
        result: Result<McpStatusSnapshot, SettingsApiError>,
    ) {
        let panel = &mut self.sections[ConfigPageKind::Mcp.index()];
        if panel.mcp_status_instance.as_deref() != Some(instance_id) {
            return;
        }
        if let Ok(snapshot) = result {
            panel.mcp_status = Some(snapshot);
        }
    }

    /// The skills page's detail read (GET /settings/skills/{path} —
    /// machine-level like the list). Records the asking path so a late
    /// answer for another skill (or a closed view) cannot repaint the page.
    fn spawn_skill_detail_load(&mut self, path: String) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let panel = &mut self.sections[ConfigPageKind::Skills.index()];
        // Only a SKILL SWITCH blanks the view; a refresh over the same path
        // keeps the painted body until the re-read lands.
        let switching = panel.skill_detail_path.as_deref() != Some(path.as_str());
        panel.skill_detail_path = Some(path.clone());
        if switching {
            panel.skill_detail = None;
            panel.skill_detail_error = None;
        }
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.skill_detail(&path).await;
            let _ = tx.send(LoopEvent::SkillDetailLoaded { path, result });
        });
    }

    /// The detail read settled: guarded by the asking path. Success paints
    /// the body; a body without a `skill` object is a malformed answer and
    /// reads as a load failure — the view must not invent an empty skill.
    fn on_skill_detail_loaded(
        &mut self,
        path: &str,
        result: Result<SkillDetailSnapshot, SettingsApiError>,
    ) {
        let panel = &mut self.sections[ConfigPageKind::Skills.index()];
        if panel.skill_detail_path.as_deref() != Some(path) {
            return;
        }
        match result {
            Ok(snapshot) => match snapshot.skill {
                Some(detail) => panel.skill_detail = Some(detail),
                None => {
                    panel.skill_detail_error =
                        Some(t!("zconfig.skillDetailLoadFailed").into_owned())
                }
            },
            Err(e) => panel.skill_detail_error = Some(e.to_string()),
        }
    }

    /// The section probe settled — same verdict handling as
    /// [`Self::on_config_probe`], scoped to the asking page.
    fn on_config_section_probe(
        &mut self,
        page: ConfigPageKind,
        result: Result<(), SettingsApiError>,
    ) {
        let panel = &mut self.sections[page.index()];
        match result {
            Ok(()) => panel.supported = Some(true),
            Err(SettingsApiError::Http { status: 404, .. }) => {
                // Bridge < 0.47.0: the capability card, and the section read
                // behind it cannot work either.
                panel.supported = Some(false);
                panel.loading = false;
            }
            Err(_) => {
                // A real failure belongs to the section read's error story;
                // the verdict stays unknown so a later probe can still run.
            }
        }
    }

    /// The section read settled (the `on_models_loaded` doctrine): Ok keeps
    /// the raw `Value` (the screens decode through config_decode at paint
    /// time), a 404 retires the page's capability verdict, anything else is
    /// the error card.
    fn on_config_section_loaded(
        &mut self,
        page: ConfigPageKind,
        result: Result<Value, SettingsApiError>,
    ) {
        let panel = &mut self.sections[page.index()];
        panel.loading = false;
        match result {
            Ok(v) => {
                panel.payload = Some(v);
                panel.error = None;
            }
            Err(SettingsApiError::Http { status: 404, .. }) => {
                panel.supported = Some(false);
            }
            Err(e) => {
                panel.error = Some(e.to_string());
            }
        }
    }

    /// POST /api/upgrade settled — the TS SettingsPanel note: restarted onto
    /// the disk version, or already the latest; a failure shows its message.
    /// The respawn itself needs no handling here: discovery's poll and the
    /// tabs' reconnect ride it out.
    fn on_hub_upgraded(&mut self, result: Result<HubUpgradeResult, SettingsApiError>) {
        self.hub_upgrade_busy = false;
        self.hub_upgrade_note_until = self.clock.now_ms() + HUB_UPGRADE_NOTE_MS;
        self.hub_upgrade_note = Some(match result {
            Ok(r) if r.restarting => crate::i18n::fill(
                &t!("panel.upgradeRestarted"),
                &[("version", r.disk_version.as_deref().unwrap_or(""))],
            ),
            Ok(r) => crate::i18n::fill(
                &t!("panel.upgradeLatest"),
                &[("version", r.running_version.as_str())],
            ),
            Err(e) => e.to_string(),
        });
    }

    /// POST …/app-update/install settled (ADR 0009). The POST's body is
    /// discarded — the install state lives in the check GET's
    /// `appUpdate.install` block, so the settle immediately polls (a
    /// blocking-POST bridge answers with the final stage already in place;
    /// a background-download one shows progress the tick then refreshes).
    /// A transport failure becomes the failed stage: the screen must show
    /// WHICH step gave up.
    fn on_app_update_installed(&mut self, result: Result<(), SettingsApiError>) {
        self.sections[ConfigPageKind::AppUpdate.index()].busy = false;
        match result {
            Ok(()) => self.spawn_app_update_poll(),
            Err(e) => {
                self.sections[ConfigPageKind::AppUpdate.index()].install =
                    Some(json!({ "stage": "failed", "error": e.to_string() }));
            }
        }
    }

    /// The App Update progress poll (TS `pollAppUpdate`): the same GET the
    /// check runs, named for the same channel. Silent by design — it never
    /// touches the section payload or its loading/error story; a failure
    /// waits for the next tick.
    fn spawn_app_update_poll(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        let channel = self.update_channel.clone();
        tokio::spawn(async move {
            let result = hub.settings_app_update(Some(&channel)).await;
            let _ = tx.send(LoopEvent::AppUpdatePolled(result));
        });
    }

    /// The install poll settled: adopt the `appUpdate.install` block when
    /// the answer carries one (TS sets `appUpdateInstall` only then), leave
    /// the last verdict otherwise.
    fn on_app_update_polled(&mut self, result: Result<Value, SettingsApiError>) {
        let block = result
            .ok()
            .and_then(|v| v.get("appUpdate").and_then(|a| a.get("install")).cloned())
            .filter(|b| b.is_object());
        if let Some(block) = block {
            self.sections[ConfigPageKind::AppUpdate.index()].install = Some(block);
        }
    }

    /// One model-connectivity probe settled. The verdict replaces whatever the
    /// same row showed before; a probe for a model the user has since moved
    /// away from still lands in the map (keyed by provider/model), so returning
    /// to the row shows its real answer instead of a stale one.
    fn on_model_test_settled(
        &mut self,
        provider_id: String,
        model_id: String,
        result: Result<protocol::settings::ConnectivityResult, SettingsApiError>,
    ) {
        self.model_test_pending = None;
        let verdict = match result {
            Ok(r) => r,
            Err(e) => protocol::settings::ConnectivityResult {
                success: false,
                message: Some(e.to_string()),
                ..Default::default()
            },
        };
        self.model_tests
            .insert((provider_id, model_id), verdict);
    }

    /// One write through the applyConfigWrite path (write, reload): the
    /// future is boxed by the spawn because each route returns its own
    /// concrete future type.
    fn spawn_config_write<F>(
        &mut self,
        page: ConfigPageKind,
        reload: &'static [ConfigPageKind],
        fut: F,
    ) where
        F: std::future::Future<Output = Result<WriteEffect, SettingsApiError>> + Send + 'static,
    {
        self.sections[page.index()].busy = true;
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = fut.await;
            let _ = tx.send(LoopEvent::ConfigWriteSettled {
                page,
                reload,
                result,
            });
        });
    }

    /// One cross-client pending-restart probe per config entry: a
    /// needs-restart write another client made never reached this app's
    /// `pending_restart` flag, and the restart banner is the only surface
    /// that says "a change is not applied yet". Skipped while the flag is
    /// already armed (the probe can only set it, never clear).
    fn maybe_spawn_pending_restart_check(&mut self) {
        if self.pending_restart {
            return;
        }
        if let Some(instance) = self.active_instance_id() {
            let hub = self.settings_client();
            let tx = self.loop_tx.clone();
            tokio::spawn(async move {
                let result = hub.settings_pending_restart(&instance).await;
                let _ = tx.send(LoopEvent::PendingRestartChecked(result));
            });
        }
    }

    /// The write settled — the applyConfigWrite outcome port (the
    /// `on_model_upsert` doctrine): ok reloads the sections the write
    /// touched, a needs-restart effect ARMS the restart affordance with its
    /// notice, a refusal surfaces its BODY, and the form-close result goes
    /// to the view.
    fn on_config_write_settled(
        &mut self,
        page: ConfigPageKind,
        reload: &[ConfigPageKind],
        result: Result<WriteEffect, SettingsApiError>,
    ) {
        self.sections[page.index()].busy = false;
        let ok = match result {
            Ok(w) if w.ok => {
                if w.effect == Some(Effect::NeedsRestart) {
                    self.notice_needs_restart();
                } else {
                    self.notice_saved("notice.saved");
                }
                for r in reload {
                    self.spawn_config_section_load(*r);
                }
                // An MCP write changes what the health route would say (an
                // enable flip at least flips its own dot after the backend
                // catches up) — re-read the dots with the section.
                if reload.contains(&ConfigPageKind::Mcp) {
                    self.spawn_mcp_status_load();
                }
                // A restore rewrites the WHOLE config document, so the
                // models page's snapshot is stale too (TS BackupsPage
                // reloads models alongside the four sections).
                if page == ConfigPageKind::Backups {
                    self.spawn_models_load();
                }
                true
            }
            Ok(w) => {
                self.notice_refused(w.error);
                false
            }
            Err(e) => {
                self.notice_failed(&e, false);
                false
            }
        };
        let _ = self.ev_tx.send(RuntimeEvent::ConfigWriteResult { ok });
    }

    // ---- Workflows page + gate (batch J) ----

    /// The active tab's instance id — the workflows page's LAST-RESORT
    /// action address (TS `instanceId`) and the gate probe's target.
    fn active_instance_id(&self) -> Option<String> {
        self.active_tab
            .and_then(|id| self.tab(id))
            .map(|t| t.instance_id.clone())
    }

    /// The active tab's (instance, session) pair — the third session
    /// ladder's poll scope. `None` while no tab holds an attached session
    /// (there is nothing to ask conversationRuns about).
    fn active_session_pair(&self) -> Option<(String, String)> {
        self.active_tab
            .and_then(|id| self.tab(id))
            .and_then(|t| t
                .core
                .active_session_id
                .clone()
                .map(|sid| (t.instance_id.clone(), sid)))
    }

    /// The launch-memory joins for the run rows the open page paints
    /// (batch M, TS `lookupLaunch` per row): run id → the session/instance
    /// this app's own start minted. Scoped to the visible rows so the
    /// snapshot carries a handful of entries, never the whole 200-deep
    /// table.
    fn workflow_launch_joins(&self) -> HashMap<String, WorkflowLaunchRef> {
        let page_open = self.workflows.open;
        let rows: Vec<&str> = if !page_open {
            Vec::new()
        } else {
            let mut rows = Vec::new();
            if let Some(o) = &self.workflows.overview {
                rows.extend(o.active_runs.iter().map(|r| r.run_id.as_str()));
                rows.extend(o.recent_runs.iter().map(|r| r.run_id.as_str()));
            }
            if let Some(d) = &self.workflows.detail {
                if let Some(runs) = &d.runs {
                    rows.extend(runs.iter().map(|r| r.run_id.as_str()));
                }
            }
            rows
        };
        rows.into_iter()
            .filter_map(|run_id| {
                self.launches.lookup(run_id).map(|l| {
                    (
                        run_id.to_string(),
                        WorkflowLaunchRef {
                            instance_id: l.instance_id.clone(),
                            acp_session_id: l.acp_session_id.clone(),
                        },
                    )
                })
            })
            .collect()
    }

    /// Anything flying anywhere (TS WorkflowsPage `anyRunning`): the badges'
    /// union across the overview's last-runs and the active-run zone drives
    /// the poll cadence.
    fn workflows_any_active(&self) -> bool {
        self.workflows.overview.as_ref().is_some_and(|o| {
            o.groups.iter().any(|g| {
                g.last_runs
                    .values()
                    .any(|r| r.status == "pending" || r.status == "running")
            }) || o
                .active_runs
                .iter()
                .any(|r| r.status == "pending" || r.status == "running")
        })
    }

    /// One overview read (TS `loadWorkflowHub`): sets the spinner, schedules
    /// the NEXT poll (the adaptive interval's tick lands here — the cadence
    /// follows what the last answer showed), and fires.
    fn spawn_workflow_overview(&mut self, now: u64) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        self.workflows.loading = true;
        let live = self.workflows_any_active();
        self.workflows.next_poll_at =
            now + if live { WORKFLOWS_POLL_LIVE_MS } else { WORKFLOWS_POLL_IDLE_MS };
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.workflow_overview().await;
            let _ = tx.send(LoopEvent::WorkflowOverview(result));
        });
    }

    /// The overview settled: success replaces the snapshot (the app renders
    /// the hub's answer as-is — no client-side merging) and re-arms the NEXT
    /// poll off the fresh answer's liveness (the TS effect re-runs when
    /// `anyRunning` flips — an open that lands on live runs must not wait
    /// out the idle interval the pre-read state picked). A failure keeps
    /// the last snapshot, except the FIRST load, which still needs a story.
    /// A 404 is the old-hub window (bridge < 0.60.0) — the actionable
    /// "restart the hub" error, not a dead spinner.
    fn on_workflow_overview(&mut self, result: Result<WorkflowOverviewResponse, SettingsApiError>) {
        self.workflows.loading = false;
        match result {
            Ok(overview) => {
                self.workflows.overview = Some(overview);
                self.workflows.error = None;
                let live = self.workflows_any_active();
                self.workflows.next_poll_at = self.clock.now_ms()
                    + if live {
                        WORKFLOWS_POLL_LIVE_MS
                    } else {
                        WORKFLOWS_POLL_IDLE_MS
                    };
            }
            Err(e) if e.status() == Some(404) => {
                if self.workflows.overview.is_none() {
                    self.workflows.error = Some(
                        "this hub predates the workflow-overview route — restart the hub \
                         (POST /api/upgrade) to pick up the newer bridge"
                            .to_string(),
                    );
                }
            }
            Err(e) => {
                if self.workflows.overview.is_none() {
                    self.workflows.error = Some(e.to_string());
                }
            }
        }
    }

    /// The gate probe (`/settings/all`'s workflow block on the active tab's
    /// instance — the only honest source; the machine-level mount always
    /// reports `{available:false}`).
    fn spawn_workflow_gate_probe(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let Some(instance_id) = self.active_instance_id() else {
            return;
        };
        self.workflows.gate_probe_instance = Some(instance_id.clone());
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub
                .instance_settings_all(&instance_id)
                .await
                // The per-instance mount always answers the verdict shape; a
                // degrade block (machine-level shape) carries no verdict.
                .map(|all| all.workflow.and_then(|w| w.verdict()));
            let _ = tx.send(LoopEvent::WorkflowGateProbed { instance_id, result });
        });
    }

    /// The third session-resolution ladder's read (TS ActiveRunsBlock's
    /// `load`): the attached session's conversationRuns, polled 5s while
    /// live rows are on screen. Silent by design — a transient failure just
    /// keeps the previous map (stale keys are run-id-exact, so a kept entry
    /// can only act on a run that was in this session).
    fn spawn_workflow_session_runs(&mut self, pair: (String, String)) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let (instance_id, session_id) = &pair;
            let result = hub.conversation_runs(instance_id, session_id, None).await;
            let _ = tx.send(LoopEvent::WorkflowSessionRuns { pair, result });
        });
    }

    /// The sessionRuns read settled: guarded by the pair (an in-flight read
    /// from a previous instance/session drops); success REPLACES the map
    /// (run ids are exact, a vanished run must leave it), failure keeps it.
    fn on_workflow_session_runs(
        &mut self,
        pair: (String, String),
        result: Result<ConversationRunsResponse, SettingsApiError>,
    ) {
        if self.workflows.session_runs_pair.as_ref() != Some(&pair) {
            return;
        }
        if let Ok(res) = result {
            let (_, session_id) = &pair;
            self.workflows.session_runs = fold_session_runs(&res.runs, session_id);
        }
    }

    /// The probe settled: only the current active instance's answer may
    /// land — an in-flight probe from a pre-switch instance would pin a
    /// wrong verdict, and every re-probe path requires `gate.is_none()`,
    /// so a wrong answer would stick for good. A missing block (an older
    /// bridge) or a failure keeps the verdict unknown (fail-closed reads
    /// "auto" in the switch row).
    fn on_workflow_gate_probed(
        &mut self,
        instance_id: String,
        result: Result<Option<WorkflowGateBlock>, SettingsApiError>,
    ) {
        if self.active_instance_id().as_deref() != Some(instance_id.as_str()) {
            return;
        }
        if let Ok(Some(gate)) = result {
            self.workflows.gate = Some(gate);
        }
    }

    /// PUT /settings/workflow-gate: the write is busy-guarded at the
    /// command; the answer's effective verdict IS the next read.
    fn on_workflow_gate_set(
        &mut self,
        result: Result<WorkflowGateSetResponse, SettingsApiError>,
    ) {
        self.workflows.gate_busy = false;
        match result {
            Ok(res) if res.ok => {
                self.workflows.gate = Some(res.gate);
                self.notice_saved("notice.saved");
            }
            Ok(_) => {
                self.notice_refused(None);
            }
            Err(e) => {
                self.notice_failed(&e, false);
            }
        }
    }

    /// Open one workflow (TS WorkflowDetail's `load`): the detail read plus
    /// the journal history, on the group's instance.
    fn spawn_workflow_detail_loads(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let Some(d) = &self.workflows.detail else {
            return;
        };
        let (seq, scope, name, instance_id) =
            (d.seq, d.scope, d.name.clone(), d.instance_id.clone());
        self.workflows.detail.as_mut().unwrap().loading = true;
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.workflow_get(&instance_id, scope, &name).await;
            let _ = tx.send(LoopEvent::WorkflowDetailLoaded { seq, result });
        });
        self.spawn_workflow_runs_load();
    }

    /// The workflow's journal history (the runs list).
    fn spawn_workflow_runs_load(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let Some(d) = &self.workflows.detail else {
            return;
        };
        let (seq, scope, name, instance_id) =
            (d.seq, d.scope, d.name.clone(), d.instance_id.clone());
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.workflow_runs_history(&instance_id, Some(scope), Some(&name), None).await;
            let _ = tx.send(LoopEvent::WorkflowRunsLoaded { seq, result });
        });
    }

    /// The detail read settled (seq-guarded: a late answer from a closed or
    /// replaced page drops).
    fn on_workflow_detail_loaded(
        &mut self,
        seq: u64,
        result: Result<WorkflowDetailResponse, SettingsApiError>,
    ) {
        let Some(d) = &mut self.workflows.detail else {
            return;
        };
        if d.seq != seq {
            return;
        }
        d.loading = false;
        match result {
            Ok(detail) => d.detail = Some(detail),
            Err(_) => {
                // A failed read keeps the old payload — the runs list below
                // owns its own error story; the TS toast said the rest.
            }
        }
    }

    /// The runs read settled: only a LANDED answer updates the list (a
    /// failure keeps `None` — never dressed up as "no runs recorded yet"),
    /// and the resumable-verdict join re-reads for the sessions the rows
    /// can act on (this app's launches carry no memory here — the
    /// bridge-joined `acpSessionId` is the actionable alias, bridge 0.57).
    fn on_workflow_runs_loaded(
        &mut self,
        seq: u64,
        result: Result<WorkflowRunsHistoryResponse, SettingsApiError>,
    ) {
        let Some(d) = &mut self.workflows.detail else {
            return;
        };
        if d.seq != seq {
            return;
        }
        if let Ok(runs) = result {
            d.runs = Some(runs.runs.clone());
            // The resumable-verdict ladder collects every session a row can
            // act on: this app's launch memory FIRST (batch M — a row the
            // bridge never aliased still resolves), then the bridge-joined
            // `acpSessionId` (bridge 0.57).
            let sessions: Vec<String> = {
                let mut seen = std::collections::HashSet::new();
                runs.runs
                    .iter()
                    .filter_map(|r| {
                        self.launches
                            .lookup(&r.run_id)
                            .map(|l| l.acp_session_id.clone())
                            .or_else(|| r.acp_session_id.clone())
                    })
                    .filter(|sid| seen.insert(sid.clone()))
                    .collect()
            };
            if !sessions.is_empty() {
                let instance_id = d.instance_id.clone();
                let hub = self.settings_client();
                let tx = self.loop_tx.clone();
                tokio::spawn(async move {
                    let mut out = Vec::new();
                    for sid in &sessions {
                        if let Ok(res) = hub.conversation_runs(&instance_id, sid, None).await {
                            out.push((sid.clone(), res.runs));
                        }
                    }
                    let _ = tx.send(LoopEvent::WorkflowDetailSummaries {
                        seq,
                        result: Ok(out),
                    });
                });
            }
        }
    }

    /// The summaries join settled (seq-guarded): replace the whole map — a
    /// session that disappeared from the rows must not keep a stale
    /// verdict.
    fn on_workflow_detail_summaries(
        &mut self,
        seq: u64,
        result: Result<Vec<(String, Vec<ConversationRunSummary>)>, SettingsApiError>,
    ) {
        let Some(d) = &mut self.workflows.detail else {
            return;
        };
        if d.seq != seq {
            return;
        }
        if let Ok(list) = result {
            d.summaries = list.into_iter().collect();
        }
    }

    /// POST …/start settled: on success the page closes and the returned
    /// `acpSessionId` opens as a tab (the TS closeConfig + openSession
    /// pair), and the minted runId → session join lands in the launch
    /// memory (the only place it will ever be readable — history rows
    /// carry the BACKEND session id). A failure re-opens nothing — the
    /// notice owns the story and the form stays gone (the TS toast path).
    fn on_workflow_started(
        &mut self,
        scope: WorkflowScope,
        name: String,
        instance_id: String,
        result: Result<WorkflowStartResponse, SettingsApiError>,
    ) {
        self.workflows.busy = false;
        match result {
            Ok(res) => {
                if let Some(run_id) = res.run_id.clone() {
                    let launch = protocol::workflow::WorkflowLaunch {
                        run_id,
                        acp_session_id: res.acp_session_id.clone(),
                        instance_id: instance_id.clone(),
                        name: name.clone(),
                        scope,
                        at: 0,
                    };
                    if let Err(e) = self
                        .launches
                        .remember(launch, self.clock.now_ms(), &launches_path())
                    {
                        traceln!("[driver] launch memory save failed: {e}");
                    }
                }
                self.workflows.open = false;
                self.workflows.detail = None;
                self.open_session_by_id(res.acp_session_id, instance_id);
            }
            Err(e) => {
                self.notice_failed_ctx(&e, false, &format!("\"{name}\" ({scope:?})"));
            }
        }
    }

    /// PUT …/meta settled (seq-guarded): a success reloads the whole detail
    /// (TS `if (res) void load()`); a failure explains itself in the notice
    /// — the sheet already closed on submit, like the amend form.
    fn on_workflow_meta_updated(
        &mut self,
        seq: u64,
        result: Result<Value, SettingsApiError>,
    ) {
        let Some(d) = &mut self.workflows.detail else {
            return;
        };
        if d.seq != seq {
            return;
        }
        d.busy = false;
        match result {
            Ok(_) => {
                self.notice_saved("notice.saved");
                self.spawn_workflow_detail_loads();
            }
            Err(e) => {
                self.notice_failed(&e, false);
            }
        }
    }

    /// POST …/move settled (batch M): on success the page backs out to the
    /// overview (TS `onBack`) — the workflow now lives under the project's
    /// group, so the detail's scope is stale by construction. Seq-guarded:
    /// a late answer from a replaced page only reports, never navigates.
    fn on_workflow_moved(&mut self, seq: u64, result: Result<Value, SettingsApiError>) {
        self.workflows.busy = false;
        match result {
            Ok(_) if self.workflows.detail.as_ref().is_some_and(|d| d.seq == seq) => {
                self.workflows.detail = None;
                self.workflows.workflow_seq += 1;
                self.notice_saved("notice.saved");
                let now = self.clock.now_ms();
                self.spawn_workflow_overview(now);
            }
            Ok(_) => {}
            Err(e) => {
                self.notice_failed(&e, false);
            }
        }
    }

    /// DELETE …/workflows/{scope}/{name} settled (batch M): on success the
    /// page backs out to the overview (TS `remove` → `onBack`). Same
    /// seq-guard as the move.
    fn on_workflow_deleted(&mut self, seq: u64, result: Result<Value, SettingsApiError>) {
        self.workflows.busy = false;
        match result {
            Ok(_) if self.workflows.detail.as_ref().is_some_and(|d| d.seq == seq) => {
                self.workflows.detail = None;
                self.workflows.workflow_seq += 1;
                self.notice_saved("notice.saved");
                let now = self.clock.now_ms();
                self.spawn_workflow_overview(now);
            }
            Ok(_) => {}
            Err(e) => {
                self.notice_failed(&e, false);
            }
        }
    }

    /// The "create via conversation" prompt settled: stage it as the
    /// composer draft (never auto-send), close the page, and say so when no
    /// session is open to review it (TS `createViaChat`).
    fn on_workflow_create_prompt(
        &mut self,
        result: Result<WorkflowCreatePromptResponse, SettingsApiError>,
    ) {
        self.workflows.busy = false;
        match result {
            Ok(res) => {
                self.workflows.open = false;
                if self.active_tab.is_none() {
                    let now = self.clock.now_ms();
                    self.toast.notify(
                        now,
                        "prompt staged — open a session to review and send it",
                    );
                }
                let _ = self.ev_tx.send(RuntimeEvent::ComposerPrefill(PromptDraft {
                    text: res.prompt,
                    images: Vec::new(),
                }));
            }
            Err(e) => {
                self.notice_failed(&e, true);
            }
        }
    }

    /// POST …/resume settled: on success open the run's session (the TS
    /// closeConfig + openSession pair) and refresh the lists the row lives
    /// in.
    fn on_workflow_run_resumed(
        &mut self,
        session_id: String,
        instance_id: String,
        result: Result<Value, SettingsApiError>,
    ) {
        self.workflows.busy = false;
        match result {
            Ok(_) => {
                // Resume success leaves the workflows surface entirely (TS
                // closes the config page and opens the session) — drop the
                // run sub-page too, or reopening Workflows would render the
                // stale run instead of the overview (CloseWorkflows parity).
                self.workflows.open = false;
                self.workflows.detail = None;
                self.workflows.run = None;
                self.workflows.workflow_seq += 1;
                self.open_session_by_id(session_id, instance_id);
            }
            Err(e) => {
                self.notice_failed(&e, false);
            }
        }
    }

    /// POST …/stop settled: refresh the open run view (summary + events) —
    /// 409 (already settled) refreshes too; the row just settles.
    fn on_workflow_run_stopped(&mut self, result: Result<Value, SettingsApiError>) {
        self.workflows.busy = false;
        if let Err(e) = result {
            self.notice_failed(&e, false);
        }
        self.spawn_workflow_run_reads(true);
    }

    /// POST …/dismiss settled: the row must leave every list — reload the
    /// overview (page-level lists) and the open detail's runs.
    fn on_workflow_run_dismissed(
        &mut self,
        run_id: String,
        result: Result<DismissRunResponse, SettingsApiError>,
    ) {
        self.workflows.busy = false;
        if let Err(e) = result {
            self.notice_failed_ctx(&e, false, &run_id);
        }
        if self.workflows.open {
            let now = self.clock.now_ms();
            self.spawn_workflow_overview(now);
        }
        if self.workflows.detail.is_some() {
            self.spawn_workflow_runs_load();
        }
    }

    /// POST …/dismiss-batch settled (the clear-finished): the hidden rows
    /// must leave the open detail's runs (TS `load()`); the page-level
    /// lists catch up on the next overview poll, as in TS.
    fn on_workflow_runs_dismissed(&mut self, result: Result<DismissRunsResponse, SettingsApiError>) {
        self.workflows.busy = false;
        if let Err(e) = result {
            self.notice_failed(&e, false);
        }
        if self.workflows.detail.is_some() {
            self.spawn_workflow_runs_load();
        }
    }

    /// The run view's reads (TS `refreshSummary` + `fetchEvents`): the
    /// conversation summary and the journal page past `after` (`None` =
    /// the head). One summary + one events read per call.
    fn spawn_workflow_run_reads(&mut self, initial: bool) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let Some(r) = &self.workflows.run else {
            return;
        };
        let (seq, instance_id, session_id, run_id) =
            (r.seq, r.instance_id.clone(), r.session_id.clone(), r.run_id.clone());
        // The head read is also what a poll with nothing held falls back to
        // (TS `fetchEvents(events === null, …)` — an appender with no floor
        // must not silently store nothing).
        let initial = initial || r.events.is_none();
        let after = if initial {
            None
        } else {
            Some(max_run_sequence(r.events.as_deref().unwrap_or(&[])))
        };
        // One journal read at a time (TS `eventsInFlight`): the tick and the
        // "Load more" both gate on this flag, so a manual append cannot race
        // the 3s poll into reading the SAME cursor twice. The flag clears
        // when this read lands (success or failure).
        self.workflows.run.as_mut().unwrap().events_busy = true;
        let hub = self.settings_client();
        let hub2 = self.settings_client();
        let tx = self.loop_tx.clone();
        let tx2 = self.loop_tx.clone();
        let instance_id2 = instance_id.clone();
        let session_id2 = session_id.clone();
        tokio::spawn(async move {
            let result = hub.conversation_runs(&instance_id, &session_id, None).await;
            let _ = tx.send(LoopEvent::WorkflowRunSummary { seq, result });
        });
        tokio::spawn(async move {
            // Newest-first reads want the journal's tail (TS `fetchEvents`'s
            // drain loop): pull up to RUN_EVENT_DRAIN_PAGES pages per call so
            // a long settled journal does not open on its OLDEST page with
            // the ending hidden behind a button. `events_busy` stays raised
            // across the whole drain — the pages land as one.
            let result = 'drain: {
                let mut held: Vec<WorkflowRunEvent> = Vec::new();
                let mut more = false;
                let mut cursor = after;
                for _ in 0..RUN_EVENT_DRAIN_PAGES {
                    match hub2
                        .run_events(&instance_id2, &session_id2, &run_id, cursor)
                        .await
                    {
                        Ok(res) => {
                            more = res.has_more.unwrap_or(false);
                            let next = res.events.iter().map(|e| e.sequence).max();
                            held = merge_run_events(held, res.events);
                            if !more {
                                break;
                            }
                            cursor = Some(match (cursor, next) {
                                (Some(c), Some(n)) => c.max(n),
                                (Some(c), None) => c,
                                (None, Some(n)) => n,
                                // An empty page that still claims has_more:
                                // keep the incoming cursor and stop climbing.
                                (None, None) => 0,
                            });
                        }
                        // A failed page with earlier pages already in hand
                        // keeps them (TS `if (!res) break`): only a total
                        // failure surfaces as an error.
                        Err(err) => {
                            if held.is_empty() {
                                break 'drain Err(err);
                            }
                            break;
                        }
                    }
                }
                Ok(WorkflowRunEventsResponse {
                    ok: true,
                    events: held,
                    has_more: Some(more),
                })
            };
            let _ = tx2.send(LoopEvent::WorkflowRunEvents { seq, initial, result });
        });
    }

    /// The summary read settled (seq-guarded): pick this run's row; two
    /// consecutive failures retire the poll (read-only degradation).
    fn on_workflow_run_summary(
        &mut self,
        seq: u64,
        result: Result<ConversationRunsResponse, SettingsApiError>,
    ) {
        let Some(r) = &mut self.workflows.run else {
            return;
        };
        if r.seq != seq {
            return;
        }
        match result {
            Ok(res) => {
                r.fail = 0;
                r.summary = res.runs.into_iter().find(|s| s.run_id == r.run_id);
            }
            Err(_) => {
                r.fail += 1;
                if r.fail >= 2 {
                    r.session_dead = true;
                }
            }
        }
    }

    /// The journal read settled (seq-guarded): the head replaces; an append
    /// page is sequence-filtered regardless — a cursor the server could not
    /// honor answers with the FULL journal, which must never re-append.
    fn on_workflow_run_events(
        &mut self,
        seq: u64,
        initial: bool,
        result: Result<WorkflowRunEventsResponse, SettingsApiError>,
    ) {
        let Some(r) = &mut self.workflows.run else {
            return;
        };
        if r.seq != seq {
            return;
        }
        r.events_busy = false;
        let Ok(res) = result else {
            return;
        };
        r.has_more = res.has_more.unwrap_or(false);
        if initial {
            r.events = Some(res.events);
        } else if let Some(held) = r.events.take() {
            r.events = Some(merge_run_events(held, res.events));
        }
    }

    /// The amendment settled (seq-guarded — a stale answer must not re-point
    /// whatever run page is open now): on success re-point the run view when
    /// the amendment superseded the flying run (the NEW id continues the
    /// work — its journal cursor starts over, so the reads reset), then
    /// reload.
    fn on_workflow_run_amended(
        &mut self,
        seq: u64,
        result: Result<AmendRunSettingsResponse, SettingsApiError>,
    ) {
        if !self
            .workflows
            .run
            .as_ref()
            .is_some_and(|r| r.seq == seq)
        {
            return;
        }
        match result {
            Ok(res) => {
                let mut repointed = false;
                if let Some(r) = &mut self.workflows.run {
                    r.amend_busy = false;
                    repointed = res.run_id != r.run_id;
                    r.run_id = res.run_id;
                    if repointed {
                        // The new run's journal is a fresh sequence space —
                        // the old cursor must not survive (the TS
                        // key={runId} remount), and neither do the lazy
                        // tabs, the open viewer, or the expanded node.
                        r.events = None;
                        r.has_more = false;
                        r.summary = None;
                        r.reset_tabs();
                    }
                }
                if repointed {
                    if let Some(r) = &mut self.workflows.run {
                        r.seq = self.workflows.workflow_seq;
                    }
                    self.workflows.workflow_seq += 1;
                }
                self.post_notice(
                    NoticeKind::Saved,
                    if repointed {
                        "notice.runSettingsRepointed"
                    } else {
                        "notice.runSettingsUpdated"
                    },
                    None,
                );
                self.spawn_workflow_run_reads(true);
            }
            Err(e) => {
                if let Some(r) = &mut self.workflows.run {
                    r.amend_busy = false;
                }
                self.notice_failed(&e, false);
            }
        }
    }

    // ---- the run page's lazy tabs + viewer (batch L) ----

    /// Whether the hub is reachable for a run-page read (the same phase
    /// gate the journal reads use).
    fn workflow_reads_allowed(&self) -> bool {
        matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        )
    }

    /// The artifacts tab's lazy read (TS `useEffect([tab])`): one fetch on
    /// first open; a failed read leaves `None` so re-opening retries.
    fn spawn_workflow_run_artifacts(&mut self) {
        if !self.workflow_reads_allowed() {
            return;
        }
        let Some(r) = &mut self.workflows.run else {
            return;
        };
        if r.artifacts.is_some() || r.artifacts_busy {
            return;
        }
        r.artifacts_busy = true;
        let (seq, instance_id, session_id, run_id) =
            (r.seq, r.instance_id.clone(), r.session_id.clone(), r.run_id.clone());
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.run_artifacts(&instance_id, &session_id, &run_id).await;
            let _ = tx.send(LoopEvent::WorkflowRunArtifacts { seq, result });
        });
    }

    /// The workspace tab's lazy read (same contract as the artifacts).
    fn spawn_workflow_run_workspace(&mut self) {
        if !self.workflow_reads_allowed() {
            return;
        }
        let Some(r) = &mut self.workflows.run else {
            return;
        };
        if r.nodes.is_some() || r.nodes_busy {
            return;
        }
        r.nodes_busy = true;
        let (seq, instance_id, session_id, run_id) =
            (r.seq, r.instance_id.clone(), r.session_id.clone(), r.run_id.clone());
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.run_workspace(&instance_id, &session_id, &run_id).await;
            let _ = tx.send(LoopEvent::WorkflowRunWorkspace { seq, result });
        });
    }

    fn on_workflow_run_artifacts(
        &mut self,
        seq: u64,
        result: Result<RunArtifactsResponse, SettingsApiError>,
    ) {
        let Some(r) = &mut self.workflows.run else {
            return;
        };
        if r.seq != seq {
            return;
        }
        r.artifacts_busy = false;
        match result {
            Ok(res) => {
                // The route hands raw values; one that does not even carry
                // an id cannot be listed (TS would render an idless row —
                // nothing to open). Permissive on everything else.
                r.artifacts = Some(
                    res.artifacts
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|v| serde_json::from_value::<WorkflowArtifact>(v).ok())
                        .collect(),
                );
            }
            Err(e) => {
                self.notice_failed(&e, true);
            }
        }
    }

    fn on_workflow_run_workspace(
        &mut self,
        seq: u64,
        result: Result<WorkflowWorkspaceResponse, SettingsApiError>,
    ) {
        let Some(r) = &mut self.workflows.run else {
            return;
        };
        if r.seq != seq {
            return;
        }
        r.nodes_busy = false;
        match result {
            Ok(res) => r.nodes = Some(res.nodes),
            Err(e) => {
                self.notice_failed(&e, true);
            }
        }
    }

    /// One workspace row's result read (TS `loadNode`): the LATEST asked
    /// row wins — `node_busy` names it, a late answer for another row is
    /// dropped.
    fn spawn_workflow_run_node(&mut self, key: String, site_id: String, ordinal: u64) {
        if !self.workflow_reads_allowed() {
            return;
        }
        let Some(r) = &mut self.workflows.run else {
            return;
        };
        r.node_busy = Some(key.clone());
        let (seq, instance_id, session_id, run_id) =
            (r.seq, r.instance_id.clone(), r.session_id.clone(), r.run_id.clone());
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub
                .run_node_result(&instance_id, &session_id, &run_id, &site_id, ordinal)
                .await;
            let _ = tx.send(LoopEvent::WorkflowRunNodeResult { seq, key, result });
        });
    }

    fn on_workflow_run_node_result(
        &mut self,
        seq: u64,
        key: String,
        result: Result<WorkflowNodeResultResponse, SettingsApiError>,
    ) {
        let Some(r) = &mut self.workflows.run else {
            return;
        };
        if r.seq != seq || r.node_busy.as_deref() != Some(key.as_str()) {
            return;
        }
        r.node_busy = None;
        match result {
            Ok(res) => {
                // TS: the error wins over the result when the backend sent
                // one; a missing both renders as an empty scalar.
                let body = res
                    .error
                    .filter(|e| !e.is_null())
                    .or(res.result)
                    .unwrap_or(Value::Null);
                r.node_result = Some(WorkflowNodeResultView {
                    key,
                    status: res.status,
                    body,
                    truncated: res.truncated.unwrap_or(false),
                });
            }
            Err(e) => {
                self.notice_failed(&e, true);
            }
        }
    }

    /// Opens the viewer for one listed artifact (TS `setOpenArtifact`) and
    /// starts its first read by kind: markdown/file stream text chunks,
    /// the four preset kinds page their inventory, anything else has
    /// nothing to fetch (its metadata card renders from the row).
    fn open_workflow_artifact(&mut self, artifact_id: &str) {
        let Some(r) = &mut self.workflows.run else {
            return;
        };
        let Some(artifact) = r
            .artifacts
            .as_ref()
            .and_then(|list| list.iter().find(|a| a.id == artifact_id))
            .cloned()
        else {
            return;
        };
        self.workflows.workflow_seq += 1;
        let kind = artifact.kind.clone();
        r.artifact = Some(WorkflowArtifactViewer {
            seq: self.workflows.workflow_seq,
            artifact,
            busy: false,
            bytes: Vec::new(),
            text: None,
            binary: false,
            total_bytes: None,
            next_offset: None,
            items: None,
            items_has_more: false,
            items_cursor: None,
        });
        if kind == "markdown" || kind == "file" {
            self.spawn_workflow_artifact_chunk(0, false);
        } else if artifact_is_preset(&kind) {
            self.spawn_workflow_artifact_items(true);
        }
    }

    /// One text chunk of the open viewer (TS `loadChunk`): `READ_CHUNK`
    /// bytes from `offset` of the artifact's latest version.
    fn spawn_workflow_artifact_chunk(&mut self, offset: u64, append: bool) {
        if !self.workflow_reads_allowed() {
            return;
        }
        let Some(r) = &mut self.workflows.run else {
            return;
        };
        let Some(v) = &mut r.artifact else {
            return;
        };
        if v.busy {
            return;
        }
        v.busy = true;
        let (seq, artifact_id, version) = (v.seq, v.artifact.id.clone(), latest_version(&v.artifact));
        let (instance_id, session_id, run_id) =
            (r.instance_id.clone(), r.session_id.clone(), r.run_id.clone());
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub
                .run_artifact_read(
                    &instance_id,
                    &session_id,
                    &run_id,
                    &artifact_id,
                    version,
                    offset,
                    Some(READ_CHUNK),
                )
                .await;
            let _ = tx.send(LoopEvent::WorkflowRunArtifactChunk { seq, append, result });
        });
    }

    fn on_workflow_run_artifact_chunk(
        &mut self,
        seq: u64,
        append: bool,
        result: Result<WorkflowArtifactReadResponse, SettingsApiError>,
    ) {
        let Some(v) = self
            .workflows
            .run
            .as_mut()
            .and_then(|r| r.artifact.as_mut())
            .filter(|v| v.seq == seq)
        else {
            return;
        };
        v.busy = false;
        let res = match result {
            Ok(res) => res,
            Err(e) => {
                self.notice_failed(&e, true);
                return;
            }
        };
        v.total_bytes = res.total_bytes;
        v.next_offset = res.next_offset;
        match decode_base64(&res.data_base64) {
            Some(chunk) => {
                if !append {
                    v.bytes.clear();
                }
                v.bytes.extend_from_slice(&chunk);
                let text = String::from_utf8_lossy(&v.bytes).into_owned();
                // The verdict reads the WHOLE text once the chunks stop
                // coming (TS: the effect on `nextOffset === null`); it
                // never flips back.
                if v.next_offset.is_none() && binary_verdict(&text) {
                    v.binary = true;
                }
                v.text = Some(Arc::from(text));
            }
            None => {
                // TS `atob` threw: the payload is not text at all.
                v.binary = true;
                v.text = None;
                v.bytes.clear();
            }
        }
    }

    /// One inventory page of the open viewer (TS `loadData`): the head, or
    /// the page past the last sequence held.
    fn spawn_workflow_artifact_items(&mut self, initial: bool) {
        if !self.workflow_reads_allowed() {
            return;
        }
        let Some(r) = &mut self.workflows.run else {
            return;
        };
        let Some(v) = &mut r.artifact else {
            return;
        };
        if v.busy {
            return;
        }
        v.busy = true;
        let after = if initial { None } else { v.items_cursor };
        let (seq, artifact_id) = (v.seq, v.artifact.id.clone());
        let (instance_id, session_id, run_id) =
            (r.instance_id.clone(), r.session_id.clone(), r.run_id.clone());
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub
                .run_artifact_data(&instance_id, &session_id, &run_id, &artifact_id, after, None)
                .await;
            let _ = tx.send(LoopEvent::WorkflowRunArtifactItems { seq, initial, result });
        });
    }

    fn on_workflow_run_artifact_items(
        &mut self,
        seq: u64,
        initial: bool,
        result: Result<WorkflowArtifactItemsResponse, SettingsApiError>,
    ) {
        let Some(v) = self
            .workflows
            .run
            .as_mut()
            .and_then(|r| r.artifact.as_mut())
            .filter(|v| v.seq == seq)
        else {
            return;
        };
        v.busy = false;
        let res = match result {
            Ok(res) => res,
            Err(e) => {
                self.notice_failed(&e, true);
                return;
            }
        };
        if let Some(last) = res.items.last().and_then(|it| it.sequence) {
            v.items_cursor = Some(last);
        }
        let mapped = map_artifact_items(res.items);
        v.items = Some(match v.items.take() {
            // Same defensive dedupe as the journal poll: an unadvancing
            // cursor answers with the same page — keep only new sequences.
            Some(held) if !initial => merge_artifact_items(held, mapped),
            _ => mapped,
        });
        v.items_has_more = res.has_more.unwrap_or(false);
    }

    /// The viewer's "Load more": the next text chunk or the next page.
    fn workflow_artifact_load_more(&mut self) {
        let Some(v) = self.workflows.run.as_ref().and_then(|r| r.artifact.as_ref()) else {
            return;
        };
        if v.busy {
            return;
        }
        let kind = v.artifact.kind.as_str();
        if kind == "markdown" || kind == "file" {
            if let Some(offset) = v.next_offset {
                self.spawn_workflow_artifact_chunk(offset, true);
            }
        } else if artifact_is_preset(kind) && v.items_has_more {
            self.spawn_workflow_artifact_items(false);
        }
    }

    /// The OpenSession handler's body (appStore `openSession`): a tab
    /// already holding the session activates; otherwise a new tab attaches.
    /// Shared by the discovery rows and the workflow start/resume paths.
    fn open_session_by_id(&mut self, session_id: String, instance_id: String) {
        let existing = self.tabs.iter().find(|t| {
            t.instance_id == instance_id
                && (t.core.active_session_id.as_deref() == Some(session_id.as_str())
                    || t.target.as_deref() == Some(session_id.as_str()))
        });
        match existing.map(|t| t.id) {
            Some(id) => self.active_tab = Some(id),
            None => {
                let cwd = self
                    .instances
                    .iter()
                    .find(|i| i.id == instance_id)
                    .and_then(|i| i.workspace.clone())
                    .filter(|w| !w.is_empty())
                    .unwrap_or_else(|| "/".to_string());
                self.open_tab(instance_id, Some(session_id), cwd);
                self.spawn_discovery(false);
            }
        }
    }

    // ---- Remote Terminal (ADR-0011) ----

    /// Dial the control connection: one outbound WS next to the tab links,
    /// retried on the reconnect curve. Nothing here knows the exec switch —
    /// the hub gates clients itself; the control link also carries Desktop
    /// Presence, which is never switch-gated.
    fn spawn_terminal_control(&mut self, now: u64) {
        if self.terminal_wire.is_some()
            || self.terminal_connecting
            || !matches!(self.phase, Phase::Discovering | Phase::Connected | Phase::Reconnecting)
        {
            return;
        }
        if self.terminal_retry_at.is_some_and(|at| now < at) {
            return;
        }
        let Ok(url) = remote_terminal::control_ws_url(&self.hub_url) else {
            return; // a bad hub URL kills the tab links too; nothing to do
        };
        let token = self.token.clone();
        let factory = self.factory.clone();
        let tx = self.loop_tx.clone();
        self.terminal_connecting = true;
        tokio::spawn(async move {
            match factory
                .connect_with_headers(&url, &token, &[remote_terminal::DESKTOP_CLIENT_HEADER])
                .await
            {
                Ok((stream, mut events)) => {
                    let _ = tx.send(LoopEvent::TerminalControlUp { stream });
                    while let Some(ev) = events.recv().await {
                        if tx.send(LoopEvent::TerminalWs(ev)).is_err() {
                            break;
                        }
                    }
                }
                Err(e) => traceln!("[terminal] control connect failed: {e}"),
            }
            // Feed ended or the handshake failed — one dead-link signal.
            let _ = tx.send(LoopEvent::TerminalWs(WsEvent::Closed));
        });
    }

    /// The control link is gone (hub restart, tunnel blip, failed dial):
    /// drop the writer, KEEP the pane taps (panes die with the app, not the
    /// link — a reconnect re-binds them), mark every terminal gone, and arm
    /// the backoff.
    fn terminal_link_dead(&mut self, now: u64) {
        self.terminal_wire = None;
        self.terminal_connecting = false;
        self.terminal_attempts += 1;
        self.terminal_retry_at = Some(now + reconnect_delay_ms(self.terminal_attempts));
        self.terminal_subs = 0;
        self.terminals.detach_all();
    }

    /// Frames out the control socket, best-effort (a dead link re-dials via
    /// its own Closed signal).
    fn terminal_send(&self, frames: Vec<String>) {
        if let Some(wire) = self.terminal_wire.as_ref() {
            for frame in frames {
                wire.send(&frame);
            }
        }
    }

    fn terminal_error(&self, code: &str, message: &str) {
        self.terminal_send(vec![remote_terminal::error_frame(code, message)]);
    }

    /// One inbound control-socket frame: a relayed phone frame or a
    /// hub-generated `subs` count. Unknown kinds are ignored (the
    /// forward-compat rule).
    fn handle_terminal_ws(&mut self, text: &str, now: u64) {
        let Ok(frame) = serde_json::from_str::<serde_json::Value>(text) else {
            return;
        };
        let session_id = frame.get("sessionId").and_then(|v| v.as_str()).map(str::to_string);
        match frame.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "subs" => {
                self.terminal_subs =
                    frame.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            }
            "open" => match session_id {
                Some(session_id) => self.terminal_open(&session_id),
                None => self.terminal_error("bad_request", "open: missing sessionId"),
            },
            "replay" => match session_id {
                Some(session_id) => {
                    let after = frame.get("afterSeq").and_then(|v| v.as_u64()).unwrap_or(0);
                    let frames = self.terminals.replay(&session_id, after);
                    self.terminal_send(frames);
                }
                None => self.terminal_error("bad_request", "replay: missing sessionId"),
            },
            "turn" => match (
                session_id,
                frame.get("command").and_then(|v| v.as_str()).map(str::to_string),
            ) {
                (Some(session_id), Some(command)) => {
                    self.terminal_turn(&session_id, &command, now)
                }
                _ => self.terminal_error("bad_request", "turn: needs sessionId and command"),
            },
            "interrupt" => {
                if let Some(session_id) = session_id {
                    if let Some(tap) = self.terminal_handles.get(&session_id) {
                        // Same byte a local Ctrl-C writes. An interactive
                        // zsh ABANDONS the rest of the interrupted line —
                        // marker included — so a running turn also gets a
                        // standalone marker line: it executes at the fresh
                        // prompt with the shell's real post-interrupt
                        // status (`$?`, typically 130). On bash the original
                        // line's printf may fire too; the tee stops at the
                        // FIRST marker, so the second one is inert.
                        tap.write_raw(&[0x03]);
                        if self.terminals.turn_running(&session_id) {
                            tap.write_line(remote_terminal::MARKER_PRINTF);
                        }
                    }
                }
            }
            "close" => {
                if let Some(session_id) = session_id {
                    let frames = self.terminals.close(&session_id);
                    self.terminal_send(frames);
                    if let Some(tab) = self.tab_for_session(&session_id) {
                        let _ = self.ev_tx.send(RuntimeEvent::TerminalClosePane { tab });
                    }
                }
            }
            // Terminal Mirror (2026-11-20): the phone's list view.
            "panes" => {
                self.terminal_send(vec![self.panes.snapshot_frame()]);
            }
            "pane_interrupt" => match frame.get("paneId").and_then(|v| v.as_str()) {
                Some(pane_id) => self.pane_interrupt(pane_id),
                None => self.terminal_error("bad_request", "pane_interrupt: missing paneId"),
            },
            _ => {}
        }
    }

    /// Phone `pane_interrupt {paneId}` (Terminal Mirror): the same byte a
    /// local Ctrl-C writes, repeatable, never escalated — a SIGINT-trapping
    /// process stays (the desktop is the escape hatch). Feedback is the
    /// busy→idle `pane` frame the hooks produce, not an ack.
    fn pane_interrupt(&mut self, pane_id: &str) {
        if !self.panes.has(pane_id) {
            self.terminal_error("unknown_pane", "no such pane");
            return;
        }
        if let Some(tap) = self.pane_taps.get(pane_id) {
            tap.write_raw(&[0x03]);
        }
    }

    /// The workbench's pane inventory (Terminal Mirror): diff it into the
    /// mirror — new panes frame open, missing ones frame gone — and refresh
    /// every tap (a restarted pane is a new id, so repeats are no-ops).
    fn apply_pane_inventory(&mut self, facts: Vec<PaneFact>) {
        let mut frames = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for fact in facts {
            let pane_id = format!("p_{}", fact.pane);
            seen.insert(pane_id.clone());
            self.pane_taps.insert(pane_id.clone(), fact.tap);
            let session_id = fact
                .remote_session
                .clone()
                .or_else(|| self.session_for_tab(fact.tab))
                .unwrap_or_default();
            let cwd = self.cwd_for_tab(fact.tab).unwrap_or_default();
            let terminal_id = fact
                .remote_session
                .as_deref()
                .and_then(|s| self.terminals.terminal_id_for(s));
            if let Some(frame) = self.panes.upsert(&pane_id, &session_id, &cwd, terminal_id) {
                frames.push(frame);
            }
        }
        for pane_id in self.panes.pane_ids() {
            if !seen.contains(&pane_id) {
                if let Some(frame) = self.panes.gone(&pane_id) {
                    frames.push(frame);
                }
                self.pane_taps.remove(&pane_id);
            }
        }
        self.terminal_send(frames);
    }

    /// The session a tab holds (a mirrored pane's `sessionId`).
    fn session_for_tab(&self, tab: u64) -> Option<String> {
        self.tabs
            .iter()
            .find(|t| t.id == tab)
            .and_then(|t| t.core.active_session_id.clone().or_else(|| t.target.clone()))
    }

    /// The tab's workspace (a mirrored pane's `cwd`).
    fn cwd_for_tab(&self, tab: u64) -> Option<String> {
        self.tabs.iter().find(|t| t.id == tab).map(|t| t.cwd.clone())
    }

    /// Phone `open {sessionId}`: resolve the surface (an existing tab, else
    /// discovery's session opens one), then the registry decides between
    /// re-binding a live pane and asking the workbench for a spawn.
    fn terminal_open(&mut self, session_id: &str) {
        let Some((tab, cwd)) = self.terminal_surface(session_id) else {
            self.terminal_error("unknown_session", "no tab or advertised session with that id");
            return;
        };
        let pane_alive = self.terminal_handles.contains_key(session_id);
        let (outcome, frames) = self.terminals.open(session_id, &cwd, pane_alive);
        self.terminal_send(frames);
        if matches!(outcome, remote_terminal::OpenOutcome::SpawnNeeded) {
            let _ = self.ev_tx.send(RuntimeEvent::TerminalSpawnPane {
                session_id: session_id.to_string(),
                tab,
                cwd,
            });
        }
    }

    /// The tab (id, cwd) a session's terminal pane belongs under — opening a
    /// tab via the existing discovery path when none holds the session.
    fn terminal_surface(&mut self, session_id: &str) -> Option<(u64, String)> {
        if let Some(tab) = self.tabs.iter().find(|t| self.tab_holds(t, session_id)) {
            return Some((tab.id, tab.cwd.clone()));
        }
        // No tab: the session must be one discovery advertises — open one
        // and take the new tab's cwd.
        let instance = self
            .instances
            .iter()
            .find(|i| i.sessions.iter().any(|s| s.session_id == session_id))
            .map(|i| i.id.clone())?;
        self.open_session_by_id(session_id.to_string(), instance);
        let tab = self.tabs.iter().find(|t| self.tab_holds(t, session_id))?;
        Some((tab.id, tab.cwd.clone()))
    }

    fn tab_holds(&self, tab: &Tab, session_id: &str) -> bool {
        tab.core.active_session_id.as_deref() == Some(session_id)
            || tab.target.as_deref() == Some(session_id)
    }

    fn tab_for_session(&self, session_id: &str) -> Option<u64> {
        self.tabs.iter().find(|t| self.tab_holds(t, session_id)).map(|t| t.id)
    }

    fn terminal_turn(&mut self, session_id: &str, command: &str, now: u64) {
        match self.terminals.turn_start(session_id, command, now) {
            Ok(frames) => {
                self.terminal_send(frames);
                if let Some(tap) = self.terminal_handles.get(session_id) {
                    // Arm BEFORE the write: the echo of the injected line is
                    // part of the turn's capture.
                    tap.arm();
                    tap.write_line(&remote_terminal::injection_line(command));
                }
            }
            Err(error_frame) => self.terminal_send(vec![error_frame]),
        }
    }

    /// Poll running turns for the OSC 641 marker: settle the ones whose
    /// shell answered — tail + exit events out, plus the hub-consumed pair
    /// (one audit line per turn; one WeCom push when nobody watches).
    fn terminal_settle_tick(&mut self, now: u64) {
        // Terminal Mirror first (2026-11-20): drain every pane's busy
        // markers into the mirror and frame the transitions — the running
        // state the phone sees and an interrupt's feedback ride on these.
        let pane_ids: Vec<String> = self.pane_taps.keys().cloned().collect();
        for pane_id in pane_ids {
            let Some(tap) = self.pane_taps.get(&pane_id) else {
                continue;
            };
            for event in tap.take_busy_events() {
                let frame = match event {
                    terminal_panel::BusyEvent::CommandStart(text) => {
                        let clean = remote_terminal::strip_injection(&text);
                        let command = if clean.is_empty() { None } else { Some(clean) };
                        self.panes.busy_start(&pane_id, command, now)
                    }
                    terminal_panel::BusyEvent::PromptReturn(exit) => {
                        self.panes.busy_end(&pane_id, exit)
                    }
                };
                if let Some(frame) = frame {
                    self.terminal_send(vec![frame]);
                }
            }
        }

        let running: Vec<String> = self
            .terminal_handles
            .keys()
            .filter(|s| self.terminals.turn_running(s))
            .cloned()
            .collect();
        for session_id in running {
            let (exit, raw) = match self.terminal_handles.get(&session_id) {
                Some(tap) => match tap.exit_code() {
                    Some(exit) => (exit, tap.take_output()),
                    None => continue,
                },
                None => continue,
            };
            let Some((settled, frames)) = self
                .terminals
                .settle(&session_id, exit as i64, remote_terminal::turn_tail(&raw), now)
            else {
                continue;
            };
            self.terminal_send(frames);
            let command: String = settled.command.chars().take(120).collect();
            let line = format!(
                "session={} cmd={} exit={} dur={}ms",
                session_id, command, settled.exit_code, settled.duration_ms
            );
            let mut hub_frames = vec![
                serde_json::json!({
                    "v": 1, "type": "audit", "line": line,
                })
                .to_string(),
            ];
            if self.terminal_subs == 0 {
                hub_frames.push(
                    serde_json::json!({
                        "v": 1, "type": "push",
                        "title": t!("terminal.pushTitle"),
                        "body": format!(
                            "{} → exit {} ({:.1}s)",
                            command,
                            settled.exit_code,
                            settled.duration_ms as f64 / 1000.0
                        ),
                    })
                    .to_string(),
                );
            }
            self.terminal_send(hub_frames);
        }

        // A dead pane reports through its tap, not the view: the view's exit
        // callback only fires on render, and a HIDDEN dock never renders — a
        // shell exiting there (`exit`, kill) would hang a running turn
        // forever. EOF on the tap's reader means a dead shell, so sweep the
        // taps every tick: settle like a pane death, then ask the workbench
        // to close the pane view itself.
        let dead: Vec<String> = self
            .terminal_handles
            .iter()
            .filter(|(_, tap)| tap.is_closed())
            .map(|(s, _)| s.clone())
            .collect();
        for session_id in dead {
            self.terminal_handles.remove(&session_id);
            let frames = self.terminals.pane_gone(&session_id);
            self.terminal_send(frames);
            if let Some(tab) = self.tab_for_session(&session_id) {
                let _ = self.ev_tx.send(RuntimeEvent::TerminalClosePane { tab });
            }
        }

        // The mirror's twin sweep: a dead pane leaves the mirror here too
        // (the workbench's inventory diff reports the same — idempotent).
        let dead_panes: Vec<String> = self
            .pane_taps
            .iter()
            .filter(|(_, tap)| tap.is_closed())
            .map(|(pane, _)| pane.clone())
            .collect();
        for pane_id in dead_panes {
            self.pane_taps.remove(&pane_id);
            if let Some(frame) = self.panes.gone(&pane_id) {
                self.terminal_send(vec![frame]);
            }
        }
    }

    // ---- usage statistics (config page "usage" / "usagePlatform") ----

    /// The loads a freshly-mounted Usage page runs: the capability probe
    /// once (`/settings/all` — the TS config entry list's load, whose
    /// snapshot seeds the local tab) plus the active tab's own section read.
    /// No-op before a hub is dialable (the TS `if (!client) return` guard).
    fn spawn_usage_loads(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        if self.usage.supported.is_none() {
            self.usage.loading = true;
            let hub = self.settings_client();
            let tx = self.loop_tx.clone();
            tokio::spawn(async move {
                let result = hub.settings_all().await;
                let _ = tx.send(LoopEvent::UsageAll(result));
            });
        }
        self.spawn_usage_section(None);
    }

    /// One usage section read (TS `loadConfigSection("usage"` |
    /// `"usagePlatform")`). The range rides the QUERY — an upstream control,
    /// not a client-side filter — and the ask is recorded BEFORE the await:
    /// the stale-response guard below compares answers against the newest
    /// ask, so a read that lands first must not overwrite the record of one
    /// still in flight.
    fn spawn_usage_section(&mut self, range: Option<String>) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let requested = range.unwrap_or_else(|| "7d".to_string());
        let platform = self.usage.tab == UsageTab::Platform;
        if platform {
            self.usage.platform_range = requested.clone();
        } else {
            self.usage.local_range = requested.clone();
        }
        self.usage.loading = true;
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = if platform {
                hub.settings_usage_platform(&requested).await
            } else {
                hub.settings_usage(&requested).await
            };
            let _ = tx.send(LoopEvent::UsageSection {
                platform,
                requested,
                result,
            });
        });
    }

    /// The probe settled (TS loadConfigAll): 404 marks an OLDER hub — the
    /// whole-page capability card; the snapshot's usage section seeds the
    /// local tab (the entry-list behavior — a section screen opening
    /// straight after needs no second request for it).
    fn on_usage_all(&mut self, result: Result<SettingsAll, SettingsApiError>) {
        self.usage.loading = false;
        match result {
            Ok(all) => {
                self.usage.supported = Some(true);
                if let Some(u) = all.usage {
                    self.usage.local_range = u.range.as_str().to_string();
                    self.usage.local = Some(u);
                }
            }
            Err(SettingsApiError::Http { status: 404, .. }) => {
                // Bridge < 0.47.0: the "hub too old" card (the whole page).
                self.usage.supported = Some(false);
            }
            Err(_) => {
                // A real failure lands in TS `configError`, which the usage
                // page does not render (its frame shows loading/empty
                // states); the verdict stays unknown so a later probe can
                // still run (the TS probe only runs while the value is null).
            }
        }
    }

    /// One section read settled (the loadConfigSection arms): the
    /// stale-range guard drops answers nobody asked for anymore; a platform
    /// 404 retires the PLATFORM TAB alone (the route verdict belongs to
    /// /settings/all); a local 404 flips the shared verdict (the TS shared
    /// catch).
    fn on_usage_section(
        &mut self,
        platform: bool,
        requested: String,
        result: Result<Value, SettingsApiError>,
    ) {
        self.usage.loading = false;
        let current = if platform {
            self.usage.platform_range.clone()
        } else {
            self.usage.local_range.clone()
        };
        match result {
            Ok(payload) => {
                // The routes wrap the payload (`{ok, usage}` /
                // `{ok, platformUsage}`). Storing the whole response would
                // make every `usage.available` read wrong and the screen
                // would show its empty state forever.
                let key = if platform { "platformUsage" } else { "usage" };
                let body = payload.get(key).cloned();
                let answered = body
                    .as_ref()
                    .and_then(|b| b.get("range"))
                    .and_then(Value::as_str)
                    .unwrap_or(&requested)
                    .to_string();
                // Stale-response guard: the range pills fire a fresh read per
                // tap and nothing serializes them — drop any answer that no
                // longer matches the newest ask (configSlice.ts).
                if answered != current {
                    return;
                }
                match body {
                    Some(b) => {
                        if platform {
                            match serde_json::from_value::<SettingsPlatformUsage>(b) {
                                Ok(u) => {
                                    self.usage.platform = Some(u);
                                    self.usage.platform_error = None;
                                }
                                // The TS page casts the payload untyped, so
                                // this state has no TS shape; surface it
                                // instead of hiding a silently-wrong page.
                                Err(e) => {
                                    self.usage.platform_error =
                                        Some(format!("invalid platform usage payload: {e}"))
                                }
                            }
                        } else {
                            // Permissive-wire doctrine: an undecodable answer
                            // keeps the last snapshot, never fails the page.
                            if let Ok(u) = serde_json::from_value::<SettingsUsage>(b) {
                                self.usage.local_range = u.range.as_str().to_string();
                                self.usage.local = Some(u);
                            }
                        }
                    }
                    None => {
                        // TS `payload.usage ?? null` clears the section.
                        if platform {
                            self.usage.platform = None;
                        } else {
                            self.usage.local = None;
                        }
                    }
                }
            }
            Err(SettingsApiError::Http { status: 404, .. }) if platform => {
                // The bridge predates the platform route — NOT the global
                // verdict (that belongs to /settings/all): only the platform
                // tab shows its upgrade note.
                self.usage.platform_supported = false;
            }
            Err(SettingsApiError::Http { status: 404, .. }) => {
                self.usage.supported = Some(false);
            }
            Err(_) => {
                // TS configError — not rendered by this page (same as the
                // probe's real-failure arm above).
            }
        }
    }

    // ---- plan quota (config page "quota") ----

    /// The /settings/all snapshot read (TS `loadConfigAll`): the capability
    /// verdict plus the reset-card eligibility — the provider ids that COULD
    /// own cards, and whether the credential store was readable at all. A
    /// 404 marks an OLDER hub; the page explains instead of erroring.
    fn spawn_quota_settings_all(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        self.quota.loading = true;
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.settings_all().await;
            let _ = tx.send(LoopEvent::QuotaSettingsAll(result));
        });
    }

    fn on_quota_settings_all(&mut self, result: Result<SettingsAll, SettingsApiError>) {
        self.quota.loading = false;
        match result {
            Ok(all) => {
                self.quota.supported = Some(true);
                // The hub reports the coding-plan provider ids that COULD
                // own cards, not the ones this account actually has, so a
                // picker is the norm. `credentials: false` means the store
                // could not be decrypted — a different (and non-fatal)
                // state from having no plan at all.
                self.quota.eligible = all.reset_cards.providers;
                self.quota.credentials = all.reset_cards.credentials;
                self.quota.error = None;
            }
            Err(SettingsApiError::Http { status: 404, .. }) => {
                self.quota.supported = Some(false);
            }
            Err(e) => {
                self.quota.error = Some(e.to_string());
            }
        }
    }

    /// The quota read (TS `refreshUsageStats`): standard `quota/status`
    /// (pools + meters) over an open ACP connection whose agent declared
    /// `capabilities.quota`; the hub REST `/api/quota` combined payload only
    /// for a view with no such connection. Pull-only — failures land in
    /// `quota_unavailable` (hide data, retry later), never in a toast; a
    /// failed `quota/status` does NOT fall back to REST.
    ///
    /// The status bar's dock line rides along: it is the same account quota
    /// in one line, so a read that repaints the drawer or page (a manual
    /// refresh, a spent reset card) must not leave the resident line stale.
    /// The two are separate hub endpoints with separate caches, so the dock
    /// needs its own request — `spawn_quota_dock` dedupes an in-flight one.
    fn spawn_quota_usage(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        self.spawn_quota_dock();
        if let Some(conn) = self.quota_connection() {
            let tx = self.loop_tx.clone();
            tokio::spawn(async move {
                let result = match conn.request("quota/status", json!({})).await {
                    // The standard alone: the pools ARE the snapshot.
                    Ok(value) => Ok(QuotaUsageSnapshot {
                        pools: Some(protocol::quota::parse_quota_status(&value)),
                        usage: None,
                    }),
                    Err(e) => Err(SettingsApiError::Unexpected(e.to_string())),
                };
                let _ = tx.send(LoopEvent::QuotaUsage { result });
            });
            return;
        }
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            // parseUsageStats: a 2xx body that does not fit the combined
            // shape reads as no data — NOT as a failed fetch.
            let result = match hub.quota().await {
                Ok(v) => Ok(QuotaUsageSnapshot {
                    pools: None,
                    usage: serde_json::from_value::<AccountUsageStats>(v).ok(),
                }),
                Err(e) => Err(e),
            };
            let _ = tx.send(LoopEvent::QuotaUsage { result });
        });
    }

    /// The open ACP connection that declared `capabilities.quota` — the
    /// active tab's first, else any open tab's; `None` leaves the read on
    /// the hub REST fallback.
    fn quota_connection(&self) -> Option<AcpConnection> {
        let usable = |t: &Tab| {
            t.quota_capable && t.conn.as_ref().is_some_and(|c| c.is_open())
        };
        self.active_tab
            .and_then(|id| self.tab(id))
            .filter(|t| usable(t))
            .and_then(|t| t.conn.clone())
            .or_else(|| {
                self.tabs
                    .iter()
                    .find(|t| usable(t))
                    .and_then(|t| t.conn.clone())
            })
    }

    fn on_quota_usage(
        &mut self,
        result: Result<QuotaUsageSnapshot, SettingsApiError>,
        now: u64,
    ) {
        match result {
            Ok(snapshot) => {
                self.quota.pools = snapshot.pools;
                self.quota.usage = snapshot.usage;
                self.quota.quota_unavailable = false;
                // TS `Date.now()` rides the successful set() only; a failed
                // refresh keeps the old stamp.
                self.quota.usage_stats_at = Some(now);
            }
            Err(_) => {
                self.quota.pools = None;
                self.quota.usage = None;
                self.quota.quota_unavailable = true;
            }
        }
    }

    /// The title-bar quota dock line (TS `refreshQuotaDock`, ADR-0021):
    /// pulled when the hub first answers, at every turn end (usage moved —
    /// the bridge force-refreshes its cache exactly then, so the read is
    /// cheap), and alongside every quota usage read (`spawn_quota_usage`).
    /// Failures stay silent and sticky.
    fn spawn_quota_dock(&mut self) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        if self.quota_dock_loading {
            return;
        }
        self.quota_dock_loading = true;
        let gen = self.quota_dock_gen;
        let hub = self.hub_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.quota_dock().await;
            let _ = tx.send(LoopEvent::QuotaDock { gen, result });
        });
    }

    /// Sticky-on-failure: a transient hub hiccup must not blank the resident
    /// line; only a successful `None` (no quota data) clears it. A result
    /// from the PREVIOUS lifecycle (a hub switch raced the read) drops
    /// whole — it must neither paint the old hub's line nor disturb the new
    /// lifecycle's in-flight bookkeeping.
    fn on_quota_dock(&mut self, gen: u64, result: Result<Option<String>, HubApiError>) {
        if gen != self.quota_dock_gen {
            return;
        }
        self.quota_dock_loading = false;
        if let Ok(line) = result {
            self.quota_dock = line;
        }
    }

    /// Persist one session's readouts after its turn settled (batch T — the
    /// first-open seed source, the TS `writeSessionCache` readout half). A
    /// failed write logs and keeps the in-memory map; the next settle
    /// retries.
    fn record_readouts(&mut self, session_id: &str) {
        let readout = self
            .tabs
            .iter()
            .find(|t| t.core.active_session_id.as_deref() == Some(session_id))
            .map(|t| SessionReadout {
                usage: t.core.usage,
                cache_hit: t.core.cache_hit,
                turn_stats: t.core.turn_stats,
            });
        let Some(readout) = readout else {
            return;
        };
        self.readouts.record(session_id, readout);
        if let Err(e) = self.readouts.save(&readouts_path()) {
            traceln!("[driver] readout store write failed: {e}");
        }
    }

    /// One provider's card inventory (TS `loadResetCards`). The previous
    /// provider's cards drop NOW, not when the read lands: while it is in
    /// flight the screen must not show provider A's cards under a nonce
    /// minted for another plan — and a failed read must not keep them.
    fn spawn_quota_cards(&mut self, provider_id: String) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        self.quota.busy = true;
        self.quota.provider_id = Some(provider_id.clone());
        self.quota.cards = None;
        self.quota.nonce = None;
        self.quota.idempotency_key = None;
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.reset_card_status(&provider_id).await;
            let _ = tx.send(LoopEvent::QuotaCards { provider_id, result });
        });
    }

    fn on_quota_cards(
        &mut self,
        provider_id: String,
        result: Result<ResetCardStatus, SettingsApiError>,
    ) {
        // Stale-read guard (configSlice): the picker fires a read per tap,
        // and the SLOWER one must not land its nonce under a provider the
        // user has already moved past — a spend would pair the two and the
        // route answers 409, reading as a broken button.
        if self.quota.provider_id.as_deref() != Some(provider_id.as_str()) {
            return;
        }
        self.quota.busy = false;
        match result {
            Ok(status) => {
                self.quota.nonce = Some(status.reset_cards.nonce.clone());
                self.quota.cards = Some(status.reset_cards);
                // Minted HERE, with the nonce it belongs to, so a spend's
                // every retry sends the same key (a fresh key per attempt
                // defeats the backend's dedupe and can burn a second card).
                self.quota.idempotency_key = Some(new_idempotency_key());
                // The unread-badge clear (QuotaPage's mount effect): purely
                // cosmetic, then the reload clears the flag; a failure is
                // not worth a toast.
                if self.quota.open
                    && self
                        .quota
                        .cards
                        .as_ref()
                        .is_some_and(|c| c.has_unread_history)
                {
                    self.spawn_quota_history_read(provider_id);
                }
            }
            Err(e) => {
                self.notice_failed(&e, true);
            }
        }
    }

    fn spawn_quota_history_read(&mut self, provider_id: String) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub.mark_reset_history_read(&provider_id).await.map(|_| ());
            let _ = tx.send(LoopEvent::QuotaHistoryRead { provider_id, result });
        });
    }

    /// The badge clear reloads the inventory (TS `markResetHistoryRead`) —
    /// that reload also issues the next nonce.
    fn on_quota_history_read(&mut self, provider_id: String, result: Result<(), SettingsApiError>) {
        if result.is_ok() {
            self.spawn_quota_cards(provider_id);
        }
    }

    /// The spend (TS `spendResetCard`). The provider + nonce were captured
    /// at the confirmation; the driver re-checks the provider (a switch
    /// since would pair the nonce with another plan's inventory) and keeps
    /// one spend in flight at a time.
    fn spawn_quota_spend(&mut self, provider_id: String, nonce: String, reset_type: ResetCardType) {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Connected | Phase::Reconnecting
        ) {
            return;
        }
        self.quota.busy = true;
        // The key minted WITH this nonce, NOT a fresh one: the backend keys
        // the spend on it, so a retry (the 502/504 the bridge answers when a
        // spend may already have been carried out) gets the same outcome.
        let idempotency_key = self
            .quota
            .idempotency_key
            .clone()
            .unwrap_or_else(new_idempotency_key);
        let hub = self.settings_client();
        let tx = self.loop_tx.clone();
        tokio::spawn(async move {
            let result = hub
                .spend_reset_card(SpendResetCard {
                    provider_id,
                    reset_type,
                    nonce,
                    idempotency_key,
                })
                .await;
            let _ = tx.send(LoopEvent::QuotaSpent { result });
        });
    }

    fn on_quota_spent(&mut self, result: Result<Value, SettingsApiError>) {
        self.quota.busy = false;
        let provider_id = self.quota.provider_id.clone();
        match result {
            Ok(res) => {
                let used = res.get("used").and_then(Value::as_bool) != Some(false);
                if used {
                    self.notice_saved(NOTICE_RESET_SPENT);
                } else {
                    self.post_notice(NoticeKind::Error, NOTICE_RESET_SPEND_FAILED, None);
                }
                // Refresh both surfaces: the card list (one fewer card — and
                // the next nonce) and the quota (the window it cleared). A
                // spend that shows no result reads as a failure even when it
                // worked.
                if let Some(provider_id) = provider_id {
                    self.spawn_quota_cards(provider_id);
                }
                self.spawn_quota_usage();
            }
            Err(SettingsApiError::Http { status: 409, .. }) => {
                // 409 = the nonce is no longer the one the server issued (a
                // newer status read replaced it). Re-read to mint a fresh
                // one and say so: without this the button looks broken. The
                // route burns a nonce only AFTER the spend settles, so a
                // mid-request failure is NOT a 409 — that retry path keeps
                // its key.
                if let Some(provider_id) = provider_id {
                    self.spawn_quota_cards(provider_id);
                }
                self.post_notice(NoticeKind::Error, NOTICE_RESET_STALE, None);
            }
            Err(e) => {
                self.notice_failed(&e, false);
            }
        }
    }

    // ---- tick ----

    fn tick(&mut self, now: u64) {
        // Liveness probes to spawn after the loop: the spawn reads
        // `self.loop_tx`, so the candidates (and their connections) are
        // collected under the tabs borrow first.
        let mut probes: Vec<(u64, AcpConnection)> = Vec::new();
        // Session-level notices (`notice` updates) batched with the turn's
        // updates: they are not transcript content, so each goes up as a
        // toast once its batch applies — at its severity. An error in the
        // ACTIVE tab also becomes that tab's standing banner: a 10s window
        // is still gone before a user who looked away comes back.
        let mut notices: Vec<(String, protocol::toast::ToastLevel, u64)> = Vec::new();
        for tab in &mut self.tabs {
            tab.core.flush_update_batch(now);
            tab.core.flush_late_page(now);
            tab.core.poll_earlier_window(now);
            notices.extend(
                tab.core
                    .take_notices()
                    .iter()
                    .map(|n| (notice_text(n), toast_level_of(&n.severity), tab.id)),
            );
            // A force-send's cancelled turn that never settled: release the
            // queue here rather than leaving the button permanently inert.
            tab.core.poll_force_send_stall(now);
            // A failed session/resume retries on the live socket after its
            // delay. A session the store has since switched away from (or a
            // tab no longer Connected) drops the schedule — the reconnect's
            // auto-attach owns the catch-up there.
            if let Some((req, at)) = tab.load_retry.clone() {
                if now >= at {
                    tab.load_retry = None;
                    if tab.state == TabPhase::Connected
                        && tab.core.active_session_id.as_deref() == Some(req.session_id.as_str())
                    {
                        traceln!(
                            "[driver] tab {} retrying session/resume for {}",
                            tab.id,
                            req.session_id
                        );
                        tab.core.load_session_as(&req.session_id, req.intent);
                    }
                }
            }
            // Liveness probe arming: only a Connected tab with a live-silent
            // window and no probe in flight. The ping itself rides the tab's
            // own connection (see the spawn below).
            if tab.state == TabPhase::Connected
                && !tab.probe_in_flight
                && tab.conn.is_some()
                && now.saturating_sub(tab.last_wire_activity) > TAB_PROBE_AFTER_MS
            {
                tab.probe_in_flight = true;
                traceln!(
                    "[driver] tab {} silent {}ms; probing",
                    tab.id,
                    now.saturating_sub(tab.last_wire_activity)
                );
                probes.push((tab.id, tab.conn.clone().expect("conn checked above")));
            }
        }
        for (tab_id, conn) in probes {
            let tx = self.loop_tx.clone();
            tokio::spawn(async move {
                let alive = match tokio::time::timeout(
                    std::time::Duration::from_millis(TAB_PROBE_TIMEOUT_MS),
                    conn.request("_zcode/ping", serde_json::json!({})),
                )
                .await
                {
                    // Any settle proves the round-trip — the V2 face answers
                    // `_zcode/ping` with an empty object at once (reconnect.rs
                    // probe_alive semantics). A locally-refused send, or
                    // silence past the budget, means the socket is a zombie.
                    Ok(Ok(_)) => true,
                    Ok(Err(e)) => e.0 != "connection not open",
                    Err(_) => false,
                };
                let _ = tx.send(LoopEvent::ProbeResult { tab: tab_id, alive });
            });
        }
        for (text, level, tab_id) in notices {
            if level == protocol::toast::ToastLevel::Error && self.active_tab == Some(tab_id) {
                if let Some(t) = self.tab_mut(tab_id) {
                    let session_id = t.core.active_session_id.clone().unwrap_or_default();
                    t.notice = Some(TabNotice {
                        session_id,
                        reason: text.clone(),
                        text: Some(text.clone()),
                    });
                }
            }
            self.toast.notify_level(now, &text, level);
        }
        // Remote Terminal (ADR-0011): dial the control link when dark, and
        // settle running turns whose OSC 641 marker fired.
        if self.terminal_wire.is_none() {
            self.spawn_terminal_control(now);
        }
        self.terminal_settle_tick(now);
        // Toast auto-clear (the notify timer's body).
        self.toast.expire(now);
        // The hub-upgrade note's 5s timer (TS SidePanel's effect).
        if self.hub_upgrade_note.is_some() && now >= self.hub_upgrade_note_until {
            self.hub_upgrade_note = None;
        }
        // A Saved notice's 3s window (ADR-0014 §2): the deadline names its
        // notice, so a replaced banner survives its predecessor's timer.
        if let Some((id, at)) = self.notice_deadline {
            if now >= at
                && self
                    .config_notice
                    .as_ref()
                    .is_some_and(|n| n.id == id && n.kind == NoticeKind::Saved)
            {
                self.config_notice = None;
                self.notice_deadline = None;
            }
        }
        // The status bar's quota dock line keeps itself fresh while the app
        // sits idle: turn-end refreshes only cover usage movement, so without
        // this poll an idle session's quota never moved (Martty's TUI dock
        // gets the same 60s refresher from the bridge). `spawn_quota_dock`
        // no-ops outside the hub-reachable phases and dedupes an in-flight
        // read; the cadence advances regardless so a reconnect can't
        // hot-loop the hub.
        if now >= self.next_quota_dock_poll_at {
            self.next_quota_dock_poll_at = now + QUOTA_DOCK_POLL_MS;
            self.spawn_quota_dock();
        }
        // The System Status page's 5s poll (TS `setInterval(loadSystemStats,
        // POLL_MS)`) — live only while the page is open.
        if self.system.open && now >= self.system.next_poll_at {
            self.spawn_system_stats(now);
        }
        // The App Update progress poll (TS AppUpdatePage's 2s interval —
        // live while the install flies). Wider than TS's `busy`-derived
        // interval on purpose: the POST itself can block for the whole
        // download, so the poll also runs while it is in flight, and a page
        // re-opened mid-download resumes polling instead of showing a
        // frozen verdict.
        let au = &self.sections[ConfigPageKind::AppUpdate.index()];
        let au_flying = au.open
            && (au.busy
                || au.install
                    .as_ref()
                    .and_then(|i| i.get("stage"))
                    .and_then(|s| s.as_str())
                    .is_some_and(|s| s == "downloading" || s == "installing"));
        if au_flying && now >= self.next_app_update_poll_at {
            self.next_app_update_poll_at = now + APP_UPDATE_POLL_MS;
            self.spawn_app_update_poll();
        }
        // The Workflows page's adaptive overview poll (TS WorkflowsPage
        // 5s-live / 30s-idle): a journal row can be terminal-and-wrong, so
        // the poll is NOT gated on "something already looks live".
        if self.workflows.open && now >= self.workflows.next_poll_at {
            self.spawn_workflow_overview(now);
        }
        // The gate probe's retry rule (batch M's seed generalized to TS
        // ZCodeConfigScreen's `instanceId` effect dep): the gated config
        // entry and the session manage row need the verdict to render at
        // all, so while it is unknown a CHANGE of the active instance
        // re-probes — the first live instance included (`gate_probe_instance`
        // starts None). A probe that failed for THIS instance is not
        // hammered on a timer; the next config-dock / workflows-page open
        // retries it.
        if self.workflows.gate.is_none()
            && matches!(
                self.phase,
                Phase::Discovering | Phase::Connected | Phase::Reconnecting
            )
            && self.active_instance_id() != self.workflows.gate_probe_instance
        {
            self.spawn_workflow_gate_probe();
        }
        // The third session-resolution ladder (TS ActiveRunsBlock): the
        // attached session's conversationRuns, polled 5s while the page
        // shows live rows — a run neither launch memory nor the bridge join
        // could place is still actionable if it flies in the CURRENT
        // session. Any dropped condition (page closed, a detail/run
        // sub-page replaces the overview where the block lives, zone
        // empty, no session) clears the map, and a pair switch drops it
        // FIRST so an in-flight answer from the old pair cannot land (TS's
        // epoch ref).
        let live_rows = self
            .workflows
            .overview
            .as_ref()
            .is_some_and(|o| !o.active_runs.is_empty());
        let session_pair = self.active_session_pair();
        match session_pair.filter(|_| {
            self.workflows.open
                && self.workflows.detail.is_none()
                && self.workflows.run.is_none()
                && live_rows
        }) {
            Some(pair) => {
                if self.workflows.session_runs_pair.as_ref() != Some(&pair) {
                    self.workflows.session_runs.clear();
                    self.workflows.session_runs_pair = Some(pair.clone());
                    self.workflows.next_session_runs_poll_at = 0;
                }
                if now >= self.workflows.next_session_runs_poll_at {
                    self.workflows.next_session_runs_poll_at = now + WORKFLOW_SESSION_RUNS_POLL_MS;
                    self.spawn_workflow_session_runs(pair);
                }
            }
            None => {
                if self.workflows.session_runs_pair.is_some() {
                    self.workflows.session_runs.clear();
                    self.workflows.session_runs_pair = None;
                }
            }
        }
        // One workflow's runs-history poll (TS WorkflowDetail's 5s tick,
        // `skipDetail` mode): armed only while its newest run flies — meta
        // is static between runs, so only history + summaries refresh.
        let detail_poll_due = self.workflows.detail.as_ref().is_some_and(|d| {
            !d.busy
                && d.runs
                    .as_ref()
                    .is_some_and(|runs| runs.iter().any(|r| crate::workflows_page::run_is_active(&r.status)))
                && now >= d.next_runs_poll_at
        });
        if detail_poll_due {
            if let Some(d) = self.workflows.detail.as_mut() {
                d.next_runs_poll_at = now + WORKFLOW_DETAIL_POLL_MS;
            }
            self.spawn_workflow_runs_load();
        }
        // The run view's 3s journal poll (TS WorkflowRunDetail): live while
        // the run is unsettled or its status is still unknown; two failed
        // ticks retire it (session_dead) and the read-only notice stays.
        let run_poll_due = self.workflows.run.as_ref().is_some_and(|r| {
            let active = !r.session_dead
                && r.summary
                    .as_ref()
                    .map(|s| s.status == "running" || s.status == "pending")
                    .unwrap_or(true);
            active && now >= r.next_poll_at && !r.events_busy
        });
        if run_poll_due {
            if let Some(r) = self.workflows.run.as_mut() {
                r.next_poll_at = now + WORKFLOW_RUN_POLL_MS;
            }
            self.spawn_workflow_run_reads(false);
        }
        // Reconnect due tabs (collected first — spawn_connect borrows self).
        let due: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| t.retry_at.map(|at| now >= at).unwrap_or(false))
            .map(|t| t.id)
            .collect();
        for id in due {
            traceln!("[driver] tab {id} reconnecting");
            self.spawn_connect(id);
        }
        if now >= self.next_discovery_at {
            let probe = self.discovery_probe
                || self.instances.is_empty()
                || self.phase == Phase::Reconnecting;
            self.next_discovery_at =
                now + if self.instances.is_empty() && self.phase == Phase::Connected {
                    NO_INSTANCE_RETRY_MS
                } else {
                    DISCOVERY_REFRESH_MS
                };
            self.spawn_discovery(probe);
        }
    }

    // ---- wire pump ----

    /// Sends a tab's outbox wire requests, shipping their results back
    /// through the loop channel. Wire shapes come from protocol's builders;
    /// the one envelope protocol exposes no helper for
    /// (`_zcode/session/load_earlier`) uses the exact field spellings of the
    /// TS store.
    fn pump_tab(&mut self, tab_id: u64) {
        // Take the outbox + connection first — the loop below borrows self
        // again for the channel clone.
        let wires = match self.tab_mut(tab_id) {
            Some(tab) if tab.state == TabPhase::Connected => {
                let conn = tab.conn.clone();
                let outbox = tab.core.take_wire();
                // Every prompt leaves the tab through this outbox: a resend
                // (manual, force-send, or the settle's auto-flush) retires
                // the standing notice the earlier rejection raised.
                tab.retire_notice(&outbox);
                match conn {
                    Some(conn) => (conn, outbox),
                    None => return,
                }
            }
            _ => return,
        };
        let (conn, outbox) = wires;
        let cwd = self.tab(tab_id).map(|t| t.cwd.clone()).unwrap_or_default();
        let queue_edit_seq = self.tab(tab_id).map(|t| t.queue_edit_seq).unwrap_or(0);
        for wire in outbox {
            let tx = self.loop_tx.clone();
            match wire {
                WireRequest::Load(req) => {
                    let conn = conn.clone();
                    let params =
                        session_resume_params(&req.session_id, &cwd, req.limit as u64, req.intent);
                    tokio::spawn(async move {
                        let res = conn.request("session/resume", params).await.map_err(|e| e.0);
                        let _ = tx.send(LoopEvent::LoadResult {
                            tab: tab_id,
                            req,
                            result: res,
                        });
                    });
                }
                WireRequest::LoadEarlier(req) => {
                    let conn = conn.clone();
                    let session_id = req.session_id.clone();
                    let params = load_earlier_params(&req);
                    tokio::spawn(async move {
                        let res = conn
                            .request("_zcode/session/load_earlier", params)
                            .await
                            .map_err(|e| e.0);
                        let _ = tx.send(LoopEvent::LoadEarlierResult {
                            tab: tab_id,
                            session_id,
                            result: res,
                        });
                    });
                }
                WireRequest::Prompt(req) => {
                    let conn = conn.clone();
                    // The envelope is SessionCore's: the content blocks plus
                    // the delivery hints the user asked for (`_meta.zcode`).
                    let params = req.params();
                    tokio::spawn(async move {
                        let res = conn.request("session/prompt", params).await;
                        let _ = tx.send(LoopEvent::PromptResult {
                            tab: tab_id,
                            req,
                            result: res,
                        });
                    });
                }
                WireRequest::CancelTurn { session_id } => {
                    conn.notify("session/cancel", json!({ "sessionId": session_id }));
                }
                WireRequest::SetConfig {
                    session_id,
                    config_id,
                    value,
                } => {
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        let res = conn
                            .request(
                                "session/set_config_option",
                                // ACP V2 types the value (see the builder).
                                set_config_params(&session_id, &config_id, &value),
                            )
                            .await
                            .map_err(|e| e.0);
                        let _ = tx.send(LoopEvent::SetConfigResult { tab: tab_id, result: res });
                    });
                }
                WireRequest::Rewind {
                    session_id,
                    cursor_id,
                } => {
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        let res = conn
                            .request(
                                "session/rewind",
                                json!({
                                    "sessionId": session_id,
                                    "cursorId": cursor_id,
                                }),
                            )
                            .await;
                        let _ = tx.send(LoopEvent::RewindResult {
                            tab: tab_id,
                            result: res,
                        });
                    });
                }
                // The server queue (ACP V2): a re-read, or a user command
                // carrying `sessionId` plus its own params.
                WireRequest::QueueGet { session_id } => {
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        let res = conn
                            .request("_zcode/queue/get", json!({ "sessionId": session_id }))
                            .await;
                        let _ = tx.send(LoopEvent::QueueResult {
                            tab: tab_id,
                            session_id,
                            result: res,
                            command: false,
                        });
                    });
                }
                WireRequest::TurnSummaries { session_id } => {
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        let res = conn
                            .request("_zcode/turn_summaries", json!({ "sessionId": session_id }))
                            .await
                            .map_err(|e| e.0);
                        let _ = tx.send(LoopEvent::TurnSummariesResult {
                            tab: tab_id,
                            session_id,
                            result: res,
                        });
                    });
                }
                WireRequest::QueueCommand {
                    session_id,
                    method,
                    mut params,
                } => {
                    let conn = conn.clone();
                    let queue_item_id = params
                        .get("queueItemId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let new_text = params
                        .get("newText")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    tokio::spawn(async move {
                        params["sessionId"] = json!(session_id);
                        let res = conn.request(&method, params).await;
                        if method == "_zcode/queue/lockEdit" {
                            let _ = tx.send(LoopEvent::QueueLockEditResult {
                                tab: tab_id,
                                seq: queue_edit_seq,
                                session_id,
                                queue_item_id,
                                result: res,
                            });
                        } else if method == "_zcode/queue/edit" {
                            let _ = tx.send(LoopEvent::QueueSaveEditResult {
                                tab: tab_id,
                                seq: queue_edit_seq,
                                session_id,
                                queue_item_id,
                                text: new_text,
                                result: res,
                            });
                        } else {
                            let _ = tx.send(LoopEvent::QueueResult {
                                tab: tab_id,
                                session_id,
                                result: res,
                                command: true,
                            });
                        }
                    });
                }
                WireRequest::CancelBackground {
                    session_id,
                    method,
                    mut params,
                    task,
                } => {
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        params["sessionId"] = json!(session_id);
                        let res = conn.request(method, params).await;
                        let _ = tx.send(LoopEvent::BackgroundCancelResult {
                            tab: tab_id,
                            task,
                            result: res,
                        });
                    });
                }
            }
        }
    }

    fn pump_all(&mut self) {
        let ids: Vec<u64> = self.tabs.iter().map(|t| t.id).collect();
        for id in ids {
            self.pump_tab(id);
        }
    }

    /// Batch H1 persistence sync (the TS `setQueue` → `savePending` seam):
    /// fold every tab's live queues into the persisted map — live queues
    /// overwrite, an attached session with no queue drops its entry, and
    /// sessions no tab holds keep their drafts until the next attach. Runs
    /// after every driver-loop turn; queue mutations only happen inside
    /// command/loop handlers, so one diff per turn catches them all, and a
    /// quit (which never drains queues) leaves the store current.
    fn sync_pending(&mut self) {
        let live: Vec<(Option<&str>, &HashMap<String, Vec<PromptDraft>>)> = self
            .tabs
            .iter()
            .map(|t| (t.core.active_session_id.as_deref(), &t.core.pending_prompts))
            .collect();
        if let Some(next) = merge_pending_queues(self.pending.snapshot(), &live) {
            if let Err(e) = self.pending.adopt(next) {
                traceln!("[driver] pending queue save failed: {e}");
            }
        }
    }

    // ---- event handling ----

    /// A tab's live socket died — an unexpected close, or the liveness probe
    /// answered silence. The pending asks died with the socket — their
    /// responders point into the void and would silently swallow taps;
    /// broadcast activity is equally untrustworthy now (appStore.ts
    /// "closed": clear permissions/elicitations/sessionStates). Back into
    /// the reconnect ladder. Only a live socket dying reconnects: a
    /// handshake failure fires Closed too but retries through
    /// ConnectResult, and the state guard is what keeps a probe failure
    /// and the socket's own close from both tearing the tab down.
    fn socket_lost(&mut self, tab: u64, now: u64) {
        let Some(t) = self.tab_mut(tab) else {
            return;
        };
        if t.state != TabPhase::Connected {
            return;
        }
        // Kill the socket itself, not just the tab's bookkeeping. The
        // Closed arm arrives with it already dead, but a probe verdict
        // reaches this method with a zombie still open: left alone it
        // lingers until TCP gives up on the probe's unanswered ping
        // (minutes), then fires a second Closed that carries no connection
        // identity and — the tab being Connected again by then — tears the
        // healthy replacement down. It also pins its pending requests in
        // memory and, on a false-negative verdict (a live-but-slow socket),
        // would leave two connections pushing one tab. Closing now settles
        // all three; closed-by-us keeps the corpse's own pump from emitting
        // another Closed (acp_client.rs pump). Mobile's probeAlive does the
        // same (`acp?.close()`).
        if let Some(conn) = t.conn.clone() {
            conn.close();
        }
        traceln!("[driver] tab {tab} socket closed; reconnecting");
        let delay = reconnect_delay_ms(t.reconnect_attempts);
        t.reconnect_attempts += 1;
        t.state = TabPhase::Reconnecting;
        t.retry_at = Some(now + delay);
        t.core.conn_open = false;
        t.probe_in_flight = false;
        // The reconnect's auto-attach re-loads the session; a pending load
        // retry here would double it (the retry budget itself persists —
        // it resets on the next successful connect).
        t.load_retry = None;
        // Drop any open change-detail modal: its in-flight RPC died with the
        // socket, and keeping `applying: true` would trap the user.
        t.change_detail = None;
        t.change_detail_seq = t.change_detail_seq.wrapping_add(1);
        // Same for an in-place queue edit or held-queue choice: the reconnect
        // replay + fresh queue view will rebuild truth (and release any orphan
        // edit lock we left behind upstream).
        t.queue_editing = None;
        t.queue_edit_seq = t.queue_edit_seq.wrapping_add(1);
        t.orphan_releases_sent.clear();
        t.held_choice = None;
    }

    fn handle_loop_event(&mut self, ev: LoopEvent, now: u64) {
        // Session switches also arrive as events (session/new, load results)
        // — keep the files browser honest about its owner here too.
        self.files_reconcile();
        // Every inbound wire frame lands here as a tab-tagged event: stamp
        // the freshness the liveness probe reads (a streaming turn keeps its
        // tab probe-free; an idle tab asks the pipe directly).
        if let Some(tab) = loop_event_tab(&ev) {
            if let Some(t) = self.tab_mut(tab) {
                t.last_wire_activity = now;
            }
        }
        match ev {
            LoopEvent::ConnHandle { tab, conn } => {
                if self.tab(tab).is_some() && !self.closing.contains(&tab) {
                    if let Some(t) = self.tab_mut(tab) {
                        t.conn = Some(conn);
                    }
                } else {
                    // Tab gone (closed while the handshake raced) — drop it.
                    conn.close();
                }
            }
            LoopEvent::ConnectResult { tab, result } => {
                self.on_connect_result(tab, result, now);
            }
            LoopEvent::TabReincubated { tab, result } => match result {
                Ok(created) => {
                    // Re-point and reconnect: the tab keeps its target
                    // session (the attach replays it over the new bridge).
                    // The same id back (a re-registering bridge) reconnects
                    // just the same — only without the toast.
                    let outcome = self.tab_mut(tab).map(|t| {
                        let was = t.instance_id.clone();
                        t.instance_id = created.id.clone();
                        t.reconnect_attempts = 0;
                        t.retry_at = None;
                        was != created.id
                    });
                    if outcome.is_some() {
                        if outcome == Some(true) {
                            self.toast.notify(now, "backend restarted — resuming the session");
                            traceln!(
                                "[driver] tab {tab} re-pointed at instance {} (reused: {})",
                                created.id,
                                created.reused
                            );
                        }
                        self.spawn_connect(tab);
                    }
                }
                Err(e) if e.session_closed() => {
                    // The hub's remote-close tombstone refused the ladder's
                    // auto resume: this session was closed from another
                    // surface and the broadcast missed us (or raced the
                    // ladder). Retire exactly like the broadcast path — tab,
                    // row, tombstone — instead of parking in Failed, which
                    // the user would have to dismiss for a close they made
                    // elsewhere.
                    let holder = self.tab(tab).and_then(|t| {
                        let sid = t
                            .core
                            .active_session_id
                            .clone()
                            .or_else(|| t.target.clone());
                        Some((t.instance_id.clone(), sid?))
                    });
                    if let Some((instance_id, sid)) = holder {
                        traceln!(
                            "[driver] tab {tab}: auto resume refused (session closed) — retiring {sid}"
                        );
                        self.retire_closed_session(&instance_id, &sid, now);
                    } else if let Some(t) = self.tab_mut(tab) {
                        t.state = TabPhase::Failed(format!("backend restart failed: {e}"));
                    }
                }
                Err(e) => {
                    // The revival itself failed (unknown project, hub
                    // refusing): parking in Failed is more honest than an
                    // endless retry ladder against a dead id.
                    traceln!("[driver] tab {tab} re-incubation failed: {e}");
                    if let Some(t) = self.tab_mut(tab) {
                        t.state = TabPhase::Failed(format!("backend restart failed: {e}"));
                    }
                }
            },
            LoopEvent::Closed { tab } => {
                if self.closing.remove(&tab) {
                    return; // we closed it — expected
                }
                if self.tab(tab).is_none() {
                    return;
                }
                self.socket_lost(tab, now);
            }
            LoopEvent::ProbeResult { tab, alive } => {
                let Some(t) = self.tab_mut(tab) else {
                    return;
                };
                t.probe_in_flight = false;
                if !alive {
                    self.socket_lost(tab, now);
                }
            }
            LoopEvent::Update {
                tab,
                session_id,
                update,
                meta,
            } => {
                if let Some(t) = self.tab_mut(tab) {
                    t.core.on_update(now, &session_id, update, meta);
                }
            }
            LoopEvent::StateUpdate {
                tab,
                session_id,
                running,
                turn,
            } => {
                if let Some(t) = self.tab_mut(tab) {
                    t.core.on_state_update(now, &session_id, running, turn.as_ref());
                    // A real new turn (started from here or another client)
                    // retires the previous failure banner for this session.
                    if running && turn.as_ref().is_none_or(|info| info.loading.is_none()) {
                        if t.notice
                            .as_ref()
                            .is_some_and(|n| n.session_id == session_id)
                        {
                            t.notice = None;
                        }
                    }
                }
                // A failed turn's idle snapshot names why. The core hands the
                // reason out once per failure (a re-attach replays the same
                // snapshot): the ACTIVE tab gets the standing banner a
                // rejected prompt gets, plus the toast; a tab the user is
                // not looking at gets the toast alone.
                if !running {
                    let failed = self
                        .tab_mut(tab)
                        .and_then(|t| t.core.take_turn_error(&session_id));
                    if let Some(reason) = failed {
                        let text = crate::i18n::fill(
                            &rust_i18n::t!("notice.turnFailed"),
                            &[("reason", reason.as_str())],
                        );
                        if self.active_tab == Some(tab) {
                            if let Some(t) = self.tab_mut(tab) {
                                t.notice = Some(TabNotice {
                                    session_id: session_id.clone(),
                                    reason,
                                    text: Some(text.clone()),
                                });
                            }
                        }
                        self.toast
                            .notify_level(now, &text, protocol::toast::ToastLevel::Error);
                    }
                }
                // A subagent child's own snapshot is its phase, not a turn
                // of the tab's session: no refresh, no readout record.
                let child = self
                    .tab(tab)
                    .is_some_and(|t| t.core.child_parent(&session_id).is_some());
                // Turn end = quota refresh point (the bridge force-refreshes
                // its dock cache at the same moment).
                if !running && !child {
                    self.spawn_quota_dock();
                    // And the readout persistence point (batch T): the
                    // usage/cache/tps this snapshot folded become the next
                    // first-open seed for this session.
                    self.record_readouts(&session_id);
                }
            }
            LoopEvent::BackgroundCancelResult { tab, task, result } => {
                self.background_cancel_settled(tab, &task, &result, now);
            }
            // Upstream's prompt queue moved: the stored view is the tray's
            // and the outbox's (a routing change can free a parked draft).
            LoopEvent::QueueChanged {
                tab,
                session_id,
                view,
            } => {
                if let Some(t) = self.tab_mut(tab) {
                    t.core.on_queue_view(now, &session_id, &view);
                }
                self.after_queue_view_updated(tab, &session_id, true);
            }
            LoopEvent::QueueResult {
                tab,
                session_id,
                result,
                command,
            } => {
                let mut toast_text = None;
                let view_updated = result.is_ok();
                if let Some(t) = self.tab_mut(tab) {
                    match result {
                        Ok(value) => t.core.on_queue_result(now, &session_id, &value),
                        Err(e) => match t.core.on_queue_failed(&session_id, &e) {
                            // A dead link says nothing — the banner speaks.
                            QueueFailure::Transport => {}
                            // A re-read's refusal is background noise; a
                            // command's is an answer the user is waiting for.
                            // The reason is upstream's code when it named one,
                            // else the error's own wording.
                            QueueFailure::Refused(reason) if command => {
                                toast_text =
                                    queue_refusal_text(reason.as_deref().unwrap_or(&e.0));
                            }
                            QueueFailure::Refused(_) => {}
                        },
                    }
                }
                self.after_queue_view_updated(tab, &session_id, view_updated);
                if let Some(text) = toast_text {
                    self.toast.notify(now, &text);
                }
            }
            LoopEvent::QueueLockEditResult {
                tab,
                seq,
                session_id,
                queue_item_id,
                result,
            } => {
                let mut prefill = None;
                let mut toast_text = None;
                let editor_id = self.queue_editor_id.clone();
                let view_updated = result.is_ok();
                if let Some(t) = self.tab_mut(tab) {
                    match result {
                        Ok(value) => {
                            t.core.on_queue_result(now, &session_id, &value);
                            let noop = value.pointer("/ack/status").and_then(Value::as_str)
                                == Some("noop");
                            let matches = t.queue_editing.as_ref().is_some_and(|e| {
                                e.seq == seq
                                    && e.session_id == session_id
                                    && e.queue_item_id == queue_item_id
                            });
                            if matches {
                                if noop {
                                    t.queue_editing = None;
                                } else {
                                    let locked = t
                                        .core
                                        .server_queues
                                        .get(&session_id)
                                        .is_some_and(|v| {
                                            v.items.iter().any(|i| {
                                                i.queue_item_id == queue_item_id
                                                    && i.locked_by(&editor_id)
                                            })
                                        });
                                    if let Some(editing) = t.queue_editing.as_mut() {
                                        editing.phase = QueueEditPhase::Editing;
                                        editing.lock_seen |= locked;
                                        prefill = Some(PromptDraft {
                                            text: editing.original_text.clone(),
                                            images: Vec::new(),
                                        });
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            let matches = t.queue_editing.as_ref().is_some_and(|ed| {
                                ed.seq == seq
                                    && ed.session_id == session_id
                                    && ed.queue_item_id == queue_item_id
                            });
                            if matches {
                                t.queue_editing = None;
                            }
                            if let QueueFailure::Refused(reason) =
                                t.core.on_queue_failed(&session_id, &e)
                            {
                                if matches {
                                    toast_text =
                                        queue_refusal_text(reason.as_deref().unwrap_or(&e.0));
                                }
                            }
                        }
                    }
                }
                self.after_queue_view_updated(tab, &session_id, view_updated);
                if let Some(draft) = prefill {
                    let _ = self.ev_tx.send(RuntimeEvent::ComposerPrefill(draft));
                }
                if let Some(text) = toast_text {
                    self.toast.notify(now, &text);
                }
            }
            LoopEvent::QueueSaveEditResult {
                tab,
                seq,
                session_id,
                queue_item_id,
                text,
                result,
            } => {
                let mut prefill = None;
                let mut toast_text = None;
                let mut fallback_send = None;
                let view_updated = result.is_ok();
                if let Some(t) = self.tab_mut(tab) {
                    let matches = t.queue_editing.as_ref().is_some_and(|e| {
                        e.seq == seq
                            && e.session_id == session_id
                            && e.queue_item_id == queue_item_id
                    });
                    match result {
                        Ok(value) => {
                            t.core.on_queue_result(now, &session_id, &value);
                            let noop = value.pointer("/ack/status").and_then(Value::as_str)
                                == Some("noop");
                            if !matches {
                                // Cancelled while the save was in flight: a
                                // rewrite that did not land is still owed back
                                // to the composer.
                                if noop {
                                    prefill = Some(PromptDraft {
                                        text,
                                        images: Vec::new(),
                                    });
                                }
                            } else {
                                t.queue_editing = None;
                                if noop {
                                    fallback_send = Some(text);
                                }
                            }
                        }
                        Err(e) => {
                            let failure = t.core.on_queue_failed(&session_id, &e);
                            if !matches {
                                prefill = Some(PromptDraft {
                                    text,
                                    images: Vec::new(),
                                });
                            } else {
                                let reason = match &failure {
                                    QueueFailure::Refused(r) => r.as_deref(),
                                    QueueFailure::Transport => None,
                                };
                                let gone = matches!(
                                    reason,
                                    Some(
                                        "queue.itemMissing"
                                            | "guard.queueEditLockLost"
                                            | "guard.queueItemNotEditable"
                                    )
                                );
                                if gone {
                                    t.queue_editing = None;
                                    fallback_send = Some(text);
                                } else {
                                    if let Some(editing) = t.queue_editing.as_mut() {
                                        editing.phase = QueueEditPhase::Editing;
                                    }
                                    prefill = Some(PromptDraft {
                                        text,
                                        images: Vec::new(),
                                    });
                                    if let QueueFailure::Refused(r) = failure {
                                        toast_text =
                                            queue_refusal_text(r.as_deref().unwrap_or(&e.0));
                                    }
                                }
                            }
                        }
                    }
                }
                self.after_queue_view_updated(tab, &session_id, view_updated);
                if let Some(new_msg) = fallback_send {
                    self.submit_normal_prompt_on_tab(tab, now, new_msg, Vec::new());
                }
                if let Some(draft) = prefill {
                    let _ = self.ev_tx.send(RuntimeEvent::ComposerPrefill(draft));
                }
                if let Some(text) = toast_text {
                    self.toast.notify(now, &text);
                }
            }
            LoopEvent::NewSession { tab, result } => match result {
                Ok(info) => {
                    self.cancel_queue_edit_on_tab(tab);
                    if let Some(t) = self.tab_mut(tab) {
                        t.held_choice = None;
                        t.change_detail = None;
                        t.change_detail_seq = t.change_detail_seq.wrapping_add(1);
                        // A new session attaches with no history; the core
                        // resets the tab's view and re-reads the fresh
                        // session's (empty) server queue.
                        t.core.on_new_session(&info);
                    }
                }
                Err(e) => {
                    traceln!("[driver] tab {tab} session/new failed: {e}");
                    if let Some(t) = self.tab_mut(tab) {
                        t.state = TabPhase::Failed(format!("session/new failed: {e}"));
                    }
                }
            },
            LoopEvent::LoadResult { tab, req, result } => {
                // The bridge's sessionClosed disclosure (auto re-attach of a
                // conversation it retired on a remote close): the history was
                // replayed as asked, discovery was NOT re-armed — the close is
                // the answer, not a failure. Retire the tab instead of
                // parking it Failed or retrying into a resurrect.
                if result.as_ref().is_ok_and(load_result_session_closed) {
                    traceln!(
                        "[driver] session {} closed remotely (auto re-attach answer via tab {tab})",
                        req.session_id
                    );
                    if let Some(instance_id) =
                        self.tab(tab).map(|t| t.instance_id.clone())
                    {
                        self.retire_closed_session(&instance_id, &req.session_id, now);
                    }
                } else if let Some(t) = self.tab_mut(tab) {
                    match result {
                        Ok(value) => {
                            t.core.on_load_result(now, &req, &value);
                            // A settled load makes any armed retry moot. Only
                            // a FULL tail replay settling refills the budget:
                            // a limit-0 reconcile success is not settlement —
                            // when history moved it chains a full replay, and
                            // a refill here would let a chain that keeps
                            // failing re-arm the retry every cycle (a hot
                            // load/replay loop). The next connect refills.
                            t.load_retry = None;
                            if req.limit == protocol::REPLAY_TAIL_LIMIT {
                                t.load_retries = 0;
                            }
                        }
                        Err(e) => {
                            traceln!("[driver] tab {tab} session/resume failed: {e}");
                            t.core.on_load_failed(&req);
                            // The failure left a cleared (or stale-snapshot)
                            // view and nothing else re-issues the load while
                            // the socket stays up — arm the bounded retry
                            // (the tick fires it; a successful connect
                            // refills the budget).
                            if t.load_retries < LOAD_RETRY_MAX {
                                t.load_retries += 1;
                                t.load_retry = Some((req.clone(), now + LOAD_RETRY_DELAY_MS));
                            }
                        }
                    }
                }
            }
            LoopEvent::LoadEarlierResult {
                tab,
                session_id,
                result,
            } => {
                if let Some(t) = self.tab_mut(tab) {
                    match result {
                        Ok(value) => {
                            t.core.on_load_earlier_result(now, &value);
                        }
                        Err(e) => {
                            t.core.on_load_earlier_failed(&session_id, &e);
                        }
                    }
                }
            }
            LoopEvent::PromptResult { tab, req, result } => {
                let is_active_tab = self.active_tab == Some(tab);
                let mut toast_text = None;
                let mut rewind_prefill = None;
                if let Some(t) = self.tab_mut(tab) {
                    match result {
                        Ok(value) => {
                            // V2 answers at INSERTION, not at turn end: the
                            // turn's usage lands on the idle `state_update`
                            // snapshot (StateUpdate above), which is where the
                            // readouts are persisted — nothing to fold here.
                            t.core.on_prompt_result(now, &req, &value);
                        }
                        Err(e) => {
                            // A server rejection retracts the bubble and parks
                            // the draft back in the queue — say why, as the
                            // tab's STANDING notice. The toast was not enough:
                            // its 4s window is gone before a user who looked
                            // away comes back, and silent it read as "the
                            // session stopped and nothing recovers it"
                            // (observed 2026-11-27). A transport failure stays
                            // quiet — the turn may have run, the reconnect
                            // replay is the answer. An image draft the server
                            // would not queue (Attachments) waits for a free
                            // session and goes out on its own: nothing to say.
                            let mut held_stale = false;
                            let reason = match t.core.on_prompt_failed(Some(&req), &e) {
                                Some(PromptFailure::Rejected(reason)) => Some(reason),
                                // The paused queue: open the clear-or-keep
                                // choice dialog against the current queue
                                // instead of stranding the draft behind a
                                // banner.
                                Some(PromptFailure::Held) => {
                                    if let Some(draft) = t.core.take_first_pending(&req.session_id)
                                    {
                                        t.held_choice = Some(HeldQueueChoiceState {
                                            session_id: req.session_id.clone(),
                                            draft,
                                            queue_item_ids: t
                                                .core
                                                .held_queue_item_ids(&req.session_id),
                                            awaiting_queue_refresh: true,
                                        });
                                        t.core.refresh_server_queue(&req.session_id);
                                    }
                                    None
                                }
                                // The queue changed while the choice dialog
                                // was open: ask again against the updated list
                                // and tell the user why.
                                Some(PromptFailure::HeldStale) => {
                                    held_stale = true;
                                    if let Some(draft) = t.core.take_first_pending(&req.session_id)
                                    {
                                        t.held_choice = Some(HeldQueueChoiceState {
                                            session_id: req.session_id.clone(),
                                            draft,
                                            queue_item_ids: t
                                                .core
                                                .held_queue_item_ids(&req.session_id),
                                            awaiting_queue_refresh: true,
                                        });
                                        t.core.refresh_server_queue(&req.session_id);
                                    }
                                    None
                                }
                                Some(PromptFailure::RewindLost) => {
                                    // Reload the session and KEEP the draft in
                                    // the composer so the user can resend.
                                    rewind_prefill = t.core.take_first_pending(&req.session_id);
                                    t.core.load_session(&req.session_id);
                                    None
                                }
                                Some(PromptFailure::RewindNeedsText) => {
                                    // The rewind is still pending: send the
                                    // text only.
                                    if let Some(mut draft) =
                                        t.core.take_first_pending(&req.session_id)
                                    {
                                        draft.images.clear();
                                        if t.core.send_prompt(now, &draft.text, Vec::new())
                                            != protocol::session::SendOutcome::Ran
                                        {
                                            rewind_prefill = Some(draft);
                                        }
                                    }
                                    None
                                }
                                Some(PromptFailure::Transport | PromptFailure::Attachments)
                                | None => None,
                            };
                            if held_stale {
                                toast_text = Some(t!("notice.heldQueueChanged").into_owned());
                            }
                            if let Some(reason) = reason {
                                t.notice = Some(TabNotice {
                                    session_id: req.session_id.clone(),
                                    reason: reason.clone(),
                                    text: None,
                                });
                                // The banner paints only in its own tab: a
                                // rejection landing in a BACKGROUND tab would
                                // change nothing in view (its strip badge
                                // reads like any queued draft), so that tab
                                // keeps the toast as a heads-up — the same
                                // gate as the approval arm below.
                                if !is_active_tab {
                                    toast_text = Some(crate::i18n::fill(
                                        &rust_i18n::t!("notice.promptRejected"),
                                        &[("reason", reason.as_str())],
                                    ));
                                }
                            }
                        }
                    }
                }
                if let Some(draft) = rewind_prefill {
                    let _ = self.ev_tx.send(RuntimeEvent::ComposerPrefill(draft));
                }
                if let Some(text) = toast_text {
                    self.toast.notify(now, &text);
                }
            }
            LoopEvent::RewindResult { tab, result } => {
                if let Some(t) = self.tab_mut(tab) {
                    if let Err(e) = &result {
                        traceln!("[driver] tab {tab} rewind failed: {e}");
                    }
                    t.core.on_rewind_result(now, result);
                }
            }
            LoopEvent::SetTitleResult {
                instance_id,
                session_id,
                title,
                result,
            } => match result {
                Ok(value) => {
                    // Display the returned title (the bridge may normalize it).
                    let shown = value
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(title.as_str())
                        .to_owned();
                    for inst in &mut self.instances {
                        if inst.id == instance_id {
                            for sess in &mut inst.sessions {
                                if sess.session_id == session_id {
                                    sess.title = Some(shown.clone());
                                }
                            }
                        }
                    }
                    self.toast
                        .notify(now, &rust_i18n::t!("notice.sessionRenamed"));
                }
                Err(e) => {
                    // A bridge that does not know the session (-32002) or a
                    // transport failure still renames through the hub REST
                    // route (which owns its own result and toast).
                    traceln!("[driver] session/set_title failed, falling back to hub rename: {e}");
                    self.spawn_session_rename(instance_id, session_id, title);
                }
            },
            LoopEvent::TurnSummariesResult {
                tab,
                session_id,
                result,
            } => {
                if let (Ok(value), Some(t)) = (&result, self.tab_mut(tab)) {
                    t.core.on_turn_summaries_result(now, &session_id, value);
                }
            }
            LoopEvent::ChangeDetailResult {
                tab,
                seq,
                session_id,
                turn_ref,
                result,
            } => {
                if let Some(t) = self.tab_mut(tab) {
                    if t.change_detail_seq == seq {
                        if let Some(detail) = t.change_detail.as_mut() {
                            if detail.session_id == session_id && detail.turn_ref == turn_ref {
                                match result {
                                    Ok(value) => {
                                        let parsed = parse_change_detail(&value);
                                        detail.status = ChangeDetailStatus::Ready;
                                        detail.summary = Some(parsed.summary);
                                        detail.files = parsed.files;
                                    }
                                    Err(err) => {
                                        detail.status = ChangeDetailStatus::Error(err);
                                        detail.summary = None;
                                        detail.files.clear();
                                    }
                                }
                            }
                        }
                    }
                }
            }
            LoopEvent::RewindPreviewResult {
                tab,
                seq,
                session_id,
                turn_ref,
                result,
            } => {
                if let Some(t) = self.tab_mut(tab) {
                    if t.change_detail_seq == seq {
                        if let Some(detail) = t.change_detail.as_mut() {
                            if detail.session_id == session_id && detail.turn_ref == turn_ref {
                                detail.preview = match result {
                                    Ok(value) => match parse_rewind_preview(&value) {
                                        Some(preview) => RewindPreviewState::Ready(preview),
                                        None => RewindPreviewState::Failed(
                                            t!("changes.previewFailed").into_owned(),
                                        ),
                                    },
                                    Err(err) => RewindPreviewState::Failed(err),
                                };
                            }
                        }
                    }
                }
            }
            LoopEvent::RewindApplyResult {
                tab,
                seq,
                session_id,
                turn_ref,
                result,
            } => {
                let outcome = match result {
                    Ok(value) => parse_rewind_apply_ack(&value),
                    Err(err) => Err(err),
                };
                let mut toast: Option<(String, protocol::toast::ToastLevel)> = None;
                if let Some(t) = self.tab_mut(tab) {
                    let matches = t.change_detail_seq == seq
                        && t.change_detail
                            .as_ref()
                            .is_some_and(|d| d.session_id == session_id && d.turn_ref == turn_ref);
                    match outcome {
                        Ok(()) => {
                            if matches {
                                t.change_detail = None;
                                t.change_detail_seq = t.change_detail_seq.wrapping_add(1);
                            }
                            t.core.refresh_turn_summaries(&session_id);
                            toast = Some((
                                t!("notice.filesRestored").into_owned(),
                                protocol::toast::ToastLevel::Info,
                            ));
                        }
                        Err(err) => {
                            if matches {
                                if let Some(d) = t.change_detail.as_mut() {
                                    d.applying = false;
                                }
                            }
                            toast = Some((
                                format!("restore files failed: {err}"),
                                protocol::toast::ToastLevel::Error,
                            ));
                        }
                    }
                }
                if let Some((msg, level)) = toast {
                    self.toast.notify_level(now, &msg, level);
                }
            }
            // A failed set surfaces nowhere but the log — the chips keep the
            // last broadcast truth (the TS notice path is not ported).
            LoopEvent::SetConfigResult { tab, result } => {
                if let (Ok(value), Some(t)) = (&result, self.tab_mut(tab)) {
                    t.core.on_set_config_result(value);
                }
            }
            // ---- approval cards (Permission Race; CONTEXT.md) ----
            LoopEvent::ServerRequest { tab, request, responder } => {
                let is_active_tab = self.active_tab == Some(tab);
                let toast_text = if let Some(t) = self.tab_mut(tab) {
                    // Let the raising tool_call land before resolving the
                    // card context: the bridge emits it right before the
                    // request, so it may still sit in the 120ms coalescing
                    // batch (CONTEXT.md: context comes from the tool_call
                    // matched by toolCallId).
                    t.core.flush_update_batch(now);
                    // The subject's card may never have reached this
                    // transcript at all (a re-delivered ask after a
                    // reconnect): fold the request's own view of the call in
                    // first, so the card and the approval agree.
                    if let Some(subject) = request
                        .params
                        .pointer("/subject/toolCall")
                        .filter(|v| v.is_object())
                    {
                        if let Some(sid) = request
                            .params
                            .get("sessionId")
                            .and_then(serde_json::Value::as_str)
                        {
                            t.core.fold_permission_tool_call(now, sid, subject);
                        }
                    }
                    let active_session = if is_active_tab {
                        t.core.active_session_id.clone()
                    } else {
                        None
                    };
                    let report = t.approvals.on_request(
                        request.id,
                        &request.method,
                        &request.params,
                        &t.core.messages,
                        active_session.as_deref(),
                    );
                    match report.ask {
                        IncomingAsk::Stored {
                            session_id,
                            displaced_request_id,
                        } => {
                            // A bridge re-send (reconnect) displaced a stale
                            // entry — its responder is dead by construction.
                            if let Some(old) = displaced_request_id {
                                t.responders.remove(&old);
                            }
                            t.responders.insert(request.id, responder);
                            t.core.set_activity_awaiting(&session_id, true);
                        }
                        IncomingAsk::AnswerNow(result) => responder.send(result),
                        // Unsupported interaction: deliberately NOT answered —
                        // first-response-wins, and the always-attached editor
                        // client may still answer.
                        IncomingAsk::Unsupported => {}
                    }
                    report.toast
                } else {
                    None
                };
                if let Some(text) = toast_text {
                    self.toast.notify(now, &text);
                }
            }
            LoopEvent::CancelRequest { tab, id } => {
                // We lost the Permission Race: drop the card(s) for this
                // request without answering (the server's race is settled).
                if let Some(t) = self.tab_mut(tab) {
                    let cleared = t.approvals.on_cancel_request(id);
                    t.responders.remove(&id);
                    for sid in cleared {
                        let awaiting = t.approvals.has_pending(&sid);
                        t.core.set_activity_awaiting(&sid, awaiting);
                    }
                }
            }
            // ---- hub REST ----
            LoopEvent::Discovery(result) => self.on_discovery(result, now),
            LoopEvent::EnginesLoaded { gen, result } => self.on_engines_loaded(gen, result),
            LoopEvent::HubRespawn(result) => self.on_hub_respawn(result),
            LoopEvent::TerminalControlUp { stream } => {
                self.terminal_wire = Some(stream);
                self.terminal_connecting = false;
                self.terminal_attempts = 0;
                self.terminal_retry_at = None;
            }
            LoopEvent::TerminalWs(WsEvent::Open) => {} // Up already told us
            LoopEvent::TerminalWs(WsEvent::Text(text)) => self.handle_terminal_ws(&text, now),
            LoopEvent::TerminalWs(WsEvent::Closed) => {
                if self.terminal_wire.is_some() || self.terminal_connecting {
                    self.terminal_link_dead(now);
                }
            }
            LoopEvent::HistoryProjects { seq, result } => {
                if seq != self.history.seq {
                    return; // superseded by an open/back toggle
                }
                match result {
                    Ok(list) => {
                        self.history.projects = Some(list);
                        self.history.projects_error = None;
                    }
                    Err(e) => {
                        self.history.projects_error = Some(format!("projects: {e}"));
                    }
                }
            }
            LoopEvent::HistoryPage { seq, more, result } => {
                if seq != self.history.seq {
                    return; // a late page must never land in the wrong list
                }
                let Some(sel) = self.history.selected.as_mut() else { return };
                match result {
                    Ok(page) => {
                        // The FIRST page names the serving instance — the
                        // delete target for every row of the view (load-more
                        // pages never re-capture it, TS dialog parity).
                        if more {
                            sel.rows.extend(page.sessions);
                        } else {
                            sel.instance_id = page.instance.id;
                            sel.rows = page.sessions;
                        }
                        sel.next_cursor = page.next_cursor;
                        sel.error = None;
                    }
                    Err(e) => {
                        sel.error = Some(describe_history_error(&e));
                    }
                }
                sel.loading_page = false;
                sel.loading_more = false;
            }
            LoopEvent::ResumeReady {
                workspace_path,
                session_id,
                result,
            } => {
                if let Some(sel) = self.history.selected.as_mut() {
                    sel.resuming = None;
                }
                match result {
                    Ok(created) => {
                        self.closed_sessions.retain(|(_, sid), _| sid != &session_id);
                        if let Some(sel) = self.history.selected.as_mut() {
                            sel.error = None;
                            if let Some(row) = sel.rows.iter_mut().find(|r| r.session_id == session_id)
                            {
                                row.archived = Some(false);
                            }
                        }
                        traceln!(
                            "[driver] resume {} -> instance {} (reused: {})",
                            session_id,
                            created.id,
                            created.reused
                        );
                        // The tab remembers the engine the listing was read
                        // from (server ADR-0040).
                        let engine = self
                            .history
                            .selected
                            .as_ref()
                            .and_then(|sel| sel.engine.clone());
                        // Attach the same id on the (new or reused) instance
                        // — one more independent ACP context.
                        self.open_tab_as(created.id, Some(session_id), workspace_path, engine);
                        // Discovery refresh (best-effort) so the new instance
                        // shows in the sidebar.
                        self.spawn_discovery(false);
                    }
                    Err(e) => {
                        // The page's error slot while its project view is
                        // still open; when the panel closed mid-incubation
                        // (a ~12-20s wait) the toast carries the failure —
                        // otherwise the click just silently never lands.
                        let msg = describe_resume_error(&e);
                        match self.history.selected.as_mut() {
                            Some(sel) => sel.error = Some(msg),
                            None => {
                                self.toast.notify(now, &msg);
                            }
                        }
                    }
                }
            }
            // ---- session row actions (batch G-light) ----
            LoopEvent::SessionRenamed {
                instance_id,
                session_id,
                title,
                result,
            } => match result {
                Ok(()) => {
                    // Optimistic local rewrite (appStore renameSession's
                    // instances patch); the bridge's session_info_update
                    // broadcast lands over the tabs' sockets as well.
                    for inst in &mut self.instances {
                        if inst.id == instance_id {
                            for sess in &mut inst.sessions {
                                if sess.session_id == session_id {
                                    sess.title = Some(title.clone());
                                }
                            }
                        }
                    }
                    self.toast.notify(now, &rust_i18n::t!("notice.sessionRenamed"));
                }
                Err(e) => {
                    self.toast.notify(now, &format!("rename session failed: {e}"));
                }
            },
            LoopEvent::SessionClosed {
                instance_id,
                session_id,
                result,
            } => match result {
                Ok(()) => {
                    // V2 `session/close` ends THIS connection's holder. The
                    // hub call above is what retired the conversation and
                    // tombstoned it; this releases our own view on the bridge
                    // (the TS client's follow-up request). Sent EAGERLY — the
                    // frame leaves before the tab retires and closes its
                    // socket — and best-effort: the conversation may already
                    // be gone from the bridge.
                    for conn in self
                        .tabs
                        .iter()
                        .filter(|t| {
                            t.core.active_session_id.as_deref() == Some(session_id.as_str())
                                || t.target.as_deref() == Some(session_id.as_str())
                        })
                        .filter_map(|t| t.conn.as_ref().filter(|c| c.is_open()))
                    {
                        let _ = conn.request(
                            "session/close",
                            serde_json::json!({ "sessionId": session_id }),
                        );
                    }
                    self.retire_closed_session(&instance_id, &session_id, now);
                }
                Err(e) => {
                    let msg = if e.status == Some(409) {
                        // A turn is in flight — stop it first (ADR-0006).
                        rust_i18n::t!("notice.sessionRunning").into_owned()
                    } else {
                        format!("close session failed: {e}")
                    };
                    self.toast.notify(now, &msg);
                }
            },
            LoopEvent::SessionClosedRemotely { tab, session_id } => {
                traceln!("[driver] session {session_id} closed remotely (broadcast via tab {tab})");
                // The bridge's `_zcode/session_closed` broadcast (martty's
                // quit-cleanly contract): someone retired this conversation.
                // Retire locally exactly like an own close — tab, row,
                // tombstone — so the reconnect ladder never sees the gone
                // session and the re-incubator never resumes a deliberately
                // closed conversation (a serve bridge self-exits right after
                // this broadcast; without the retirement the revive path
                // pulled the session back up, 2026-10-23). The hub delivers
                // one copy per session alias to EVERY attached socket, so
                // the delivering tab is just where the copy landed: the
                // holder's own connection may be mid-reconnect at that
                // moment (its ladder is precisely what must not resurrect
                // the session) and a sibling tab's socket gets the copy —
                // look the holder up across every tab.
                let holder = self.tabs.iter().find(|t| {
                    t.core.active_session_id.as_deref() == Some(session_id.as_str())
                        || t.target.as_deref() == Some(session_id.as_str())
                });
                if let Some(t) = holder {
                    let instance_id = t.instance_id.clone();
                    self.retire_closed_session(&instance_id, &session_id, now);
                }
            }
            LoopEvent::HistorySessionDeleted { session_id, result } => {
                // Clear the in-flight marker first (one mutable pass; the
                // error slot is written again below on failure).
                if let Some(sel) = self.history.selected.as_mut() {
                    sel.deleting = None;
                }
                match result {
                    Ok(()) => {
                        // The tombstone hides the conversation from EVERY
                        // listing: drop it from the open page AND the
                        // sidebar's discovery rows, so it never resurrects
                        // for a refresh cycle (bytes are kept — a new session
                        // in the project records a fresh row).
                        if let Some(sel) = self.history.selected.as_mut() {
                            sel.error = None;
                            sel.rows.retain(|r| r.session_id != session_id);
                        }
                        for inst in &mut self.instances {
                            inst.sessions.retain(|s| s.session_id != session_id);
                        }
                        self.toast.notify(now, &rust_i18n::t!("notice.sessionDeleted"));
                    }
                    Err(e) => {
                        let msg = if e.status == Some(409) {
                            // Live or a turn in flight (ADR-0031): ending the
                            // live copy is the end action's job.
                            rust_i18n::t!("notice.sessionDeleteLive").into_owned()
                        } else {
                            format!("delete session failed: {e}")
                        };
                        if let Some(sel) = self.history.selected.as_mut() {
                            sel.error = Some(msg.clone());
                        }
                        self.toast.notify(now, &msg);
                    }
                }
            }
            LoopEvent::SessionDeleted {
                instance_id,
                session_id,
                result,
            } => match result {
                Ok(()) => {
                    if let Some(sel) = self.history.selected.as_mut() {
                        sel.rows.retain(|r| r.session_id != session_id);
                    }
                    self.retire_session_locally(&instance_id, &session_id, now);
                    self.toast
                        .notify(now, &rust_i18n::t!("notice.sessionDeleted"));
                }
                Err(e) => {
                    let msg = if e.status == Some(409) {
                        rust_i18n::t!("notice.sessionDeleteLive").into_owned()
                    } else {
                        format!("delete session failed: {e}")
                    };
                    self.toast.notify(now, &msg);
                    self.spawn_discovery(false);
                }
            },
            LoopEvent::ProjectDeleted {
                workspace_path,
                result,
            } => {
                self.history.deleting_project = None;
                match result {
                    Ok(()) => {
                        if let Some(list) = self.history.projects.as_mut() {
                            list.retain(|p| p.workspace_path != workspace_path);
                        }
                        if let Some(list) = self.new_session.projects.as_mut() {
                            list.retain(|p| p.workspace_path != workspace_path);
                        }
                        if self
                            .history
                            .selected
                            .as_ref()
                            .is_some_and(|s| s.workspace_path == workspace_path)
                        {
                            self.history.seq += 1;
                            self.history.selected = None;
                        }
                        // Drop discovery rows and open tabs for this workspace
                        // and tombstone them briefly so a stale heartbeat does
                        // not flash them back.
                        let affected: Vec<(String, String)> = self
                            .instances
                            .iter()
                            .filter(|i| i.workspace.as_deref() == Some(workspace_path.as_str()))
                            .flat_map(|i| {
                                i.sessions
                                    .iter()
                                    .map(|s| (i.id.clone(), s.session_id.clone()))
                                    .collect::<Vec<_>>()
                            })
                            .collect();
                        for (inst_id, sid) in &affected {
                            self.readouts.remove(sid);
                            self.retire_session_locally(inst_id, sid, now);
                        }
                        let open_tabs: Vec<u64> = self
                            .tabs
                            .iter()
                            .filter(|t| t.cwd == workspace_path)
                            .map(|t| t.id)
                            .collect();
                        for id in open_tabs {
                            self.close_tab(id, now);
                        }
                        if !affected.is_empty() {
                            if let Err(e) = self.readouts.save(&readouts_path()) {
                                traceln!("[driver] readout store write failed: {e}");
                            }
                        }
                        self.toast
                            .notify(now, &rust_i18n::t!("notice.projectDeleted"));
                        self.spawn_discovery(false);
                    }
                    Err(e) => {
                        let msg = format!("delete project failed: {e}");
                        self.history.projects_error = Some(msg.clone());
                        self.toast.notify(now, &msg);
                    }
                }
            }
            LoopEvent::SessionArchived {
                instance_id,
                session_id,
                archived,
                from_history,
                result,
            } => {
                if from_history {
                    if let Some(sel) = self.history.selected.as_mut() {
                        sel.archiving = None;
                    }
                }
                match result {
                    Ok(()) => {
                        if let Some(sel) = self.history.selected.as_mut() {
                            sel.error = None;
                            if let Some(row) =
                                sel.rows.iter_mut().find(|r| r.session_id == session_id)
                            {
                                row.archived = Some(archived);
                                if archived {
                                    row.live = Some(false);
                                }
                            }
                        }
                        if archived {
                            let mut holders: Vec<String> = self
                                .instances
                                .iter()
                                .filter(|i| i.sessions.iter().any(|s| s.session_id == session_id))
                                .map(|i| i.id.clone())
                                .collect();
                            if !holders.iter().any(|id| id == &instance_id) {
                                holders.push(instance_id.clone());
                            }
                            for inst_id in holders {
                                self.retire_session_locally(&inst_id, &session_id, now);
                            }
                        } else {
                            // Unarchiving re-opens the conversation: clear any
                            // local close tombstone so the next discovery poll
                            // does not hide it from the sidebar.
                            self.closed_sessions.retain(|(_, sid), _| sid != &session_id);
                        }
                        let label = if archived {
                            rust_i18n::t!("chat.archiveSession")
                        } else {
                            rust_i18n::t!("chat.unarchiveSession")
                        };
                        self.toast.notify(now, &label);
                        self.spawn_discovery(false);
                    }
                    Err(e) => {
                        let verb = if archived { "archive" } else { "unarchive" };
                        let msg = format!("{verb} failed: {e}");
                        if from_history {
                            if let Some(sel) = self.history.selected.as_mut() {
                                sel.error = Some(msg.clone());
                            }
                        }
                        self.toast.notify(now, &msg);
                    }
                }
            }
            // ---- new-session chooser ----
            LoopEvent::NewSessionProjects { seq, result } => {
                if seq != self.new_session.seq || !self.new_session.open {
                    return; // superseded by a close/reopen
                }
                match result {
                    Ok(list) => {
                        self.new_session.projects = Some(list);
                        self.new_session.projects_error = None;
                    }
                    Err(e) => {
                        let msg = if e.status == Some(404) {
                            // Bridge < 0.17.0: the route itself is missing.
                            rust_i18n::t!("projectDialog.tooOld").into_owned()
                        } else {
                            format!("projects: {e}")
                        };
                        self.new_session.projects_error = Some(msg);
                    }
                }
            }
            LoopEvent::NewSessionBrowse { seq, result } => {
                if seq != self.new_session.seq || !self.new_session.open {
                    return;
                }
                let Some(b) = self.new_session.browse.as_mut() else {
                    return;
                };
                b.loading = false;
                match result {
                    Ok(res) => {
                        b.path = res.path;
                        b.parent = res.parent;
                        b.creatable = res.creatable;
                        b.truncated = res.truncated;
                        // Hidden (`.`-prefixed) entries stay server-visible
                        // but off the picker (the TS dialog's filter).
                        b.entries = res
                            .entries
                            .into_iter()
                            .filter(|e| !e.name.starts_with('.'))
                            .map(|e| e.name)
                            .collect();
                        b.error = None;
                    }
                    Err(e) => {
                        let msg = if e.status == Some(404) && b.path.is_empty() {
                            // Entering browse lists HOME, which always
                            // exists — a 404 there is a bridge too old for
                            // /api/fs/list (the TS `first` distinction).
                            rust_i18n::t!("projectDialog.tooOld").into_owned()
                        } else {
                            format!("browse: {e}")
                        };
                        b.error = Some(msg);
                    }
                }
            }
            LoopEvent::NewSessionCreated { result } => {
                self.new_session.creating = None;
                match result {
                    Ok((workspace_path, created)) => {
                        traceln!(
                            "[driver] new session in {workspace_path} -> instance {} (reused: {})",
                            created.id,
                            created.reused
                        );
                        // The tab knows the engine it was created for (server
                        // ADR-0040) before the first handshake.
                        let engine = self.new_session.engine.clone();
                        self.new_session.open = false;
                        // target None = a FRESH session/new on connect, cwd
                        // = the picked workspace (the tab's identity).
                        self.open_tab_as(created.id, None, workspace_path, engine);
                        self.spawn_discovery(false);
                    }
                    Err(e) => {
                        let msg = if e.status == Some(403) {
                            rust_i18n::t!("notice.projectUnknown").into_owned()
                        } else {
                            format!("create session failed: {e}")
                        };
                        self.new_session.projects_error = Some(msg);
                    }
                }
            }
            // ---- config pages ----
            LoopEvent::SystemStats(result) => self.on_system_stats(result),
            LoopEvent::HubVersion(result) => self.on_hub_version(result),
            LoopEvent::BackendRestart(result) => self.on_backend_restart(result),
            LoopEvent::ConfigProbe(result) => self.on_config_probe(result),
            LoopEvent::ModelsLoaded(result) => self.on_models_loaded(result),
            LoopEvent::ModelUpsert { result } => self.on_model_upsert(result),
            LoopEvent::UsageAll(result) => self.on_usage_all(result),
            LoopEvent::UsageSection {
                platform,
                requested,
                result,
            } => self.on_usage_section(platform, requested, result),
            LoopEvent::QuotaSettingsAll(result) => self.on_quota_settings_all(result),
            LoopEvent::QuotaUsage { result } => self.on_quota_usage(result, now),
            LoopEvent::QuotaDock { gen, result } => self.on_quota_dock(gen, result),
            LoopEvent::QuotaCards { provider_id, result } => {
                self.on_quota_cards(provider_id, result);
            }
            LoopEvent::QuotaSpent { result } => self.on_quota_spent(result),
            LoopEvent::QuotaHistoryRead { provider_id, result } => {
                self.on_quota_history_read(provider_id, result);
            }
            // ---- Session Files (batch F) ----
            LoopEvent::FilesList { seq, result } => self.on_files_list(seq, result),
            LoopEvent::MentionListSettled { key, result } => {
                self.mention_pending = None;
                // Only successes cache — a failed read retriggers on the
                // next keystroke (the pending guard just cleared).
                if let Ok(listing) = result {
                    // Bounded cache: at the cap evict an arbitrary entry
                    // (HashMap order — NOT oldest-first); the composer
                    // simply refetches whichever directory lost its slot.
                    if !self.mentions.contains_key(&key) && self.mentions.len() >= 8 {
                        if let Some(victim) = self.mentions.keys().next().cloned() {
                            self.mentions.remove(&victim);
                        }
                    }
                    self.mentions.insert(key, listing);
                }
            }
            LoopEvent::FilesText { seq, result } => self.on_files_text(seq, result),
            LoopEvent::FilesImage { seq, result } => self.on_files_image(seq, result),
            // ---- ZCode config sections (batch I) ----
            LoopEvent::ConfigSectionProbe { page, result } => {
                self.on_config_section_probe(page, result);
            }
            LoopEvent::ConfigSectionLoaded { page, result } => {
                self.on_config_section_loaded(page, result);
            }
            LoopEvent::ConfigWriteSettled {
                page,
                reload,
                result,
            } => self.on_config_write_settled(page, reload, result),
            LoopEvent::McpStatusLoaded { instance_id, result } => {
                self.on_mcp_status_loaded(&instance_id, result);
            }
            LoopEvent::SkillDetailLoaded { path, result } => {
                self.on_skill_detail_loaded(&path, result);
            }
            LoopEvent::PendingRestartChecked(result) => {
                // A silent arm by design: the banner it raises IS the
                // notice. A failure is dropped the same way — the next
                // config entry re-probes.
                if let Ok(status) = result {
                    if status.pending_restart && !self.pending_restart {
                        self.notice_needs_restart();
                    }
                }
            }
            LoopEvent::ModelTestSettled {
                provider_id,
                model_id,
                result,
            } => self.on_model_test_settled(provider_id, model_id, result),
            LoopEvent::HubUpgraded(result) => self.on_hub_upgraded(result),
            LoopEvent::AppUpdateInstalled(result) => self.on_app_update_installed(result),
            LoopEvent::AppUpdatePolled(result) => self.on_app_update_polled(result),
            // ---- Workflows page + gate (batch J) ----
            LoopEvent::WorkflowOverview(result) => self.on_workflow_overview(result),
            LoopEvent::WorkflowGateProbed { instance_id, result } => {
                self.on_workflow_gate_probed(instance_id, result)
            }
            LoopEvent::WorkflowGateSet(result) => self.on_workflow_gate_set(result),
            LoopEvent::WorkflowDetailLoaded { seq, result } => {
                self.on_workflow_detail_loaded(seq, result);
            }
            LoopEvent::WorkflowRunsLoaded { seq, result } => {
                self.on_workflow_runs_loaded(seq, result);
            }
            LoopEvent::WorkflowDetailSummaries { seq, result } => {
                self.on_workflow_detail_summaries(seq, result);
            }
            LoopEvent::WorkflowStarted {
                scope,
                name,
                instance_id,
                result,
            } => self.on_workflow_started(scope, name, instance_id, result),
            LoopEvent::WorkflowMetaUpdated { seq, result } => {
                self.on_workflow_meta_updated(seq, result);
            }
            LoopEvent::WorkflowMoved { seq, result } => {
                self.on_workflow_moved(seq, result);
            }
            LoopEvent::WorkflowDeleted { seq, result } => {
                self.on_workflow_deleted(seq, result);
            }
            LoopEvent::WorkflowCreatePrompt(result) => self.on_workflow_create_prompt(result),
            LoopEvent::WorkflowRunResumed {
                session_id,
                instance_id,
                result,
            } => self.on_workflow_run_resumed(session_id, instance_id, result),
            LoopEvent::WorkflowRunStopped(result) => self.on_workflow_run_stopped(result),
            LoopEvent::WorkflowRunDismissed { run_id, result } => {
                self.on_workflow_run_dismissed(run_id, result);
            }
            LoopEvent::WorkflowRunsDismissed(result) => {
                self.on_workflow_runs_dismissed(result);
            }
            LoopEvent::WorkflowSessionRuns { pair, result } => {
                self.on_workflow_session_runs(pair, result);
            }
            LoopEvent::WorkflowRunSummary { seq, result } => {
                self.on_workflow_run_summary(seq, result);
            }
            LoopEvent::WorkflowRunEvents { seq, initial, result } => {
                self.on_workflow_run_events(seq, initial, result);
            }
            LoopEvent::WorkflowRunAmended { seq, result } => {
                self.on_workflow_run_amended(seq, result)
            }
            LoopEvent::WorkflowRunArtifacts { seq, result } => {
                self.on_workflow_run_artifacts(seq, result);
            }
            LoopEvent::WorkflowRunWorkspace { seq, result } => {
                self.on_workflow_run_workspace(seq, result);
            }
            LoopEvent::WorkflowRunNodeResult { seq, key, result } => {
                self.on_workflow_run_node_result(seq, key, result);
            }
            LoopEvent::WorkflowRunArtifactChunk { seq, append, result } => {
                self.on_workflow_run_artifact_chunk(seq, append, result);
            }
            LoopEvent::WorkflowRunArtifactItems { seq, initial, result } => {
                self.on_workflow_run_artifact_items(seq, initial, result);
            }
        }
    }

    /// Initialize landed for a tab: the Desktop Presence identity is on the
    /// wire (clientInfo rides `initialize`, protocol::acp_client) — attach.
    fn on_connect_result(
        &mut self,
        tab: u64,
        result: Result<AcpInitializeResult, ConnectError>,
        now: u64,
    ) {
        // Collect the spawn inputs before the mutable tab borrow.
        let mut fresh_session: Option<(AcpConnection, String)> = None;
        // Dead-backend revival candidate (see the Err arm): the (instance,
        // cwd, session) the re-incubation would target. Decided after the
        // tab borrow — the discovery list read needs `&self`.
        let mut revive: Option<(String, String, Option<String>)> = None;
        // Batch H1 restore-on-attach: this tab is about to attach a session
        // that may have persisted pending drafts. Read the seed before the
        // mutable borrow; seed ONLY when the core holds no live queue for
        // the session (a reconnect keeps its in-memory queue — re-seeding
        // would duplicate every draft).
        let attach_sid = self.tab(tab).and_then(|t| {
            t.core.active_session_id.clone().or_else(|| t.target.clone())
        });
        // Batch T readout restore: a cold process holds no in-memory
        // snapshot for the session, so load_session below just blanked the
        // readouts — the persisted last-known values re-seed them (read
        // before the mutable tab borrow, like the queue seed below).
        let readout_seed = attach_sid
            .as_deref()
            .and_then(|sid| self.readouts.get(sid));
        let seed: Option<(String, Vec<PromptDraft>)> = attach_sid
            .filter(|sid| {
                self.tab(tab)
                    .map(|t| !t.core.pending_prompts.contains_key(sid))
                    .unwrap_or(false)
            })
            .and_then(|sid| {
                self.pending.queue(&sid).map(|q| (sid, q.to_vec()))
            });
        // The tab's discovery row names the engine for a bridge that
        // announces none (server ADR-0040).
        let row_kind = self
            .tab(tab)
            .and_then(|t| self.instances.iter().find(|i| i.id == t.instance_id))
            .and_then(|i| i.backend_kind.clone());
        if let Some(t) = self.tab_mut(tab) {
            match result {
                Ok(init) => {
                    traceln!(
                        "[driver] tab {tab} connected; agent {}",
                        init.agent_version().unwrap_or("<unknown>")
                    );
                    t.core.on_initialize(init.agent_version());
                    t.fs_capable = init.fs_capability();
                    t.quota_capable = init.quota_capability();
                    // Remembered per tab: a list row gates its entries on what
                    // the row's own bridge advertised. A bridge that announces
                    // no engine keeps the one the tab was opened for.
                    let mut caps = instance_caps_of(&init, row_kind.as_deref());
                    if caps.engine.is_none() {
                        caps.engine = t.caps.engine.clone();
                    }
                    t.caps = caps;
                    t.core.conn_open = true;
                    t.reconnect_attempts = 0;
                    // A fresh socket generation gets a fresh load-retry
                    // budget (the previous socket's failures are behind it).
                    t.load_retries = 0;
                    t.load_retry = None;
                    // A fresh wire knows nothing until events arrive; the
                    // active session's activity is restored by the replay
                    // below (appStore.ts "open" resets sessionStates). Its
                    // server queue views are just as stale: the attach's
                    // answer and the next push rebuild them.
                    t.core.session_states.clear();
                    t.core.server_queues.clear();
                    t.state = TabPhase::Connected;
                    // Attach: an already-active session (reconnect) replays —
                    // CLIENT-automatic, so the load declares auto intent (the
                    // conversation may have been closed elsewhere while this
                    // socket was down; the bridge then answers sessionClosed
                    // instead of re-arming it — see LoadResult); otherwise the
                    // tab's target (a human opened it: user intent), else a
                    // fresh session/new.
                    let attach = match t.core.active_session_id.clone() {
                        Some(sid) => Some((sid, LoadIntent::Auto)),
                        None => t.target.clone().map(|sid| (sid, LoadIntent::User)),
                    };
                    match attach {
                        Some((sid, intent)) => {
                            // The restored drafts ride the queue; the load's
                            // settle flushes them exactly like drafts queued
                            // before a reconnect (SessionCore::flush_pending).
                            if let Some((seed_sid, queue)) = &seed {
                                t.core
                                    .pending_prompts
                                    .insert(seed_sid.clone(), queue.clone());
                                traceln!(
                                    "[driver] tab {tab} restored {} persisted pending draft(s) for {seed_sid}",
                                    queue.len()
                                );
                            }
                            t.core.load_session_as(&sid, intent);
                            // None-gated seeding: a warm in-memory snapshot
                            // already restored fresher readouts inside
                            // load_session, and the load result's usage
                            // still lands on top of whatever this painted.
                            if let Some(r) = readout_seed {
                                let core = &mut t.core;
                                if core.usage.is_none() {
                                    core.usage = r.usage;
                                }
                                if core.cache_hit.is_none() {
                                    core.cache_hit = r.cache_hit;
                                }
                                if core.turn_stats.is_none() {
                                    core.turn_stats = r.turn_stats;
                                }
                                traceln!(
                                    "[driver] tab {tab} restored persisted readouts for {sid}"
                                );
                            }
                        }
                        None => {
                            let conn =
                                t.conn.clone().expect("ConnHandle precedes ConnectResult");
                            fresh_session = Some((conn, t.cwd.clone()));
                        }
                    }
                }
                Err(ConnectError::TooOld) => {
                    // This client speaks ACP V2 only (app ADR-0011) and a
                    // bridge's answer cannot change under a redial: the tab
                    // parks and NO retry is armed. The ladder and the
                    // re-incubation below stay out of it too — a bridge
                    // re-incubated from the same install answers the same.
                    // RetryTab re-handshakes once the bridge is updated.
                    traceln!("[driver] tab {tab} bridge speaks a pre-V2 ACP; not retried");
                    t.core.conn_open = false;
                    t.quota_capable = false;
                    t.core.session_states.clear();
                    t.load_retry = None;
                    t.state = TabPhase::Unsupported;
                }
                Err(e) => {
                    traceln!("[driver] tab {tab} connect failed: {e}");
                    let delay = reconnect_delay_ms(t.reconnect_attempts);
                    t.reconnect_attempts += 1;
                    t.state = TabPhase::Reconnecting;
                    t.retry_at = Some(now + delay);
                    t.core.conn_open = false;
                    t.quota_capable = false;
                    // Revival candidate: the tab holds a session target, this
                    // failure is not the first, and the cooldown allows
                    // another attempt. `ever_connected` is deliberately NOT
                    // required — a tab opened right before a hub restart has
                    // never connected, yet a hub restart that wipes the
                    // registry (a busy serve bridge can stay unregistered for
                    // minutes mid-turn) leaves it dialing a corpse id forever
                    // (observed 2026-10-21: a 2.5min "unknown instance"
                    // ladder until the user closed and reopened the tab).
                    // The instance-gone check (the actual trigger) runs after
                    // the borrow — a bridge still in discovery gets the plain
                    // retry ladder.
                    if t.reconnect_attempts >= TAB_REINCUBATE_ATTEMPTS
                        && t
                            .reincubated_at
                            .map(|at| now >= at + TAB_REINCUBATE_COOLDOWN_MS)
                            .unwrap_or(true)
                    {
                        let sid = t
                            .core
                            .active_session_id
                            .clone()
                            .or_else(|| t.target.clone());
                        if sid.is_some() {
                            revive = Some((t.instance_id.clone(), t.cwd.clone(), sid));
                        }
                    }
                }
            }
        }
        if let Some((instance_id, cwd, sid)) = revive {
            // The instance left discovery: retrying its dead id can never
            // succeed. Re-incubate instead — the desktop-stamped POST
            // (server ADR-0010 amendment) reuses the workspace's live serve
            // bridge or headless-spawns one, and TabReincubated re-points
            // the tab there. A discovery snapshot up to 15s stale only
            // delays this to the next retry. A live close-tombstone vetoes
            // the revive: the ladder can burn out right as the remote-close
            // broadcast lands, and a resume POST cannot be recalled —
            // resuming a retired session is the resurrection this gate
            // exists to prevent.
            let tombstoned = sid.as_ref().is_some_and(|sid| {
                self.closed_sessions
                    .get(&(instance_id.clone(), sid.clone()))
                    .is_some_and(|at| now.saturating_sub(*at) < CLOSE_TOMBSTONE_MS)
            });
            if !tombstoned && !self.instances.iter().any(|i| i.id == instance_id) {
                if let Some(t) = self.tab_mut(tab) {
                    t.reincubated_at = Some(now);
                }
                traceln!(
                    "[driver] tab {tab}: instance {instance_id} left discovery — re-incubating its backend"
                );
                self.spawn_reincubate(tab, cwd, sid);
            }
        }
        if let Some((conn, cwd)) = fresh_session {
            let tx = self.loop_tx.clone();
            tokio::spawn(async move {
                let res = conn
                    .request("session/new", session_new_params(&cwd))
                    .await
                    .map(|v| parse_session_new_result(&v))
                    .map_err(|e| e.0);
                let _ = tx.send(LoopEvent::NewSession { tab, result: res });
            });
        }
    }

    // ---- commands ----

    /// After a queue view update lands on `tab`: confirm `lock_seen` when our
    /// active edit lock appears on the view, backfill an open held-queue
    /// dialog's item ids once its accompanying refresh settles, and release
    /// any orphan lock our editor id still holds on an item we are not actively
    /// editing.
    fn after_queue_view_updated(&mut self, tab: u64, session_id: &str, view_updated: bool) {
        let editor_id = self.queue_editor_id.clone();
        let Some(t) = self.tab_mut(tab) else {
            return;
        };
        if view_updated {
            let latest_ids = t.core.held_queue_item_ids(session_id);
            if let Some(choice) = t.held_choice.as_mut() {
                if choice.session_id == session_id && choice.awaiting_queue_refresh {
                    choice.queue_item_ids = latest_ids;
                    choice.awaiting_queue_refresh = false;
                }
            }
        }
        let items: Vec<(String, bool)> = t
            .core
            .server_queues
            .get(session_id)
            .map(|v| {
                v.items
                    .iter()
                    .map(|i| (i.queue_item_id.clone(), i.locked_by(&editor_id)))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(editing) = t.queue_editing.as_mut() {
            if editing.session_id == session_id
                && !editing.lock_seen
                && items
                    .iter()
                    .any(|(id, ours)| *ours && id == &editing.queue_item_id)
            {
                editing.lock_seen = true;
            }
        }
        // Drop stale orphan-release markers for items no longer locked by us.
        t.orphan_releases_sent.retain(|id| {
            items
                .iter()
                .any(|(item_id, ours)| *ours && item_id == id)
        });
        let active_edit_id = t
            .queue_editing
            .as_ref()
            .filter(|e| e.session_id == session_id)
            .map(|e| e.queue_item_id.clone());
        let mut orphans = Vec::new();
        for (item_id, ours) in items {
            if !ours {
                continue;
            }
            if active_edit_id.as_deref() == Some(item_id.as_str()) {
                continue;
            }
            if t.orphan_releases_sent.insert(item_id.clone()) {
                orphans.push(item_id);
            }
        }
        for item_id in orphans {
            t.core.queue_release_edit(session_id, &item_id);
        }
    }

    /// Cancels any active in-place queue edit on `tab` and releases its lock.
    fn cancel_queue_edit_on_tab(&mut self, tab: u64) {
        if let Some(t) = self.tab_mut(tab) {
            if let Some(editing) = t.queue_editing.take() {
                t.queue_edit_seq = t.queue_edit_seq.wrapping_add(1);
                t.core
                    .queue_release_edit(&editing.session_id, &editing.queue_item_id);
            }
        }
    }

    /// Sends a normal prompt on `tab`, opening the held-queue choice dialog
    /// whenever the server queue is paused with waiting items.
    fn submit_normal_prompt_on_tab(
        &mut self,
        tab: u64,
        now: u64,
        text: String,
        images: Vec<protocol::chat::AttachmentDraft>,
    ) {
        if let Some(t) = self.tab_mut(tab) {
            let outcome = t.core.send_prompt(now, &text, images);
            if outcome == SendOutcome::Held {
                if let Some(sid) = t.core.active_session_id.clone() {
                    if let Some(draft) = t.core.take_last_pending(&sid) {
                        t.held_choice = Some(HeldQueueChoiceState {
                            session_id: sid.clone(),
                            draft,
                            queue_item_ids: t.core.held_queue_item_ids(&sid),
                            awaiting_queue_refresh: false,
                        });
                    }
                }
            }
        }
    }

    /// Runs a server queue command (`_zcode/queue/*`). A command the core
    /// refuses because upstream's `availability` says no raises the toast its
    /// wire refusal would: a button that does nothing reads as dead. A closed
    /// connection or a no-op edge check (e.g. reorder at edge) stays silent.
    fn run_queue_command(
        &mut self,
        now: u64,
        action: Option<&str>,
        send: impl FnOnce(&mut SessionCore, &str) -> bool,
    ) {
        let mut refusal = None;
        if let Some(t) = self.active_tab_mut() {
            if let Some(sid) = t.core.active_session_id.clone() {
                let sent = send(&mut t.core, &sid);
                if !sent && t.core.conn_open {
                    if let Some(action) = action {
                        if !t.core.queue_allows(&sid, action) {
                            refusal = Some(
                                t.core
                                    .server_queues
                                    .get(&sid)
                                    .and_then(|view| view.refused.get(action).map(String::as_str))
                                    .filter(|reason| !reason.is_empty())
                                    .unwrap_or(action)
                                    .to_owned(),
                            );
                        }
                    }
                }
            }
        }
        if let Some(reason) = refusal {
            if let Some(text) = queue_refusal_text(&reason) {
                self.toast.notify(now, &text);
            }
        }
    }

    fn handle_cmd(&mut self, cmd: UiCommand, now: u64) -> Flow {
        // Session Files state must never outlive the session it belongs to
        // (tabs switch here; load/new events reconcile in the loop handler).
        self.files_reconcile();
        match cmd {
            // Consumed by the driver's guided-setup wait loop while it is
            // up; in the steady state there is no plan to confirm — ignore.
            UiCommand::ConfirmTokenWrite => {}
            // Connection Profile edits persist the book and restart the
            // lifecycle so the next dial uses the new book (CONTEXT.md).
            UiCommand::SwitchProfile { id } => {
                self.book.active_id = id;
                if let Err(e) = self.book.save(&protocol::profiles::servers_path()) {
                    traceln!("[driver] server book save failed: {e}");
                }
                // The queued drafts belong to the previous hub's sessions
                // (TS switchServer/disconnectHub `savePending({})`).
                self.pending.reset();
                return Flow::Restart;
            }
            UiCommand::AddServer {
                name,
                hub_url,
                token,
            } => {
                let id = format!("srv-{}-{}", self.clock.now_ms(), name.len());
                self.book
                    .upsert_active(protocol::hub::SavedServer {
                        id,
                        name,
                        hub_url,
                        token,
                    });
                if let Err(e) = self.book.save(&protocol::profiles::servers_path()) {
                    traceln!("[driver] server book save failed: {e}");
                }
                // Saving activates — the app dials a different hub next
                // round, so its drafts start clean (same TS rule).
                self.pending.reset();
                return Flow::Restart;
            }
            UiCommand::RemoveServer { id } => {
                let was_active = self.book.active_id.as_deref() == Some(id.as_str());
                self.book.remove(&id);
                if let Err(e) = self.book.save(&protocol::profiles::servers_path()) {
                    traceln!("[driver] server book save failed: {e}");
                }
                if was_active {
                    // Falls back to the local hub — a hub change all the
                    // same (TS deleteServer's `savePending({})`).
                    self.pending.reset();
                    return Flow::Restart;
                }
            }
            UiCommand::UpdateServer {
                id,
                name,
                hub_url,
                token,
            } => {
                // TS saveServer: replace by id without touching active_id;
                // only an edit of the ACTIVE server reconnects.
                let was_active = self.book.active_id.as_deref() == Some(id.as_str());
                if let Some(i) = self.book.servers.iter().position(|s| s.id == id) {
                    let hub_url = hub_url.trim().trim_end_matches('/').to_string();
                    self.book.servers[i] = protocol::hub::SavedServer {
                        id,
                        name: name.trim().to_string(),
                        hub_url,
                        token,
                    };
                    if let Err(e) = self.book.save(&protocol::profiles::servers_path()) {
                        traceln!("[driver] server book save failed: {e}");
                    }
                    if was_active {
                        // The live dial still points at the old URL/token —
                        // restart so the edit takes effect now (TS routes
                        // through switchServer for the same reason).
                        self.pending.reset();
                        return Flow::Restart;
                    }
                }
            }
            UiCommand::UpdateLocalHub {
                host,
                port,
                token,
            } => {
                // The local-row Edit form's save. The file feeds only the
                // LOCAL dial, so this is UpdateServer's was_active rule in
                // its local edition: restart (re-run ensure_hub, which
                // re-reads the file) only when local is the active target.
                let env = BootstrapEnv::from_env();
                match protocol::bootstrap::plan_remote_edit(
                    &protocol::bootstrap::user_config_path(&env),
                    &host,
                    port,
                    &token,
                ) {
                    Ok(plan) => match apply_token_write(&plan) {
                        Ok(()) => {
                            traceln!(
                                "[driver] local hub config written to {}",
                                plan.path.display()
                            );
                            if self.book.active_id.is_none() {
                                self.pending.reset();
                                return Flow::Restart;
                            }
                        }
                        Err(e) => {
                            traceln!("[driver] local hub config write failed: {e}");
                        }
                    },
                    Err(e) => {
                        traceln!("[driver] local hub config plan failed: {e}");
                    }
                }
            }
            UiCommand::UpgradeHub => {
                if !self.hub_upgrade_busy
                    && matches!(
                        self.phase,
                        Phase::Discovering | Phase::Connected | Phase::Reconnecting
                    )
                {
                    self.hub_upgrade_busy = true;
                    self.hub_upgrade_note = None;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub.upgrade_hub().await;
                        let _ = tx.send(LoopEvent::HubUpgraded(result));
                    });
                }
            }
            UiCommand::SetUpdateChannel { channel } => {
                if self.update_channel != channel {
                    crate::ui_prefs::store_update_channel(&channel);
                    self.update_channel = channel;
                    // TS configSlice `setUpdateChannel`: the open page
                    // refetches so it never shows the other stream's verdict
                    // (and an install never pairs stable's version with
                    // `channel: preview`, which the route refuses).
                    if self.sections[ConfigPageKind::AppUpdate.index()].open {
                        self.spawn_config_section_load(ConfigPageKind::AppUpdate);
                    }
                }
            }
            UiCommand::InstallAppUpdate {
                version,
                url,
                channel,
            } => {
                let panel = &mut self.sections[ConfigPageKind::AppUpdate.index()];
                if !panel.busy
                    && matches!(
                        self.phase,
                        Phase::Discovering | Phase::Connected | Phase::Reconnecting
                    )
                {
                    panel.busy = true;
                    // A fresh install clears the last outcome so the poll's
                    // in-flight progress (the payload's `install` block)
                    // paints instead of a stale verdict.
                    panel.install = None;
                    self.next_app_update_poll_at = now + APP_UPDATE_POLL_MS;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub
                            .install_app_update(&version, &url, Some(&channel))
                            .await
                            .map(|_| ());
                        let _ = tx.send(LoopEvent::AppUpdateInstalled(result));
                    });
                }
            }
            UiCommand::SendPrompt { text, images } => {
                if let Some(tab_id) = self.active_tab {
                    let editor_id = self.queue_editor_id.clone();
                    let editing_for_active = self.tab(tab_id).and_then(|t| {
                        let sid = t.core.active_session_id.as_deref()?;
                        let editing = t.queue_editing.as_ref()?;
                        (editing.session_id == sid).then(|| editing.clone())
                    });
                    if let Some(editing) = editing_for_active {
                        if editing.phase == QueueEditPhase::Saving
                            || editing.phase == QueueEditPhase::Locking
                        {
                            // Keep the user's text while lock/save is in flight.
                            let _ = self.ev_tx.send(RuntimeEvent::ComposerPrefill(PromptDraft {
                                text,
                                images,
                            }));
                        } else {
                            let mut still_valid = false;
                            let mut submitted = false;
                            let mut refusal = None;
                            let has_images = !images.is_empty();
                            if let Some(t) = self.tab_mut(tab_id) {
                                let item = t
                                    .core
                                    .server_queues
                                    .get(&editing.session_id)
                                    .and_then(|v| {
                                        v.items
                                            .iter()
                                            .find(|i| i.queue_item_id == editing.queue_item_id)
                                    });
                                let lock_theirs = item
                                    .is_some_and(|i| i.edit_locked && !i.locked_by(&editor_id));
                                let lock_lost =
                                    editing.lock_seen && item.is_some_and(|i| !i.edit_locked);
                                still_valid = item.is_some() && !lock_theirs && !lock_lost;
                                if !still_valid {
                                    // Target disappeared or lock changed hands:
                                    // leave edit mode and post as a new message
                                    // (images included).
                                    t.queue_editing = None;
                                } else if !has_images {
                                    if t.core.queue_edit_in_place(
                                        &editing.session_id,
                                        &editing.queue_item_id,
                                        &text,
                                        &editor_id,
                                    ) {
                                        if let Some(e) = t.queue_editing.as_mut() {
                                            e.phase = QueueEditPhase::Saving;
                                        }
                                        submitted = true;
                                    } else if t.core.conn_open
                                        && !t.core.queue_allows(&editing.session_id, "queueEdit")
                                    {
                                        refusal = Some(
                                            t.core
                                                .server_queues
                                                .get(&editing.session_id)
                                                .and_then(|v| v.refused.get("queueEdit").cloned())
                                                .filter(|r| !r.is_empty())
                                                .unwrap_or_else(|| "queueEdit".to_owned()),
                                        );
                                    }
                                }
                            }
                            if !still_valid {
                                self.submit_normal_prompt_on_tab(tab_id, now, text, images);
                            } else if has_images {
                                // Upstream in-place queue edit is text-only:
                                // keep editing mode open and return the draft.
                                self.toast.notify_level(
                                    now,
                                    &t!("chat.queueEditNoImages"),
                                    protocol::toast::ToastLevel::Warning,
                                );
                                let _ =
                                    self.ev_tx.send(RuntimeEvent::ComposerPrefill(PromptDraft {
                                        text,
                                        images,
                                    }));
                            } else if !submitted {
                                let _ = self.ev_tx.send(RuntimeEvent::ComposerPrefill(
                                    PromptDraft {
                                        text,
                                        images: Vec::new(),
                                    },
                                ));
                                if let Some(reason) = refusal {
                                    if let Some(msg) = queue_refusal_text(&reason) {
                                        self.toast.notify(now, &msg);
                                    }
                                }
                            }
                        }
                    } else {
                        self.submit_normal_prompt_on_tab(tab_id, now, text, images);
                    }
                }
            }
            // The server queue commands (tray controls + settings).
            UiCommand::QueueSendNow { queue_item_id } => {
                self.run_queue_command(now, Some("sendQueuedNow"), |core, sid| {
                    core.queue_send_now(sid, &queue_item_id)
                });
            }
            UiCommand::QueueDiscard { queue_item_id } => {
                self.run_queue_command(now, Some("queueEdit"), |core, sid| {
                    core.queue_delete(sid, &queue_item_id)
                });
            }
            UiCommand::QueueReorder {
                queue_item_id,
                direction,
            } => {
                self.run_queue_command(now, Some("queueEdit"), |core, sid| {
                    core.queue_reorder(sid, &queue_item_id, direction)
                });
            }
            UiCommand::QueueSetAutoDrain { auto_drain } => {
                self.run_queue_command(now, None, |core, sid| {
                    core.queue_set_auto_drain(sid, auto_drain)
                });
            }
            UiCommand::QueueSetFollowupMode { guide } => {
                self.run_queue_command(now, Some("setFollowupMode"), |core, sid| {
                    core.queue_set_followup_mode(sid, guide)
                });
            }
            UiCommand::QueueReleaseEdit { queue_item_id } => {
                self.run_queue_command(now, None, |core, sid| {
                    core.queue_release_edit(sid, &queue_item_id)
                });
            }
            UiCommand::QueueCancelEdit => {
                if let Some(tab_id) = self.active_tab {
                    self.cancel_queue_edit_on_tab(tab_id);
                }
            }
            UiCommand::QueueEdit { queue_item_id } => {
                // In-place edit: acquire upstream's edit lock so auto-drain
                // pauses before this item while the user rewrites it in the
                // composer. Any previous edit on this tab releases its lock
                // first.
                if let Some(tab_id) = self.active_tab {
                    let editor_id = self.queue_editor_id.clone();
                    let target = self.tab(tab_id).and_then(|t| {
                        let sid = t.core.active_session_id.clone()?;
                        let item = t.core.server_queues.get(&sid)?.items.iter().find(|i| {
                            i.queue_item_id == queue_item_id && i.is_editable()
                        })?;
                        Some((sid, item.text.clone().unwrap_or_default()))
                    });
                    if let Some((sid, original_text)) = target {
                        self.cancel_queue_edit_on_tab(tab_id);
                        let mut refusal = None;
                        if let Some(t) = self.tab_mut(tab_id) {
                            if t.core.queue_lock_edit(&sid, &queue_item_id, &editor_id) {
                                t.queue_edit_seq = t.queue_edit_seq.wrapping_add(1);
                                t.queue_editing = Some(QueueEditingState {
                                    session_id: sid,
                                    queue_item_id,
                                    phase: QueueEditPhase::Locking,
                                    lock_seen: false,
                                    seq: t.queue_edit_seq,
                                    original_text,
                                });
                            } else if t.core.conn_open && !t.core.queue_allows(&sid, "queueEdit") {
                                refusal = Some(
                                    t.core
                                        .server_queues
                                        .get(&sid)
                                        .and_then(|v| v.refused.get("queueEdit").cloned())
                                        .filter(|r| !r.is_empty())
                                        .unwrap_or_else(|| "queueEdit".to_owned()),
                                );
                            }
                        }
                        if let Some(reason) = refusal {
                            if let Some(msg) = queue_refusal_text(&reason) {
                                self.toast.notify(now, &msg);
                            }
                        }
                    }
                }
            }
            UiCommand::AnswerHeldQueueChoice { disposition } => {
                let mut prefill = None;
                if let Some(t) = self.active_tab_mut() {
                    if let Some(choice) = t.held_choice.take() {
                        match disposition {
                            None => {
                                // Cancel: return the draft to the composer so
                                // the user does not lose their typing.
                                prefill = Some(choice.draft);
                            }
                            Some(disp) => {
                                if t.core.active_session_id.as_deref()
                                    == Some(choice.session_id.as_str())
                                {
                                    if !t.core.send_prompt_with_held_disposition(
                                        now,
                                        choice.draft.clone(),
                                        disp,
                                        choice.queue_item_ids,
                                    ) {
                                        prefill = Some(choice.draft);
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(draft) = prefill {
                    let _ = self.ev_tx.send(RuntimeEvent::ComposerPrefill(draft));
                }
            }
            UiCommand::RetryTab { id } => {
                // The bridge behind an Unsupported tab was updated: handshake
                // again. Any other phase is left alone — its own ladder owns
                // the next dial.
                if self.tab(id).is_some_and(|t| t.state == TabPhase::Unsupported) {
                    traceln!("[driver] tab {id} re-handshaking after a bridge update");
                    self.spawn_connect(id);
                }
            }
            UiCommand::CancelTurn => {
                if let Some(t) = self.active_tab_mut() {
                    if let (Some(sid), Some(conn)) =
                        (t.core.active_session_id.clone(), t.conn.clone())
                    {
                        conn.notify("session/cancel", json!({ "sessionId": sid }));
                    }
                }
            }
            UiCommand::CancelBackground { task } => {
                // An item that is not cancellable any more, or that the
                // session no longer lists, sends nothing: the card that
                // offered the control is about to catch up with its final
                // update.
                let active = self.active_tab;
                if !self
                    .active_tab_mut()
                    .is_some_and(|t| t.core.cancel_background(&task))
                {
                    traceln!(
                        "[driver] tab {active:?}: background item {} no longer cancellable",
                        task.key()
                    );
                }
            }
            UiCommand::DismissBackground { task } => {
                if let Some(t) = self.active_tab_mut() {
                    if let Some(sid) = t.core.active_session_id.clone() {
                        t.core.dismiss_background(&sid, &task.key());
                    }
                }
            }
            UiCommand::SetConfigOption { config_id, value } => {
                if let Some(t) = self.active_tab_mut() {
                    t.core.set_config_option(&config_id, &value);
                }
            }
            UiCommand::EditUserMessage {
                cursor_id,
                new_text,
            } => {
                if let Some(t) = self.active_tab_mut() {
                    t.core.edit_user_message(&cursor_id, &new_text);
                }
            }
            UiCommand::RetryTurn { cursor_id } => {
                if let Some(t) = self.active_tab_mut() {
                    t.core.regenerate(&cursor_id);
                }
            }
            UiCommand::OpenChangeDetail {
                session_id,
                turn_ref,
            } => {
                let tx = self.loop_tx.clone();
                if let Some(t) = self.active_tab_mut() {
                    if !t.change_detail.as_ref().is_some_and(|d| d.applying) {
                        if let Some(conn) = t.conn.clone() {
                            let tab_id = t.id;
                            t.change_detail_seq = t.change_detail_seq.wrapping_add(1);
                            let seq = t.change_detail_seq;
                            t.change_detail = Some(ChangeDetailView {
                                session_id: session_id.clone(),
                                turn_ref: turn_ref.clone(),
                                status: ChangeDetailStatus::Loading,
                                summary: None,
                                files: Vec::new(),
                                preview: RewindPreviewState::Idle,
                                applying: false,
                            });
                            tokio::spawn(async move {
                                let params = json!({
                                    "sessionId": session_id,
                                    "rowId": turn_ref.row_id,
                                    "entityId": turn_ref.entity_id,
                                });
                                let res = conn
                                    .request("_zcode/rewind/file_changes", params)
                                    .await
                                    .map_err(|e| e.0);
                                let _ = tx.send(LoopEvent::ChangeDetailResult {
                                    tab: tab_id,
                                    seq,
                                    session_id,
                                    turn_ref,
                                    result: res,
                                });
                            });
                        }
                    }
                }
            }
            UiCommand::CloseChangeDetail => {
                if let Some(t) = self.active_tab_mut() {
                    if t.change_detail.as_ref().is_some_and(|d| !d.applying) {
                        t.change_detail = None;
                        t.change_detail_seq = t.change_detail_seq.wrapping_add(1);
                    }
                }
            }
            UiCommand::PreviewFileRewind => {
                let tx = self.loop_tx.clone();
                if let Some(t) = self.active_tab_mut() {
                    if let Some(conn) = t.conn.clone() {
                        let tab_id = t.id;
                        let seq = t.change_detail_seq;
                        if let Some(detail) = t.change_detail.as_mut() {
                            if !detail.applying
                                && !matches!(detail.preview, RewindPreviewState::Loading)
                            {
                                detail.preview = RewindPreviewState::Loading;
                                let session_id = detail.session_id.clone();
                                let turn_ref = detail.turn_ref.clone();
                                tokio::spawn(async move {
                                    let params = json!({
                                        "sessionId": session_id,
                                        "rowId": turn_ref.row_id,
                                        "entityId": turn_ref.entity_id,
                                    });
                                    let res = conn
                                        .request("_zcode/rewind/preview", params)
                                        .await
                                        .map_err(|e| e.0);
                                    let _ = tx.send(LoopEvent::RewindPreviewResult {
                                        tab: tab_id,
                                        seq,
                                        session_id,
                                        turn_ref,
                                        result: res,
                                    });
                                });
                            }
                        }
                    }
                }
            }
            UiCommand::ApplyFileRewind => {
                let tx = self.loop_tx.clone();
                if let Some(t) = self.active_tab_mut() {
                    if let Some(conn) = t.conn.clone() {
                        let tab_id = t.id;
                        let seq = t.change_detail_seq;
                        if let Some(detail) = t.change_detail.as_mut() {
                            let can_apply = matches!(
                                &detail.preview,
                                RewindPreviewState::Ready(p)
                                    if p.can_apply && !p.safe_files.is_empty()
                            );
                            if !detail.applying && can_apply {
                                detail.applying = true;
                                let session_id = detail.session_id.clone();
                                let turn_ref = detail.turn_ref.clone();
                                tokio::spawn(async move {
                                    let params = json!({
                                        "sessionId": session_id,
                                        "rowId": turn_ref.row_id,
                                        "entityId": turn_ref.entity_id,
                                    });
                                    let res = conn
                                        .request("_zcode/rewind/apply", params)
                                        .await
                                        .map_err(|e| e.0);
                                    let _ = tx.send(LoopEvent::RewindApplyResult {
                                        tab: tab_id,
                                        seq,
                                        session_id,
                                        turn_ref,
                                        result: res,
                                    });
                                });
                            }
                        }
                    }
                }
            }
            UiCommand::ToggleSessionPin { session_id } => {
                // Local display order only (req 0.4) — persist and repaint;
                // the row sort reads the set on the next snapshot build.
                if self.pinned.0.remove(&session_id) {
                    traceln!("[driver] session {session_id} unpinned");
                } else {
                    self.pinned.0.insert(session_id.clone());
                    traceln!("[driver] session {session_id} pinned");
                }
                crate::ui_prefs::store_pinned_sessions(&self.pinned.0);
            }
            UiCommand::ReopenClosedTab => {
                if let Some(closed) = self.recently_closed.pop() {
                    traceln!(
                        "[driver] reopening closed tab (instance {}, session {:?})",
                        closed.instance_id,
                        closed.session_id
                    );
                    self.open_tab(closed.instance_id, closed.session_id, closed.cwd);
                }
            }
            UiCommand::MentionList { path } => {
                // @-mention (req 0.7): one listing per directory of the
                // active session, cached; a cached or in-flight dir is a
                // no-op (the composer retriggers on every keystroke).
                let Some((instance_id, session_id)) = self.active_fs_target() else {
                    return Flow::Continue;
                };
                let key = format!("{instance_id}|{session_id}|{path}");
                if self.mentions.contains_key(&key)
                    || self.mention_pending.as_deref() == Some(key.as_str())
                {
                    return Flow::Continue;
                }
                self.mention_pending = Some(key.clone());
                let hub = self.hub_client();
                let tx = self.loop_tx.clone();
                tokio::spawn(async move {
                    let result = hub.fs_list(&instance_id, &session_id, &path).await;
                    let _ = tx.send(LoopEvent::MentionListSettled { key, result });
                });
            }
            UiCommand::ForceSendPending => {
                // No active tab is a refusal too: the key was pressed on
                // nothing, and staying quiet is the dead-key symptom.
                let outcome = match self.active_tab_mut() {
                    Some(t) => t.core.force_send_pending(now, None),
                    None => ForceSendOutcome::Refused(ForceSendRefusal::NoSession),
                };
                // The refusal is not silent: an empty composer + Enter on a
                // parked queue that paints nothing reads as a dead key.
                if let ForceSendOutcome::Refused(reason) = outcome {
                    let text = force_send_refusal_text(reason);
                    self.toast.notify(now, &text);
                }
            }
            UiCommand::ForceSendPendingAt { index } => {
                let outcome = match self.active_tab_mut() {
                    Some(t) => t.core.force_send_pending(now, Some(index)),
                    None => ForceSendOutcome::Refused(ForceSendRefusal::NoSession),
                };
                traceln!("[driver] force-send pending[{index}] -> {outcome:?}");
                if let ForceSendOutcome::Refused(reason) = outcome {
                    let text = force_send_refusal_text(reason);
                    self.toast.notify(now, &text);
                }
            }
            UiCommand::DiscardPending { index } => {
                if let Some(t) = self.active_tab_mut() {
                    t.core.discard_pending(index);
                }
            }
            UiCommand::EditPending { index } => {
                let draft = self
                    .active_tab_mut()
                    .and_then(|t| t.core.edit_pending(index));
                if let Some(draft) = draft {
                    let _ = self
                        .ev_tx
                        .send(RuntimeEvent::ComposerPrefill(draft));
                }
            }
            UiCommand::LoadEarlier => {
                if let Some(t) = self.active_tab_mut() {
                    t.core.load_earlier(now);
                }
            }
            UiCommand::Retry => {
                self.close_all_tabs();
                return Flow::Restart;
            }
            UiCommand::SelectTab { id } => {
                if self.tab(id).is_some() {
                    self.active_tab = Some(id);
                }
            }
            UiCommand::CloseTab { id } => {
                self.close_tab(id, now);
            }
            UiCommand::MoveTab { id, before_id } => {
                // A drop on the dragged tab's own slot is a no-op; without
                // the guard the target lookup would fail after the remove
                // and the tab would fall through to the END slot.
                if before_id == Some(id) {
                    return Flow::Continue;
                }
                if let Some(at) = self.tabs.iter().position(|t| t.id == id) {
                    let tab = self.tabs.remove(at);
                    match before_id.and_then(|b| self.tabs.iter().position(|t| t.id == b)) {
                        Some(to) => self.tabs.insert(to, tab),
                        None => self.tabs.push(tab),
                    }
                }
            }
            UiCommand::CloseOtherTabs { id } => {
                // A vanished anchor (closed between the render that built the
                // menu and the click) must not close the whole strip.
                if self.tabs.iter().any(|t| t.id == id) {
                    let was_active = self.active_tab;
                    let others: Vec<u64> =
                        self.tabs.iter().filter(|t| t.id != id).map(|t| t.id).collect();
                    for other in others {
                        self.close_tab(other, now);
                    }
                    self.refocus_batch_close(id, was_active);
                }
            }
            UiCommand::CloseRightTabs { id } => {
                let was_active = self.active_tab;
                let right: Vec<u64> = match self.tabs.iter().position(|t| t.id == id) {
                    Some(at) => self.tabs[at + 1..].iter().map(|t| t.id).collect(),
                    None => Vec::new(),
                };
                for rid in right {
                    self.close_tab(rid, now);
                }
                self.refocus_batch_close(id, was_active);
            }
            UiCommand::OpenSession {
                instance_id,
                session_id,
            } => {
                // A tab already holding this session just activates
                // (appStore openSession's same-session branch).
                self.open_session_by_id(session_id, instance_id);
            }
            UiCommand::NewSessionToggle => {
                self.new_session.open = !self.new_session.open;
                if self.new_session.open {
                    // Cached-then-fetch (the TS dialog's pair): the cached
                    // list paints at once and EVERY open re-reads it — the
                    // known list moves between visits (tombstones, new
                    // projects), and a create aimed at a stale row is the
                    // hub's 502/403.
                    self.spawn_new_session_projects();
                    // The engine picker never waits for the catalog: the
                    // default engine is creatable at once and the picker
                    // appears when the answer lands.
                    self.spawn_engines_load(false);
                } else {
                    // In-flight reads belong to the closed sheet; the browse
                    // sub-view dies with it (the TS dialog unmounts), and so
                    // does the engine picked in it — the next sheet opens on
                    // the default engine.
                    self.new_session.seq += 1;
                    self.new_session.creating = None;
                    self.new_session.browse = None;
                    self.new_session.engine = None;
                }
            }
            UiCommand::NewSessionPickEngine { engine } => {
                // Mid-create the pick stays what the create asked for.
                if self.new_session.creating.is_none() && self.engine_offered(engine.as_deref()) {
                    self.new_session.engine = engine;
                }
            }
            UiCommand::EnginesRefresh => self.spawn_engines_load(true),
            UiCommand::NewSessionBrowse { path } => {
                if self.new_session.browse.is_none() {
                    self.new_session.browse = Some(FsBrowseView::default());
                }
                self.spawn_new_session_browse(path);
            }
            UiCommand::NewSessionCloseBrowse => {
                self.new_session.browse = None;
            }
            UiCommand::NewSessionCreate { workspace_path } => {
                if self.new_session.creating.is_some() {
                    return Flow::Continue; // mid-create — no navigation
                }
                self.spawn_new_session_create(workspace_path);
            }
            UiCommand::OpenHistorySession {
                workspace_path,
                session_id,
            } => {
                let mut unarchive_instance = None;
                let mut engine = None;
                if let Some(sel) = self.history.selected.as_mut() {
                    if sel.resuming.is_some() {
                        return Flow::Continue;
                    }
                    if sel
                        .rows
                        .iter()
                        .any(|r| r.session_id == session_id && r.archived == Some(true))
                        && !sel.instance_id.is_empty()
                    {
                        unarchive_instance = Some(sel.instance_id.clone());
                    }
                    sel.resuming = Some(session_id.clone());
                    sel.error = None;
                    engine = sel.engine.clone();
                }
                self.spawn_resume(workspace_path, session_id, unarchive_instance, engine);
            }
            UiCommand::HistoryToggle => {
                self.history.open = !self.history.open;
                if self.history.open {
                    // Cached-then-fetch (the TS dialog's pair): the cached
                    // chooser paints at once and EVERY open re-reads it —
                    // the known list moves between visits.
                    self.spawn_history_projects();
                    // The engine switch rides on the catalog: read it with
                    // the chooser, never blocking the default listing.
                    self.spawn_engines_load(false);
                } else {
                    // A load-more still in flight belongs to the view we are
                    // leaving (the TS back() invalidation), and the open
                    // project's page dies with the dialog (the TS unmount):
                    // a reopen starts at the chooser, never at a session
                    // list whose rows may no longer resume.
                    self.history.seq += 1;
                    self.history.selected = None;
                }
            }
            UiCommand::HistoryOpenProject { workspace_path } => {
                self.history.seq += 1;
                self.history.selected = Some(HistorySelectedInner {
                    workspace_path: workspace_path.clone(),
                    loading_page: true,
                    ..Default::default()
                });
                // A project opens on the default engine's listing.
                self.spawn_history_page(workspace_path, None, None);
            }
            UiCommand::HistorySwitchEngine {
                workspace_path,
                engine,
            } => {
                // Another engine is reachable only while it may be picked.
                if !self.engine_offered(engine.as_deref()) {
                    return Flow::Continue;
                }
                let same = self
                    .history
                    .selected
                    .as_ref()
                    .is_some_and(|s| s.workspace_path == workspace_path && s.engine == engine);
                if same {
                    return Flow::Continue;
                }
                // Replaces the view even while a page is still waking: the
                // sequence bump retires the old load, the new one owns the
                // spinner from here (the TS `switchEngine`).
                self.history.seq += 1;
                self.history.selected = Some(HistorySelectedInner {
                    workspace_path: workspace_path.clone(),
                    engine: engine.clone(),
                    loading_page: true,
                    ..Default::default()
                });
                self.spawn_history_page(workspace_path, None, engine);
            }
            UiCommand::HistoryBack => {
                self.history.seq += 1;
                self.history.selected = None;
            }
            UiCommand::HistoryLoadMore => {
                let Some(sel) = self.history.selected.as_ref() else { return Flow::Continue };
                if sel.loading_page || sel.loading_more || sel.next_cursor.is_none() {
                    return Flow::Continue;
                }
                let cursor = sel.next_cursor.clone();
                let workspace_path = sel.workspace_path.clone();
                let engine = sel.engine.clone();
                if let Some(sel) = self.history.selected.as_mut() {
                    sel.loading_more = true;
                }
                // seq NOT bumped: this view owns the sequence until
                // back/openProject (the TS loadMore contract).
                self.spawn_history_page(workspace_path, cursor, engine);
            }
            UiCommand::RefreshSessions => {
                self.spawn_discovery(true);
            }
            UiCommand::RenameSession {
                instance_id,
                session_id,
                title,
            } => {
                // appStore renameSession: trim, cap at 80, no-op when empty.
                // The cap counts chars (TS slices UTF-16 code units); both
                // spell "a title line", never a wire-format constraint.
                let title = title.trim().chars().take(80).collect::<String>();
                if title.is_empty() {
                    return Flow::Continue;
                }
                // A connection that holds the session renames over the
                // standard `session/set_title`; the hub REST route stays for
                // a session no tab holds (the history dialog).
                if !self.spawn_session_set_title(
                    instance_id.clone(),
                    session_id.clone(),
                    title.clone(),
                ) {
                    self.spawn_session_rename(instance_id, session_id, title);
                }
            }
            UiCommand::CloseSession {
                instance_id,
                session_id,
            } => {
                self.spawn_session_close(instance_id, session_id);
            }
            UiCommand::DeleteHistorySession { session_id } => {
                let Some(sel) = self.history.selected.as_mut() else {
                    return Flow::Continue;
                };
                // One delete at a time, and only once the first page named
                // the serving instance (the TS `instanceId` guard).
                if sel.deleting.is_some() || sel.instance_id.is_empty() {
                    return Flow::Continue;
                }
                sel.deleting = Some(session_id.clone());
                sel.error = None;
                // The tombstoned session's persisted readouts go with it —
                // a deleted id never re-attaches, but a stale file entry
                // outlives the session it described (batch T).
                self.readouts.remove(&session_id);
                if let Err(e) = self.readouts.save(&readouts_path()) {
                    traceln!("[driver] readout store write failed: {e}");
                }
                let instance = sel.instance_id.clone();
                self.spawn_history_delete(instance, session_id);
            }
            UiCommand::DeleteSession {
                instance_id,
                session_id,
                workspace_path,
            } => {
                self.readouts.remove(&session_id);
                if let Err(e) = self.readouts.save(&readouts_path()) {
                    traceln!("[driver] readout store write failed: {e}");
                }
                self.spawn_session_delete(instance_id, session_id, workspace_path);
            }
            UiCommand::DeleteProject { workspace_path } => {
                if self.history.deleting_project.is_some() {
                    return Flow::Continue;
                }
                self.history.deleting_project = Some(workspace_path.clone());
                self.history.projects_error = None;
                self.spawn_project_delete(workspace_path);
            }
            UiCommand::ArchiveSession {
                instance_id,
                session_id,
                archived,
            } => {
                self.spawn_session_archive(instance_id, session_id, archived, false);
            }
            UiCommand::ArchiveHistorySession {
                session_id,
                archived,
            } => {
                let Some(sel) = self.history.selected.as_mut() else {
                    return Flow::Continue;
                };
                if sel.archiving.is_some() || sel.instance_id.is_empty() {
                    return Flow::Continue;
                }
                sel.archiving = Some(session_id.clone());
                sel.error = None;
                let instance = sel.instance_id.clone();
                self.spawn_session_archive(instance, session_id, archived, true);
            }
            UiCommand::AnswerPermission {
                request_id,
                option_id,
            } => {
                if let Some(t) = self.active_tab_mut() {
                    // First answer wins; an unknown id (race already lost or
                    // settled) is a no-op, exactly like the TS store.
                    if let Some(out) = t.approvals.answer_permission(request_id, &option_id) {
                        if let Some(responder) = t.responders.remove(&request_id) {
                            responder.send(out.result);
                        }
                        for sid in &out.cleared_sessions {
                            let awaiting = t.approvals.has_pending(sid);
                            t.core.set_activity_awaiting(sid, awaiting);
                        }
                    }
                }
            }
            UiCommand::AnswerElicitation {
                request_id,
                answers,
            } => {
                if let Some(t) = self.active_tab_mut() {
                    if let Some(out) = t.approvals.answer_elicitation(request_id, answers.as_ref())
                    {
                        if let Some(responder) = t.responders.remove(&request_id) {
                            responder.send(out.result);
                        }
                        for sid in &out.cleared_sessions {
                            let awaiting = t.approvals.has_pending(sid);
                            t.core.set_activity_awaiting(sid, awaiting);
                        }
                    }
                }
            }
            UiCommand::DismissToast => {
                self.toast.dismiss();
            }
            UiCommand::DismissNotice => {
                if let Some(t) = self.active_tab_mut() {
                    t.notice = None;
                }
            }
            UiCommand::OpenSystemStatus => {
                self.system.open = true;
                // Seed a read on EVERY open (the TS ZCodeConfigScreen mount
                // effect — not only the first): a reopened page refreshes
                // over its surviving snapshot.
                self.spawn_system_stats(now);
                // Cross-client pending-restart probe (see
                // maybe_spawn_pending_restart_check).
                self.maybe_spawn_pending_restart_check();
            }
            UiCommand::CloseSystemStatus => {
                self.system.open = false;
            }
            UiCommand::RefreshSystemStatus => {
                self.spawn_system_stats(now);
            }
            UiCommand::DismissConfigNotice => {
                self.config_notice = None;
                self.notice_deadline = None;
            }
            UiCommand::RestartBackend => {
                self.spawn_backend_restart();
            }
            UiCommand::OpenModels => {
                self.models.open = true;
                // The TS mount pair, on EVERY open (not only the first): a
                // reopened page refreshes over its surviving payload, and
                // the probe only runs while the verdict is still unknown.
                if self.models.supported.is_none() {
                    self.spawn_config_probe();
                }
                self.spawn_models_load();
                // Cross-client pending-restart probe (see
                // maybe_spawn_pending_restart_check).
                self.maybe_spawn_pending_restart_check();
            }
            UiCommand::CloseModels => {
                self.models.open = false;
            }
            UiCommand::RefreshModels => {
                self.spawn_models_load();
            }
            UiCommand::UpsertModel { body } => {
                // One write at a time (the form's Save disables while busy;
                // this is the same guard on the driver side).
                if !self.models.busy {
                    self.spawn_model_upsert(body);
                }
            }
            UiCommand::CreateProvider {
                provider_name,
                api_type,
                base_url,
                api_key,
            } => {
                if !self.models.busy {
                    self.models.busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub
                            .create_provider(
                                &provider_name,
                                api_type.as_deref(),
                                base_url.as_deref(),
                                api_key.as_deref(),
                            )
                            .await
                            // The created id rides the response, not the UI —
                            // the section reload lands the new row either way.
                            .map(|c| WriteEffect {
                                ok: c.ok,
                                effect: c.effect,
                                error: None,
                            });
                        let _ = tx.send(LoopEvent::ModelUpsert { result });
                    });
                }
            }
            UiCommand::RemoveProvider { provider_id } => {
                if !self.models.busy {
                    self.models.busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub.remove_provider(&provider_id).await;
                        let _ = tx.send(LoopEvent::ModelUpsert { result });
                    });
                }
            }
            UiCommand::ReorderProviders { provider_ids } => {
                if !self.models.busy {
                    self.models.busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub.reorder_providers(&provider_ids).await;
                        let _ = tx.send(LoopEvent::ModelUpsert { result });
                    });
                }
            }
            UiCommand::RemoveModel {
                provider_id,
                model_id,
            } => {
                if !self.models.busy {
                    self.models.busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub.remove_model(&provider_id, &model_id).await;
                        let _ = tx.send(LoopEvent::ModelUpsert { result });
                    });
                }
            }
            UiCommand::UpdateProvider {
                provider_id,
                enabled,
                provider_name,
                base_url,
                api_type,
                api_key,
            } => {
                if !self.models.busy {
                    self.models.busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let mut body = serde_json::Map::new();
                        if let Some(v) = enabled {
                            body.insert("enabled".into(), serde_json::json!(v));
                        }
                        if let Some(v) = provider_name {
                            body.insert("providerName".into(), serde_json::json!(v));
                        }
                        if let Some(v) = base_url {
                            body.insert("baseUrl".into(), serde_json::json!(v));
                        }
                        if let Some(v) = api_type {
                            body.insert("apiType".into(), serde_json::json!(v));
                        }
                        if let Some(v) = api_key {
                            body.insert("apiKey".into(), serde_json::json!(v));
                        }
                        let result = hub
                            .update_provider(&provider_id, serde_json::Value::Object(body))
                            .await;
                        let _ = tx.send(LoopEvent::ModelUpsert { result });
                    });
                }
            }
            UiCommand::OpenUsage => {
                // A fresh page mount (UsagePage.tsx): platform tab first —
                // the account-level view the page leads with — then the
                // mount loads.
                self.usage.open = true;
                self.usage.tab = UsageTab::Platform;
                self.spawn_usage_loads();
                // Cross-client pending-restart probe (see
                // maybe_spawn_pending_restart_check).
                self.maybe_spawn_pending_restart_check();
            }
            UiCommand::CloseUsage => {
                self.usage.open = false;
            }
            UiCommand::UsageTab { platform } => {
                self.usage.tab = if platform {
                    UsageTab::Platform
                } else {
                    UsageTab::Local
                };
                // The TS tab switch REMOUNTS the tab component, whose effect
                // refetches the section (default range included) — so a
                // switch always reads, even switching back.
                self.spawn_usage_section(None);
            }
            UiCommand::UsageRange { platform, range } => {
                self.usage.tab = if platform {
                    UsageTab::Platform
                } else {
                    UsageTab::Local
                };
                self.spawn_usage_section(Some(range));
            }
            UiCommand::OpenQuota => {
                self.quota.open = true;
                // The TS mount pair, on EVERY open (not only the first): the
                // /settings/all snapshot (capability + card eligibility) and
                // the quota read — a reopened page refreshes over its
                // surviving payloads.
                self.spawn_quota_settings_all();
                self.spawn_quota_usage();
                // Cross-client pending-restart probe (see
                // maybe_spawn_pending_restart_check).
                self.maybe_spawn_pending_restart_check();
            }
            UiCommand::CloseQuota => {
                self.quota.open = false;
            }
            UiCommand::RefreshQuota => {
                self.spawn_quota_usage();
            }
            UiCommand::QuotaPickProvider { provider_id } => {
                // The picker chips disable while busy (TS `resetBusy`).
                if !self.quota.busy {
                    self.spawn_quota_cards(provider_id);
                }
            }
            UiCommand::QuotaSpendCard {
                provider_id,
                nonce,
                reset_type,
            } => {
                // The view captured both halves at the confirmation; refuse
                // an unspendable pair (TS `if (!spendProviderId ||
                // !spendNonce) return`) and a provider switched since (the
                // nonce was minted for another inventory — spending it would
                // burn the wrong card).
                if provider_id.is_empty() || nonce.is_empty() {
                    return Flow::Continue;
                }
                if self
                    .quota
                    .provider_id
                    .as_deref()
                    .is_some_and(|p| p != provider_id)
                {
                    return Flow::Continue;
                }
                if !self.quota.busy {
                    self.spawn_quota_spend(provider_id, nonce, reset_type);
                }
            }
            // ---- Session Files (batch F) ----
            UiCommand::FilesNavigate { path } => {
                self.spawn_files_list(path);
            }
            UiCommand::FilesView { path } => {
                self.spawn_files_view(path);
            }
            UiCommand::FilesCloseView => {
                self.files.viewing = None;
            }
            // ---- ZCode config sections (batch I) ----
            UiCommand::OpenConfigPage { page } => {
                self.sections[page.index()].open = true;
                // Reopening the skills page always re-enters the list — a
                // detail left open by the last visit would paint stale data.
                if page == ConfigPageKind::Skills {
                    let panel = &mut self.sections[page.index()];
                    panel.skill_detail_path = None;
                    panel.skill_detail = None;
                    panel.skill_detail_error = None;
                }
                // The TS mount pair, on EVERY open (not only the first): a
                // reopened page refreshes over its surviving payload.
                if self.sections[page.index()].supported.is_none() {
                    self.spawn_config_section_probe(page);
                }
                self.spawn_config_section_load(page);
                // The MCP page's status dots read the per-instance health
                // route (best-effort — no instance, no dots).
                if page == ConfigPageKind::Mcp {
                    self.spawn_mcp_status_load();
                }
                // The Agents page's picker reads the models section (TS
                // AgentsPage's `loadConfigSection("models")` effect); the
                // entry screen's snapshot may not have carried it.
                if page == ConfigPageKind::Agents && self.models.models.is_none() {
                    self.spawn_models_load();
                }
                // Cross-client pending-restart probe (see
                // maybe_spawn_pending_restart_check).
                self.maybe_spawn_pending_restart_check();
            }
            UiCommand::CloseConfigPage { page } => {
                self.sections[page.index()].open = false;
            }
            UiCommand::RefreshConfigPage { page } => {
                self.spawn_config_section_load(page);
                if page == ConfigPageKind::Mcp {
                    self.spawn_mcp_status_load();
                }
                // A refresh while the detail is open re-reads it too — the
                // body it paints is as stale as the list otherwise.
                if page == ConfigPageKind::Skills {
                    let path = self.sections[page.index()].skill_detail_path.clone();
                    if let Some(path) = path {
                        self.spawn_skill_detail_load(path);
                    }
                }
            }
            UiCommand::SetSkillEnabled { path, enable } => {
                // One write at a time per page (the switches disable while
                // busy; this is the same guard on the driver side).
                if !self.sections[ConfigPageKind::Skills.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Skills,
                        &[ConfigPageKind::Skills],
                        async move { hub.set_skill_enabled(&path, enable).await },
                    );
                }
            }
            UiCommand::CopySkillToUser { path } => {
                if !self.sections[ConfigPageKind::Skills.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Skills,
                        &[ConfigPageKind::Skills],
                        async move { hub.copy_skill_to_user(&path).await },
                    );
                }
            }
            UiCommand::DeleteSkill { path } => {
                if !self.sections[ConfigPageKind::Skills.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Skills,
                        &[ConfigPageKind::Skills],
                        async move { hub.delete_skill(&path).await },
                    );
                }
            }
            UiCommand::OpenSkillDetail { path } => {
                self.spawn_skill_detail_load(path);
            }
            UiCommand::CloseSkillDetail => {
                let panel = &mut self.sections[ConfigPageKind::Skills.index()];
                panel.skill_detail_path = None;
                panel.skill_detail = None;
                panel.skill_detail_error = None;
            }
            UiCommand::UpsertMcpServer { name, body } => {
                if !self.sections[ConfigPageKind::Mcp.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Mcp,
                        &[ConfigPageKind::Mcp],
                        async move { hub.upsert_mcp_server(&name, body).await },
                    );
                }
            }
            UiCommand::SetMcpEnabled { name, enable } => {
                if !self.sections[ConfigPageKind::Mcp.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Mcp,
                        &[ConfigPageKind::Mcp],
                        async move { hub.set_mcp_enabled(&name, enable).await },
                    );
                }
            }
            UiCommand::DeleteMcpServer { name } => {
                if !self.sections[ConfigPageKind::Mcp.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Mcp,
                        &[ConfigPageKind::Mcp],
                        async move { hub.remove_mcp_server(&name).await },
                    );
                }
            }
            UiCommand::SetHooksEnabled { enabled } => {
                if !self.sections[ConfigPageKind::Hooks.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Hooks,
                        &[ConfigPageKind::Hooks],
                        async move { hub.set_hooks_enabled(enabled).await },
                    );
                }
            }
            UiCommand::UpdateHookEntry {
                event,
                matcher_index,
                hook_index,
                patch,
            } => {
                if !self.sections[ConfigPageKind::Hooks.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Hooks,
                        &[ConfigPageKind::Hooks],
                        async move {
                            hub.update_hook(&event, matcher_index, hook_index, patch)
                                .await
                        },
                    );
                }
            }
            UiCommand::AddHookEntry {
                event,
                matcher,
                body,
            } => {
                if !self.sections[ConfigPageKind::Hooks.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Hooks,
                        &[ConfigPageKind::Hooks],
                        async move { hub.add_hook(&event, &matcher, body).await },
                    );
                }
            }
            UiCommand::RemoveHookEntry {
                event,
                matcher_index,
                hook_index,
                command,
            } => {
                if !self.sections[ConfigPageKind::Hooks.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Hooks,
                        &[ConfigPageKind::Hooks],
                        async move {
                            hub.remove_hook(&event, matcher_index, hook_index, &command)
                                .await
                        },
                    );
                }
            }
            UiCommand::SetAgentEnabled { name, enable } => {
                if !self.sections[ConfigPageKind::Agents.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Agents,
                        &[ConfigPageKind::Agents],
                        async move { hub.set_agent_enabled(&name, enable).await },
                    );
                }
            }
            UiCommand::UpsertAgent { name, body } => {
                if !self.sections[ConfigPageKind::Agents.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Agents,
                        &[ConfigPageKind::Agents],
                        async move { hub.upsert_agent(&name, body).await },
                    );
                }
            }
            UiCommand::DeleteAgent { name } => {
                if !self.sections[ConfigPageKind::Agents.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Agents,
                        &[ConfigPageKind::Agents],
                        async move { hub.delete_agent(&name).await },
                    );
                }
            }
            UiCommand::SetBuiltInAgentModel { name, selection } => {
                if !self.sections[ConfigPageKind::Agents.index()].busy {
                    let hub = self.settings_client();
                    // Clearing sends providerId+modelId as null TOGETHER — the
                    // route's documented clear shape, and the only way to
                    // restore inheritance.
                    let body = match selection {
                        Some(s) => protocol::settings::AgentUpsert {
                            provider_id: Some(Some(s.provider_id)),
                            model_id: Some(Some(s.model_id)),
                            reasoning_level: s.reasoning_level,
                            ..Default::default()
                        },
                        None => protocol::settings::AgentUpsert {
                            provider_id: Some(None),
                            model_id: Some(None),
                            ..Default::default()
                        },
                    };
                    self.spawn_config_write(
                        ConfigPageKind::Agents,
                        &[ConfigPageKind::Agents],
                        async move { hub.upsert_agent(&name, body).await },
                    );
                }
            }
            UiCommand::TestModelConnectivity {
                provider_id,
                model_id,
            } => {
                let hub = self.settings_client();
                let tx = self.loop_tx.clone();
                self.model_test_pending = Some((provider_id.clone(), model_id.clone()));
                tokio::spawn(async move {
                    let result = hub.test_model_connectivity(&provider_id, &model_id).await;
                    let _ = tx.send(LoopEvent::ModelTestSettled {
                        provider_id,
                        model_id,
                        result,
                    });
                });
            }
            UiCommand::RestoreBackup { file, path } => {
                if !self.sections[ConfigPageKind::Backups.index()].busy {
                    let hub = self.settings_client();
                    self.spawn_config_write(
                        ConfigPageKind::Backups,
                        &[
                            ConfigPageKind::Skills,
                            ConfigPageKind::Mcp,
                            ConfigPageKind::Hooks,
                            ConfigPageKind::Agents,
                        ],
                        async move { hub.restore_backup(&file, &path).await },
                    );
                }
            }
            // ---- Workflows page + gate (batch J) ----
            UiCommand::OpenWorkflows => {
                self.workflows.open = true;
                // The TS mount pair: the overview read on EVERY open (the
                // poll re-arms from its answer) plus the gate probe while
                // its verdict is unknown.
                let now = self.clock.now_ms();
                self.spawn_workflow_overview(now);
                if self.workflows.gate.is_none() {
                    self.spawn_workflow_gate_probe();
                }
                // Cross-client pending-restart probe (see
                // maybe_spawn_pending_restart_check).
                self.maybe_spawn_pending_restart_check();
            }
            UiCommand::CloseWorkflows => {
                self.workflows.open = false;
                self.workflows.detail = None;
                self.workflows.run = None;
                self.workflows.workflow_seq += 1;
            }
            UiCommand::RefreshWorkflows => {
                let now = self.clock.now_ms();
                self.spawn_workflow_overview(now);
            }
            UiCommand::OpenWorkflowDetail {
                scope,
                name,
                instance_id,
            } => {
                self.workflows.workflow_seq += 1;
                self.workflows.detail = Some(WorkflowDetailPanel {
                    seq: self.workflows.workflow_seq,
                    scope,
                    name,
                    instance_id,
                    loading: false,
                    detail: None,
                    runs: None,
                    summaries: HashMap::new(),
                    busy: false,
                    next_runs_poll_at: 0,
                });
                self.spawn_workflow_detail_loads();
            }
            UiCommand::CloseWorkflowDetail => {
                self.workflows.detail = None;
                self.workflows.workflow_seq += 1;
                // The overview re-reads on back (TS WorkflowDetail's
                // onBack): badges follow whatever the run just did.
                let now = self.clock.now_ms();
                self.spawn_workflow_overview(now);
            }
            UiCommand::StartWorkflow {
                scope,
                name,
                instance_id,
                args,
            } => {
                if !self.workflows.busy {
                    self.workflows.busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub
                            .workflow_start(&instance_id, scope, &name, args, None)
                            .await;
                        let _ = tx.send(LoopEvent::WorkflowStarted {
                            scope,
                            name,
                            instance_id,
                            result,
                        });
                    });
                }
            }
            UiCommand::WorkflowPromoteGlobal { name } => {
                // Promote-to-global rides the chat-prefill path (the
                // desktop's launcher does exactly this — no dedicated
                // REST); the prompt mirrors the TS app's wording.
                let prompt = format!(
                    "Please promote the saved workflow \"{name}\" from this project's scope to \
                     the global scope: move the file under ~/.zcode/workflows/ keeping its \
                     script, description, whenToUse and args declaration unchanged, then remove \
                     the project copy. If it is inherently bound to this project and cannot be \
                     generalized meaningfully, say why and stop without saving."
                );
                self.workflows.open = false;
                self.workflows.detail = None;
                if self.active_tab.is_none() {
                    let now = self.clock.now_ms();
                    self.toast.notify(
                        now,
                        "prompt staged — open a session to review and send it",
                    );
                }
                let _ = self.ev_tx.send(RuntimeEvent::ComposerPrefill(PromptDraft {
                    text: prompt,
                    images: Vec::new(),
                }));
            }
            UiCommand::UpdateWorkflowMeta {
                scope,
                name,
                instance_id,
                meta,
            } => {
                // Only the OPEN page's write rides (a stale form's submit
                // after a back must not fire).
                if let Some(d) = &self.workflows.detail {
                    if !d.busy {
                        let seq = d.seq;
                        self.workflows.detail.as_mut().unwrap().busy = true;
                        let hub = self.settings_client();
                        let tx = self.loop_tx.clone();
                        tokio::spawn(async move {
                            let result =
                                hub.workflow_update_meta(&instance_id, scope, &name, meta).await;
                            let _ = tx.send(LoopEvent::WorkflowMetaUpdated { seq, result });
                        });
                    }
                }
            }
            UiCommand::MoveWorkflowToProject {
                scope,
                name,
                instance_id,
            } => {
                // The button lives on the open detail page — no page, no
                // write (and the seq guard below drops late answers).
                if let Some(d) = &self.workflows.detail {
                    if !d.busy && !self.workflows.busy {
                        self.workflows.busy = true;
                        let seq = d.seq;
                        let hub = self.settings_client();
                        let tx = self.loop_tx.clone();
                        tokio::spawn(async move {
                            let result = hub.workflow_move(&instance_id, scope, &name).await;
                            let _ = tx.send(LoopEvent::WorkflowMoved { seq, result });
                        });
                    }
                }
            }
            UiCommand::DeleteWorkflow {
                scope,
                name,
                instance_id,
            } => {
                if let Some(d) = &self.workflows.detail {
                    if !d.busy && !self.workflows.busy {
                        self.workflows.busy = true;
                        let seq = d.seq;
                        let hub = self.settings_client();
                        let tx = self.loop_tx.clone();
                        tokio::spawn(async move {
                            let result = hub.workflow_delete(&instance_id, scope, &name).await;
                            let _ = tx.send(LoopEvent::WorkflowDeleted { seq, result });
                        });
                    }
                }
            }
            UiCommand::WorkflowCreateViaChat { instance_id } => {
                if !self.workflows.busy {
                    self.workflows.busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub.workflow_create_prompt(&instance_id, None).await;
                        let _ = tx.send(LoopEvent::WorkflowCreatePrompt(result));
                    });
                }
            }
            UiCommand::WorkflowResumeRun {
                run_id,
                session_id,
                name,
                instance_id,
            } => {
                if !self.workflows.busy {
                    self.workflows.busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub.workflow_resume(&instance_id, &run_id, &session_id, name.as_deref()).await;
                        let _ = tx.send(LoopEvent::WorkflowRunResumed {
                            session_id,
                            instance_id,
                            result,
                        });
                    });
                }
            }
            UiCommand::WorkflowStopRun {
                run_id,
                session_id,
                instance_id,
            } => {
                // No owning instance: a tab that lists the run as background
                // work stops it over its own socket. Only a run nobody
                // lists falls through to the hub route's error.
                let over_socket = instance_id.as_deref().is_none_or(str::is_empty)
                    && self.stop_listed_workflow_run(&session_id, &run_id);
                if !over_socket && !self.workflows.busy {
                    self.workflows.busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        // The hub route: it reaches ANY instance and stops
                        // the run inside the owner bridge. A 409 (already
                        // settled) stays as the answer: nothing is left to
                        // cancel, and the settle refresh takes over.
                        let result = match instance_id.as_deref() {
                            Some(iid) if !iid.is_empty() => {
                                hub.workflow_stop(iid, &run_id, &session_id).await
                            }
                            _ => Err(SettingsApiError::Network(
                                "no instance owns this run".to_string(),
                            )),
                        };
                        let _ = tx.send(LoopEvent::WorkflowRunStopped(result));
                    });
                }
            }
            UiCommand::DismissWorkflowRun {
                instance_id,
                run_id,
            } => {
                if !self.workflows.busy {
                    self.workflows.busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub.dismiss_workflow_run(&instance_id, &run_id).await;
                        let _ = tx.send(LoopEvent::WorkflowRunDismissed { run_id, result });
                    });
                }
            }
            UiCommand::DismissWorkflowRuns {
                instance_id,
                run_ids,
            } => {
                if !self.workflows.busy {
                    self.workflows.busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub.dismiss_workflow_runs(&instance_id, &run_ids).await;
                        let _ = tx.send(LoopEvent::WorkflowRunsDismissed(result));
                    });
                }
            }
            UiCommand::OpenWorkflowRun {
                instance_id,
                session_id,
                run_id,
                name,
            } => {
                self.workflows.workflow_seq += 1;
                self.workflows.run = Some(WorkflowRunPanel {
                    seq: self.workflows.workflow_seq,
                    instance_id,
                    session_id,
                    run_id,
                    name,
                    // The first poll tick comes one interval after the mount
                    // (TS setInterval) — the open's own head read covers now.
                    next_poll_at: self.clock.now_ms() + WORKFLOW_RUN_POLL_MS,
                    ..WorkflowRunPanel::default()
                });
                self.spawn_workflow_run_reads(true);
            }
            UiCommand::WorkflowRunLoadMore => {
                if self
                    .workflows
                    .run
                    .as_ref()
                    .is_some_and(|r| r.has_more && !r.events_busy)
                {
                    self.spawn_workflow_run_reads(false);
                }
            }
            UiCommand::WorkflowRunRetryEvents => {
                if self
                    .workflows
                    .run
                    .as_ref()
                    .is_some_and(|r| r.events.is_none() && !r.events_busy)
                {
                    self.spawn_workflow_run_reads(true);
                }
            }
            UiCommand::WorkflowRunSelectTab { tab } => {
                if let Some(r) = self.workflows.run.as_mut() {
                    r.tab = tab;
                }
                match tab {
                    WorkflowRunTab::Events => {}
                    WorkflowRunTab::Artifacts => self.spawn_workflow_run_artifacts(),
                    WorkflowRunTab::Workspace => self.spawn_workflow_run_workspace(),
                }
            }
            UiCommand::WorkflowRunToggleNode {
                key,
                site_id,
                ordinal,
            } => {
                let open = self
                    .workflows
                    .run
                    .as_ref()
                    .and_then(|r| r.node_result.as_ref())
                    .is_some_and(|n| n.key == key);
                if open {
                    // Tap again collapses (TS `loadNode`'s first branch).
                    if let Some(r) = self.workflows.run.as_mut() {
                        r.node_result = None;
                    }
                } else {
                    self.spawn_workflow_run_node(key, site_id, ordinal);
                }
            }
            UiCommand::WorkflowRunOpenArtifact { artifact_id } => {
                self.open_workflow_artifact(&artifact_id);
            }
            UiCommand::WorkflowRunCloseArtifact => {
                if let Some(r) = self.workflows.run.as_mut() {
                    r.artifact = None;
                }
            }
            UiCommand::WorkflowRunArtifactLoadMore => self.workflow_artifact_load_more(),
            UiCommand::CloseWorkflowRun => {
                self.workflows.run = None;
                self.workflows.workflow_seq += 1;
            }
            UiCommand::AmendWorkflowRun {
                instance_id,
                session_id,
                run_id,
                body,
            } => {
                if self.workflows.run.as_ref().is_some_and(|r| !r.amend_busy) {
                    let seq = self.workflows.run.as_ref().unwrap().seq;
                    self.workflows.run.as_mut().unwrap().amend_busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result =
                            hub.amend_run_settings(&instance_id, &run_id, &session_id, body).await;
                        let _ = tx.send(LoopEvent::WorkflowRunAmended { seq, result });
                    });
                }
            }
            UiCommand::SetWorkflowGate { instance_id, mode } => {
                if !self.workflows.gate_busy {
                    self.workflows.gate_busy = true;
                    let hub = self.settings_client();
                    let tx = self.loop_tx.clone();
                    tokio::spawn(async move {
                        let result = hub.workflow_gate_set(&instance_id, mode).await;
                        let _ = tx.send(LoopEvent::WorkflowGateSet(result));
                    });
                }
            }
            UiCommand::TerminalPaneResult { session_id, result } => match result {
                Ok(tap) => {
                    let frames = self.terminals.pane_bound(&session_id);
                    self.terminal_handles.insert(session_id, tap);
                    self.terminal_send(frames);
                }
                Err(TerminalPaneError::Cap) => {
                    let frames = self.terminals.pane_refused(
                        &session_id,
                        "pane_full",
                        "terminal pane cap reached",
                    );
                    self.terminal_send(frames);
                }
                Err(TerminalPaneError::Failed(e)) => {
                    let frames = self.terminals.pane_refused(&session_id, "internal", &e);
                    self.terminal_send(frames);
                }
            },
            UiCommand::TerminalPaneGone { session_id } => {
                self.terminal_handles.remove(&session_id);
                let frames = self.terminals.pane_gone(&session_id);
                self.terminal_send(frames);
            }
            UiCommand::TerminalPaneInventory(facts) => {
                self.apply_pane_inventory(facts);
            }
            UiCommand::ProbeWorkflowGate => {
                if self.workflows.gate.is_none() {
                    self.spawn_workflow_gate_probe();
                }
            }
        }
        Flow::Continue
    }

    // ---- snapshot ----

    /// Distinct sessions whose Session Activity reads `running` across all
    /// tabs, plus each tab's optimistic local turn — the status bar's
    /// number. The quit dialog gates on the NARROWER own-turn count
    /// instead (see [`WorkbenchSnapshot::own_running_session_count`]).
    fn running_sessions(&self) -> HashSet<String> {
        let mut running = HashSet::new();
        for tab in &self.tabs {
            for (sid, activity) in &tab.core.session_states {
                if activity.running {
                    running.insert(sid.clone());
                }
            }
            if tab.core.is_running {
                if let Some(sid) = &tab.core.active_session_id {
                    running.insert(sid.clone());
                }
            }
        }
        running
    }

    fn session_rows(&self, running: &HashSet<String>, awaiting: &HashSet<String>) -> Vec<SessionRow> {
        // The just-finished join (TS SessionList's finishedAt rung) and the
        // "has any broadcast activity" marker (the restRunning fallback only
        // paints rows with NO entry at all — a known-idle broadcast wins).
        let mut finished_at: HashMap<&str, u64> = HashMap::new();
        let mut activity_known: HashSet<&str> = HashSet::new();
        for tab in &self.tabs {
            for (sid, act) in &tab.core.session_states {
                activity_known.insert(sid.as_str());
                if let Some(at) = act.finished_at {
                    finished_at.insert(sid.as_str(), at);
                }
            }
        }
        let mut rows = Vec::new();
        // Unread counts aggregate across the tabs' cores (req 0.4) — each
        // idle snapshot lands on the tab that owns the session's instance.
        let mut unread: HashMap<&str, u32> = HashMap::new();
        for tab in &self.tabs {
            for (sid, n) in &tab.core.unread {
                *unread.entry(sid.as_str()).or_insert(0) += n;
            }
        }
        for inst in &self.instances {
            // What a tab on this instance's bridge saw it advertise; an
            // instance nothing attached to advertised nothing — the default
            // engine keeps its entries all the same (server ADR-0040).
            let caps = self
                .tabs
                .iter()
                .find(|t| t.instance_id == inst.id)
                .map(|t| &t.caps);
            let kind = inst.backend_kind.as_deref();
            let ops = session_ops(kind, caps.map(|c| c.ops).unwrap_or(SessionOps::NONE));
            // The tag names only another engine than the default one.
            let engine = (!is_default_engine(kind)).then(|| {
                engine_label(
                    kind,
                    self.engines.catalog.as_deref().unwrap_or(&[]),
                    caps.and_then(|c| c.engine.as_ref()),
                )
            });
            for sess in &inst.sessions {
                rows.push(SessionRow {
                    instance_id: inst.id.clone(),
                    workspace: inst.workspace.clone().unwrap_or_default(),
                    session_id: sess.session_id.clone(),
                    title: sess.title.clone(),
                    updated_at: sess.updated_at,
                    running: running.contains(&sess.session_id),
                    awaiting: awaiting.contains(&sess.session_id),
                    finished_at: finished_at.get(sess.session_id.as_str()).copied(),
                    rest_running: sess.status.as_deref() == Some("running"),
                    activity_known: activity_known.contains(sess.session_id.as_str()),
                    open_tab: self.tabs.iter().find_map(|t| {
                        (t.core.active_session_id.as_deref() == Some(sess.session_id.as_str())
                            || t.target.as_deref() == Some(sess.session_id.as_str()))
                        .then_some(t.id)
                    }),
                    unread: unread.get(sess.session_id.as_str()).copied().unwrap_or(0),
                    pinned: self.pinned.0.contains(&sess.session_id),
                    engine: engine.clone(),
                    ops,
                });
            }
        }
        // Pinned rows float to the top of their workspace group (req 0.4) —
        // the sidebar's group headings stay contiguous because the workspace
        // order itself is preserved.
        // Owns its strings — the sort below borrows `rows` mutably while
        // this index is captured inside the key closure.
        let mut group_order: Vec<String> = Vec::new();
        for row in &rows {
            if !group_order.contains(&row.workspace) {
                group_order.push(row.workspace.clone());
            }
        }
        let group_of = move |ws: &str| group_order.iter().position(|g| g == ws).unwrap_or(0);
        rows.sort_by_key(move |r| (group_of(&r.workspace), !r.pinned));
        rows
    }

    /// Distinct sessions whose Session Activity reads `awaiting
    /// confirmation` (a pending approval ask) across all tabs.
    fn awaiting_sessions(&self) -> HashSet<String> {
        let mut awaiting = HashSet::new();
        for tab in &self.tabs {
            for (sid, activity) in &tab.core.session_states {
                if activity.awaiting_permission || tab.approvals.has_pending(sid) {
                    awaiting.insert(sid.clone());
                }
            }
        }
        awaiting
    }

    /// Stops a workflow run a tab already lists as background work, over
    /// that tab's socket: the run's registration names it (the listener's
    /// task id is the run id) and the cancel goes through its tool call.
    /// False when no tab holds the run as a live, cancellable item.
    fn stop_listed_workflow_run(&mut self, session_id: &str, run_id: &str) -> bool {
        let listed = self.tabs.iter_mut().find_map(|t| {
            let task = t
                .core
                .background_tasks(session_id)
                .iter()
                .find(|task| {
                    matches!(
                        task,
                        protocol::background::BackgroundTask::Workflow(run)
                            if run.task_id.as_deref() == Some(run_id) && run.cancellable
                    )
                })
                .cloned()?;
            t.core.cancel_background(&task).then_some(task)
        });
        if let Some(task) = &listed {
            traceln!("[driver] stopping listed workflow run {run_id} ({})", task.key());
        }
        listed.is_some()
    }

    /// The answer to a background cancel: a refusal puts the control back
    /// and says why; unknown work simply left the list.
    fn background_cancel_settled(
        &mut self,
        tab: u64,
        task: &protocol::background::BackgroundTask,
        result: &Result<Value, AcpRequestError>,
        now: u64,
    ) {
        let outcome = match self.tab_mut(tab) {
            Some(t) => t
                .core
                .on_background_cancel_result(task, result.as_ref().map_err(|e| e)),
            None => protocol::session::BackgroundCancelOutcome::Ignored,
        };
        if outcome == protocol::session::BackgroundCancelOutcome::Refused {
            let reason = match result {
                Err(e) => e.0.clone(),
                Ok(_) => String::new(),
            };
            self.toast.notify(
                now,
                &crate::i18n::fill(
                    &rust_i18n::t!("notice.backgroundStopFailed"),
                    &[("reason", &reason)],
                ),
            );
        }
    }

    fn tab_view(tab: &Tab) -> TabView {
        let pending = tab
            .core
            .pending_prompts
            .get(tab.core.active_session_id.as_deref().unwrap_or(""))
            .map(|q| {
                q.iter()
                    .map(|d| PendingDraftView {
                        text: d.text.clone(),
                        images: d.images.len(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let sending = tab
            .core
            .sending_prompts(tab.core.active_session_id.as_deref().unwrap_or(""))
            .iter()
            .map(|p| PendingDraftView {
                text: p.draft.text.clone(),
                images: p.draft.images.len(),
            })
            .collect();
        let server_queue_view = tab
            .core
            .server_queues
            .get(tab.core.active_session_id.as_deref().unwrap_or(""));
        let server_queue = server_queue_view
            .map(|view| view.items.clone())
            .unwrap_or_default();
        let server_queue_meta = server_queue_view
            .map(|view| ServerQueueMetaView {
                auto_drain: view.auto_drain,
                pause_reason: view.pause_reason.clone(),
                followup_guide: view.followup_guide,
                can_send_now: view.allows("sendQueuedNow"),
                can_edit: view.allows("queueEdit"),
                can_set_followup_mode: view.allows("setFollowupMode"),
            })
            .unwrap_or_default();
        let background = tab
            .core
            .active_session_id
            .as_deref()
            .map(|sid| tab.core.background_tasks(sid))
            .unwrap_or_default()
            .to_vec();
        let mut child_transcripts = std::collections::HashMap::new();
        for task in &background {
            if let protocol::background::BackgroundTask::Subagent(sub) = task {
                if let Some(rows) = tab.core.child_transcript(&sub.session_id) {
                    child_transcripts.insert(sub.session_id.clone(), rows.to_vec());
                }
            }
        }
        TabView {
            instance_id: Some(tab.instance_id.clone()),
            session_id: tab.core.active_session_id.clone(),
            phase: tab.state.clone(),
            running: tab.core.is_running,
            loading_session: tab.core.loading_session,
            messages: tab.core.messages.clone(),
            pending,
            sending,
            server_queue,
            server_queue_meta,
            queue_editing: tab.active_queue_editing(&tab.queue_editor_id),
            held_queue_choice: tab.active_held_choice(),
            background,
            child_transcripts,
            has_more: tab.core.has_more,
            total_messages: tab.core.total_messages,
            loading_earlier: tab.core.loading_earlier,
            approval: tab
                .core
                .active_session_id
                .as_deref()
                .and_then(|sid| tab.approvals.pending_for_session(sid)),
            config_options: tab.core.config_options.clone(),
            usage: tab.core.usage,
            cache_hit: tab.core.cache_hit,
            turn_stats: tab.core.turn_stats,
            live_tps: tab.core.live_tps,
            plan_entries: tab.core.plan_entries.clone(),
            fs_capable: tab.fs_capable,
            rewind_cursor: tab.core.rewind_cursor.clone(),
            rewind_mark: tab.core.rewind_mark,
            approval_queue: 0,
            available_commands: tab.core.available_commands.clone(),
            notice: tab.standing_notice().cloned(),
            change_detail: tab.active_change_detail().cloned(),
        }
    }

    /// Cheap content signature deciding whether the tick owes the window a
    /// snapshot (idle ticks must not trigger redraws).
    fn fingerprint(&self) -> u64 {
        let mut sig: u64 = 17;
        let mix = |v: u64, sig: &mut u64| {
            *sig = sig.wrapping_mul(31).wrapping_add(v);
        };
        mix(self.phase.fingerprint(), &mut sig);
        mix(self.note.clone().map(|n| n.len() as u64).unwrap_or(u64::MAX), &mut sig);
        mix(self.discovery_note.clone().map(|n| n.len() as u64).unwrap_or(u64::MAX), &mut sig);
        mix(self.instances.len() as u64, &mut sig);
        for row in self.session_rows(&self.running_sessions(), &self.awaiting_sessions()) {
            mix(row.session_id.len() as u64, &mut sig);
            // Titles repaint on rename (batch G-light) — length only, the
            // cheap idiom used everywhere else in this signature.
            mix(row.title.clone().map(|t| t.len() as u64).unwrap_or(u64::MAX), &mut sig);
            mix(row.updated_at.unwrap_or(0), &mut sig);
            mix(row.running as u64, &mut sig);
            mix(row.awaiting as u64, &mut sig);
            mix(row.finished_at.unwrap_or(0), &mut sig);
            mix(row.rest_running as u64, &mut sig);
            mix(row.activity_known as u64, &mut sig);
            mix(row.open_tab.unwrap_or(0), &mut sig);
            // The unread badge and the pin reorder (req 0.4).
            mix(row.unread as u64, &mut sig);
            mix(row.pinned as u64, &mut sig);
        }
        for tab in &self.tabs {
            mix(tab.id, &mut sig);
            // The tab label's project half (TabSummary.workspace); length
            // only, the cheap idiom used everywhere else in this signature.
            mix(tab.cwd.len() as u64, &mut sig);
            mix(messages_signature(&tab.core.messages), &mut sig);
            mix(tab.core.is_running as u64, &mut sig);
            // The own-turn gate rides along: a turn of ours starting — and
            // especially one ENDING (the idle snapshot) — must re-emit, or
            // the quit dialog would count a finished turn.
            mix(tab.core.own_turn_active() as u64, &mut sig);
            mix(tab.core.active_session_id.clone().map(|s| s.len() as u64).unwrap_or(u64::MAX), &mut sig);
            // The queue's CONTENT, not just its length — an edit/discard
            // swaps drafts without a count change.
            for d in tab
                .core
                .pending_prompts
                .get(tab.core.active_session_id.as_deref().unwrap_or(""))
                .into_iter()
                .flatten()
            {
                mix(d.text.len() as u64, &mut sig);
                mix(d.images.len() as u64, &mut sig);
            }
            // The server queue's rows (the tray below the outbox): content
            // and dispatch state alike — an item leaving, arriving, or being
            // reserved into a turn must all re-emit. A routing change moves
            // the composer's held state with it.
            if let Some(view) = tab
                .core
                .server_queues
                .get(tab.core.active_session_id.as_deref().unwrap_or(""))
            {
                mix(view.items.len() as u64, &mut sig);
                for item in &view.items {
                    mix(fold_str(&item.queue_item_id), &mut sig);
                    mix(
                        item.text.as_deref().map(fold_str).unwrap_or(u64::MAX),
                        &mut sig,
                    );
                    mix(
                        item.dispatch_state
                            .as_deref()
                            .map(fold_str)
                            .unwrap_or(u64::MAX),
                        &mut sig,
                    );
                    mix(item.edit_locked as u64, &mut sig);
                    mix(
                        item.edit_lock_editor_id
                            .as_deref()
                            .map(fold_str)
                            .unwrap_or(u64::MAX),
                        &mut sig,
                    );
                    mix(item.attachments_count as u64, &mut sig);
                }
                mix(view.auto_drain as u64, &mut sig);
                mix(
                    view.pause_reason.as_deref().map(fold_str).unwrap_or(u64::MAX),
                    &mut sig,
                );
                mix(view.followup_guide as u64, &mut sig);
                mix(view.allows("sendQueuedNow") as u64, &mut sig);
                mix(view.allows("queueEdit") as u64, &mut sig);
                mix(view.allows("setFollowupMode") as u64, &mut sig);
                mix(view.routing.map(|r| r as u64).unwrap_or(u64::MAX), &mut sig);
            }
            if let Some(editing) = tab.active_queue_editing(&tab.queue_editor_id) {
                mix(fold_str(&editing.queue_item_id), &mut sig);
                mix(editing.phase as u64, &mut sig);
                mix(editing.target_gone as u64, &mut sig);
            } else {
                mix(u64::MAX, &mut sig);
            }
            if let Some(choice) = tab.active_held_choice() {
                mix(choice.draft_text.len() as u64, &mut sig);
                mix(choice.draft_images as u64, &mut sig);
                mix(choice.queue_item_ids.len() as u64, &mut sig);
                for id in &choice.queue_item_ids {
                    mix(fold_str(id), &mut sig);
                }
            } else {
                mix(u64::MAX, &mut sig);
            }
            // Background work (V2): the tab badge counts the live items and
            // the task bar shows each one's state and output growth.
            if let Some(sid) = tab.core.active_session_id.as_deref() {
                mix(tab.core.background_live_count(sid) as u64, &mut sig);
                for task in tab.core.background_tasks(sid) {
                    mix(task.key().len() as u64, &mut sig);
                    mix(task.is_live() as u64, &mut sig);
                    mix(task.cancellable() as u64, &mut sig);
                    mix(background_task_fingerprint(task), &mut sig);
                    if let protocol::background::BackgroundTask::Subagent(sub) = task {
                        mix(
                            messages_signature(
                                tab.core.child_transcript(&sub.session_id).unwrap_or(&[]),
                            ),
                            &mut sig,
                        );
                    }
                }
            }
            mix(tab.core.loading_session as u64, &mut sig);
            mix(tab.core.loading_earlier as u64, &mut sig);
            mix(tab.core.has_more as u64, &mut sig);
            mix(tab.core.total_messages.unwrap_or(u64::MAX), &mut sig);
            mix(tab.state.fingerprint(), &mut sig);
            // Session Files gating: the files panel's capability note and
            // the dock-seed decision read it off the active tab.
            mix(tab.fs_capable as u64, &mut sig);
            // Rewind gating + the boundary chip (message-action buttons and
            // the rewound-and-resent divider repaint with these).
            mix(
                tab.core
                    .rewind_cursor
                    .as_ref()
                    .map(|c| {
                        c.cursor_id
                            .bytes()
                            .chain(c.message_id.bytes())
                            .fold(0u64, |h, b| h.wrapping_mul(131).wrapping_add(b as u64))
                            .wrapping_add(1)
                    })
                    .unwrap_or(0),
                &mut sig,
            );
            mix(
                tab.core
                    .rewind_mark
                    .map(|(k, at)| {
                        ((k == protocol::session::RewindKind::Edit) as u64)
                            .wrapping_mul(1_000_000_007)
                            .wrapping_add(at as u64)
                    })
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            // The approval queue footer (2.16) rides the same per-tab mix.
            mix(tab.approvals.pending_total() as u64, &mut sig);
            // The @-mention cache (0.7): a listing landing must repaint the
            // composer's menu even between empty states. Content, not count
            // — at the 8-dir cap an evict+insert leaves len unchanged. The
            // per-entry hashes SUM (order-independent): HashMap iteration
            // order must not jitter the signature into constant redraws.
            mix(
                self.mentions
                    .iter()
                    .map(|(k, v)| {
                        (k.len() as u64)
                            .wrapping_mul(131)
                            .wrapping_add(v.entries.len() as u64)
                    })
                    .sum(),
                &mut sig,
            );
            // The in-flight guard rides along: a request starting — and
            // especially one FAILING (no cache change) — must reach the
            // composer or its stale guard wedges the menu.
            mix(
                self.mention_pending
                    .as_ref()
                    .map(|p| p.len() as u64)
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            // Slash commands (batch K): the composer's "/" menu contents —
            // an overwrite landing must re-emit even between empty states.
            mix(tab.core.available_commands.len() as u64, &mut sig);
            for cmd in &tab.core.available_commands {
                mix(cmd.name.len() as u64, &mut sig);
                mix(
                    cmd.description.as_ref().map(|d| d.len() as u64).unwrap_or(u64::MAX),
                    &mut sig,
                );
            }
            // Config chips: the picked values (model/mode/thought) relabel
            // the tab toolbar's buttons.
            for opt in &tab.core.config_options {
                mix(opt.id.len() as u64, &mut sig);
                mix(
                    opt.current_value.as_ref().map(|v| v.len() as u64).unwrap_or(u64::MAX),
                    &mut sig,
                );
                mix(
                    opt.options.as_ref().map(|o| o.len() as u64).unwrap_or(u64::MAX),
                    &mut sig,
                );
            }
            // Title-bar readouts (E1): usage/cache/tps repaint the status
            // bar segments and the progress hairline — the live rate of a
            // running turn included.
            mix(
                tab.core
                    .usage
                    .map(|u| u.used.wrapping_mul(31).wrapping_add(u.size))
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            mix(tab.core.cache_hit.map(u64::from).unwrap_or(u64::MAX), &mut sig);
            mix(
                tab.core
                    .turn_stats
                    .map(|s| s.tps.to_bits() ^ s.output_tokens.rotate_left(17) ^ s.seconds.to_bits())
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            mix(
                tab.core.live_tps.map(f64::to_bits).unwrap_or(u64::MAX),
                &mut sig,
            );
            // The plan/todo strip (E3): entry count plus each entry's
            // content/status — a same-count status flip must still re-emit.
            mix(
                tab.core
                    .plan_entries
                    .as_ref()
                    .map(|entries| {
                        let mut s: u64 = entries.len() as u64;
                        for e in entries {
                            s = s.wrapping_mul(31).wrapping_add(fold_str(&e.content));
                            s = s.wrapping_mul(31).wrapping_add(
                                e.status.as_ref().map(|st| st.len() as u64).unwrap_or(u64::MAX),
                            );
                        }
                        s
                    })
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            // The pending approval card: request id + channel tag (the card
            // content itself is immutable once stored).
            if let Some(ask) = tab
                .core
                .active_session_id
                .as_deref()
                .and_then(|sid| tab.approvals.pending_for_session(sid))
            {
                mix(ask.request_id().wrapping_mul(2), &mut sig);
                mix(matches!(ask, PendingAsk::Elicitation(_)) as u64, &mut sig);
            } else {
                mix(u64::MAX, &mut sig);
            }
            // The chat column's standing notice: raised, replaced, retired,
            // or hidden again by a session switch must all re-emit.
            mix(
                tab.standing_notice().map(|n| fold_str(&n.reason)).unwrap_or(u64::MAX),
                &mut sig,
            );
            // The open per-turn change-detail / file-rewind modal.
            if let Some(d) = tab.active_change_detail() {
                mix(d.turn_ref.row_id as u64, &mut sig);
                mix(fold_str(&d.turn_ref.entity_id), &mut sig);
                mix(
                    match &d.status {
                        ChangeDetailStatus::Loading => 1,
                        ChangeDetailStatus::Ready => 2,
                        ChangeDetailStatus::Error(e) => 3u64.wrapping_add(e.len() as u64),
                    },
                    &mut sig,
                );
                mix(d.files.len() as u64, &mut sig);
                mix(
                    match &d.preview {
                        RewindPreviewState::Idle => 10,
                        RewindPreviewState::Loading => 11,
                        RewindPreviewState::Ready(p) => 12u64
                            .wrapping_add((p.can_apply as u64) << 16)
                            .wrapping_add(p.safe_files.len() as u64)
                            .wrapping_add((p.unsafe_files.len() as u64) << 8),
                        RewindPreviewState::Failed(e) => 13u64.wrapping_add(e.len() as u64),
                    },
                    &mut sig,
                );
                mix(d.applying as u64, &mut sig);
            } else {
                mix(u64::MAX, &mut sig);
            }
        }
        mix(self.toast.current().map(|t| t.id).unwrap_or(u64::MAX), &mut sig);
        mix(self.active_tab.unwrap_or(0), &mut sig);
        // The gate sheet's write target and its need-instance warning repaint
        // when the active tab (and with it the active instance) changes.
        mix(
            self.active_instance_id().map(|i| i.len() as u64).unwrap_or(u64::MAX),
            &mut sig,
        );
        let h = &self.history;
        mix(h.open as u64, &mut sig);
        mix(h.seq, &mut sig);
        mix(h.projects.as_ref().map(|p| p.len() as u64).unwrap_or(u64::MAX), &mut sig);
        mix((h.projects_error.is_some()) as u64, &mut sig);
        mix(
            h.deleting_project
                .as_deref()
                .map(fold_str)
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        if let Some(sel) = &h.selected {
            mix(sel.rows.len() as u64, &mut sig);
            for row in &sel.rows {
                mix(
                    (row.archived.unwrap_or(false) as u64)
                        | ((row.live.unwrap_or(false) as u64) << 1),
                    &mut sig,
                );
            }
            mix(sel.loading_page as u64, &mut sig);
            mix(sel.loading_more as u64, &mut sig);
            mix(sel.error.is_some() as u64, &mut sig);
            mix(sel.resuming.is_some() as u64, &mut sig);
            mix(sel.deleting.is_some() as u64, &mut sig);
            mix(
                sel.archiving.as_deref().map(fold_str).unwrap_or(u64::MAX),
                &mut sig,
            );
            mix(sel.next_cursor.is_some() as u64, &mut sig);
            // The engine whose history the page lists (server ADR-0040): the
            // engine bar's highlight paints it.
            mix(sel.engine.as_deref().map(fold_str).unwrap_or(u64::MAX), &mut sig);
        }
        // The new-session chooser: open/close plus the fields the sheet
        // paints (project identity, browse directory, the busy row).
        let ns = &self.new_session;
        mix(ns.open as u64, &mut sig);
        mix(ns.seq, &mut sig);
        mix(
            ns.projects
                .as_ref()
                .map(|p| fold_str(&p.last().map(|x| x.workspace_path.clone()).unwrap_or_default()))
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        mix((ns.projects_error.is_some()) as u64, &mut sig);
        mix(ns.creating.as_ref().map(|c| c.len() as u64).unwrap_or(u64::MAX), &mut sig);
        // The picked engine (server ADR-0040): the chips' highlight paints it
        // — a pick between otherwise-idle lists must re-emit on its own.
        mix(ns.engine.as_deref().map(fold_str).unwrap_or(u64::MAX), &mut sig);
        if let Some(b) = &ns.browse {
            mix(fold_str(&b.path), &mut sig);
            mix(b.entries.len() as u64, &mut sig);
            mix(b.creatable as u64, &mut sig);
            mix(b.truncated as u64, &mut sig);
            mix(b.loading as u64, &mut sig);
            mix(b.error.is_some() as u64, &mut sig);
        }
        // The engine catalog (server ADR-0040): the pickers' chips paint it,
        // so a landing catalog must re-emit even when nothing else changed.
        // Order matters (chips render in catalog order) — a sequential fold,
        // unlike the commutative ones above.
        mix(self.engines.loading as u64, &mut sig);
        mix(self.engines.unsupported as u64, &mut sig);
        let offered = self.offered_engines();
        let mut engines_sig = offered.len() as u64;
        for e in &offered {
            engines_sig = engines_sig
                .wrapping_mul(31)
                .wrapping_add(fold_str(&e.kind))
                .wrapping_add(fold_str(&e.label))
                .wrapping_add((e.probe.status as u64).rotate_left(8))
                .wrapping_add(e.probe.version.as_deref().map(fold_str).unwrap_or(u64::MAX))
                .wrapping_add(e.probe.message.as_deref().map(fold_str).unwrap_or(u64::MAX));
        }
        mix(engines_sig, &mut sig);
        // The config surfaces: page open/close, snapshot identity (the
        // hub's collectedAt changes every collect), the state flags, and the
        // notice/pending-restart pair.
        mix(self.system.open as u64, &mut sig);
        mix(
            self.system
                .stats
                .as_ref()
                .map(|s| s.collected_at)
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(self.system.loading as u64, &mut sig);
        mix(self.system.supported as u64, &mut sig);
        mix(self.system.error.is_some() as u64, &mut sig);
        mix(
            self.config_notice
                .as_ref()
                .map(|n| fold_str(&format!("{:?}|{}|{}", n.kind, n.key, n.detail.as_deref().unwrap_or(""))))
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(self.pending_restart as u64, &mut sig);
        // The Models page: open/close, the state flags, and a content
        // signature of the payload — every field the page renders (a
        // same-count reload with an edited rule must still re-emit).
        mix(self.models.open as u64, &mut sig);
        mix(
            self.models.supported.map(|s| s as u64).unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(self.models.loading as u64, &mut sig);
        mix(self.models.busy as u64, &mut sig);
        mix(self.models.error.is_some() as u64, &mut sig);
        mix(
            self.models
                .models
                .as_ref()
                .map(models_signature)
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        // The Usage page: open/tab chrome, the verdicts, and content
        // signatures of both payloads (a same-count reload with different
        // numbers must still re-emit).
        mix(self.usage.open as u64, &mut sig);
        mix(self.usage.tab as u64, &mut sig);
        mix(
            self.usage.supported.map(|s| s as u64).unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(self.usage.loading as u64, &mut sig);
        mix(self.usage.platform_supported as u64, &mut sig);
        mix(self.usage.platform_error.is_some() as u64, &mut sig);
        mix(fold_str(&self.usage.local_range), &mut sig);
        mix(
            self.usage
                .local
                .as_ref()
                .map(|u| fold_str(&serde_json::to_string(u).unwrap_or_default()))
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(fold_str(&self.usage.platform_range), &mut sig);
        mix(
            self.usage
                .platform
                .as_ref()
                .map(|p| fold_str(&serde_json::to_string(p).unwrap_or_default()))
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        // The plan-quota page: open/close, the state flags, the allowance
        // and card-inventory content (the nonce included — a fresh nonce
        // must repaint the halves a spend gesture captures).
        mix(self.quota.open as u64, &mut sig);
        mix(
            self.quota.supported.map(|s| s as u64).unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(self.quota.loading as u64, &mut sig);
        mix(self.quota.error.is_some() as u64, &mut sig);
        mix(self.quota.quota_unavailable as u64, &mut sig);
        mix(self.quota.usage_stats_at.unwrap_or(u64::MAX), &mut sig);
        mix(
            quota_payload_signature(&self.quota.pools, &self.quota.usage),
            &mut sig,
        );
        mix(self.quota.eligible.len() as u64, &mut sig);
        for id in &self.quota.eligible {
            mix(id.len() as u64, &mut sig);
        }
        mix(self.quota.credentials as u64, &mut sig);
        mix(
            self.quota
                .provider_id
                .as_ref()
                .map(|p| p.len() as u64)
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(self.quota.busy as u64, &mut sig);
        mix(
            self.quota
                .nonce
                .as_ref()
                .map(|n| n.len() as u64)
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(
            self.quota
                .cards
                .as_ref()
                .map(quota_cards_signature)
                .unwrap_or(u64::MAX / 2),
            &mut sig,
        );
        // The Session Files browser (F1/F3): the reset seq (a session switch
        // must repaint even between all-empty states), the current path,
        // the state flags, the listing content, and the viewer.
        mix(self.files.seq, &mut sig);
        mix(fold_str(&self.files.path), &mut sig);
        mix(self.files.loading as u64, &mut sig);
        mix(self.files.error.is_some() as u64, &mut sig);
        mix(
            self.files
                .listing
                .as_ref()
                .map(fs_listing_signature)
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(
            self.files
                .viewing
                .as_ref()
                .map(file_viewing_signature)
                .unwrap_or(u64::MAX / 2),
            &mut sig,
        );
        // The five ZCode-config section pages (batch I): open/close, the
        // state flags, and a content signature of each payload.
        for page in ConfigPageKind::ALL {
            let panel = &self.sections[page.index()];
            mix(panel.open as u64, &mut sig);
            mix(
                panel.supported.map(|s| s as u64).unwrap_or(u64::MAX),
                &mut sig,
            );
            mix(panel.loading as u64, &mut sig);
            mix(panel.busy as u64, &mut sig);
            mix(panel.error.is_some() as u64, &mut sig);
            mix(
                panel
                    .payload
                    .as_ref()
                    .map(|p| fold_str(&p.to_string()))
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            // App Update's install block (progress bytes + stage moves).
            mix(
                panel
                    .install
                    .as_ref()
                    .map(|i| fold_str(&i.to_string()))
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
        }
        // App Update's channel + the settings drawer's hub-upgrade check.
        mix(fold_str(&self.update_channel), &mut sig);
        // The status bar's quota dock line (ADR-0021).
        mix(
            self.quota_dock.as_ref().map(|n| fold_str(n)).unwrap_or(u64::MAX),
            &mut sig,
        );
        // The status bar's global hub-version chip.
        mix(
            self.hub_version.as_ref().map(|n| fold_str(n)).unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(self.hub_upgrade_busy as u64, &mut sig);
        mix(
            self.hub_upgrade_note
                .as_ref()
                .map(|n| fold_str(n))
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        // The Workflows page + gate (batch J): open/close, the state flags,
        // the gate verdict's identity (position + mode), and content
        // signatures of the overview / detail / run payloads — every field
        // the page paints.
        let wf = &self.workflows;
        mix(wf.open as u64, &mut sig);
        mix(wf.loading as u64, &mut sig);
        mix(wf.error.is_some() as u64, &mut sig);
        mix(wf.busy as u64, &mut sig);
        mix(wf.workflow_seq, &mut sig);
        mix(
            wf.overview
                .as_ref()
                .map(workflow_overview_signature)
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(
            wf.gate
                .as_ref()
                .map(|g| {
                    fold_str(&g.source)
                        ^ fold_str(&g.mode)
                        ^ (g.enabled as u64).rotate_left(8)
                        ^ g.r#override.map(|o| o as u64).unwrap_or(7).rotate_left(16)
                })
                .unwrap_or(u64::MAX),
            &mut sig,
        );
        mix(wf.gate_busy as u64, &mut sig);
        // The launch-memory joins (batch M): a freshly remembered launch
        // makes rows actionable — the paint must follow the table. The fold
        // is XOR-commutative on purpose: a HashMap's iteration order is
        // arbitrary, and a multiplicative fold would jitter the signature
        // (spurious repaints) across identical maps.
        {
            let joins = self.workflow_launch_joins();
            mix(joins.len() as u64, &mut sig);
            let mut s: u64 = 0;
            for (run_id, l) in &joins {
                s ^= fold_str(run_id)
                    ^ fold_str(&l.instance_id).rotate_left(8)
                    ^ fold_str(&l.acp_session_id).rotate_left(16);
            }
            mix(s, &mut sig);
        }
        // The third ladder's map: a fresh conversationRuns answer must
        // repaint the active rows it just made actionable. Same
        // XOR-commutative fold as the launch joins (HashMap order is
        // arbitrary).
        {
            mix(self.workflows.session_runs.len() as u64, &mut sig);
            let mut s: u64 = 0;
            for (run_id, sid) in &self.workflows.session_runs {
                s ^= fold_str(run_id) ^ fold_str(sid).rotate_left(8);
            }
            mix(s, &mut sig);
        }
        if let Some(d) = &wf.detail {
            mix(d.seq, &mut sig);
            mix(fold_str(&d.name), &mut sig);
            mix((d.scope == WorkflowScope::Global) as u64, &mut sig);
            mix(fold_str(&d.instance_id), &mut sig);
            mix(d.loading as u64, &mut sig);
            mix(d.busy as u64, &mut sig);
            mix(
                d.detail
                    .as_ref()
                    .map(|x| fold_str(&serde_json::to_string(x).unwrap_or_default()))
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            mix(
                d.runs
                    .as_ref()
                    .map(|rows| {
                        let mut s: u64 = rows.len() as u64;
                        for r in rows {
                            s = s.wrapping_mul(31).wrapping_add(fold_str(&r.run_id));
                            s = s.wrapping_mul(31).wrapping_add(fold_str(&r.status));
                            s = s.wrapping_mul(31).wrapping_add(r.updated_at.unwrap_or(0));
                        }
                        s
                    })
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            for (sid, list) in &d.summaries {
                mix(fold_str(sid), &mut sig);
                for sum in list {
                    mix(fold_str(&sum.run_id) ^ (sum.resumable as u64).rotate_left(20), &mut sig);
                }
            }
        }
        if let Some(r) = &wf.run {
            mix(r.seq, &mut sig);
            mix(fold_str(&r.run_id), &mut sig);
            mix(fold_str(&r.session_id), &mut sig);
            mix(r.events_busy as u64, &mut sig);
            mix(r.has_more as u64, &mut sig);
            mix(r.session_dead as u64, &mut sig);
            mix(r.amend_busy as u64, &mut sig);
            mix(
                r.summary
                    .as_ref()
                    .map(|s| fold_str(&s.status) ^ s.updated_at.unwrap_or(0).rotate_left(12))
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            mix(
                r.events
                    .as_ref()
                    .map(|events| {
                        let mut s: u64 = events.len() as u64;
                        for e in events {
                            s = s.wrapping_mul(31).wrapping_add(e.sequence);
                        }
                        s
                    })
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            // The lazy tabs + viewer (batch L): every painted field.
            mix(r.tab as u64, &mut sig);
            mix(r.artifacts_busy as u64, &mut sig);
            mix(
                r.artifacts
                    .as_ref()
                    .map(|list| {
                        let mut s: u64 = list.len() as u64;
                        for a in list {
                            s = s.wrapping_mul(31).wrapping_add(fold_str(&a.id));
                            s = s.wrapping_mul(31).wrapping_add(
                                a.versions.as_ref().map(|v| v.len() as u64).unwrap_or(0),
                            );
                            s = s.wrapping_mul(31).wrapping_add(a.item_count.unwrap_or(0));
                        }
                        s
                    })
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            mix(r.nodes_busy as u64, &mut sig);
            mix(
                r.nodes
                    .as_ref()
                    .map(|list| {
                        let mut s: u64 = list.len() as u64;
                        for n in list {
                            s = s.wrapping_mul(31).wrapping_add(fold_str(
                                n.status.as_deref().unwrap_or(""),
                            ));
                            s = s.wrapping_mul(31).wrapping_add(n.updated_at.unwrap_or(0));
                        }
                        s
                    })
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            mix(
                r.node_busy.as_deref().map(fold_str).unwrap_or(u64::MAX),
                &mut sig,
            );
            mix(
                r.node_result
                    .as_ref()
                    .map(|n| fold_str(&n.key) ^ fold_str(&n.body.to_string()).rotate_left(7))
                    .unwrap_or(u64::MAX),
                &mut sig,
            );
            if let Some(v) = &r.artifact {
                mix(v.seq, &mut sig);
                mix(v.busy as u64, &mut sig);
                mix(v.binary as u64, &mut sig);
                mix(v.text.as_ref().map(|t| t.len() as u64).unwrap_or(u64::MAX), &mut sig);
                mix(v.next_offset.unwrap_or(u64::MAX), &mut sig);
                mix(v.total_bytes.unwrap_or(u64::MAX), &mut sig);
                mix(v.items_has_more as u64, &mut sig);
                mix(
                    v.items
                        .as_ref()
                        .map(|items| {
                            let mut s: u64 = items.len() as u64;
                            for it in items {
                                s = s.wrapping_mul(31).wrapping_add(it.sequence);
                            }
                            s
                        })
                        .unwrap_or(u64::MAX),
                    &mut sig,
                );
            } else {
                mix(u64::MAX - 1, &mut sig);
            }
        }
        sig
    }

    fn emit_if_changed(&mut self) {
        let fp = self.fingerprint();
        if fp == self.last_fingerprint {
            return;
        }
        self.last_fingerprint = fp;
        let running = self.running_sessions();
        let running_session_count = running.len();
        let own_running_session_count = self
            .tabs
            .iter()
            .filter(|t| t.core.own_turn_active())
            .count();
        let background_count = self
            .tabs
            .iter()
            .filter_map(|t| Some(t.core.background_live_count(t.core.active_session_id.as_deref()?)))
            .sum();
        let awaiting = self.awaiting_sessions();
        let sessions = self.session_rows(&running, &awaiting);
        // @-mention cache slice for the ACTIVE session (req 0.7): the keys
        // are instance|session|path — strip the active target's prefix so
        // the view keys by plain path. The pending request mirrors the same
        // stripping (a pending key from ANOTHER session strips to None —
        // it must not guard this session's composer).
        let active_prefix = self
            .active_fs_target()
            .map(|(i, s)| format!("{i}|{s}|"));
        let mention_listings = active_prefix
            .as_ref()
            .map(|prefix| {
                self.mentions
                    .iter()
                    .filter(|(k, _)| k.starts_with(prefix.as_str()))
                    .map(|(k, v)| (k[prefix.len()..].to_string(), v.clone()))
                    .collect::<HashMap<String, FsListing>>()
            })
            .unwrap_or_default();
        let mention_pending = active_prefix.as_ref().and_then(|prefix| {
            self.mention_pending
                .as_deref()
                .filter(|k| k.starts_with(prefix.as_str()))
                .map(|k| k[prefix.len()..].to_string())
        });
        let tabs: Vec<TabSummary> = self
            .tabs
            .iter()
            .map(|t| TabSummary {
                id: t.id,
                session_id: t.core.active_session_id.clone().or_else(|| t.target.clone()),
                workspace: (!t.cwd.is_empty()).then(|| t.cwd.clone()),
                session_title: t.core.active_session_id.as_deref().and_then(|sid| {
                    sessions
                        .iter()
                        .find(|row| row.session_id == sid)
                        .and_then(|row| row.title.clone())
                        .filter(|title| !title.trim().is_empty())
                }),
                phase: t.state.clone(),
                running: t.core.is_running,
                pending: pending_count(t),
                awaiting: t
                    .core
                    .active_session_id
                    .as_deref()
                    .map(|sid| t.approvals.has_pending(sid))
                    .unwrap_or(false),
                background: t
                    .core
                    .active_session_id
                    .as_deref()
                    .map(|sid| t.core.background_live_count(sid))
                    .unwrap_or(0),
            })
            .collect();
        let active = self.active_tab.and_then(|id| self.tab(id)).map(|tab| {
            // Other sessions' pending asks (req 2.16): everything across the
            // tabs minus this tab's own — the footer count behind the card.
            let queue: usize = self
                .tabs
                .iter()
                .map(|t| t.approvals.pending_total())
                .sum::<usize>()
                .saturating_sub(tab.approvals.pending_total());
            let mut view = Self::tab_view(tab);
            view.approval_queue = queue;
            view
        });
        let engines = EnginesView {
            offered: self.offered_engines(),
            loading: self.engines.loading,
        };
        let history = HistoryPanelView {
            open: self.history.open,
            projects: self.history.projects.as_ref().map(|list| {
                list.iter()
                    .map(|p| HistoryProjectRow {
                        workspace_path: p.workspace_path.clone(),
                        sessions: p.sessions,
                        last_active: p.last_active,
                    })
                    .collect()
            }),
            projects_error: self.history.projects_error.clone(),
            deleting_project: self.history.deleting_project.clone(),
            selected: self.history.selected.as_ref().map(|sel| HistorySelected {
                workspace_path: sel.workspace_path.clone(),
                rows: sel
                    .rows
                    .iter()
                    .map(|r| HistoryRow {
                        session_id: r.session_id.clone(),
                        title: r.title.clone(),
                        updated_at: r.updated_at.clone(),
                        live: r.live.unwrap_or(false),
                        archived: r.archived.unwrap_or(false),
                    })
                    .collect(),
                next_cursor: sel.next_cursor.clone(),
                loading_page: sel.loading_page,
                loading_more: sel.loading_more,
                error: sel.error.clone(),
                resuming: sel.resuming.clone(),
                deleting: sel.deleting.clone(),
                archiving: sel.archiving.clone(),
                engine: sel.engine.clone(),
                // The listing holds no connection: another engine than the
                // default one offers nothing beyond what every row keeps.
                ops: session_ops(sel.engine.as_deref(), SessionOps::NONE),
            }),
        };
        let new_session = self.new_session.open.then(|| NewSessionView {
            projects: self.new_session.projects.as_ref().map(|list| {
                list.iter()
                    .map(|p| HistoryProjectRow {
                        workspace_path: p.workspace_path.clone(),
                        sessions: p.sessions,
                        last_active: p.last_active,
                    })
                    .collect()
            }),
            error: self.new_session.projects_error.clone(),
            browse: self.new_session.browse.clone(),
            creating: self.new_session.creating.clone(),
            engine: self.new_session.engine.clone(),
            offered: engines.offered.clone(),
            engines_loading: engines.loading,
        });
        let _ = self.ev_tx.send(RuntimeEvent::Snapshot(WorkbenchSnapshot {
            phase: self.phase.clone(),
            hub_addr: Some(self.hub_url.clone()).filter(|_| !self.hub_url.is_empty()),
            bootstrap_note: self
                .note
                .clone()
                .or_else(|| self.discovery_note.clone()),
            sessions,
            mention_listings,
            mention_pending,
            tabs,
            active_tab: self.active_tab,
            active,
            history,
            engines,
            running_session_count,
            own_running_session_count,
            background_count,
            toast: self.toast.current().cloned(),
            servers: self.book.servers.clone(),
            active_server_id: self.book.active_id.clone(),
            local_hub: self.local_hub_config.clone(),
            new_session,
            system_status: self.system.open.then(|| SystemStatusPageView {
                stats: self.system.stats.clone(),
                error: self.system.error.clone(),
                supported: self.system.supported,
                loading: self.system.loading,
            }),
            models_page: self.models.open.then(|| ModelsPageView {
                supported: self.models.supported,
                loading: self.models.loading,
                error: self.models.error.clone(),
                models: self.models.models.clone(),
                busy: self.models.busy,
            }),
            usage_page: self.usage.open.then(|| UsagePageView {
                tab: self.usage.tab,
                supported: self.usage.supported,
                loading: self.usage.loading,
                local: self.usage.local.clone(),
                local_range: self.usage.local_range.clone(),
                platform: self.usage.platform.clone(),
                platform_range: self.usage.platform_range.clone(),
                platform_supported: self.usage.platform_supported,
                platform_error: self.usage.platform_error.clone(),
            }),
            quota_page: self.quota.open.then(|| QuotaPageView {                supported: self.quota.supported,
                loading: self.quota.loading,
                error: self.quota.error.clone(),
                quota_unavailable: self.quota.quota_unavailable,
                pools: self.quota.pools.clone(),
                glm_kind: self.quota.usage.as_ref().map(|u| u.glm.kind.clone()),
                glm_items: self
                    .quota
                    .usage
                    .as_ref()
                    .and_then(|u| u.glm.items.clone())
                    .unwrap_or_default(),
                usage_stats_at: self.quota.usage_stats_at,
                eligible: self.quota.eligible.clone(),
                credentials: self.quota.credentials,
                provider_id: self.quota.provider_id.clone(),
                cards: self.quota.cards.clone(),
                nonce: self.quota.nonce.clone(),
                busy: self.quota.busy,
                next_try_at: self.quota.next_try_at,
                now_ms: self.clock.now_ms(),
            }),
            quota_card: QuotaCardView {
                usage: self.quota.usage.clone(),
                pools: self.quota.pools.clone(),
                quota_unavailable: self.quota.quota_unavailable,
                usage_stats_at: self.quota.usage_stats_at,
            },
            quota_dock: self.quota_dock.clone(),
            hub_version: self.hub_version.clone(),
            config_notice: self.config_notice.clone(),
            pending_restart: self.pending_restart,
            model_tests: self.model_tests.clone(),
            model_test_pending: self.model_test_pending.clone(),
            workflows_page: self.workflows.open.then(|| WorkflowsPageView {
                loading: self.workflows.loading,
                error: self.workflows.error.clone(),
                overview: self.workflows.overview.clone(),
                detail: self.workflows.detail.as_ref().map(|d| WorkflowDetailView {
                    scope: d.scope,
                    name: d.name.clone(),
                    instance_id: d.instance_id.clone(),
                    loading: d.loading,
                    detail: d.detail.clone(),
                    runs: d.runs.clone(),
                    summaries: d.summaries.clone(),
                }),
                run: self.workflows.run.as_ref().map(|r| {
                    let active = !r.session_dead
                        && r.summary
                            .as_ref()
                            .map(|s| s.status == "running" || s.status == "pending")
                            .unwrap_or(true);
                    WorkflowRunView {
                        instance_id: r.instance_id.clone(),
                        session_id: r.session_id.clone(),
                        run_id: r.run_id.clone(),
                        name: r.name.clone(),
                        summary: r.summary.clone(),
                        events: r.events.clone(),
                        events_busy: r.events_busy,
                        has_more: r.has_more,
                        session_dead: r.session_dead,
                        active,
                        amend_busy: r.amend_busy,
                        tab: r.tab,
                        artifacts: r.artifacts.clone(),
                        artifacts_busy: r.artifacts_busy,
                        nodes: r.nodes.clone(),
                        nodes_busy: r.nodes_busy,
                        node_result: r.node_result.clone(),
                        node_busy: r.node_busy.clone(),
                        artifact: r.artifact.as_ref().map(WorkflowArtifactViewer::view),
                    }
                }),
                busy: self.workflows.busy,
                action_instance: self.active_instance_id(),
                launches: self.workflow_launch_joins(),
                session_runs: self.workflows.session_runs.clone(),
            }),
            workflow_gate: self.workflows.gate.clone(),
            workflow_gate_busy: self.workflows.gate_busy,
            active_instance: self.active_instance_id(),
            files: self.files.view(),
            config_section_page: ConfigPageKind::ALL
                .iter()
                .find(|page| self.sections[page.index()].open)
                .map(|page| {
                    let panel = &self.sections[page.index()];
                    ConfigSectionPageView {
                        kind: *page,
                        supported: panel.supported,
                        loading: panel.loading,
                        error: panel.error.clone(),
                        payload: panel.payload.clone(),
                        busy: panel.busy,
                        // The Agents page's picker decodes the models
                        // payload; every other page leaves it None.
                        models: (*page == ConfigPageKind::Agents)
                            .then(|| self.models.models.clone())
                            .flatten(),
                        update_channel: self.update_channel.clone(),
                        install: panel.install.clone(),
                        mcp_status: (*page == ConfigPageKind::Mcp)
                            .then(|| panel.mcp_status.clone())
                            .flatten(),
                        skill_detail_path: (*page == ConfigPageKind::Skills)
                            .then(|| panel.skill_detail_path.clone())
                            .flatten(),
                        skill_detail: (*page == ConfigPageKind::Skills)
                            .then(|| panel.skill_detail.clone())
                            .flatten(),
                        skill_detail_error: (*page == ConfigPageKind::Skills)
                            .then(|| panel.skill_detail_error.clone())
                            .flatten(),
                    }
                }),
            hub_upgrade_busy: self.hub_upgrade_busy,
            hub_upgrade_note: self.hub_upgrade_note.clone(),
        }));
    }
}

// Tab/Phase fingerprint helpers keep the PartialEq-free cheap compare.
trait Fingerprint {
    fn fingerprint(&self) -> u64;
}

impl Fingerprint for Phase {
    fn fingerprint(&self) -> u64 {
        match self {
            Phase::Bootstrapping => 1,
            Phase::Discovering => 2,
            Phase::Connected => 3,
            Phase::Reconnecting => 4,
            Phase::Failed(m) => 5u64.wrapping_mul(31).wrapping_add(m.len() as u64),
            Phase::TokenGuide {
                path,
                preview,
                error,
            } => 6u64
                .wrapping_mul(31)
                .wrapping_add(path.len() as u64)
                .wrapping_mul(31)
                .wrapping_add(preview.len() as u64)
                .wrapping_mul(31)
                .wrapping_add(error.as_ref().map(|e| e.len()).unwrap_or(0) as u64),
        }
    }
}

impl Fingerprint for TabPhase {
    fn fingerprint(&self) -> u64 {
        match self {
            TabPhase::Connecting => 1,
            TabPhase::Connected => 2,
            TabPhase::Reconnecting => 3,
            TabPhase::Failed(m) => 4u64.wrapping_mul(31).wrapping_add(m.len() as u64),
            TabPhase::Unsupported => 5,
        }
    }
}

/// Drafts waiting to run, in send order: the outbox's, then the server
/// queue's items at rest (what the tray lists, and what the tab badge
/// counts).
fn pending_count(tab: &Tab) -> usize {
    let sid = tab.core.active_session_id.as_deref().unwrap_or("");
    let outbox = tab
        .core
        .pending_prompts
        .get(sid)
        .map(Vec::len)
        .unwrap_or(0);
    let server = tab
        .core
        .server_queues
        .get(sid)
        .map(|view| view.items.iter().filter(|item| item.at_rest()).count())
        .unwrap_or(0);
    outbox + server
}

/// The toast a refused queue command raises: known upstream reason codes map
/// to dedicated messages, already-gone / lock-already-released codes stay
/// quiet (the refreshed view shows it), and any other code falls back to the
/// generic refusal template.
fn queue_refusal_text(reason: &str) -> Option<String> {
    match reason {
        "queue.itemMissing" | "queue.editLockMissing" => None,
        "guard.queueItemEditLocked" => Some(t!("notice.queueItemLocked").into_owned()),
        "guard.queueEditLockLost" => Some(t!("notice.queueEditLockLost").into_owned()),
        "guard.queuePromotionBusy" | "guard.queueItemReserved" => {
            Some(t!("notice.queuePromotionBusy").into_owned())
        }
        "proto.staleRevision" => Some(t!("notice.queueStale").into_owned()),
        _ => Some(crate::i18n::fill(
            &t!("notice.queueRefused"),
            &[("reason", reason)],
        )),
    }
}

/// A V2 `notice` update as one toast line — the title, then the description
/// when it carries one (the React transcript line's join).
fn notice_text(notice: &NoticeInfo) -> String {
    match notice.description.as_deref() {
        Some(description) if !description.is_empty() => {
            format!("{} — {}", notice.title, description)
        }
        _ => notice.title.clone(),
    }
}

/// The V2 `notice` severities as toast levels (an unknown spelling is info).
fn toast_level_of(severity: &str) -> protocol::toast::ToastLevel {
    match severity {
        "error" => protocol::toast::ToastLevel::Error,
        "warning" => protocol::toast::ToastLevel::Warning,
        _ => protocol::toast::ToastLevel::Info,
    }
}

/// The toast a refused force-send raises. Every branch names what the user
/// can do about it — a silent refusal is what reads as "the button is dead".
fn force_send_refusal_text(reason: ForceSendRefusal) -> String {
    match reason {
        ForceSendRefusal::NoSession => t!("notice.noSession").into_owned(),
        ForceSendRefusal::EmptyQueue => t!("notice.queueEmpty").into_owned(),
        // The queue is not empty: upstream keeps the waiting item behind the
        // running turn (the relay's queue does), so "already went out" is the
        // one thing it must not say.
        ForceSendRefusal::SendNowRefused => t!("notice.queuePromotionBusy").into_owned(),
        ForceSendRefusal::Replaying => t!("notice.sendWhileLoading").into_owned(),
        ForceSendRefusal::Disconnected => t!("notice.sendWhileDisconnected").into_owned(),
    }
}

/// Message-content signature (the M1 helper, per tab now).
fn messages_signature(messages: &[ChatMessage]) -> u64 {
    use protocol::chat::ChatPart;
    let mut sig: u64 = messages.len() as u64;
    for msg in messages {
        sig = sig.wrapping_mul(31).wrapping_add(msg.id.len() as u64);
        if let Some(mid) = msg.mid.as_deref() {
            sig = sig.wrapping_mul(31).wrapping_add(mid.len() as u64);
        }
        if let Some(fc) = msg.file_changes.as_ref() {
            sig = sig
                .wrapping_mul(31)
                .wrapping_add(fc.files.unwrap_or(0))
                .wrapping_mul(31)
                .wrapping_add(fc.additions.unwrap_or(0))
                .wrapping_mul(31)
                .wrapping_add(fc.deletions.unwrap_or(0))
                .wrapping_mul(31)
                .wrapping_add(fc.state.as_deref().map(fold_str).unwrap_or(0));
        }
        if let Some(tr) = msg.turn_ref.as_ref() {
            sig = sig
                .wrapping_mul(31)
                .wrapping_add(tr.row_id as u64)
                .wrapping_mul(31)
                .wrapping_add(tr.entity_id.len() as u64);
        }
        for part in &msg.parts {
            let part_sig = match part {
                ChatPart::Text { text } | ChatPart::Thought { text } => text.len() as u64,
                ChatPart::Image { image } => image.len() as u64,
                ChatPart::ToolCall(tc) => (tc.status.len() as u64)
                    .wrapping_mul(7)
                    .wrapping_add(tc.detail.len() as u64)
                    .wrapping_add(tc.partial_input.as_deref().map(str::len).unwrap_or(0) as u64),
                ChatPart::Compaction(c) => fold_str(&c.status)
                    .wrapping_add(c.summary.as_deref().map(str::len).unwrap_or(0) as u64),
            };
            sig = sig.wrapping_mul(31).wrapping_add(part_sig);
        }
    }
    sig
}

/// A background task's own state for the snapshot signature: status, exit
/// code, output growth, phase and stop reason — cheap lengths, the idiom of
/// the signature around it.
fn background_task_fingerprint(task: &protocol::background::BackgroundTask) -> u64 {
    use protocol::background::{BackgroundTask, TaskPhase, TaskStatus};
    let status = |s: TaskStatus| s as u64;
    match task {
        BackgroundTask::Terminal(t) => {
            (status(t.status) as u64)
                .wrapping_mul(1_000_003)
                .wrapping_add(t.exit_code.unwrap_or(i64::MIN) as u64)
                .wrapping_mul(1_000_003)
                .wrapping_add(t.output.len() as u64)
        }
        BackgroundTask::Subagent(sub) => {
            ((sub.state == TaskPhase::Idle) as u64)
                .wrapping_mul(1_000_003)
                .wrapping_add(sub.stop_reason.as_ref().map(|r| r.len() as u64).unwrap_or(u64::MAX))
                .wrapping_mul(1_000_003)
                .wrapping_add(sub.error.as_ref().map(|e| e.len() as u64).unwrap_or(u64::MAX))
        }
        BackgroundTask::Workflow(w) => status(w.status) as u64,
    }
}

/// ProjectHistoryDialog's `describeListError` port: an older bridge lacks
/// the route (404); a dropped project leaves the known list (403).
fn describe_history_error(e: &HubApiError) -> String {
    if e.status == Some(404) {
        return "bridge 0.19.0+ required for session history".to_string();
    }
    if e.status == Some(403) {
        return "project unknown to the hub — refresh and re-pick".to_string();
    }
    format!("history: {e}")
}

/// The resume POST's error story (TS `resumeSession`): the listing's 404
/// mapping does NOT apply here — on a resume that 404 is the hub's
/// "session deleted" tombstone (a stale cached row), not an old bridge's
/// missing route. 403 keeps the shared dropped-project wording.
fn describe_resume_error(e: &HubApiError) -> String {
    if e.status == Some(403) {
        return "project unknown to the hub — refresh and re-pick".to_string();
    }
    if e.status == Some(404) {
        return "session deleted — the listing is stale, reopen the project".to_string();
    }
    format!("resume session failed: {e}")
}

/// The files panel's error story: a dead bridge is the one failure with an
/// action behind it (the hub revives the instance on its next use, then a
/// retry works); everything else is the plain wire error.
fn describe_files_error(e: &HubApiError) -> String {
    if e.instance_dead {
        return "the bridge serving this session went away — it revives on its \
                next use; retry afterwards"
            .to_string();
    }
    format!("files: {e}")
}

/// Content signature of a listing for the fingerprint: root, truncation,
/// and every entry's identity (name/kind/size) — a same-count reload with
/// a changed entry must still re-emit.
fn fs_listing_signature(listing: &FsListing) -> u64 {
    let mut sig: u64 = 19;
    sig = sig.wrapping_mul(31).wrapping_add(fold_str(&listing.root));
    sig = sig.wrapping_mul(31).wrapping_add(listing.truncated as u64);
    sig = sig.wrapping_mul(31).wrapping_add(listing.entries.len() as u64);
    for e in &listing.entries {
        sig = sig.wrapping_mul(31).wrapping_add(fold_str(&e.name));
        sig = sig.wrapping_mul(31).wrapping_add(e.size);
        sig = sig.wrapping_mul(31).wrapping_add(match e.kind {
            FsEntryKind::File => 1,
            FsEntryKind::Dir => 2,
            FsEntryKind::Symlink => 3,
        });
    }
    sig
}

/// Content signature of the open viewer for the fingerprint: identity,
/// kind, the loaded window's extent, and the state flags.
fn file_viewing_signature(v: &FileViewing) -> u64 {
    let mut sig: u64 = 23;
    sig = sig.wrapping_mul(31).wrapping_add(fold_str(&v.path));
    sig = sig.wrapping_mul(31).wrapping_add(v.size);
    sig = sig.wrapping_mul(31).wrapping_add(match v.kind {
        FileKind::Image => 1,
        FileKind::Text => 2,
        FileKind::Binary => 3,
    });
    sig = sig.wrapping_mul(31).wrapping_add(v.first_line.unwrap_or(u64::MAX));
    sig = sig
        .wrapping_mul(31)
        .wrapping_add(v.text.as_ref().map(|t| t.len() as u64).unwrap_or(u64::MAX));
    // The decoded raster's identity (batch K): the placeholder → image swap
    // must re-emit even with every other field unchanged.
    sig = sig
        .wrapping_mul(31)
        .wrapping_add(v.image.as_ref().map(|i| i.id).unwrap_or(u64::MAX));
    sig = sig.wrapping_mul(31).wrapping_add(v.loading as u64);
    sig = sig.wrapping_mul(31).wrapping_add(v.error.is_some() as u64);
    sig
}

/// Sniffs the fetched bytes and wraps them for `img()` — the file viewer's
/// decode step (batch K). Vector formats and unknown payloads return None
/// (the viewer shows its placeholder instead); gpui decodes lazily at paint.
fn decode_preview_image(bytes: &[u8]) -> Option<Image> {
    let mime = protocol::image::sniff_mime(bytes)?;
    // from_mime_type maps mimes gpui cannot rasterize too (svg) — exclude
    // the vector form explicitly, mirroring the attachment echo's rule.
    if mime == "image/svg+xml" {
        return None;
    }
    let format = ImageFormat::from_mime_type(mime)?;
    Some(Image::from_bytes(format, bytes.to_vec()))
}

/// FNV-1a over a string — the usage payloads' content signature for the
/// fingerprint (a length-only mix would miss same-length rewrites, and the
/// page renders every number in the payload).
fn fold_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Content signature of the workflow overview for the fingerprint: group
/// identity, the per-name last-run badges, and both run zones (row
/// identity, status, stamps — the fields the page's rows paint).
fn workflow_overview_signature(overview: &WorkflowOverviewResponse) -> u64 {
    let mut sig: u64 = 11;
    let mix = |v: u64, sig: &mut u64| {
        *sig = sig.wrapping_mul(31).wrapping_add(v);
    };
    let row_sig = |r: &WorkflowRunRow, sig: &mut u64| {
        mix(fold_str(&r.run_id), sig);
        mix(fold_str(&r.status), sig);
        mix(r.updated_at.unwrap_or(0), sig);
    };
    for g in &overview.groups {
        mix(fold_str(&g.instance_id), &mut sig);
        mix(fold_str(&g.workspace), &mut sig);
        mix((g.scope == WorkflowScope::Global) as u64, &mut sig);
        mix(g.error.is_some() as u64, &mut sig);
        mix(g.workflows.len() as u64, &mut sig);
        for w in &g.workflows {
            mix(fold_str(&w.name), &mut sig);
        }
        for (name, last) in &g.last_runs {
            mix(fold_str(name), &mut sig);
            row_sig(last, &mut sig);
        }
    }
    mix(overview.active_runs.len() as u64, &mut sig);
    for r in &overview.active_runs {
        row_sig(r, &mut sig);
    }
    mix(overview.recent_runs.len() as u64, &mut sig);
    for r in &overview.recent_runs {
        row_sig(r, &mut sig);
    }
    sig
}

/// Content signature of the models payload for the fingerprint: everything
/// the page renders — row identity, the rule joins (context window,
/// reasoning levels, enabled), and the provider list the add-form offers.
fn models_signature(payload: &ModelsPayload) -> u64 {
    let mut sig: u64 = 7;
    let mix = |v: u64, sig: &mut u64| {
        *sig = sig.wrapping_mul(31).wrapping_add(v);
    };
    let str_sig = |s: &Option<String>| match s {
        Some(s) if s.is_empty() => 1,
        Some(s) => s.len() as u64 + 2,
        None => 0,
    };
    if let Some(block) = &payload.models {
        match &block.available {
            Some(rows) => {
                mix(rows.len() as u64, &mut sig);
                for m in rows {
                    mix(str_sig(&m.provider_id), &mut sig);
                    mix(str_sig(&m.provider_name), &mut sig);
                    mix(str_sig(&m.model_id), &mut sig);
                }
            }
            None => mix(u64::MAX, &mut sig),
        }
        match &block.providers {
            Some(rows) => {
                mix(rows.len() as u64, &mut sig);
                for p in rows {
                    mix(str_sig(&p.provider_id), &mut sig);
                    mix(str_sig(&p.provider_name), &mut sig);
                }
            }
            None => mix(u64::MAX, &mut sig),
        }
        match &block.model_rules {
            Some(rows) => {
                mix(rows.len() as u64, &mut sig);
                for r in rows {
                    mix(str_sig(&r.provider_id), &mut sig);
                    mix(str_sig(&r.model_id), &mut sig);
                    mix((r.enabled == Some(false)) as u64, &mut sig);
                    mix(r.context_window.unwrap_or(u64::MAX), &mut sig);
                    mix(
                        r.reasoning_levels
                            .as_ref()
                            .map(|l| l.len() as u64)
                            .unwrap_or(u64::MAX),
                        &mut sig,
                    );
                }
            }
            None => mix(u64::MAX, &mut sig),
        }
    } else {
        mix(u64::MAX, &mut sig);
    }
    sig
}

// ---------------------------------------------------------------------------
// Plan-quota helpers
// ---------------------------------------------------------------------------

/// FNV-1a fold of a serialized payload — the fingerprint's content
/// signature for the quota section.
fn quota_str_sig(text: &str) -> u64 {
    text.bytes().fold(1469598103934665603u64, |h, b| {
        (h ^ b as u64).wrapping_mul(1099511628211)
    })
}

/// Content signature of the quota payload: every provider section (the plan
/// page paints GLM, the side panels' card paints all of them — a same-count
/// reload with a changed percent in any section must re-emit).
fn quota_payload_signature(
    pools: &Option<Vec<QuotaPool>>,
    usage: &Option<AccountUsageStats>,
) -> u64 {
    let pools_sig = pools
        .as_ref()
        .map(|p| quota_str_sig(&serde_json::to_string(p).unwrap_or_default()))
        .unwrap_or(u64::MAX);
    let usage_sig = usage
        .as_ref()
        .map(|u| quota_str_sig(&serde_json::to_string(u).unwrap_or_default()))
        .unwrap_or(u64::MAX);
    pools_sig.wrapping_mul(31) ^ usage_sig
}

/// Content signature of the card inventory: counts, each expiry, the
/// latest-use stamps, and the unread badge (the nonce is mixed separately).
fn quota_cards_signature(cards: &ResetCardInventory) -> u64 {
    let mut sig: u64 = 13;
    let mix = |v: u64, sig: &mut u64| {
        *sig = sig.wrapping_mul(31).wrapping_add(v);
    };
    mix(cards.available_five_hour.len() as u64, &mut sig);
    mix(cards.available_week.len() as u64, &mut sig);
    for card in cards.available_five_hour.iter().chain(&cards.available_week) {
        mix(card.expire_at, &mut sig);
    }
    mix(
        cards
            .latest_five_hour
            .as_ref()
            .map(|u| u.used_at)
            .unwrap_or(u64::MAX),
        &mut sig,
    );
    mix(
        cards
            .latest_week
            .as_ref()
            .map(|u| u.used_at)
            .unwrap_or(u64::MAX),
        &mut sig,
    );
    mix(cards.has_unread_history as u64, &mut sig);
    sig
}

// ---------------------------------------------------------------------------
// The driver loop
// ---------------------------------------------------------------------------

async fn driver(cmd_rx: UnboundedReceiver<UiCommand>, ev_tx: UnboundedSender<RuntimeEvent>) {
    let factory: Arc<dyn WsFactory> = Arc::new(TungsteniteWsFactory);
    let clock: Arc<dyn Clock> = Arc::new(TokioClock);
    let (loop_tx, mut loop_rx) = unbounded_channel::<LoopEvent>();
    let mut d = Driver::new(cmd_rx, ev_tx, factory, clock, loop_tx);
    // Bootstrap failures are usually transient (cold daemon, slow
    // registration); each lifecycle round that fails bumps this and the next
    // auto-retry backs off like a dropped tab socket.
    let mut bootstrap_attempts: u32 = 0;

    'lifecycle: loop {
        // ---- Hub Bootstrap (requirements §3): read the local config, probe
        // the port, spawn the daemon detached when dark (joining the EADDRINUSE
        // singleton race), connect to whichever daemon won.
        d.phase = Phase::Bootstrapping;
        d.note = None;
        d.instances.clear();
        d.close_all_tabs();
        // The config connection-reset patch (TS `connectionResetPatch`): the
        // dashboard and its capability verdict describe ONE machine — re-probe
        // on the next hub instead of trusting the old one. `pending_restart`
        // is the one that can do damage: left armed across a switch, the next
        // machine's screens would offer a restart whose backend never had the
        // write, cancelling its in-flight turns for nothing.
        d.system.reset_data();
        d.models.reset_data();
        d.quota.reset_data();
        d.usage.reset_data();
        for page in ConfigPageKind::ALL {
            d.sections[page.index()].reset_data();
        }
        d.workflows.reset_data();
        // The hub-upgrade verdict names the OLD hub (TS: component state
        // that dies with the panel) — it must not greet the next one.
        d.hub_upgrade_busy = false;
        d.hub_upgrade_note = None;
        // The quota dock line is the OLD hub's account (ADR-0021); the next
        // hub's discovery re-seeds it. The generation bump drops any read
        // still in flight for the old hub (the TS mid-flight `profile`
        // guard).
        d.quota_dock = None;
        d.quota_dock_loading = false;
        d.quota_dock_gen += 1;
        // The version chip names the OLD hub; the next hub's connect cycle
        // re-reads it (a stale read in flight has nowhere to land — the
        // handler only ever sets, and the next spawn re-reads anyway).
        d.hub_version = None;
        // The engine catalog names the OLD hub too (server ADR-0040); the
        // generation bump drops a read still in flight for it.
        d.engines.reset_data();
        // Session Files belong to a (hub, instance, session) triple — a new
        // lifecycle means a new machine's paths; nothing survives.
        d.files.reset();
        // Close tombstones name the OLD hub's instance ids; the new hub's
        // rows owe them nothing.
        d.closed_sessions.clear();
        // The Remote Terminal pair names the OLD hub (ADR-0011): reset the
        // registry and drop the taps' driver-side state — the panes die with
        // their tabs (close_all_tabs above), and closing the wire drops the
        // hub's client sockets promptly. The mirror dies with the panes.
        d.terminals.reset();
        d.terminal_handles.clear();
        d.panes.clear();
        d.pane_taps.clear();
        if let Some(wire) = d.terminal_wire.take() {
            wire.close();
        }
        d.terminal_connecting = false;
        d.terminal_attempts = 0;
        d.terminal_retry_at = None;
        d.terminal_subs = 0;
        // The remote-open watch's memory names the OLD hub's sessions too:
        // without this reset, the new hub's first snapshot would treat every
        // row the old hub never carried as a mid-run arrival and pop tabs
        // for all of them — the mass-open the cold-start baseline exists to
        // prevent. The next successful discovery re-baselines quietly.
        d.seen_at.clear();
        d.discovery_baselined = false;
        d.config_notice = None;
        d.notice_deadline = None;
        d.pending_restart = false;
        d.emit_if_changed();

        // Connection Profile (CONTEXT.md): an active remote book entry dials
        // its saved hub directly — Hub Bootstrap is the local-hub path only;
        // a remote hub is never spawned, only dialed.
        let remote = d.book.active().cloned();
        let config = if let Some(server) = remote {
            traceln!("[driver] remote profile '{}' active; dialing {}", server.name, server.hub_url);
            d.hub_url = server.hub_url.clone();
            d.token = server.token.clone();
            d.note = Some(format!("remote: {}", server.name));
            d.local_hub_config = None;
            None
        } else {
            let env = BootstrapEnv::from_env();
            if !assess_local_hub(&env).enabled {
                d.note =
                    Some("remote access disabled in ~/.config/zcode-acp/config.json".to_string());
            }
            let config = match ensure_hub(&env, &EnsureOptions::default()).await {
            Ok((outcome, config)) => {
                // The outcome is a bootstrap diagnostic, not a status-bar
                // fact: it stays in the trace (the bar used to read "hub
                // already listening" for the whole session with nothing to
                // act on).
                traceln!("[driver] hub bootstrap: {outcome:?}");
                config
            }
            Err(err) => {
                traceln!("[driver] bootstrap failed: {err}");
                // MissingToken is not a failure — it is the guided-setup
                // entry (requirements §3.1): plan a token, surface the exact
                // write, and wait for confirmation before anything lands.
                if matches!(err, protocol::bootstrap::BootstrapError::MissingToken) {
                    match protocol::bootstrap::plan_guided_token_setup(&env) {
                        Ok((_token, plan)) => {
                            d.phase = Phase::TokenGuide {
                                path: plan.path.display().to_string(),
                                preview: plan.content.clone(),
                                error: None,
                            };
                            d.emit_if_changed();
                            loop {
                                match d.cmd_rx.recv().await {
                                    None => return,
                                    Some(UiCommand::ConfirmTokenWrite) => {
                                        match apply_token_write(&plan) {
                                            Ok(()) => {
                                                traceln!(
                                                    "[driver] token written to {}",
                                                    plan.path.display()
                                                );
                                                continue 'lifecycle;
                                            }
                                            Err(e) => {
                                                d.phase = Phase::TokenGuide {
                                                    path: plan.path.display().to_string(),
                                                    preview: plan.content.clone(),
                                                    error: Some(e.to_string()),
                                                };
                                                d.emit_if_changed();
                                            }
                                        }
                                    }
                                    // Retry re-plans (a fresh token) through
                                    // the lifecycle; anything else waits.
                                    Some(UiCommand::Retry) => continue 'lifecycle,
                                    Some(_) => {}
                                }
                            }
                        }
                        Err(pe) => {
                            d.phase = Phase::Failed(pe.to_string());
                        }
                    }
                } else {
                    d.phase = Phase::Failed(err.to_string());
                }
                d.emit_if_changed();
                // Auto-retry on the same backoff curve as a dropped tab
                // socket; a manual Retry still short-circuits the wait.
                let delay = reconnect_delay_ms(bootstrap_attempts);
                bootstrap_attempts += 1;
                if !wait_for_retry(&mut d.cmd_rx, Some(Duration::from_millis(delay))).await {
                    return;
                }
                continue 'lifecycle;
            }
            };
            Some(config)
        };
        bootstrap_attempts = 0;
        // The local path resolves the dial target here; a remote profile
        // already set both before the branch. The flag arms the steady-state
        // respawn supervisor (a local hub is OURS to re-spawn; a remote one
        // is only ever dialed), and the supervisor's state resets with the
        // lifecycle — a fresh bootstrap just proved the hub reachable.
        d.local_hub = config.is_some();
        d.hub_down_streak = 0;
        d.hub_respawn_busy = false;
        d.hub_respawn_next_at = 0;
        if let Some(config) = config {
            d.hub_url = format!(
                "http://{}:{}",
                dial_host(&config.hub_host),
                config.hub_port
            );
            d.token = config.token.clone().unwrap_or_default();
            d.local_hub_config = Some(config);
        }
        traceln!(
            "[driver] hub ready {} ({})",
            d.hub_url,
            d.note.as_deref().unwrap_or("")
        );

        // ---- Steady state: one 120ms tick, commands, and every tab's wire
        // events. Discovery rides the same loop; replay (a fresh
        // `session/resume`) is each tab's catch-up.
        d.phase = Phase::Discovering;
        d.next_discovery_at = 0; // fire on the first tick
        // A config page the user left open through the re-bootstrap re-seeds
        // itself against the new hub (its data did not survive the switch).
        // The Agents page's picker reads the models payload, so EITHER page
        // being open re-seeds that read.
        if d.models.open || d.sections[ConfigPageKind::Agents.index()].open {
            d.spawn_config_probe();
            d.spawn_models_load();
        }
        // The five config-section pages (batch I) re-seed the same way: a
        // page left open through the switch lost its payload (reset_data),
        // and without these reads it would paint the empty-state card for
        // the new hub until a manual refresh.
        for page in ConfigPageKind::ALL {
            if d.sections[page.index()].open {
                if d.sections[page.index()].supported.is_none() {
                    d.spawn_config_section_probe(page);
                }
                d.spawn_config_section_load(page);
            }
        }
        // The quota page re-seeds itself against the new hub the same way
        // (its payloads — and the provider session with its nonce — did not
        // survive the switch).
        if d.quota.open {
            d.spawn_quota_settings_all();
            d.spawn_quota_usage();
        }
        // The usage page re-runs its mount loads on the new hub the same
        // way (probe + section read; its payloads did not survive the
        // switch). The TS app blanks the open page across a hub switch;
        // asking again matches the page's own mount semantics.
        if d.usage.open {
            d.spawn_usage_loads();
        }
        d.emit_if_changed();

        let mut batch = tokio::time::interval(Duration::from_millis(UPDATE_BATCH_MS));
        batch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let now = d.clock.now_ms();
            tokio::select! {
                _ = batch.tick() => {
                    d.tick(now);
                }
                cmd = d.cmd_rx.recv() => {
                    match cmd {
                        None => {
                            d.close_all_tabs();
                            return;
                        }
                        Some(c) => match d.handle_cmd(c, now) {
                            Flow::Continue => {}
                            Flow::Restart => continue 'lifecycle,
                            Flow::Quit => {
                                d.close_all_tabs();
                                return;
                            }
                        },
                    }
                }
                ev = loop_rx.recv() => {
                    match ev {
                        None => {}
                        Some(e) => d.handle_loop_event(e, now),
                    }
                }
            }
            d.pump_all();
            d.sync_pending();
            d.emit_if_changed();
        }
    }
}

/// `_zcode/session/load_earlier` envelope (appStore.ts: `{sessionId, before,
/// limit}` — `before` is the stored cursor, passed back VERBATIM). The V2
/// face carries pagination under its private surface; `session/load_earlier`
/// itself is V1-only.
fn load_earlier_params(req: &LoadEarlierRequest) -> Value {
    json!({
        "sessionId": req.session_id,
        "before": req.before,
        "limit": req.limit,
    })
}

/// Persist a confirmed guided-setup plan: create the config directory when
/// missing, then write the byte-exact preview body. protocol::bootstrap
/// deliberately exposes no write API — the caller persists only after the
/// user confirmed the exact content (requirements §3.1).
fn apply_token_write(plan: &protocol::bootstrap::TokenWritePlan) -> std::io::Result<()> {
    if let Some(dir) = plan.path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&plan.path, &plan.content)
}

/// Wait for a manual Retry, optionally auto-retrying after `auto`. Returns
/// false when the driver should shut down (window handle dropped).
async fn wait_for_retry(
    cmd_rx: &mut UnboundedReceiver<UiCommand>,
    auto: Option<Duration>,
) -> bool {
    if let Some(delay) = auto {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                None | Some(UiCommand::Retry) => true,
                _ => true,
            },
            _ = tokio::time::sleep(delay) => true,
        }
    } else {
        loop {
            match cmd_rx.recv().await {
                None | Some(UiCommand::Retry) => return true,
                _ => {}
            }
        }
    }
}

// Keep the HashMap import exercised for the tab-view bookkeeping contract
// documented in workbench.rs (per-tab identity caches keyed by tab id).
#[allow(dead_code)]
type _TabViewMap = HashMap<u64, ()>;

#[cfg(test)]
mod tests {
    // Plain #[test] with explicit imports — this file has no kit glob, but
    // the sibling test modules' explicit-import shape is the convention.
    use super::{fold_session_runs, max_run_sequence, merge_run_events, LoadIntent, LoopEvent};
    use protocol::hub::{HubInstance, HubSessionInfo, InstanceOrigin};
    use protocol::hub_client::HubApiError;
    use protocol::workflow::WorkflowRunEvent;
    use tokio::sync::mpsc::unbounded_channel;

    fn run_event(sequence: u64) -> WorkflowRunEvent {
        WorkflowRunEvent {
            sequence,
            r#type: "log".to_string(),
            payload: Default::default(),
            truncated: None,
        }
    }

    /// L4's full-replay dedupe (TS `fetchEvents`): a degenerate cursor
    /// makes the server answer with the WHOLE journal — only sequences past
    /// the highest one held may append, and the floor is the MAX seen, not
    /// the last element (a clipped page can end on a lower sequence).
    #[test]
    fn journal_append_filters_replayed_prefix() {
        let held = vec![run_event(1), run_event(3), run_event(2)];
        assert_eq!(max_run_sequence(&held), 3, "the cursor is the max, not the tail");
        let replayed_full = vec![run_event(1), run_event(2), run_event(3), run_event(4), run_event(5)];
        let merged = merge_run_events(held, replayed_full);
        assert_eq!(
            merged.iter().map(|e| e.sequence).collect::<Vec<_>>(),
            vec![1, 3, 2, 4, 5]
        );
        // An empty hold appends everything (the floor is 0).
        let merged = merge_run_events(Vec::new(), vec![run_event(1)]);
        assert_eq!(merged.len(), 1);
    }

    fn session(session_id: &str, updated_at: Option<u64>) -> HubSessionInfo {
        HubSessionInfo {
            session_id: session_id.to_string(),
            title: None,
            updated_at,
            status: None,
            archived: None,
        }
    }

    fn instance(id: &str, workspace: Option<&str>, sessions: Vec<HubSessionInfo>) -> HubInstance {
        HubInstance {
            id: id.to_string(),
            port: Some(4900),
            pid: Some(42),
            started_at: Some(1),
            workspace: workspace.map(str::to_string),
            origin: InstanceOrigin::Editor,
            backend_kind: None,
            sessions,
            extra: Default::default(),
        }
    }

    /// Serve-origin fixture — the remote-open watch's pop only applies to
    /// serve bridges (an editor conversation's home is the editor's window).
    fn serve_instance(
        id: &str,
        workspace: Option<&str>,
        sessions: Vec<HubSessionInfo>,
    ) -> HubInstance {
        let mut inst = instance(id, workspace, sessions);
        inst.origin = InstanceOrigin::Serve;
        inst
    }

    /// A failed dial — the handshake-error shape the reconnect ladder
    /// retries (anything but [`protocol::acp_client::ConnectError::TooOld`]).
    fn dial_failed() -> protocol::acp_client::ConnectError {
        protocol::acp_client::ConnectError::Initialize("dial failed".to_string())
    }

    /// A request the bridge refused, with its message and no `data` (the
    /// shape a plain server rejection takes on the wire).
    fn wire_err(message: &str) -> protocol::acp_client::AcpRequestError {
        protocol::acp_client::AcpRequestError(message.to_string(), None, None)
    }

    fn driver() -> super::Driver {
        let (loop_tx, _loop_rx) = unbounded_channel();
        let (_cmd_tx, cmd_rx) = unbounded_channel();
        let (ev_tx, _ev_rx) = unbounded_channel();
        let mut d = super::Driver::new(
            cmd_rx,
            ev_tx,
            std::sync::Arc::new(protocol::ws::TungsteniteWsFactory),
            std::sync::Arc::new(protocol::clock::TokioClock),
            loop_tx,
        );
        // Plain #[test]s run without a reactor — the cold-start attach's
        // open_tab would panic on tokio::spawn. The dedicated tokio test
        // covers that path; every other test opts out (and encodes the
        // discovery-quiet rule the attach amends only on the boot snapshot).
        d.cold_attach_done = true;
        d
    }

    /// A driver whose snapshot channel is readable — `emit_if_changed` is
    /// the loop's job, so a test calls it by hand and reads what the chat
    /// column would get.
    fn driver_with_events()
        -> (
            super::Driver,
            tokio::sync::mpsc::UnboundedReceiver<super::RuntimeEvent>,
        ) {
        let (loop_tx, _loop_rx) = unbounded_channel();
        let (_cmd_tx, cmd_rx) = unbounded_channel();
        let (ev_tx, ev_rx) = unbounded_channel();
        let mut d = super::Driver::new(
            cmd_rx,
            ev_tx,
            std::sync::Arc::new(protocol::ws::TungsteniteWsFactory),
            std::sync::Arc::new(protocol::clock::TokioClock),
            loop_tx,
        );
        d.cold_attach_done = true;
        (d, ev_rx)
    }

    /// A driver whose loop channel is readable — spawned reads settle into
    /// `loop_rx` as their terminal events (the empty default hub URL fails
    /// the fetch in-line, no network involved). Poll until a matching event
    /// arrives, skipping unrelated ones; `None` = timed out.
    async fn driver_with_loop()
        -> (super::Driver, tokio::sync::mpsc::UnboundedReceiver<LoopEvent>) {
        let (loop_tx, loop_rx) = unbounded_channel();
        let (_cmd_tx, cmd_rx) = unbounded_channel();
        let (ev_tx, _ev_rx) = unbounded_channel();
        let mut d = super::Driver::new(
            cmd_rx,
            ev_tx,
            std::sync::Arc::new(protocol::ws::TungsteniteWsFactory),
            std::sync::Arc::new(protocol::clock::TokioClock),
            loop_tx,
        );
        d.cold_attach_done = true;
        (d, loop_rx)
    }

    async fn await_loop_event(
        loop_rx: &mut tokio::sync::mpsc::UnboundedReceiver<LoopEvent>,
        mut pred: impl FnMut(&LoopEvent) -> bool,
    ) -> Option<LoopEvent> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            while let Ok(ev) = loop_rx.try_recv() {
                if pred(&ev) {
                    return Some(ev);
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// ADR-0014 §2 lifecycle: a Saved notice lives exactly its 3s window,
    /// and a banner that REPLACED a Saved one survives the old deadline —
    /// the deadline names the notice, not the slot.
    #[tokio::test]
    async fn saved_notice_expires_on_tick_and_a_replaced_banner_survives() {
        let mut d = driver();
        d.notice_saved("notice.saved");
        let at = d.notice_deadline.expect("a Saved notice carries a deadline").1;
        d.tick(at - 1);
        assert!(d.config_notice.is_some(), "the window has not closed yet");
        d.tick(at);
        assert!(d.config_notice.is_none(), "the window closed");

        d.notice_saved("notice.saved");
        d.notice_failed(
            &protocol::settings_client::HubApiError::Http {
                status: 409,
                message: "nonce is stale".into(),
            },
            false,
        );
        assert_eq!(d.notice_deadline, None, "an Error notice carries no deadline");
        // Far future, but below every `now + interval` tick computes.
        d.tick(1_000_000_000_000);
        assert!(
            d.config_notice.is_some(),
            "an Error notice waits for the dismiss click, not a timer"
        );
    }

    /// The needs-restart pair: the notice arms `pending_restart` and both
    /// stay armed across ticks — only a restart (or hub switch) retires
    /// them.
    #[tokio::test]
    async fn needs_restart_notice_arms_the_flag_and_survives_ticks() {
        let mut d = driver();
        d.notice_needs_restart();
        assert!(d.pending_restart);
        assert!(matches!(
            d.config_notice.as_ref().map(|n| n.kind),
            Some(super::NoticeKind::NeedsRestart)
        ));
        d.tick(1_000_000_000_000);
        assert!(d.config_notice.is_some());
        assert!(d.pending_restart);
    }

    /// A serve bridge self-exits (~1.5s) once its LAST advertised session is
    /// closed (ADR-0006/0016): the instance row must drop at once so no
    /// surface dials a corpse until the hub's prune. An editor bridge (no
    /// self-exit) keeps its row and lets the heartbeat list realign.
    #[test]
    fn closing_the_last_session_drops_a_serve_instance_but_keeps_an_editor_one() {
        let mut d = driver();
        let mut serve = instance("i-serve", Some("/w"), vec![session("s1", None)]);
        serve.origin = InstanceOrigin::Serve;
        d.instances.push(serve);
        d.instances.push(instance("i-edit", Some("/e"), vec![session("s2", None)]));

        d.handle_loop_event(
            LoopEvent::SessionClosed {
                instance_id: "i-serve".to_string(),
                session_id: "s1".to_string(),
                result: Ok(()),
            },
            0,
        );
        assert!(!d.instances.iter().any(|i| i.id == "i-serve"));

        d.handle_loop_event(
            LoopEvent::SessionClosed {
                instance_id: "i-edit".to_string(),
                session_id: "s2".to_string(),
                result: Ok(()),
            },
            0,
        );
        assert!(
            d.instances.iter().any(|i| i.id == "i-edit" && i.sessions.is_empty()),
            "editor bridges stay for the heartbeat realign"
        );
    }

    /// A closed session stays gone across discovery refreshes: the hub serves
    /// the last heartbeat's list, which still carries the row (and a bridge
    /// can re-advertise a retired conversation), so the poll that REPLACES
    /// `instances` resurrected the row — gone, back, then lingering. The
    /// tombstone hides it for CLOSE_TOMBSTONE_MS; the window lapsing lets a
    /// genuinely reused session back in (ADR-0006's re-arm) — a recent
    /// sighting, so the remote-open watch stays quiet for it.
    #[tokio::test]
    async fn a_closed_session_is_not_resurrected_by_a_discovery_refresh() {
        let mut d = driver();
        // The row was live and advertised before the close (the production
        // shape — the remote-open watch has seen it).
        d.on_discovery(
            Ok(vec![instance("i-edit", Some("/e"), vec![session("s1", None), session("s2", None)])]),
            500,
        );
        d.handle_loop_event(
            LoopEvent::SessionClosed {
                instance_id: "i-edit".to_string(),
                session_id: "s1".to_string(),
                result: Ok(()),
            },
            1_000,
        );

        // The next poll still carries the row (stale heartbeat).
        d.on_discovery(
            Ok(vec![
                instance("i-edit", Some("/e"), vec![session("s1", None), session("s2", None)]),
            ]),
            5_000,
        );
        assert!(
            !d.instances.iter().any(|i| i
                .sessions
                .iter()
                .any(|s| s.session_id == "s1")),
            "the closed row stays hidden inside the window"
        );
        assert!(
            d.instances.iter().any(|i| i
                .sessions
                .iter()
                .any(|s| s.session_id == "s2")),
            "the sibling row is untouched"
        );

        // Past the window the same list re-admits the row (it was genuinely
        // used again server-side).
        d.on_discovery(
            Ok(vec![instance("i-edit", Some("/e"), vec![session("s1", None)])]),
            1_000 + super::CLOSE_TOMBSTONE_MS + 1,
        );
        assert!(
            d.instances.iter().any(|i| i
                .sessions
                .iter()
                .any(|s| s.session_id == "s1")),
            "an expired tombstone re-admits the row"
        );
        // The re-admission is half a minute after the last sighting — inside
        // the remote-open window, a reappearance rather than an opening.
        assert!(
            d.tabs.is_empty(),
            "a recently-seen re-admitted row does not pop a tab"
        );
    }

    /// The hub respawn supervisor's gate (the 2026-11-13 amendment): a LOCAL
    /// hub that went dark mid-session is re-spawned, but only after
    /// [`HUB_RESPAWN_AFTER_STREAK`] consecutive dark polls, one attempt at a
    /// time, spaced by [`HUB_RESPAWN_MIN_INTERVAL_MS`] — and never for a
    /// remote Connection Profile (dial-only, CONTEXT.md).
    #[test]
    fn hub_respawn_gates_on_local_streak_spacing_and_liveness() {
        let mut d = driver();
        // The armed, everything-satisfied shape.
        d.local_hub = true;
        d.hub_down_streak = super::HUB_RESPAWN_AFTER_STREAK;
        d.hub_respawn_next_at = 0;
        assert!(d.hub_respawn_due(1_000), "local + dark + idle = due");

        d.local_hub = false;
        assert!(
            !d.hub_respawn_due(1_000),
            "a remote profile is never spawned"
        );
        d.local_hub = true;

        d.hub_down_streak = super::HUB_RESPAWN_AFTER_STREAK - 1;
        assert!(
            !d.hub_respawn_due(1_000),
            "a self-upgrade restart window must not pay a spawn"
        );
        d.hub_down_streak = super::HUB_RESPAWN_AFTER_STREAK;

        d.hub_respawn_busy = true;
        assert!(!d.hub_respawn_due(1_000), "one attempt at a time");
        d.hub_respawn_busy = false;

        d.hub_respawn_next_at = 30_000;
        assert!(!d.hub_respawn_due(29_999), "the spacing window holds");
        assert!(d.hub_respawn_due(30_000), "the spacing window opens");
    }

    /// Only a NETWORK-level discovery miss counts as hub-dark — an answered
    /// error is a LIVE hub (the streak must not arm the supervisor off the
    /// hub's own 500s), and a successful poll clears the streak. The respawn
    /// interval is pinned open so the accounting runs without spawning a
    /// real bootstrap task.
    #[test]
    fn dark_polls_accumulate_only_on_network_misses() {
        let mut d = driver();
        d.local_hub = true;
        d.hub_respawn_next_at = u64::MAX; // supervisor trigger disarmed
        let dark = |msg: &str| HubApiError {
            message: msg.to_string(),
            status: None,
            network: true,
            instance_dead: false,
        };

        d.on_discovery(Err(dark("refused")), 1_000);
        assert_eq!(d.hub_down_streak, 1);
        d.on_discovery(Err(dark("refused")), 2_000);
        assert_eq!(d.hub_down_streak, 2, "two dark polls arm the supervisor");

        // An ANSWERED error is a live hub — the streak resets.
        d.on_discovery(
            Err(HubApiError {
                message: "500".to_string(),
                status: Some(500),
                network: false,
                instance_dead: false,
            }),
            3_000,
        );
        assert_eq!(d.hub_down_streak, 0, "an answered error means a live hub");

        // A successful poll resets too.
        d.on_discovery(Err(dark("refused")), 4_000);
        d.on_discovery(Err(dark("refused")), 5_000);
        assert_eq!(d.hub_down_streak, 2);
        d.on_discovery(Ok(Vec::new()), 6_000);
        assert_eq!(d.hub_down_streak, 0, "a successful poll clears the streak");
    }

    /// The respawn bootstrap's landing: success clears the attempt and the
    /// streak (the next discovery poll paints the recovery); a failure
    /// surfaces in the sidebar — an un-startable hub must not fail silently.
    #[test]
    fn hub_respawn_results_clear_state_and_surface_failures() {
        use protocol::bootstrap::EnsureHubOutcome;
        let mut d = driver();
        d.hub_respawn_busy = true;
        d.hub_down_streak = 3;

        d.on_hub_respawn(Ok(EnsureHubOutcome::SpawnLostToExisting));
        assert!(!d.hub_respawn_busy);
        assert_eq!(d.hub_down_streak, 0);
        assert!(
            d.discovery_note.is_none(),
            "a successful respawn is not a user-facing problem"
        );

        d.hub_respawn_busy = true;
        d.on_hub_respawn(Err("zcode-acp-server is not installed".to_string()));
        assert!(!d.hub_respawn_busy, "the attempt slot frees either way");
        assert!(
            d.discovery_note
                .as_deref()
                .is_some_and(|n| n.contains("hub restart failed")),
            "a failed respawn explains itself in the sidebar: {:?}",
            d.discovery_note
        );
    }

    /// The bridge's `_zcode/session_closed` broadcast (another client
    /// retired the conversation through the hub): the holding tab closes and
    /// the row tombstones — the same retirement an own close performs — so
    /// the reconnect ladder never sees the gone session and the re-incubator
    /// never pulls it back up. A copy addressing a session no tab holds is
    /// ignored, and a stale event for the already-closed tab is a no-op.
    #[tokio::test]
    async fn a_remote_session_close_retires_the_holding_tab() {
        let mut d = driver();
        let mut serve =
            instance("i-serve", Some("/w"), vec![session("s1", None), session("s2", None)]);
        serve.origin = InstanceOrigin::Serve;
        d.instances.push(serve);
        let tab = d.open_tab("i-serve".to_string(), Some("s1".to_string()), "/w".to_string());
        assert_eq!(d.tabs.len(), 1);

        // Another session on the same bridge: the copy is ignored.
        d.handle_loop_event(
            LoopEvent::SessionClosedRemotely { tab, session_id: "s2".to_string() },
            1_000,
        );
        assert_eq!(d.tabs.len(), 1, "an unrelated close keeps the tab");
        assert!(d.closed_sessions.is_empty());

        // The held session: tab gone, row tombstoned and dropped from the
        // instance; the instance itself stays — its sibling s2 is still
        // advertised, so no self-exit is coming.
        d.handle_loop_event(
            LoopEvent::SessionClosedRemotely { tab, session_id: "s1".to_string() },
            2_000,
        );
        assert!(d.tabs.is_empty(), "the retirement closes the holding tab");
        assert!(
            d.closed_sessions
                .contains_key(&("i-serve".to_string(), "s1".to_string())),
            "the row tombstones against the next discovery poll"
        );
        let serve = d
            .instances
            .iter()
            .find(|i| i.id == "i-serve")
            .expect("a bridge with a live sibling session keeps its row");
        assert_eq!(
            serve.sessions.iter().map(|s| s.session_id.as_str()).collect::<Vec<_>>(),
            vec!["s2"]
        );

        // A stale event for the now-closed tab is a no-op.
        d.handle_loop_event(
            LoopEvent::SessionClosedRemotely { tab, session_id: "s1".to_string() },
            3_000,
        );
    }

    /// The broadcast copy is socket-agnostic: the hub hands EVERY attached
    /// client connection one copy per session alias, and the holder's own
    /// connection may be down at that moment (mid-reconnect — the state
    /// whose ladder must not revive the session). A copy that lands on a
    /// sibling tab's socket therefore still retires the holder.
    #[tokio::test]
    async fn a_remote_close_landing_on_a_sibling_socket_still_retires_the_holder() {
        let mut d = driver();
        let mut serve =
            instance("i-serve", Some("/w"), vec![session("s1", None), session("s2", None)]);
        serve.origin = InstanceOrigin::Serve;
        d.instances.push(serve);
        let tab1 = d.open_tab("i-serve".to_string(), Some("s1".to_string()), "/w".to_string());
        let tab2 = d.open_tab("i-serve".to_string(), Some("s2".to_string()), "/w".to_string());
        assert_eq!(d.tabs.len(), 2);

        // The s1 copy arrives on tab2's socket (tab1's connection is the
        // one that would be down here): tab1 retires anyway.
        d.handle_loop_event(
            LoopEvent::SessionClosedRemotely { tab: tab2, session_id: "s1".to_string() },
            1_000,
        );
        assert_eq!(
            d.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![tab2],
            "the holder retires regardless of the delivering socket; the sibling stays"
        );
        assert!(
            d.closed_sessions
                .contains_key(&("i-serve".to_string(), "s1".to_string())),
            "the row tombstones against the next discovery poll"
        );
    }

    /// A live close-tombstone vetoes the re-incubation: a ladder that burns
    /// out right as the remote close lands must not POST a resume for the
    /// retired session — a resume cannot be recalled once sent, and the
    /// server honors it (the resurrection this prevents).
    #[tokio::test]
    async fn a_live_close_tombstone_vetoes_re_incubation() {
        let mut d = driver();
        let tab = d.open_tab("i-dead".to_string(), Some("sess_1".to_string()), "/w".to_string());
        d.closed_sessions
            .insert(("i-dead".to_string(), "sess_1".to_string()), 25_000);

        for attempt in 0..super::TAB_REINCUBATE_ATTEMPTS {
            d.handle_loop_event(
                LoopEvent::ConnectResult {
                    tab,
                    result: Err(dial_failed()),
                },
                attempt as u64 * 10_000,
            );
        }
        assert!(
            d.tabs.iter().all(|t| t.reincubated_at.is_none()),
            "a tombstoned session must not revive"
        );
    }

    /// The hub's close tombstone refusing the ladder's auto resume (409) is
    /// the authoritative "closed remotely" verdict for a tab whose broadcast
    /// copy never arrived (or raced the ladder): retire it — tab gone, row
    /// tombstoned — instead of parking in Failed for a close the user
    /// already made elsewhere. Any other refusal keeps the honest Failed.
    #[tokio::test]
    async fn a_refused_auto_resume_retires_the_tab_as_closed_remotely() {
        let mut d = driver();
        let mut serve = instance("i-serve", Some("/w"), vec![session("sess_1", None)]);
        serve.origin = InstanceOrigin::Serve;
        d.instances.push(serve);
        let tab = d.open_tab("i-serve".to_string(), Some("sess_1".to_string()), "/w".to_string());
        let refused = |status: u16| HubApiError {
            message: format!("HTTP {status}"),
            status: Some(status),
            network: false,
            instance_dead: false,
        };
        d.handle_loop_event(
            LoopEvent::TabReincubated { tab, result: Err(refused(409)) },
            1_000,
        );
        assert!(d.tabs.is_empty(), "the 409 retires the holding tab");
        assert!(
            d.closed_sessions
                .contains_key(&("i-serve".to_string(), "sess_1".to_string())),
            "the row tombstones against the next discovery poll"
        );

        let tab2 = d.open_tab("i-dead".to_string(), Some("sess_2".to_string()), "/w".to_string());
        d.handle_loop_event(
            LoopEvent::TabReincubated { tab: tab2, result: Err(refused(502)) },
            2_000,
        );
        let parked = d.tabs.iter().find(|t| t.id == tab2).expect("a non-close refusal keeps the tab");
        assert!(
            matches!(parked.state, super::TabPhase::Failed(_)),
            "a non-close refusal parks in Failed, got {:?}",
            parked.state
        );
        assert!(!d
            .closed_sessions
            .contains_key(&("i-dead".to_string(), "sess_2".to_string())));
    }

    /// The history browser's cache contract (the reported stale-click bug):
    /// the cached chooser paints instantly but EVERY open re-reads the list,
    /// and the selected project's page dies with the close — a reopen starts
    /// at the chooser, never at rows whose sessions may no longer resume.
    #[tokio::test]
    async fn history_reopen_refreshes_the_list_and_drops_the_stale_page() {
        let (mut d, mut loop_rx) = driver_with_loop().await;

        // First open: the projects read goes out even with no cache.
        d.handle_cmd(super::UiCommand::HistoryToggle, 0);
        assert!(
            await_loop_event(&mut loop_rx, |ev| matches!(ev, LoopEvent::HistoryProjects { .. }))
                .await
                .is_some(),
            "the first open reads the project list"
        );
        // The read failed (no hub); paint a cached list as if it had landed.
        d.handle_loop_event(
            LoopEvent::HistoryProjects {
                seq: d.history.seq,
                result: Ok(vec![protocol::hub::HubProject {
                    workspace_path: "/w".to_string(),
                    sessions: 2,
                    last_active: 1_000,
                }]),
            },
            0,
        );
        assert!(d.history.projects.as_ref().is_some_and(|l| l.len() == 1));

        // Open the project, land its first page.
        d.handle_cmd(
            super::UiCommand::HistoryOpenProject {
                workspace_path: "/w".to_string(),
            },
            0,
        );
        d.handle_loop_event(
            LoopEvent::HistoryPage {
                seq: d.history.seq,
                more: false,
                result: Ok(protocol::hub::HubHistoryPage {
                    workspace_path: "/w".to_string(),
                    instance: protocol::hub::HubHistoryInstance {
                        id: "i1".to_string(),
                        origin: None,
                    },
                    sessions: vec![protocol::hub::HubHistorySession {
                        session_id: "s1".to_string(),
                        title: None,
                        cwd: None,
                        updated_at: None,
                        live: None,
                        running: None,
                        archived: None,
                        workflow_activity: None,
                        extra: Default::default(),
                    }],
                    next_cursor: None,
                }),
            },
            0,
        );
        assert!(d
            .history
            .selected
            .as_ref()
            .is_some_and(|sel| sel.rows.len() == 1 && sel.instance_id == "i1" && !sel.loading_page));

        // Close: the page dies with the view; the cached chooser survives.
        let stale_page_seq = d.history.seq;
        d.handle_cmd(super::UiCommand::HistoryToggle, 0);
        assert!(
            d.history.selected.is_none(),
            "the stale page must not survive the close"
        );
        assert!(d.history.projects.is_some(), "the cached chooser still paints");

        // Reopen WITH the cache present: a refresh read must still go out,
        // a pre-close page response must not land, and the refresh result
        // replaces the cached list.
        d.handle_cmd(super::UiCommand::HistoryToggle, 0);
        assert!(
            await_loop_event(&mut loop_rx, |ev| matches!(ev, LoopEvent::HistoryProjects { .. }))
                .await
                .is_some(),
            "a reopen with a cached list still refreshes it"
        );
        d.handle_loop_event(
            LoopEvent::HistoryPage {
                seq: stale_page_seq,
                more: false,
                result: Ok(protocol::hub::HubHistoryPage {
                    workspace_path: "/w".to_string(),
                    instance: protocol::hub::HubHistoryInstance {
                        id: "i1".to_string(),
                        origin: None,
                    },
                    sessions: vec![],
                    next_cursor: None,
                }),
            },
            0,
        );
        assert!(
            d.history.selected.is_none(),
            "the pre-close page's late response is stale twice over"
        );
        d.handle_loop_event(
            LoopEvent::HistoryProjects {
                seq: d.history.seq,
                result: Ok(vec![]),
            },
            0,
        );
        assert!(d.history.projects.as_ref().is_some_and(|l| l.is_empty()));
    }

    #[tokio::test]
    async fn project_deleted_removes_project_closes_tabs_and_clears_selected_history() {
        let (mut d, _loop_rx) = driver_with_loop().await;
        d.instances = vec![
            instance("i1", Some("/w/gone"), vec![session("s1", Some(10))]),
            instance("i2", Some("/w/keep"), vec![session("s2", Some(20))]),
        ];
        d.open_tab("i1".to_string(), Some("s1".to_string()), "/w/gone".to_string());
        d.open_tab("i2".to_string(), Some("s2".to_string()), "/w/keep".to_string());
        d.history.open = true;
        d.history.projects = Some(vec![
            protocol::hub::HubProject {
                workspace_path: "/w/gone".to_string(),
                sessions: 1,
                last_active: 10,
            },
            protocol::hub::HubProject {
                workspace_path: "/w/keep".to_string(),
                sessions: 1,
                last_active: 20,
            },
        ]);
        d.history.selected = Some(super::HistorySelectedInner {
            workspace_path: "/w/gone".to_string(),
            instance_id: "i1".to_string(),
            ..Default::default()
        });
        d.history.deleting_project = Some("/w/gone".to_string());

        d.handle_loop_event(
            LoopEvent::ProjectDeleted {
                workspace_path: "/w/gone".to_string(),
                result: Ok(()),
            },
            500,
        );

        assert!(d.history.deleting_project.is_none());
        assert!(d.history.selected.is_none());
        assert_eq!(
            d.history.projects.as_ref().map(|p| p.len()),
            Some(1),
            "deleted project removed from history list"
        );
        assert_eq!(d.tabs.len(), 1);
        assert_eq!(d.tabs[0].cwd, "/w/keep");
        assert!(d.instances.iter().all(|i| i.sessions.iter().all(|s| s.session_id != "s1")));
        assert!(d.closed_sessions.contains_key(&("i1".to_string(), "s1".to_string())));
    }

    #[tokio::test]
    async fn session_deleted_and_archived_retire_live_tabs_and_update_history_rows() {
        let (mut d, _loop_rx) = driver_with_loop().await;
        d.instances = vec![instance(
            "i1",
            Some("/w"),
            vec![session("s1", Some(10)), session("s2", Some(20))],
        )];
        d.open_tab("i1".to_string(), Some("s1".to_string()), "/w".to_string());
        d.open_tab("i1".to_string(), Some("s2".to_string()), "/w".to_string());
        d.history.selected = Some(super::HistorySelectedInner {
            workspace_path: "/w".to_string(),
            instance_id: "i1".to_string(),
            rows: vec![
                protocol::hub::HubHistorySession {
                    session_id: "s1".to_string(),
                    title: Some("First".to_string()),
                    cwd: Some("/w".to_string()),
                    updated_at: None,
                    live: Some(true),
                    running: None,
                    archived: Some(false),
                    workflow_activity: None,
                    extra: Default::default(),
                },
                protocol::hub::HubHistorySession {
                    session_id: "s2".to_string(),
                    title: Some("Second".to_string()),
                    cwd: Some("/w".to_string()),
                    updated_at: None,
                    live: Some(true),
                    running: None,
                    archived: Some(false),
                    workflow_activity: None,
                    extra: Default::default(),
                },
            ],
            ..Default::default()
        });

        // Archive s1: retires tab + sidebar row, marks history row archived.
        d.handle_loop_event(
            LoopEvent::SessionArchived {
                instance_id: "i1".to_string(),
                session_id: "s1".to_string(),
                archived: true,
                from_history: true,
                result: Ok(()),
            },
            100,
        );
        assert_eq!(d.tabs.len(), 1);
        assert_eq!(d.tabs[0].target.as_deref(), Some("s2"));
        assert!(d.instances[0].sessions.iter().all(|s| s.session_id != "s1"));
        let sel = d.history.selected.as_ref().unwrap();
        assert_eq!(sel.rows[0].archived, Some(true));
        assert_eq!(sel.rows[0].live, Some(false));

        // Unarchive s1: flips history row flag back to false.
        d.handle_loop_event(
            LoopEvent::SessionArchived {
                instance_id: "i1".to_string(),
                session_id: "s1".to_string(),
                archived: false,
                from_history: true,
                result: Ok(()),
            },
            200,
        );
        assert_eq!(d.history.selected.as_ref().unwrap().rows[0].archived, Some(false));

        // Delete s2 from sidebar: retires tab + sidebar row + history row.
        d.handle_loop_event(
            LoopEvent::SessionDeleted {
                instance_id: "i1".to_string(),
                session_id: "s2".to_string(),
                result: Ok(()),
            },
            300,
        );
        assert!(d.tabs.is_empty());
        assert!(d.instances[0].sessions.is_empty());
        let rows = &d.history.selected.as_ref().unwrap().rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id, "s1");
    }

    #[tokio::test]
    async fn archive_unarchive_tombstone_cross_instance_and_history_fingerprint() {
        let (mut d, _loop_rx) = driver_with_loop().await;
        // Session s1 lives on editor instance i_editor while history is served
        // by a separate bridge i_hist.
        d.instances = vec![
            instance("i_editor", Some("/w"), vec![session("s1", Some(10))]),
            instance("i_hist", Some("/w"), vec![session("s_other", Some(20))]),
        ];
        d.open_tab("i_editor".to_string(), Some("s1".to_string()), "/w".to_string());
        d.history.open = true;
        d.history.selected = Some(super::HistorySelectedInner {
            workspace_path: "/w".to_string(),
            instance_id: "i_hist".to_string(),
            rows: vec![protocol::hub::HubHistorySession {
                session_id: "s1".to_string(),
                title: Some("Cross".to_string()),
                cwd: Some("/w".to_string()),
                updated_at: None,
                live: Some(true),
                running: None,
                archived: Some(false),
                workflow_activity: None,
                extra: Default::default(),
            }],
            ..Default::default()
        });

        // 1. Fingerprint changes for deleting_project, archiving, and row.archived.
        let sig0 = d.fingerprint();
        d.history.deleting_project = Some("/w".to_string());
        let sig1 = d.fingerprint();
        assert_ne!(sig0, sig1, "deleting_project must change fingerprint");
        d.history.deleting_project = None;
        d.history.selected.as_mut().unwrap().archiving = Some("s1".to_string());
        let sig2 = d.fingerprint();
        assert_ne!(sig0, sig2, "history archiving must change fingerprint");
        d.history.selected.as_mut().unwrap().archiving = None;
        d.history.selected.as_mut().unwrap().rows[0].archived = Some(true);
        let sig3 = d.fingerprint();
        assert_ne!(sig0, sig3, "history row.archived must change fingerprint");
        d.history.selected.as_mut().unwrap().rows[0].archived = Some(false);

        // 2. Archiving via i_hist also retires s1 from i_editor and tombstones it.
        d.handle_loop_event(
            LoopEvent::SessionArchived {
                instance_id: "i_hist".to_string(),
                session_id: "s1".to_string(),
                archived: true,
                from_history: true,
                result: Ok(()),
            },
            100,
        );
        assert!(d.tabs.is_empty());
        assert!(d.instances.iter().all(|i| i.sessions.iter().all(|s| s.session_id != "s1")));
        assert!(d.closed_sessions.contains_key(&("i_editor".to_string(), "s1".to_string())));

        // 3. Unarchiving clears the tombstone across instances so discovery sees s1 again.
        d.handle_loop_event(
            LoopEvent::SessionArchived {
                instance_id: "i_hist".to_string(),
                session_id: "s1".to_string(),
                archived: false,
                from_history: true,
                result: Ok(()),
            },
            200,
        );
        assert!(d.closed_sessions.keys().all(|(_, sid)| sid != "s1"));

        // 4. ResumeReady (opening an archived session) also clears any tombstone for s1.
        d.closed_sessions
            .insert(("i_editor".to_string(), "s1".to_string()), 250);
        d.handle_loop_event(
            LoopEvent::ResumeReady {
                workspace_path: "/w".to_string(),
                session_id: "s1".to_string(),
                result: Ok(protocol::hub::HubCreateInstanceResult {
                    id: "i_editor".to_string(),
                    reused: true,
                }),
            },
            300,
        );
        assert!(d.closed_sessions.keys().all(|(_, sid)| sid != "s1"));
    }

    // ---- engines (server ADR-0040) ----

    /// A catalog as `/api/settings/backends` answers it: the named engines
    /// with their probe verdicts.
    fn engine_catalog(
        kinds: &[(&str, protocol::hub::EngineProbeStatus)],
    ) -> protocol::hub::HubBackendsResponse {
        protocol::hub::HubBackendsResponse {
            ok: true,
            engines: kinds
                .iter()
                .map(|(kind, status)| protocol::hub::EngineProbe {
                    kind: kind.to_string(),
                    label: if *kind == "zcode" {
                        "ZCode"
                    } else {
                        "Antigravity"
                    }
                    .to_string(),
                    builtin: *kind == "zcode",
                    probe: protocol::hub::EngineProbeVerdict {
                        status: *status,
                        version: None,
                        message: None,
                        checked_at: Some(1),
                    },
                })
                .collect(),
            rejected: Vec::new(),
        }
    }

    /// The answer to the driver's CURRENT engine read.
    fn engines_loaded(
        d: &mut super::Driver,
        result: Result<Option<protocol::hub::HubBackendsResponse>, HubApiError>,
    ) {
        let gen = d.engines.gen;
        engines_loaded_as(d, gen, result);
    }

    /// The same for a read started under another lifecycle generation.
    fn engines_loaded_as(
        d: &mut super::Driver,
        gen: u64,
        result: Result<Option<protocol::hub::HubBackendsResponse>, HubApiError>,
    ) {
        d.handle_loop_event(LoopEvent::EnginesLoaded { gen, result }, 0);
    }

    fn offered_kinds(d: &super::Driver) -> Vec<String> {
        d.offered_engines().into_iter().map(|e| e.kind).collect()
    }

    fn offline() -> HubApiError {
        HubApiError {
            message: "refused".to_string(),
            status: None,
            network: true,
            instance_dead: false,
        }
    }

    /// The picker offers an engine only once the hub's catalog named it AND
    /// its probe lets it be picked. A failed read is not a verdict, and a hub
    /// predating the route (404) offers the default engine alone.
    #[test]
    fn an_engine_is_offered_only_after_the_hub_said_so() {
        use protocol::hub::EngineProbeStatus::{Error, Ready, Warning};
        let mut d = driver();
        assert!(d.offered_engines().is_empty(), "nothing read yet");
        assert!(!d.engine_offered(Some("antigravity")));

        engines_loaded(
            &mut d,
            Ok(Some(engine_catalog(&[
                ("antigravity", Error),
                ("zcode", Ready),
            ]))),
        );
        assert!(
            !d.engine_offered(Some("antigravity")),
            "a failed probe keeps it off"
        );

        // A warning is still pickable, and the default engine leads whatever
        // the catalog's order.
        engines_loaded(
            &mut d,
            Ok(Some(engine_catalog(&[
                ("antigravity", Warning),
                ("zcode", Ready),
            ]))),
        );
        assert_eq!(offered_kinds(&d), ["zcode", "antigravity"]);

        // Offline or timed out: unknown, not unsupported — the catalog stands.
        engines_loaded(&mut d, Err(offline()));
        assert!(!d.engines.unsupported);
        assert_eq!(offered_kinds(&d), ["zcode", "antigravity"]);

        // A hub predating the route: no engine UI anywhere.
        engines_loaded(&mut d, Ok(None));
        assert!(d.engines.unsupported);
        assert!(d.offered_engines().is_empty());
        assert!(!d.engine_offered(Some("antigravity")));
    }

    /// A read of the PREVIOUS hub lifecycle clears nothing: the switch reset
    /// the state and may have started its own read, which the old answer must
    /// neither end nor fill.
    #[test]
    fn a_stale_engine_read_clears_nothing() {
        use protocol::hub::EngineProbeStatus::Ready;
        let mut d = driver();
        let stale = d.engines.gen;
        d.engines.reset_data();
        d.engines.loading = true;

        engines_loaded_as(&mut d, stale, Ok(None));
        assert!(!d.engines.unsupported);
        assert!(
            d.engines.loading,
            "the old hub's 404 does not end the new hub's read"
        );
        engines_loaded_as(
            &mut d,
            stale,
            Ok(Some(engine_catalog(&[
                ("antigravity", Ready),
                ("zcode", Ready),
            ]))),
        );
        assert!(
            d.offered_engines().is_empty(),
            "the old hub's catalog does not land"
        );

        // The current lifecycle's answer does both.
        engines_loaded(
            &mut d,
            Ok(Some(engine_catalog(&[
                ("antigravity", Ready),
                ("zcode", Ready),
            ]))),
        );
        assert!(!d.engines.loading);
        assert_eq!(offered_kinds(&d), ["zcode", "antigravity"]);
    }

    /// A refresh can withdraw the engine the chooser had picked (its agent
    /// was uninstalled): the pick falls back to the default engine instead of
    /// creating on a kind that is gone.
    #[test]
    fn a_withdrawn_engine_drops_the_new_session_choosers_pick() {
        use protocol::hub::EngineProbeStatus::{Error, Ready};
        let mut d = driver();
        let pick = |d: &mut super::Driver, kind: Option<&str>| {
            d.handle_cmd(
                super::UiCommand::NewSessionPickEngine {
                    engine: kind.map(str::to_string),
                },
                0,
            )
        };
        engines_loaded(
            &mut d,
            Ok(Some(engine_catalog(&[
                ("antigravity", Ready),
                ("zcode", Ready),
            ]))),
        );
        pick(&mut d, Some("antigravity"));
        assert_eq!(d.new_session.engine.as_deref(), Some("antigravity"));

        // A failed read is not a withdrawal.
        engines_loaded(&mut d, Err(offline()));
        assert_eq!(d.new_session.engine.as_deref(), Some("antigravity"));

        engines_loaded(
            &mut d,
            Ok(Some(engine_catalog(&[
                ("antigravity", Error),
                ("zcode", Ready),
            ]))),
        );
        assert_eq!(
            d.new_session.engine, None,
            "a withdrawn engine is not created on"
        );
    }

    /// A pick (and a landing catalog) must reach the paint: the chooser's
    /// engine fields ride the snapshot fingerprint, so `emit_if_changed`
    /// re-emits on a pick even between idle lists — the chips' highlight
    /// moves on the click, not on the next unrelated event (reported: the
    /// new-session sheet's agent switch rarely showed at all).
    #[test]
    fn a_new_session_engine_pick_re_emits_the_snapshot() {
        use protocol::hub::EngineProbeStatus::Ready;
        let (mut d, mut ev_rx) = driver_with_events();
        d.new_session.open = true;
        d.emit_if_changed();
        let _ = snapshot_of(&mut ev_rx);

        engines_loaded(
            &mut d,
            Ok(Some(engine_catalog(&[
                ("antigravity", Ready),
                ("zcode", Ready),
            ]))),
        );
        d.emit_if_changed();
        let snap = snapshot_of(&mut ev_rx);
        assert_eq!(
            snap.engines.offered.len(),
            2,
            "the landing catalog paints the chips"
        );

        d.handle_cmd(
            super::UiCommand::NewSessionPickEngine {
                engine: Some("antigravity".to_string()),
            },
            0,
        );
        d.emit_if_changed();
        let snap = snapshot_of(&mut ev_rx);
        assert_eq!(
            snap.new_session.and_then(|ns| ns.engine),
            Some("antigravity".to_string()),
            "the pick rides its own emission, not the next event's"
        );

        d.handle_cmd(
            super::UiCommand::NewSessionPickEngine { engine: None },
            0,
        );
        d.emit_if_changed();
        let snap = snapshot_of(&mut ev_rx);
        assert_eq!(snap.new_session.and_then(|ns| ns.engine), None);
        assert!(ev_rx.try_recv().is_err(), "an idle driver does not re-emit");
    }

    /// The chooser picks only an engine that may be picked right now, the
    /// pick stays what a create asked for while that create is in flight, and
    /// the default engine is the reset.
    #[test]
    fn the_new_session_chooser_picks_only_an_offered_engine() {
        use protocol::hub::EngineProbeStatus::Ready;
        let mut d = driver();
        let pick = |d: &mut super::Driver, kind: Option<&str>| {
            d.handle_cmd(
                super::UiCommand::NewSessionPickEngine {
                    engine: kind.map(str::to_string),
                },
                0,
            )
        };
        pick(&mut d, Some("antigravity"));
        assert_eq!(d.new_session.engine, None, "nothing offered the engine yet");

        engines_loaded(
            &mut d,
            Ok(Some(engine_catalog(&[
                ("antigravity", Ready),
                ("zcode", Ready),
            ]))),
        );
        pick(&mut d, Some("antigravity"));
        assert_eq!(d.new_session.engine.as_deref(), Some("antigravity"));

        // Mid-create the pick stays what the create asked for.
        d.new_session.creating = Some("/w".to_string());
        pick(&mut d, None);
        assert_eq!(d.new_session.engine.as_deref(), Some("antigravity"));
        d.new_session.creating = None;

        // An engine the catalog never named is refused.
        pick(&mut d, Some("custom:mine"));
        assert_eq!(d.new_session.engine.as_deref(), Some("antigravity"));
        pick(&mut d, None);
        assert_eq!(d.new_session.engine, None, "the default engine is a reset");
    }

    /// A sidebar row's entries follow its engine (server ADR-0040): the
    /// default engine keeps rename and delete — its bridge serves both over
    /// HTTP and declares neither — and any other engine gets an entry only
    /// after ITS bridge advertised the capability. Another engine than the
    /// default one is tagged on the row.
    #[tokio::test]
    async fn a_sidebar_rows_entries_follow_its_engine() {
        use protocol::engines::SessionOps;
        use protocol::hub::EngineProbeStatus::Ready;
        let mut d = driver();
        let mut zcode = instance("i-z", Some("/w"), vec![session("s1", None)]);
        zcode.backend_kind = Some("zcode".to_string());
        let mut relay = instance("i-ag", Some("/w"), vec![session("s2", None)]);
        relay.backend_kind = Some("antigravity".to_string());
        d.instances = vec![zcode, relay];
        let row = |d: &super::Driver, sid: &str| {
            let none = std::collections::HashSet::<String>::new();
            let rows = d.session_rows(&none, &none);
            rows.into_iter().find(|r| r.session_id == sid)
        };

        let s1 = row(&d, "s1").expect("the default engine's row");
        assert_eq!((s1.engine.clone(), s1.ops), (None, SessionOps::ALL));
        let s2 = row(&d, "s2").expect("the relay's row");
        assert_eq!(
            s2.engine.as_deref(),
            Some("antigravity"),
            "no label known yet: the kind itself"
        );
        assert_eq!(s2.ops, SessionOps::NONE, "nothing advertised: no entry");

        // The catalog's label names the engine on the row.
        engines_loaded(
            &mut d,
            Ok(Some(engine_catalog(&[
                ("antigravity", Ready),
                ("zcode", Ready),
            ]))),
        );
        assert_eq!(
            row(&d, "s2").unwrap().engine.as_deref(),
            Some("Antigravity")
        );

        // A tab that saw its bridge advertise a capability opens that entry.
        let tab = d.open_tab_as(
            "i-ag".to_string(),
            Some("s2".to_string()),
            "/w".to_string(),
            Some("antigravity".to_string()),
        );
        d.tabs.iter_mut().find(|t| t.id == tab).unwrap().caps.ops = SessionOps {
            fork: false,
            title: true,
            delete: false,
        };
        assert_eq!(
            row(&d, "s2").unwrap().ops,
            SessionOps {
                fork: false,
                title: true,
                delete: false
            }
        );

        // The default engine keeps every entry whatever a bridge advertised.
        let ztab = d.open_tab("i-z".to_string(), Some("s1".to_string()), "/w".to_string());
        d.tabs.iter_mut().find(|t| t.id == ztab).unwrap().caps.ops = SessionOps::NONE;
        assert_eq!(row(&d, "s1").unwrap().ops, SessionOps::ALL);
    }

    /// The history switch reaches another engine only while it may be picked,
    /// and the switch is a FRESH page: never the other engine's rows, cursor
    /// or delete target, and the sequence bump retires the listing's late
    /// pages.
    #[tokio::test]
    async fn history_switches_engine_only_while_offered_and_starts_a_fresh_page() {
        use protocol::hub::{EngineProbeStatus::Ready, HubHistoryCursor, HubHistorySession};
        let mut d = driver();
        d.history.seq = 5;
        d.history.selected = Some(super::HistorySelectedInner {
            workspace_path: "/w".to_string(),
            instance_id: "i-z".to_string(),
            rows: vec![HubHistorySession {
                session_id: "s1".to_string(),
                title: None,
                cwd: None,
                updated_at: None,
                live: None,
                running: None,
                archived: None,
                workflow_activity: None,
                extra: Default::default(),
            }],
            next_cursor: Some(HubHistoryCursor {
                before: 9,
                before_id: "s1".to_string(),
            }),
            loading_more: true,
            ..Default::default()
        });
        let switch = |d: &mut super::Driver| {
            d.handle_cmd(
                super::UiCommand::HistorySwitchEngine {
                    workspace_path: "/w".to_string(),
                    engine: Some("antigravity".to_string()),
                },
                0,
            )
        };

        // Not offered: the listing stands as it is.
        switch(&mut d);
        assert_eq!(
            d.history.seq, 5,
            "an engine that may not be picked switches nothing"
        );
        assert_eq!(d.history.selected.as_ref().map(|s| s.rows.len()), Some(1));

        engines_loaded(
            &mut d,
            Ok(Some(engine_catalog(&[
                ("antigravity", Ready),
                ("zcode", Ready),
            ]))),
        );
        switch(&mut d);
        let sel = d.history.selected.as_ref().expect("a listing");
        assert_eq!(d.history.seq, 6);
        assert_eq!(sel.engine.as_deref(), Some("antigravity"));
        assert!(sel.loading_page, "the new listing owns the spinner");
        assert!(
            sel.rows.is_empty() && sel.next_cursor.is_none() && sel.instance_id.is_empty(),
            "a fresh page, not the other engine's"
        );

        // The engine already listed changes nothing.
        switch(&mut d);
        assert_eq!(d.history.seq, 6);
    }

    /// A resumed or newly created session knows its engine BEFORE the first
    /// handshake (server ADR-0040): a re-incubation in that window must still
    /// ask the hub for the same engine — the store id belongs to it.
    #[tokio::test]
    async fn a_resumed_or_created_session_remembers_its_engine_before_the_handshake() {
        use protocol::engines::SessionOps;
        use protocol::hub::HubCreateInstanceResult;
        let created = |id: &str| HubCreateInstanceResult {
            id: id.to_string(),
            reused: false,
        };
        let mut d = driver();
        let last_tab = |d: &super::Driver| d.tabs.last().map(|t| t.id).unwrap();
        let announced = |d: &super::Driver, tab: u64| {
            d.tab(tab)
                .and_then(|t| t.caps.engine.as_ref())
                .map(|e| (e.kind.clone(), e.label.clone()))
        };

        // Resumed from the other engine's listing.
        d.history.selected = Some(super::HistorySelectedInner {
            workspace_path: "/w".to_string(),
            engine: Some("antigravity".to_string()),
            ..Default::default()
        });
        d.handle_loop_event(
            LoopEvent::ResumeReady {
                workspace_path: "/w".to_string(),
                session_id: "s1".to_string(),
                result: Ok(created("i-ag")),
            },
            0,
        );
        let resumed = last_tab(&d);
        assert_eq!(
            announced(&d, resumed),
            Some(("antigravity".to_string(), String::new())),
            "the kind the listing was read under; no label until the handshake"
        );
        assert_eq!(d.tab(resumed).unwrap().caps.ops, SessionOps::NONE);

        // Created with the engine picked in the chooser.
        d.new_session.engine = Some("antigravity".to_string());
        d.handle_loop_event(
            LoopEvent::NewSessionCreated {
                result: Ok(("/w".to_string(), created("i-ag2"))),
            },
            0,
        );
        let fresh = announced(&d, last_tab(&d)).map(|(kind, _)| kind);
        assert_eq!(fresh, Some("antigravity".to_string()));

        // The default engine names none.
        d.history.selected = Some(super::HistorySelectedInner {
            workspace_path: "/w".to_string(),
            ..Default::default()
        });
        d.handle_loop_event(
            LoopEvent::ResumeReady {
                workspace_path: "/w".to_string(),
                session_id: "s9".to_string(),
                result: Ok(created("i-z")),
            },
            0,
        );
        assert_eq!(announced(&d, last_tab(&d)), None);
    }

    /// …and so does a tab opened by any other gesture (a sidebar row): the
    /// tab takes its engine from the hub's instance row at open, so a
    /// re-incubation before the first handshake still asks for it.
    #[tokio::test]
    async fn a_tab_takes_its_engine_from_the_instance_row_at_open() {
        let mut d = driver();
        let mut relay = instance("i-ag", Some("/w"), vec![session("s2", None)]);
        relay.backend_kind = Some("antigravity".to_string());
        d.instances = vec![
            relay,
            instance("i-z", Some("/w"), vec![session("s1", None)]),
        ];
        let kind_of = |d: &super::Driver, tab: u64| {
            d.tab(tab)
                .and_then(|t| t.caps.engine.as_ref())
                .map(|e| e.kind.clone())
        };
        let relay_tab = d.open_tab("i-ag".to_string(), Some("s2".to_string()), "/w".to_string());
        assert_eq!(kind_of(&d, relay_tab), Some("antigravity".to_string()));
        // A row that names no engine is the default one: nothing to remember.
        let z_tab = d.open_tab("i-z".to_string(), Some("s1".to_string()), "/w".to_string());
        assert_eq!(kind_of(&d, z_tab), None);
    }

    /// A bridge's `initialize` answer names its engine and the entries its
    /// sessions get; a bridge that announces no engine keeps the one its tab
    /// was opened for.
    #[tokio::test]
    async fn a_bridges_handshake_names_its_engine_and_its_entries() {
        use protocol::acp_client::AcpInitializeResult;
        use protocol::engines::{AnnouncedEngine, InstanceCaps, SessionOps};
        use serde_json::json;
        let mut d = driver();
        let mut relay = instance("i-ag", Some("/w"), vec![session("s2", None)]);
        relay.backend_kind = Some("antigravity".to_string());
        d.instances = vec![
            instance("i-z", Some("/w"), vec![session("s1", None)]),
            relay,
        ];
        let handshake = |d: &mut super::Driver, tab: u64, raw: serde_json::Value| {
            d.handle_loop_event(
                LoopEvent::ConnectResult {
                    tab,
                    result: Ok(AcpInitializeResult { raw }),
                },
                0,
            )
        };

        // The default engine's bridge: fork over ACP, rename and delete over
        // HTTP — every entry all the same.
        let z = d.open_tab("i-z".to_string(), Some("s1".to_string()), "/w".to_string());
        handshake(
            &mut d,
            z,
            json!({ "protocolVersion": 2, "capabilities": { "session": { "fork": {} } } }),
        );
        assert_eq!(
            d.tab(z).unwrap().caps,
            InstanceCaps {
                ops: SessionOps {
                    fork: true,
                    title: false,
                    delete: false
                },
                engine: None,
            }
        );
        let none = std::collections::HashSet::<String>::new();
        assert_eq!(d.session_rows(&none, &none)[0].ops, SessionOps::ALL);

        // A relay announces its engine, and only what it provides.
        let a = d.open_tab("i-ag".to_string(), Some("s2".to_string()), "/w".to_string());
        handshake(
            &mut d,
            a,
            json!({
                "protocolVersion": 2,
                "capabilities": { "session": { "fork": false, "title": {} } },
                "info": { "_meta": { "engine": { "kind": "antigravity", "label": "Antigravity" } } }
            }),
        );
        assert_eq!(
            d.tab(a).unwrap().caps,
            InstanceCaps {
                ops: SessionOps {
                    fork: false,
                    title: true,
                    delete: false
                },
                engine: Some(AnnouncedEngine {
                    kind: "antigravity".to_string(),
                    label: "Antigravity".to_string(),
                }),
            }
        );

        // A bridge that announces no engine keeps the one its tab was opened
        // for.
        let early = d.open_tab_as(
            "i-early".to_string(),
            Some("s3".to_string()),
            "/w".to_string(),
            Some("antigravity".to_string()),
        );
        handshake(
            &mut d,
            early,
            json!({ "protocolVersion": 2, "capabilities": { "session": {} } }),
        );
        assert_eq!(
            d.tab(early).unwrap().caps,
            InstanceCaps {
                ops: SessionOps::NONE,
                engine: Some(AnnouncedEngine {
                    kind: "antigravity".to_string(),
                    label: String::new(),
                }),
            }
        );
    }

    /// The new-session chooser's cache contract: the cached list paints but
    /// every open re-reads it (a create aimed at a stale project row is the
    /// hub's 502/403), and the browse sub-view dies with the close (the TS
    /// dialog unmounts).
    #[tokio::test]
    async fn new_session_reopen_refreshes_the_list_and_drops_browse() {
        let (mut d, mut loop_rx) = driver_with_loop().await;

        d.handle_cmd(super::UiCommand::NewSessionToggle, 0);
        assert!(
            await_loop_event(&mut loop_rx, |ev| matches!(ev, LoopEvent::NewSessionProjects { .. }))
                .await
                .is_some(),
            "the first open reads the project list"
        );
        // Paint a cached list, enter browse mode, then close the sheet.
        d.handle_loop_event(
            LoopEvent::NewSessionProjects {
                seq: d.new_session.seq,
                result: Ok(vec![protocol::hub::HubProject {
                    workspace_path: "/w".to_string(),
                    sessions: 1,
                    last_active: 1_000,
                }]),
            },
            0,
        );
        d.new_session.browse = Some(super::FsBrowseView::default());
        d.handle_cmd(super::UiCommand::NewSessionToggle, 0);
        assert!(d.new_session.browse.is_none(), "the browse sub-view dies with the sheet");
        assert!(d.new_session.projects.is_some(), "the cached list still paints");

        // Reopen WITH the cache present: the refresh read must still go out.
        d.handle_cmd(super::UiCommand::NewSessionToggle, 0);
        assert!(
            await_loop_event(&mut loop_rx, |ev| matches!(ev, LoopEvent::NewSessionProjects { .. }))
                .await
                .is_some(),
            "a reopen with a cached list still refreshes it"
        );
    }

    /// Resume failures carry their OWN error story: a 404 is the hub's
    /// "session deleted" tombstone (a stale cached row), NOT the listing's
    /// bridge-too-old text — and when the panel closed mid-incubation the
    /// failure toasts instead of silently vanishing with the view.
    #[test]
    fn resume_failures_map_their_own_errors_and_toast_when_the_page_is_gone() {
        let mut d = driver();
        let refused = |status: u16, msg: &str| HubApiError {
            message: msg.to_string(),
            status: Some(status),
            network: false,
            instance_dead: false,
        };

        // Page open: the 404 lands in the row's error slot.
        d.history.selected = Some(super::HistorySelectedInner {
            workspace_path: "/w".to_string(),
            resuming: Some("s1".to_string()),
            ..Default::default()
        });
        d.handle_loop_event(
            LoopEvent::ResumeReady {
                workspace_path: "/w".to_string(),
                session_id: "s1".to_string(),
                result: Err(refused(404, "HTTP 404")),
            },
            0,
        );
        let sel = d.history.selected.as_ref().expect("the page stays open");
        assert_eq!(sel.resuming, None, "the row's wait ends");
        assert_eq!(
            sel.error.as_deref(),
            Some("session deleted — the listing is stale, reopen the project"),
            "a resume 404 is the delete tombstone, not the too-old bridge"
        );

        // Panel closed mid-incubation: the 502 toasts (the click must not
        // silently never land) with the plain wire text.
        d.history.selected = None;
        d.handle_loop_event(
            LoopEvent::ResumeReady {
                workspace_path: "/w".to_string(),
                session_id: "s1".to_string(),
                result: Err(refused(502, "HTTP 502")),
            },
            0,
        );
        assert_eq!(
            d.toast.current().map(|t| t.text.as_str()),
            Some("resume session failed: HTTP 502")
        );
    }

    /// The reconnect re-attach of a remotely closed conversation (ADR-0006
    /// follow-up): the tab's socket dropped, the close happened elsewhere,
    /// the broadcast never reached us. The re-attach's AUTO session/resume
    /// answers `_meta.zcode.sessionClosed` — the disclosure retires the tab
    /// exactly like the 409 ladder refusal, instead of letting the replay
    /// re-arm the conversation into a resurrect.
    #[tokio::test]
    async fn an_auto_reattach_answer_disclosing_closure_retires_the_tab() {
        let mut d = driver();
        let mut serve = instance("i-serve", Some("/w"), vec![session("sess_1", None)]);
        serve.origin = InstanceOrigin::Serve;
        d.instances.push(serve);
        let tab = d.open_tab("i-serve".to_string(), Some("sess_1".to_string()), "/w".to_string());
        // The reconnect re-attach shape: the session was already active.
        if let Some(t) = d.tabs.iter_mut().find(|t| t.id == tab) {
            t.core.active_session_id = Some("sess_1".to_string());
        }
        d.handle_loop_event(
            LoopEvent::LoadResult {
                tab,
                req: protocol::session::LoadRequest {
                    session_id: "sess_1".to_string(),
                    limit: protocol::REPLAY_TAIL_LIMIT,
                    seq: 1,
                    intent: LoadIntent::Auto,
                },
                result: Ok(serde_json::json!({
                    "replayMeta": { "cursor": "c", "hasMore": false, "totalMessages": 2 },
                    "_meta": { "zcode": { "sessionClosed": true } },
                })),
            },
            1_000,
        );
        assert!(d.tabs.is_empty(), "the disclosure retires the holding tab");
        assert!(
            d.closed_sessions
                .contains_key(&("i-serve".to_string(), "sess_1".to_string())),
            "the row tombstones against the next discovery poll"
        );

        // A live conversation's answer (no disclosure) is a normal load: the
        // tab keeps its place (superseded loads return early inside the core).
        let tab2 = d.open_tab("i-live".to_string(), Some("sess_2".to_string()), "/w".to_string());
        d.handle_loop_event(
            LoopEvent::LoadResult {
                tab: tab2,
                req: protocol::session::LoadRequest {
                    session_id: "sess_2".to_string(),
                    limit: protocol::REPLAY_TAIL_LIMIT,
                    seq: 1,
                    intent: LoadIntent::User,
                },
                result: Ok(serde_json::json!({})),
            },
            2_000,
        );
        assert!(d.tabs.iter().any(|t| t.id == tab2), "a normal answer keeps the tab");
    }

    /// A Connected tab with a never-connected AcpConnection handle — the
    /// shape the liveness probe and the load-retry paths act on.
    /// `handle_loop_event` stamps `last_wire_activity`, so tests drive
    /// freshness by event or by hand.
    fn connected_tab(d: &mut super::Driver, instance: &str, sid: &str) -> u64 {
        let tab = d.open_tab(instance.to_string(), Some(sid.to_string()), "/w".to_string());
        let (conn, _fut) = protocol::acp_client::AcpConnection::start(
            "http://127.0.0.1:1",
            "t",
            instance,
            std::sync::Arc::new(super::DriverHandlers { tab, tx: d.loop_tx.clone() }),
            std::sync::Arc::new(protocol::ws::TungsteniteWsFactory),
            std::sync::Arc::new(protocol::clock::TokioClock),
        );
        if let Some(t) = d.tab_mut(tab) {
            t.conn = Some(conn);
            t.state = super::TabPhase::Connected;
            t.core.conn_open = true;
            t.core.active_session_id = Some(sid.to_string());
            t.last_wire_activity = 1_000;
        }
        tab
    }

    /// The probe's arming bookkeeping: only a Connected tab with a
    /// live-silent window and no probe in flight arms one, and inbound
    /// traffic defers the next one.
    #[tokio::test]
    async fn a_silent_connected_tab_arms_a_probe_and_traffic_defers_it() {
        let mut d = driver();
        let tab = connected_tab(&mut d, "i-serve", "sess_1");

        // Silent past the threshold (stamped 1_000): the probe arms.
        d.tick(super::TAB_PROBE_AFTER_MS + 2_000);
        assert!(d.tab(tab).unwrap().probe_in_flight, "silence arms a probe");
        assert_eq!(d.tab(tab).unwrap().state, super::TabPhase::Connected);

        // One at a time: a second tick inside the flight keeps the slot
        // taken instead of arming another probe.
        d.tick(super::TAB_PROBE_AFTER_MS + 3_000);
        assert!(d.tab(tab).unwrap().probe_in_flight);

        // Fresh traffic defers the NEXT probe: inside the new window nothing
        // arms even with the slot cleared.
        d.tab_mut(tab).unwrap().probe_in_flight = false;
        d.handle_loop_event(
            LoopEvent::Update {
                tab,
                session_id: "sess_1".to_string(),
                update: protocol::acp::SessionUpdate::new("usage_update"),
                meta: None,
            },
            34_000,
        );
        assert_eq!(d.tab(tab).unwrap().last_wire_activity, 34_000);
        d.tick(63_000); // 29s after traffic — inside the window
        assert!(
            !d.tab(tab).unwrap().probe_in_flight,
            "fresh traffic keeps the tab probe-free inside the window"
        );
        // Past the window it arms again.
        d.tick(65_000); // 31s after traffic
        assert!(d.tab(tab).unwrap().probe_in_flight);
    }

    /// A failed probe tears a silent Connected tab down exactly like an
    /// unexpected close, and neither the socket's own close nor a second
    /// failed probe double-fires the ladder.
    #[tokio::test]
    async fn a_failed_probe_tears_the_tab_down_like_a_closed_socket() {
        let mut d = driver();
        let tab = connected_tab(&mut d, "i-serve", "sess_1");

        d.handle_loop_event(LoopEvent::ProbeResult { tab, alive: false }, 40_000);
        let t = d.tab(tab).unwrap();
        assert_eq!(t.state, super::TabPhase::Reconnecting, "silence tears the tab down");
        assert!(t.retry_at.is_some(), "the reconnect ladder arms");
        assert!(!t.core.conn_open);
        assert!(!t.probe_in_flight);
        let attempts = t.reconnect_attempts;

        // The socket's own close lands after the probe verdict: no double
        // tear-down.
        d.handle_loop_event(LoopEvent::Closed { tab }, 41_000);
        let t = d.tab(tab).unwrap();
        assert_eq!(t.state, super::TabPhase::Reconnecting);
        assert_eq!(t.reconnect_attempts, attempts);

        // A second failed probe is equally inert.
        d.handle_loop_event(LoopEvent::ProbeResult { tab, alive: false }, 42_000);
        assert_eq!(d.tab(tab).unwrap().reconnect_attempts, attempts);
    }

    /// A settling ping keeps the tab exactly as it was — the probe is pure
    /// bookkeeping on the healthy path.
    #[tokio::test]
    async fn a_settling_probe_keeps_the_tab_connected() {
        let mut d = driver();
        let tab = connected_tab(&mut d, "i-serve", "sess_1");
        d.tab_mut(tab).unwrap().probe_in_flight = true;
        d.handle_loop_event(LoopEvent::ProbeResult { tab, alive: true }, 40_000);
        let t = d.tab(tab).unwrap();
        assert_eq!(t.state, super::TabPhase::Connected);
        assert!(!t.probe_in_flight, "the slot frees for the next probe");
        assert!(t.retry_at.is_none());
    }

    /// A failed session/resume arms a bounded retry that re-issues the same
    /// (session, intent) on the live socket; success resets the budget, the
    /// reconnect drops the schedule, and a session switch abandons it.
    #[tokio::test]
    async fn a_failed_session_load_retries_bounded_on_the_live_socket() {
        let mut d = driver();
        let tab = connected_tab(&mut d, "i-serve", "sess_1");
        let req = |seq: u64| protocol::session::LoadRequest {
            session_id: "sess_1".to_string(),
            limit: protocol::REPLAY_TAIL_LIMIT,
            seq,
            intent: LoadIntent::User,
        };

        // First failure: the retry arms for LOAD_RETRY_DELAY_MS later.
        d.handle_loop_event(
            LoopEvent::LoadResult { tab, req: req(1), result: Err("bridge busy".into()) },
            10_000,
        );
        assert_eq!(d.tab(tab).unwrap().load_retries, 1);
        d.tick(10_000 + super::LOAD_RETRY_DELAY_MS);
        let issued = d.tab_mut(tab).unwrap().core.take_wire();
        assert!(
            issued.iter().any(|w| matches!(w, super::WireRequest::Load(r)
                if r.session_id == "sess_1" && r.intent == LoadIntent::User)),
            "the retry re-issues the load with the same shape"
        );
        assert!(d.tab(tab).unwrap().load_retry.is_none());

        // The second failure still retries; the third finds the budget spent.
        d.handle_loop_event(
            LoopEvent::LoadResult { tab, req: req(2), result: Err("bridge busy".into()) },
            20_000,
        );
        d.tick(20_000 + super::LOAD_RETRY_DELAY_MS);
        let _ = d.tab_mut(tab).unwrap().core.take_wire();
        d.handle_loop_event(
            LoopEvent::LoadResult { tab, req: req(3), result: Err("bridge busy".into()) },
            30_000,
        );
        assert_eq!(d.tab(tab).unwrap().load_retries, super::LOAD_RETRY_MAX);
        assert!(d.tab(tab).unwrap().load_retry.is_none(), "the budget is spent");

        // A success resets the budget.
        d.handle_loop_event(
            LoopEvent::LoadResult { tab, req: req(4), result: Ok(serde_json::json!({})) },
            40_000,
        );
        assert_eq!(d.tab(tab).unwrap().load_retries, 0);

        // An armed retry dies with the socket (the reconnect's auto-attach
        // owns the catch-up).
        d.handle_loop_event(
            LoopEvent::LoadResult { tab, req: req(5), result: Err("bridge busy".into()) },
            50_000,
        );
        assert!(d.tab(tab).unwrap().load_retry.is_some());
        d.handle_loop_event(LoopEvent::Closed { tab }, 51_000);
        assert!(d.tab(tab).unwrap().load_retry.is_none());

        // A session switch abandons the due retry: no load for the old sid.
        d.handle_loop_event(
            LoopEvent::LoadResult { tab, req: req(6), result: Err("bridge busy".into()) },
            60_000,
        );
        d.tab_mut(tab).unwrap().core.active_session_id = Some("sess_9".to_string());
        d.tick(60_000 + super::LOAD_RETRY_DELAY_MS);
        let issued = d.tab_mut(tab).unwrap().core.take_wire();
        assert!(
            !issued.iter().any(|w| matches!(w, super::WireRequest::Load(r)
                if r.session_id == "sess_1")),
            "a switched-away session's retry is dropped"
        );
    }

    /// A limit-0 reconcile success is NOT settlement: refilling the budget
    /// there would let a chained full replay that keeps failing re-arm the
    /// retry forever (reconcile Ok refills → replay Err arms → a hot
    /// load/replay loop every LOAD_RETRY_DELAY_MS). Only a full tail replay
    /// settling refills.
    #[tokio::test]
    async fn a_reconcile_success_does_not_refill_the_load_retry_budget() {
        let mut d = driver();
        let tab = connected_tab(&mut d, "i-serve", "sess_1");
        let tail_req = |seq: u64| protocol::session::LoadRequest {
            session_id: "sess_1".to_string(),
            limit: protocol::REPLAY_TAIL_LIMIT,
            seq,
            intent: LoadIntent::User,
        };
        let reconcile_req = |seq: u64| protocol::session::LoadRequest {
            session_id: "sess_1".to_string(),
            limit: 0,
            seq,
            intent: LoadIntent::User,
        };

        // Prime the replay cache with a real settled load — a hand-built Ok
        // has no pending_load to match, so the load goes through the core.
        // This is a full settlement: the budget legitimately refills here.
        d.tab_mut(tab).unwrap().core.load_session_as("sess_1", LoadIntent::User);
        let issued = d.tab_mut(tab).unwrap().core.take_wire();
        let primed_seq = issued
            .iter()
            .find_map(|w| match w {
                super::WireRequest::Load(r) if r.session_id == "sess_1" => Some(r.seq),
                _ => None,
            })
            .expect("the priming load issues");
        d.handle_loop_event(
            LoopEvent::LoadResult {
                tab,
                req: tail_req(primed_seq),
                result: Ok(serde_json::json!({
                    "replayMeta": { "cursor": "c", "hasMore": false, "totalMessages": 2 },
                })),
            },
            1_000,
        );
        assert_eq!(d.tab(tab).unwrap().load_retries, 0);

        // Failure #1 arms retry #1; the warm cache turns the retry into a
        // limit-0 reconcile.
        d.handle_loop_event(
            LoopEvent::LoadResult { tab, req: tail_req(2), result: Err("bridge busy".into()) },
            10_000,
        );
        assert_eq!(d.tab(tab).unwrap().load_retries, 1);
        d.tick(10_000 + super::LOAD_RETRY_DELAY_MS);
        let issued = d.tab_mut(tab).unwrap().core.take_wire();
        let reconcile_seq = issued
            .iter()
            .find_map(|w| match w {
                super::WireRequest::Load(r) if r.limit == 0 => Some(r.seq),
                _ => None,
            })
            .expect("the warm retry issues a reconcile load");

        // The reconcile succeeds but history MOVED: no settlement, no
        // refill — the core chains a full tail replay instead.
        d.handle_loop_event(
            LoopEvent::LoadResult {
                tab,
                req: reconcile_req(reconcile_seq),
                result: Ok(serde_json::json!({ "replayMeta": { "totalMessages": 3 } })),
            },
            11_000,
        );
        assert_eq!(
            d.tab(tab).unwrap().load_retries,
            1,
            "a reconcile success is not settlement"
        );
        let issued = d.tab_mut(tab).unwrap().core.take_wire();
        let chained_seq = issued
            .iter()
            .find_map(|w| match w {
                super::WireRequest::Load(r) if r.limit == protocol::REPLAY_TAIL_LIMIT => {
                    Some(r.seq)
                }
                _ => None,
            })
            .expect("moved history chains a full tail replay");

        // The chained replay fails: the budget spends to its cap across one
        // more full cycle and then the loop terminates.
        d.handle_loop_event(
            LoopEvent::LoadResult { tab, req: tail_req(chained_seq), result: Err("bridge busy".into()) },
            12_000,
        );
        assert_eq!(d.tab(tab).unwrap().load_retries, super::LOAD_RETRY_MAX);
        d.tick(12_000 + super::LOAD_RETRY_DELAY_MS);
        let issued = d.tab_mut(tab).unwrap().core.take_wire();
        let reconcile_seq = issued
            .iter()
            .find_map(|w| match w {
                super::WireRequest::Load(r) if r.limit == 0 => Some(r.seq),
                _ => None,
            })
            .expect("retry #2 fires");
        d.handle_loop_event(
            LoopEvent::LoadResult {
                tab,
                req: reconcile_req(reconcile_seq),
                result: Ok(serde_json::json!({ "replayMeta": { "totalMessages": 4 } })),
            },
            13_000,
        );
        let issued = d.tab_mut(tab).unwrap().core.take_wire();
        let chained_seq = issued
            .iter()
            .find_map(|w| match w {
                super::WireRequest::Load(r) if r.limit == protocol::REPLAY_TAIL_LIMIT => {
                    Some(r.seq)
                }
                _ => None,
            })
            .expect("the second cycle chains again");
        d.handle_loop_event(
            LoopEvent::LoadResult { tab, req: tail_req(chained_seq), result: Err("bridge busy".into()) },
            14_000,
        );
        let t = d.tab(tab).unwrap();
        assert_eq!(t.load_retries, super::LOAD_RETRY_MAX, "the budget stays spent");
        assert!(t.load_retry.is_none(), "no third cycle arms");

        // And time proves it: nothing further fires.
        d.tick(20_000);
        let issued = d.tab_mut(tab).unwrap().core.take_wire();
        assert!(
            !issued.iter().any(|w| matches!(w, super::WireRequest::Load(_))),
            "the reconcile/replay loop is over"
        );
    }

    /// The spawned probe itself (not just its bookkeeping): a
    /// locally-refused ping — "connection not open", the write never
    /// reached a socket — classifies the tab dead, and the verdict drives
    /// the same teardown as an unexpected close.
    #[tokio::test]
    async fn a_locally_refused_probe_reports_the_tab_dead() {
        let (mut d, mut rx) = driver_with_loop().await;
        let tab = connected_tab(&mut d, "i-serve", "sess_1");

        d.tick(super::TAB_PROBE_AFTER_MS + 2_000);
        assert!(d.tab(tab).unwrap().probe_in_flight, "silence arms a probe");

        // The conn is a never-opened handle: the ping refuses at once and
        // the spawned task maps that verdict to alive=false.
        let ev = await_loop_event(&mut rx, |ev| {
            matches!(ev, LoopEvent::ProbeResult { .. })
        })
        .await
        .expect("the probe reports a verdict");
        assert!(
            matches!(ev, LoopEvent::ProbeResult { tab: t, alive: false } if t == tab),
            "a refused send is not proof of life"
        );
        d.handle_loop_event(ev, super::TAB_PROBE_AFTER_MS + 2_001);
        assert_eq!(d.tab(tab).unwrap().state, super::TabPhase::Reconnecting);
    }

    /// Remote-opened sessions pop a tab (2026-10-24, amending the
    /// 2026-10-22 quiet rule): a session that first appears in a LATER
    /// snapshot — a phone create, a remote resume — gets an attaching tab,
    /// because the attached client is what holds the hosting serve bridge
    /// open (its idle self-exit only counts idle time with no clients). The
    /// cold-start baseline stays quiet; a tombstone-lapsed re-admission of
    /// an already-seen id never pops.
    #[tokio::test]
    async fn a_remotely_opened_session_pops_a_tab_once_baselined() {
        let mut d = driver();

        // Cold start: everything advertised at boot is the baseline — quiet.
        d.on_discovery(Ok(vec![serve_instance("i", Some("/w"), vec![session("s0", None)])]), 1_000);
        assert!(d.tabs.is_empty(), "cold start opens nothing");

        // A remote create/resume lands next to s0 — one attaching tab,
        // active, on the right instance.
        d.on_discovery(
            Ok(vec![serve_instance("i", Some("/w"), vec![
                session("s0", None),
                session("s_new", None),
            ])]),
            16_000,
        );
        assert_eq!(d.tabs.len(), 1);
        assert_eq!(d.tabs[0].target.as_deref(), Some("s_new"));
        assert_eq!(d.tabs[0].instance_id, "i");
        assert_eq!(d.active_tab, Some(d.tabs[0].id));

        // Plain re-advertisement of the same ids never pops again.
        d.on_discovery(
            Ok(vec![serve_instance("i", Some("/w"), vec![
                session("s0", None),
                session("s_new", None),
            ])]),
            31_000,
        );
        assert_eq!(d.tabs.len(), 1, "a seen id re-advertised is not an opening");

        // The remote close retires the tab; a stubborn row riding past the
        // tombstone window back into the list is a REAPPEARANCE inside the
        // remote-open window — seen recently, no pop.
        let tab_id = d.tabs[0].id;
        d.handle_loop_event(
            LoopEvent::SessionClosedRemotely { tab: tab_id, session_id: "s_new".to_string() },
            32_000,
        );
        assert!(d.tabs.is_empty(), "the retirement closed the holding tab");
        let relapse = 32_000 + super::CLOSE_TOMBSTONE_MS + 1;
        d.on_discovery(
            Ok(vec![serve_instance("i", Some("/w"), vec![
                session("s0", None),
                session("s_new", None),
            ])]),
            relapse,
        );
        assert!(d.tabs.is_empty(), "a recently-seen id re-admitted past the tombstone never pops");

        // The resume cycle: the bridge idle-dies and the row leaves
        // discovery entirely (polls in between keep the surviving rows'
        // stamps fresh), then a remote client resumes — the row's return IS
        // a remote open and attaches again.
        let gone = relapse + 60_000;
        d.on_discovery(Ok(vec![serve_instance("i", Some("/w"), vec![session("s0", None)])]), gone);
        assert!(d.tabs.is_empty());
        let back = relapse + super::REMOTE_OPEN_REAPPEAR_MS + 30_000;
        d.on_discovery(
            Ok(vec![serve_instance("i", Some("/w"), vec![
                session("s0", None),
                session("s_new", None),
            ])]),
            back,
        );
        assert_eq!(d.tabs.len(), 1, "a resumed-after-idle-death session re-attaches");
        assert_eq!(d.tabs[0].target.as_deref(), Some("s_new"));
    }

    /// An editor-home conversation (Zed) never pops a tab (2026-10-29): the
    /// watch's liveness rationale is serve-specific, and an editor
    /// conversation's lifecycle is the editor's own — closes never broadcast
    /// cross-client for editor bridges (the serve-only fan-out in the close
    /// endpoint), so a mirrored tab was one the desktop could neither close
    /// remotely nor stop re-opening on every reappearance. Serve arrivals in
    /// the same snapshot still attach.
    #[tokio::test]
    async fn an_editor_session_never_remote_opens_a_tab() {
        let mut d = driver();

        // Baseline: an editor bridge already advertises one conversation.
        d.on_discovery(Ok(vec![instance("i-ed", Some("/e"), vec![session("s0", None)])]), 1_000);

        // A NEW editor conversation appears next snapshot — no tab: its home
        // is the editor's window.
        d.on_discovery(
            Ok(vec![instance("i-ed", Some("/e"), vec![
                session("s0", None),
                session("s_ed", None),
            ])]),
            16_000,
        );
        assert!(d.tabs.is_empty(), "an editor conversation never remote-opens");

        // The same snapshot's serve arrival still attaches.
        d.on_discovery(
            Ok(vec![
                instance("i-ed", Some("/e"), vec![session("s0", None), session("s_ed", None)]),
                serve_instance("i-sv", Some("/w"), vec![session("s_sv", None)]),
            ]),
            31_000,
        );
        assert_eq!(d.tabs.len(), 1, "the serve arrival still attaches");
        assert_eq!(d.tabs[0].target.as_deref(), Some("s_sv"));
        assert_eq!(d.tabs[0].instance_id, "i-sv");
    }

    /// A session a tab already holds is not a remote open: the desktop's own
    /// attach/resume in flight (the tab exists, discovery has not advertised
    /// the id before) must not pop — or activate — a second tab.
    #[tokio::test]
    async fn a_session_a_tab_already_holds_is_not_a_remote_open() {
        let mut d = driver();
        d.on_discovery(Ok(vec![serve_instance("i", Some("/w"), vec![session("s0", None)])]), 1_000);
        let held = d.open_tab("i".to_string(), Some("s_mine".to_string()), "/w".to_string());

        d.on_discovery(
            Ok(vec![serve_instance("i", Some("/w"), vec![
                session("s0", None),
                session("s_mine", None),
                session("s_other", None),
            ])]),
            16_000,
        );
        assert_eq!(d.tabs.len(), 2, "only the genuinely remote s_other pops");
        assert!(
            d.tabs.iter().any(|t| t.id == held && t.target.as_deref() == Some("s_mine")),
            "the held tab is untouched"
        );
        assert!(d.tabs.iter().any(|t| t.target.as_deref() == Some("s_other")));
    }

    /// A tab the user closed is not a remote open: closing a tab whose
    /// session discovery has not advertised yet (our own fresh conversation
    /// inside the heartbeat + poll lag) must not pop the tab back open when
    /// the id first appears.
    #[tokio::test]
    async fn closing_a_tab_marks_its_session_seen_not_remote_opened() {
        let mut d = driver();
        d.on_discovery(Ok(vec![serve_instance("i", Some("/w"), vec![session("s0", None)])]), 1_000);
        let tab = d.open_tab("i".to_string(), Some("s_mine".to_string()), "/w".to_string());
        d.close_tab(tab, 1_500);
        assert!(d.tabs.is_empty());

        d.on_discovery(
            Ok(vec![instance(
                "i",
                Some("/w"),
                vec![session("s0", None), session("s_mine", None)],
            )]),
            16_000,
        );
        assert!(d.tabs.is_empty(), "the closed tab's session never pops back");
    }

    /// One tab per session: a second open of the same target activates the
    /// existing tab instead of stacking a duplicate — including when the two
    /// opens name DIFFERENT instances (the session moved bridges, or a
    /// history resume raced a discovery row). An attaching tab counts; its
    /// target IS the session.
    #[tokio::test]
    async fn opening_the_same_session_twice_activates_one_tab() {
        let mut d = driver();
        let first = d.open_tab("i1".to_string(), Some("s1".to_string()), "/w".to_string());
        let second = d.open_tab("i2".to_string(), Some("s1".to_string()), "/w".to_string());
        assert_eq!(first, second, "the duplicate open must reuse the tab");
        assert_eq!(d.tabs.len(), 1);
        assert_eq!(d.active_tab, Some(first));
    }

    /// Drag-reorder: drop-before-target inserts at the target's slot, a
    /// drop on the strip's tail moves to the end, and a drop on the
    /// dragged tab's own slot leaves the order untouched (the remove-first
    /// insert would otherwise push it to the end).
    #[tokio::test]
    async fn move_tab_reorders_the_strip() {
        let mut d = driver();
        let a = d.open_tab("i1".to_string(), Some("s1".to_string()), "/w".to_string());
        let b = d.open_tab("i2".to_string(), Some("s2".to_string()), "/w".to_string());
        let c = d.open_tab("i3".to_string(), Some("s3".to_string()), "/w".to_string());
        let ids = |d: &super::Driver| d.tabs.iter().map(|t| t.id).collect::<Vec<_>>();

        d.handle_cmd(
            super::UiCommand::MoveTab { id: c, before_id: Some(a) },
            0,
        );
        assert_eq!(ids(&d), vec![c, a, b], "drop on a lands before a");

        d.handle_cmd(
            super::UiCommand::MoveTab { id: a, before_id: None },
            0,
        );
        assert_eq!(ids(&d), vec![c, b, a], "tail drop moves to the end");

        d.handle_cmd(
            super::UiCommand::MoveTab { id: b, before_id: Some(b) },
            0,
        );
        assert_eq!(ids(&d), vec![c, b, a], "a self-drop is a no-op");

        d.handle_cmd(
            super::UiCommand::MoveTab { id: b, before_id: Some(999) },
            0,
        );
        assert_eq!(ids(&d), vec![c, a, b], "a vanished target falls to the end");
    }

    /// The tab context menu's batch closes: "close others" keeps only the
    /// anchor and focuses it; "close right" trims the tail and hands focus
    /// to the anchor only when the active tab was among the closed.
    #[tokio::test]
    async fn close_other_and_close_right_batch_close() {
        let mut d = driver();
        let a = d.open_tab("i1".to_string(), Some("s1".to_string()), "/w".to_string());
        let b = d.open_tab("i2".to_string(), Some("s2".to_string()), "/w".to_string());
        let c = d.open_tab("i3".to_string(), Some("s3".to_string()), "/w".to_string());
        let e = d.open_tab("i4".to_string(), Some("s4".to_string()), "/w".to_string());
        let ids = |d: &super::Driver| d.tabs.iter().map(|t| t.id).collect::<Vec<_>>();

        d.handle_cmd(super::UiCommand::CloseOtherTabs { id: b }, 0);
        assert_eq!(ids(&d), vec![b]);
        assert_eq!(d.active_tab, Some(b), "close-others focuses the anchor");

        let mut d = driver();
        let a = d.open_tab("i1".to_string(), Some("s1".to_string()), "/w".to_string());
        let b = d.open_tab("i2".to_string(), Some("s2".to_string()), "/w".to_string());
        let _c = d.open_tab("i3".to_string(), Some("s3".to_string()), "/w".to_string());
        let _e = d.open_tab("i4".to_string(), Some("s4".to_string()), "/w".to_string());
        // Active is the LAST tab (open_tab activates); closing right of b
        // kills it, so the anchor takes focus.
        d.handle_cmd(super::UiCommand::CloseRightTabs { id: b }, 0);
        assert_eq!(ids(&d), vec![a, b]);
        assert_eq!(d.active_tab, Some(b), "the anchor takes over when the active closed");

        // Active left of the anchor stays active; a right close with no
        // tabs to the right changes nothing.
        d.handle_cmd(super::UiCommand::SelectTab { id: a }, 0);
        d.handle_cmd(super::UiCommand::CloseRightTabs { id: b }, 0);
        assert_eq!(ids(&d), vec![a, b]);
        assert_eq!(d.active_tab, Some(a), "a surviving active keeps focus");
    }

    /// The tab strip's project identity (the CLI composer-cap shape): a
    /// tab's summary carries the workspace path it was opened for, so the
    /// strip can prefix the project name and the hover can show the full
    /// path. A root-only fallback workspace ("/") is suppressed.
    #[tokio::test]
    async fn tab_summaries_carry_the_workspace_path() {
        let (loop_tx, _loop_rx) = unbounded_channel();
        let (_cmd_tx, cmd_rx) = unbounded_channel();
        let (ev_tx, mut ev_rx) = unbounded_channel();
        let mut d = super::Driver::new(
            cmd_rx,
            ev_tx,
            std::sync::Arc::new(protocol::ws::TungsteniteWsFactory),
            std::sync::Arc::new(protocol::clock::TokioClock),
            loop_tx,
        );
        let tab = d.open_tab(
            "i1".to_string(),
            Some("s1".to_string()),
            "/Users/w/demo-project".to_string(),
        );
        d.open_tab("i2".to_string(), Some("s2".to_string()), "/".to_string());
        d.emit_if_changed();
        let Ok(super::RuntimeEvent::Snapshot(snap)) = ev_rx.try_recv() else {
            panic!("expected a snapshot after emit_if_changed");
        };
        let first = snap.tabs.iter().find(|t| t.id == tab).unwrap();
        assert_eq!(first.workspace.as_deref(), Some("/Users/w/demo-project"));
        let root_only = snap.tabs.iter().find(|t| t.session_id.as_deref() == Some("s2")).unwrap();
        assert_eq!(
            root_only.workspace.as_deref(),
            Some("/"),
            "the path travels verbatim; the ROOT-only filter lives in the strip"
        );
    }

    /// The quit dialog gates on turns THIS app started only. On V2 the
    /// prompt's answer is the INSERTION ack, not the turn's end: a turn we
    /// sent stays ours from the send until the session's idle snapshot, and a
    /// turn another client started (broadcast activity only) never counts.
    #[tokio::test]
    async fn own_running_turns_count_only_prompts_this_app_sent() {
        let (loop_tx, _loop_rx) = unbounded_channel();
        let (_cmd_tx, cmd_rx) = unbounded_channel();
        let (ev_tx, mut ev_rx) = unbounded_channel();
        let mut d = super::Driver::new(
            cmd_rx,
            ev_tx,
            std::sync::Arc::new(protocol::ws::TungsteniteWsFactory),
            std::sync::Arc::new(protocol::clock::TokioClock),
            loop_tx,
        );
        // The "other" tab: a turn the CLI started — broadcast activity
        // only, never a prompt of ours.
        d.open_tab("i2".to_string(), Some("s2".to_string()), "/w".to_string());
        let t = d.tabs.iter_mut().find(|t| t.target.as_deref() == Some("s2")).unwrap();
        t.core.session_states.insert(
            "s2".to_string(),
            protocol::session::SessionActivity {
                running: true,
                ..Default::default()
            },
        );
        // The "own" tab: attached + open, then we send a prompt into it.
        let own = d.open_tab("i1".to_string(), Some("s1".to_string()), "/w".to_string());
        let t = d.tabs.iter_mut().find(|t| t.id == own).unwrap();
        t.core.conn_open = true;
        t.core.active_session_id = Some("s1".to_string());
        d.handle_cmd(
            super::UiCommand::SendPrompt {
                text: "hi".to_string(),
                images: vec![],
            },
            0,
        );
        d.emit_if_changed();
        let Ok(super::RuntimeEvent::Snapshot(snap)) = ev_rx.try_recv() else {
            panic!("expected a snapshot after emit_if_changed");
        };
        assert_eq!(snap.running_session_count, 2, "both turns run");
        assert_eq!(snap.own_running_session_count, 1, "only OUR prompt counts");

        // The insertion answer does NOT end the turn: while it runs it is
        // still ours (V2 — on V1 this answer was the turn's end).
        let wire = d
            .tabs
            .iter_mut()
            .find(|t| t.id == own)
            .unwrap()
            .core
            .take_wire()
            .pop()
            .expect("the prompt sat on the outbox (nothing pumped it)");
        let super::WireRequest::Prompt(req) = wire else {
            panic!("expected the prompt wire request");
        };
        d.handle_loop_event(
            LoopEvent::PromptResult {
                tab: own,
                req,
                result: Ok(serde_json::json!({
                    "messageId": "msg_the_turn_this_prompt_started",
                    "_meta": { "zcode": { "delivery": "started" } },
                })),
            },
            0,
        );
        d.emit_if_changed();
        let Ok(super::RuntimeEvent::Snapshot(snap)) = ev_rx.try_recv() else {
            panic!("expected a snapshot after the insertion answer");
        };
        assert_eq!(
            snap.own_running_session_count, 1,
            "the turn our prompt started is still ours"
        );
        assert_eq!(snap.running_session_count, 2, "it still runs");

        // The session's idle snapshot ends it: the own count drops while the
        // other client's turn keeps running.
        d.handle_loop_event(
            LoopEvent::StateUpdate {
                tab: own,
                session_id: "s1".to_string(),
                running: false,
                turn: None,
            },
            0,
        );
        d.emit_if_changed();
        let Ok(super::RuntimeEvent::Snapshot(snap)) = ev_rx.try_recv() else {
            panic!("expected a snapshot after the turn ended");
        };
        assert_eq!(snap.own_running_session_count, 0, "the ended turn is no longer ours");
        assert_eq!(snap.running_session_count, 1, "the other client's turn still runs");
    }

    /// A failed turn must not read as a turn that merely stopped. The idle
    /// snapshot's `stopReason: "error"` names why: the active tab gets the
    /// standing banner (it outlasts any toast window) and an error toast, and
    /// the same snapshot again — a reconnect replays it — raises nothing new.
    #[tokio::test]
    async fn a_failed_turn_snapshot_raises_a_standing_notice_once() {
        let (mut d, _ev_rx) = driver_with_events();
        let tab = d.open_tab("i1".to_string(), Some("s1".to_string()), "/w".to_string());
        let t = d.tabs.iter_mut().find(|t| t.id == tab).unwrap();
        t.core.conn_open = true;
        t.core.active_session_id = Some("s1".to_string());
        let notice = |d: &super::Driver| -> Option<super::TabNotice> {
            super::Driver::tab_view(d.tab(tab).unwrap()).notice
        };
        let snapshot = |d: &mut super::Driver, error: Option<&str>| {
            let turn = error.map(|error| protocol::acp_client::StateInfo {
                stop_reason: Some("error".to_owned()),
                error: Some(error.to_owned()),
                ..protocol::acp_client::StateInfo::default()
            });
            d.handle_loop_event(
                LoopEvent::StateUpdate {
                    tab,
                    session_id: "s1".to_string(),
                    running: error.is_none(),
                    turn,
                },
                0,
            );
        };

        snapshot(&mut d, Some("provider refused the request"));
        let banner = notice(&d).expect("the failure becomes the standing notice");
        assert_eq!(banner.session_id, "s1");
        assert_eq!(banner.reason, "provider refused the request");
        let text = banner.text.expect("a ready line, no template");
        assert!(text.ends_with("provider refused the request"), "{text}");
        let toast = d.toast.current().expect("an error toast").clone();
        assert_eq!(toast.level, protocol::toast::ToastLevel::Error);
        assert!(toast.text.ends_with("provider refused the request"), "{}", toast.text);

        // Dismissed, then the reconnect replays the very same failed
        // snapshot: no banner, no second toast.
        d.handle_cmd(super::UiCommand::DismissNotice, 0);
        assert_eq!(notice(&d), None, "dismiss clears the notice");
        snapshot(&mut d, Some("provider refused the request"));
        assert_eq!(notice(&d), None, "the same failure is not re-raised");
        assert_eq!(
            d.toast.current().map(|t| t.id),
            Some(toast.id),
            "nor re-toasted"
        );

        // A new turn retires the failure banner; a different one raises again.
        snapshot(&mut d, None);
        assert!(d.tab(tab).unwrap().core.is_running, "the new turn runs");
        assert_eq!(notice(&d), None, "starting a new turn clears the standing notice");
        snapshot(&mut d, Some("context exceeded"));
        assert_eq!(
            notice(&d).map(|n| n.reason),
            Some("context exceeded".to_owned())
        );
        // Starting another turn from any client also clears the active banner.
        snapshot(&mut d, None);
        assert_eq!(notice(&d), None);
    }

    /// A server-rejected prompt must not vanish silently — nor vanish at all
    /// before the user has seen it. The bubble is retracted and the draft
    /// goes back to the queue, and the reason becomes the tab's STANDING
    /// notice (the TS store's `notice`): no toast, no timer. Silent, six
    /// refused prompts in a row read as "the session stopped and nothing
    /// recovers it" (observed 2026-11-27), and a 4s toast is gone before a
    /// user who looked away comes back. A transport failure stays quiet —
    /// the turn may have run, the reconnect replay is the answer.
    #[tokio::test]
    async fn a_rejected_prompt_raises_a_standing_notice_until_dismissed_or_replaced() {
        let (mut d, mut ev_rx) = driver_with_events();
        let tab = d.open_tab("i1".to_string(), Some("s1".to_string()), "/w".to_string());
        let t = d.tabs.iter_mut().find(|t| t.id == tab).unwrap();
        t.core.conn_open = true;
        t.core.active_session_id = Some("s1".to_string());

        // Send from the composer; hand back what went on the wire.
        let send = |d: &mut super::Driver, text: &str| -> protocol::session::PromptRequest {
            d.handle_cmd(
                super::UiCommand::SendPrompt {
                    text: text.to_string(),
                    images: vec![],
                },
                0,
            );
            let wire = d
                .tabs
                .iter_mut()
                .find(|t| t.id == tab)
                .unwrap()
                .core
                .take_wire()
                .pop()
                .expect("the prompt sat on the outbox (nothing pumped it)");
            let super::WireRequest::Prompt(req) = wire else {
                panic!("expected the prompt wire request");
            };
            req
        };
        let queued = |d: &super::Driver| -> Vec<String> {
            d.tabs
                .iter()
                .find(|t| t.id == tab)
                .unwrap()
                .core
                .pending_prompts
                .get("s1")
                .map(|q| q.iter().map(|p| p.text.clone()).collect())
                .unwrap_or_default()
        };
        let reason = |d: &super::Driver| -> Option<String> {
            d.tabs
                .iter()
                .find(|t| t.id == tab)
                .unwrap()
                .notice
                .as_ref()
                .map(|n| n.reason.clone())
        };
        let reject = |d: &mut super::Driver,
                       req: protocol::session::PromptRequest,
                       reason: &str| {
            d.handle_loop_event(
                LoopEvent::PromptResult {
                    tab,
                    req,
                    result: Err(wire_err(reason)),
                },
                0,
            );
        };

        // Transport failure: no server reason exists, and the draft is NOT
        // re-queued (a re-send could duplicate a turn that did run).
        let req = send(&mut d, "maybe ran");
        reject(&mut d, req, "connection closed");
        assert_eq!(reason(&d), None, "a transport failure has nothing to announce");
        assert!(queued(&d).is_empty(), "no re-queue on a transport failure");

        // Server rejection: the reason stands on the tab and the draft
        // survives — with no toast behind it to expire.
        let req = send(&mut d, "继续");
        reject(&mut d, req, "a prompt is already running for this session");
        assert_eq!(
            reason(&d),
            Some("a prompt is already running for this session".to_string())
        );
        assert_eq!(
            d.toast.current(),
            None,
            "the banner is the surface, not the toast strip"
        );
        assert_eq!(
            queued(&d),
            vec!["继续".to_string()],
            "the rejected draft is back at the head of the queue"
        );

        // Far past the toast window: the notice has no timer.
        d.tick(1_000_000_000_000);
        assert!(reason(&d).is_some(), "a standing notice does not expire");

        // What the chat column gets: the snapshot carries the standing
        // notice, and an unchanged driver does not re-emit.
        d.emit_if_changed();
        let Ok(super::RuntimeEvent::Snapshot(snap)) = ev_rx.try_recv() else {
            panic!("a standing notice re-emits the snapshot");
        };
        assert_eq!(
            snap.active.and_then(|t| t.notice).map(|n| n.reason),
            Some("a prompt is already running for this session".to_string()),
            "the banner reads the emitted snapshot"
        );
        d.emit_if_changed();
        assert!(
            ev_rx.try_recv().is_err(),
            "an unchanged notice does not re-emit"
        );

        // A second rejection REPLACES the reason — one banner, the latest.
        let req = send(&mut d, "再来");
        reject(&mut d, req, "auto-compact busy");
        assert_eq!(reason(&d), Some("auto-compact busy".to_string()));

        // The dismiss click clears the notice and leaves the queue alone.
        d.handle_cmd(super::UiCommand::DismissNotice, 0);
        assert_eq!(reason(&d), None, "dismiss clears the notice");
        assert_eq!(
            queued(&d),
            vec!["再来".to_string(), "继续".to_string()],
            "dismiss does not touch the queue"
        );

        // Dismiss changed nothing but the notice — and that alone re-emits,
        // so the banner leaves the screen.
        d.emit_if_changed();
        let Ok(super::RuntimeEvent::Snapshot(snap)) = ev_rx.try_recv() else {
            panic!("a dismissed notice re-emits the snapshot");
        };
        assert!(
            snap.active.and_then(|t| t.notice).is_none(),
            "the dismissed notice is gone from the snapshot"
        );
    }

    /// The notice describes a session's LAST prompt attempt. A prompt going
    /// out for that session retires it (`pump_tab` hands every outbox to
    /// `retire_notice`), so a resend that lands leaves no stale "back in the
    /// queue" behind; another session's resend does not touch it. And the
    /// banner paints only while the rejected prompt's session is the tab's
    /// active one — kept, not cleared, across a session switch.
    #[tokio::test]
    async fn a_resent_prompt_retires_its_sessions_standing_notice() {
        let mut d = driver();
        let tab = d.open_tab("i1".to_string(), Some("s1".to_string()), "/w".to_string());
        let t = d.tab_mut(tab).unwrap();
        t.core.conn_open = true;
        t.core.active_session_id = Some("s1".to_string());
        let prompt_for = |sid: &str| {
            super::WireRequest::Prompt(protocol::session::PromptRequest {
                session_id: sid.to_string(),
                prompt: vec![],
                started_at_ms: 0,
                bubble_id: "b1".to_string(),
                meta: Default::default(),
            })
        };
        let shown = |d: &super::Driver| -> Option<super::TabNotice> {
            super::Driver::tab_view(d.tab(tab).unwrap()).notice
        };

        // A rejected prompt raises the notice.
        d.handle_cmd(
            super::UiCommand::SendPrompt {
                text: "继续".to_string(),
                images: vec![],
            },
            0,
        );
        let super::WireRequest::Prompt(req) =
            d.tab_mut(tab).unwrap().core.take_wire().pop().unwrap()
        else {
            panic!("expected the prompt wire request");
        };
        d.handle_loop_event(
            LoopEvent::PromptResult {
                tab,
                req,
                result: Err(wire_err("a prompt is already running for this session")),
            },
            0,
        );
        assert_eq!(
            shown(&d).map(|n| n.reason),
            Some("a prompt is already running for this session".to_string())
        );

        // The tab switches to another session: the notice hides, and is
        // still there when the tab comes back.
        d.tab_mut(tab).unwrap().core.active_session_id = Some("s2".to_string());
        assert_eq!(
            shown(&d),
            None,
            "another session's chat shows no foreign reason"
        );
        d.tab_mut(tab).unwrap().core.active_session_id = Some("s1".to_string());
        assert!(shown(&d).is_some(), "the reason comes back with its session");

        // Another session's prompt leaving the tab leaves the notice alone.
        d.tab_mut(tab).unwrap().retire_notice(&[prompt_for("s2")]);
        assert!(shown(&d).is_some(), "another session's resend is not this one's");
        // The session's own resend retires it.
        d.tab_mut(tab).unwrap().retire_notice(&[prompt_for("s1")]);
        assert_eq!(
            shown(&d),
            None,
            "a prompt going out for the session retires the notice"
        );
    }

    /// The banner paints only in its own tab. A rejection landing in a
    /// BACKGROUND tab would change nothing in view — its strip badge reads
    /// like any queued draft — so that tab keeps the toast as a heads-up
    /// (the approval arm's gate); in the active tab the banner is the
    /// surface and nothing toasts.
    #[tokio::test]
    async fn a_rejection_in_a_background_tab_also_toasts() {
        let mut d = driver();
        let background = connected_tab(&mut d, "i1", "s1");
        let active = connected_tab(&mut d, "i2", "s2");
        assert_eq!(d.active_tab, Some(active), "the last opened tab is active");
        let reject = |d: &mut super::Driver, tab: u64, sid: &str, reason: &str| {
            let t = d.tab_mut(tab).unwrap();
            let _ = t.core.send_prompt(0, "继续", Vec::new());
            let super::WireRequest::Prompt(req) = t.core.take_wire().pop().unwrap() else {
                panic!("expected the prompt wire request");
            };
            assert_eq!(req.session_id, sid);
            d.handle_loop_event(
                LoopEvent::PromptResult {
                    tab,
                    req,
                    result: Err(wire_err(reason)),
                },
                0,
            );
        };

        reject(&mut d, background, "s1", "background busy");
        assert!(d.tab(background).unwrap().notice.is_some(), "its own banner");
        let text = d
            .toast
            .current()
            .map(|t| t.text.clone())
            .expect("a background tab's rejection still toasts");
        assert!(text.ends_with("background busy"), "the toast carries the reason: {text}");

        d.toast.dismiss();
        reject(&mut d, active, "s2", "active busy");
        assert!(d.tab(active).unwrap().notice.is_some(), "its own banner");
        assert_eq!(
            d.toast.current(),
            None,
            "the active tab's banner is the surface"
        );
    }

    /// The retire runs on the real send path: a resend that leaves through
    /// `pump_tab` retires the notice, and the retire alone re-emits — the
    /// banner leaves the screen with nothing else changing.
    #[tokio::test]
    async fn a_resend_through_pump_tab_retires_the_notice_and_re_emits() {
        let (mut d, mut ev_rx) = driver_with_events();
        let tab = connected_tab(&mut d, "i1", "s1");

        // A rejected prompt raises the notice.
        d.handle_cmd(
            super::UiCommand::SendPrompt {
                text: "first".to_string(),
                images: vec![],
            },
            0,
        );
        let super::WireRequest::Prompt(req) =
            d.tab_mut(tab).unwrap().core.take_wire().pop().unwrap()
        else {
            panic!("expected the prompt wire request");
        };
        d.handle_loop_event(
            LoopEvent::PromptResult {
                tab,
                req,
                result: Err(wire_err("busy")),
            },
            0,
        );
        d.emit_if_changed();
        let Ok(super::RuntimeEvent::Snapshot(snap)) = ev_rx.try_recv() else {
            panic!("the raise re-emits");
        };
        assert!(snap.active.unwrap().notice.is_some());

        // The resend leaves through the REAL pump.
        d.handle_cmd(super::UiCommand::ForceSendPending, 0);
        d.pump_all();
        assert!(d.tab(tab).unwrap().notice.is_none(), "pump_tab retired it");
        assert!(
            d.tab_mut(tab).unwrap().core.take_wire().is_empty(),
            "the prompt left the tab"
        );
        d.emit_if_changed();
        let Ok(super::RuntimeEvent::Snapshot(snap)) = ev_rx.try_recv() else {
            panic!("the retire re-emits");
        };
        assert!(
            snap.active.unwrap().notice.is_none(),
            "the banner is gone from the snapshot"
        );

        // Nothing changed since: no re-emit.
        d.emit_if_changed();
        assert!(ev_rx.try_recv().is_err(), "an idle driver does not re-emit");
    }

    // ---- ACP V2: the bridge too old, the server queue ----

    /// A bridge answering a pre-V2 handshake is not retried: the tab parks
    /// as Unsupported with no retry armed and no re-incubation, however many
    /// ticks pass — it will not become V2 by being redialled, and a bridge
    /// re-incubated from the same install answers the same. RetryTab is the
    /// way back, once the bridge is updated.
    #[tokio::test]
    async fn a_bridge_too_old_for_v2_parks_the_tab_unsupported_and_is_not_retried() {
        let mut d = driver();
        let tab = d.open_tab("i-old".to_string(), Some("sess_1".to_string()), "/w".to_string());
        let t = d.tab_mut(tab).unwrap();
        t.core.conn_open = true;
        t.core.active_session_id = Some("sess_1".to_string());
        t.core.session_states.insert(
            "sess_1".to_string(),
            protocol::session::SessionActivity {
                running: true,
                ..Default::default()
            },
        );

        d.handle_loop_event(
            LoopEvent::ConnectResult {
                tab,
                result: Err(protocol::acp_client::ConnectError::TooOld),
            },
            1_000,
        );
        let t = d.tab(tab).unwrap();
        assert_eq!(t.state, super::TabPhase::Unsupported);
        assert!(t.retry_at.is_none(), "no retry is armed");
        assert!(t.reincubated_at.is_none(), "and no re-incubation");
        assert!(!t.core.conn_open);
        assert!(
            t.core.session_states.is_empty(),
            "a refused wire's activity is not trustable"
        );
        assert_eq!(super::TabPhase::Unsupported.label(), "unsupported");

        // Far past every backoff budget: nothing redials, the tab stays for
        // the user to retry or close.
        d.tick(1_000_000_000);
        let t = d.tab(tab).unwrap();
        assert_eq!(t.state, super::TabPhase::Unsupported);
        assert!(t.retry_at.is_none());
        assert!(t.reincubated_at.is_none());
        assert_eq!(d.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), vec![tab]);

        // The bridge was updated: the re-handshake takes the normal connect
        // path. Other phases are left alone — their own ladder owns the dial.
        d.handle_cmd(super::UiCommand::RetryTab { id: tab }, 2_000);
        assert_eq!(d.tab(tab).unwrap().state, super::TabPhase::Connecting);
    }

    /// A server-queue view on a Connected tab (the push's params object).
    fn background_update(kind: &str, rest: serde_json::Value) -> protocol::acp::SessionUpdate {
        let mut rest = rest.as_object().cloned().expect("an object");
        rest.insert("sessionUpdate".to_owned(), serde_json::json!(kind));
        protocol::acp::SessionUpdate::with_rest(kind, rest)
    }

    fn snapshot_of(
        ev_rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::RuntimeEvent>,
    ) -> super::WorkbenchSnapshot {
        match ev_rx.try_recv() {
            Ok(super::RuntimeEvent::Snapshot(snap)) => snap,
            other => panic!("expected a snapshot, got {}", matches!(other, Err(_))),
        }
    }

    /// A background item shows in the tab's snapshot the moment the bridge
    /// announces it (tab badge and task list), and its Stop rides the tab's
    /// wire with the method its kind takes. The answer settles the control.
    #[tokio::test]
    async fn background_items_show_in_the_snapshot_and_stop_through_their_own_method() {
        let (mut d, mut ev_rx) = driver_with_events();
        let tab = connected_tab(&mut d, "i1", "s1");
        let mut update = |d: &mut super::Driver, kind: &str, rest: serde_json::Value| {
            d.handle_loop_event(
                LoopEvent::Update {
                    tab,
                    session_id: "s1".to_string(),
                    update: background_update(kind, rest),
                    meta: None,
                },
                1_000,
            );
        };
        update(
            &mut d,
            "terminal_update",
            serde_json::json!({
                "terminalId": "call_b",
                "output": { "data": "" },
                "capabilities": { "cancel": {} },
                "_meta": { "zcode": { "taskId": "exec_1", "title": "npm test" } },
            }),
        );
        update(
            &mut d,
            "subagent_update",
            serde_json::json!({
                "sessionId": "child_1",
                "title": "research the parser",
                "capabilities": { "cancel": {} },
                "state": { "state": "running" },
            }),
        );
        // A child's own snapshot is no turn end of the tab's session.
        d.handle_loop_event(
            LoopEvent::StateUpdate {
                tab,
                session_id: "child_1".to_string(),
                running: false,
                turn: None,
            },
            1_100,
        );
        d.emit_if_changed();
        let snap = snapshot_of(&mut ev_rx);
        assert_eq!(snap.tabs[0].background, 2, "the tab badge counts the live items");
        let active = snap.active.expect("an active tab");
        assert_eq!(active.background.len(), 2);
        assert_eq!(active.background[0].key(), "terminal:call_b");
        assert!(active.background[0].cancellable());

        // The shell stops through its terminal, the subagent through its own
        // session/cancel.
        d.handle_cmd(
            super::UiCommand::CancelBackground {
                task: active.background[0].clone(),
            },
            1_200,
        );
        d.handle_cmd(
            super::UiCommand::CancelBackground {
                task: active.background[1].clone(),
            },
            1_201,
        );
        let mut wire = d.tab_mut(tab).unwrap().core.take_wire();
        wire.sort_by_key(|w| match w {
            super::WireRequest::CancelTurn { .. } => 1,
            _ => 0,
        });
        assert!(matches!(
            wire.as_slice(),
            [
                super::WireRequest::CancelBackground {
                    method: "terminal/cancel",
                    ..
                },
                super::WireRequest::CancelTurn { session_id }
            ] if session_id == "child_1"
        ));
        // Handed over: the control is gone until the answer says otherwise.
        d.emit_if_changed();
        let snap = snapshot_of(&mut ev_rx);
        assert!(
            snap.active.expect("active").background.iter().all(|t| !t.cancellable()),
            "no second click can race a second request"
        );

        // Refused: the control comes back and the refusal is said.
        d.handle_loop_event(
            LoopEvent::BackgroundCancelResult {
                tab,
                task: active.background[0].clone(),
                result: Err(protocol::acp_client::AcpRequestError(
                    "busy".to_string(),
                    None,
                    Some(-32603),
                )),
            },
            1_300,
        );
        assert!(
            d.toast.current().is_some_and(|t| t.text.contains("busy")),
            "the refusal is said out loud: {:?}",
            d.toast.current().map(|t| t.text.clone())
        );
        // Unknown or already finished: the item leaves the list, quietly.
        d.toast.dismiss();
        d.handle_loop_event(
            LoopEvent::BackgroundCancelResult {
                tab,
                task: active.background[0].clone(),
                result: Err(protocol::acp_client::AcpRequestError(
                    "no such background work".to_string(),
                    None,
                    Some(-32602),
                )),
            },
            1_400,
        );
        d.emit_if_changed();
        let snap = snapshot_of(&mut ev_rx);
        assert_eq!(snap.tabs[0].background, 1);
        assert_eq!(snap.active.expect("active").background.len(), 1);
        assert!(d.toast.current().is_none());
    }

    /// A subagent that SendMessage resumed comes back through the bridge's
    /// resumed announcement: the snapshot counts it as live again and lists
    /// it newest.
    #[tokio::test]
    async fn a_resumed_subagent_returns_to_the_live_background_count() {
        let (mut d, mut ev_rx) = driver_with_events();
        let tab = connected_tab(&mut d, "i1", "s1");
        let mut update = |d: &mut super::Driver, kind: &str, rest: serde_json::Value| {
            d.handle_loop_event(
                LoopEvent::Update {
                    tab,
                    session_id: "s1".to_string(),
                    update: background_update(kind, rest),
                    meta: None,
                },
                1_000,
            );
        };
        update(
            &mut d,
            "subagent_update",
            serde_json::json!({
                "sessionId": "child_1",
                "title": "research the parser",
                "capabilities": { "cancel": {} },
                "state": { "state": "running" },
                "_meta": { "zcode": { "taskId": "agent_1" } },
            }),
        );
        update(
            &mut d,
            "subagent_update",
            serde_json::json!({
                "sessionId": "child_1",
                "capabilities": null,
                "state": { "state": "idle", "stopReason": "end_turn" },
            }),
        );
        d.emit_if_changed();
        let _ = snapshot_of(&mut ev_rx);
        assert_eq!(
            d.tab(tab).unwrap().core.background_live_count("s1"),
            0,
            "the finished subagent is no longer live"
        );

        update(
            &mut d,
            "subagent_update",
            serde_json::json!({
                "sessionId": "child_1",
                "title": "research the parser again",
                "capabilities": { "cancel": {} },
                "state": { "state": "running" },
                "_meta": { "zcode": { "taskId": "agent_1", "resumed": true } },
            }),
        );
        d.emit_if_changed();
        let snap = snapshot_of(&mut ev_rx);
        assert_eq!(snap.tabs[0].background, 1);
        let active = snap.active.expect("active");
        assert_eq!(active.background.len(), 1);
        assert!(active.background[0].is_live());
        assert_eq!(
            active.background[0].title(),
            "research the parser again",
            "the resumed run's title supersedes the finished one"
        );
    }

    /// A workflow page's Stop with no owning instance reaches a run a tab
    /// already lists — through that tab's socket; a run nobody lists still
    /// falls through to the hub route's own answer.
    #[tokio::test]
    async fn a_workflow_stop_with_no_instance_rides_the_tab_that_lists_the_run() {
        let (mut d, mut ev_rx) = driver_with_events();
        let tab = connected_tab(&mut d, "i1", "s1");
        d.handle_loop_event(
            LoopEvent::Update {
                tab,
                session_id: "s1".to_string(),
                update: background_update(
                    "tool_call_update",
                    serde_json::json!({
                        "toolCallId": "call_wf",
                        "status": "in_progress",
                        "capabilities": { "cancel": {} },
                        "_meta": { "zcode": { "taskId": "run_42", "title": "nightly build" } },
                    }),
                ),
                meta: None,
            },
            1_000,
        );
        d.handle_cmd(
            super::UiCommand::WorkflowStopRun {
                run_id: "run_42".to_string(),
                session_id: "s1".to_string(),
                instance_id: None,
            },
            1_100,
        );
        assert!(!d.workflows.busy, "the hub route was not taken");
        let wire = d.tab_mut(tab).unwrap().core.take_wire();
        assert!(matches!(
            wire.as_slice(),
            [super::WireRequest::CancelBackground {
                method: "tool_call/cancel",
                params,
                ..
            }] if params["toolCallId"] == "call_wf"
        ));

        // Not listed on any tab (another session's run): the hub route
        // answers, as before.
        d.handle_cmd(
            super::UiCommand::WorkflowStopRun {
                run_id: "run_other".to_string(),
                session_id: "s9".to_string(),
                instance_id: None,
            },
            1_200,
        );
        assert!(d.workflows.busy, "the hub route owns the answer");
    }

    fn queue_view(
        routing: &str,
        items: &[(&str, &str)],
        refused: Option<(&str, &str)>,
    ) -> serde_json::Value {
        let mut view = serde_json::json!({
            "queue": {
                "items": items
                    .iter()
                    .map(|(id, text)| serde_json::json!({ "queueItemId": id, "kind": "sendText", "text": text }))
                    .collect::<Vec<_>>(),
            },
            "inputRouting": { "mode": routing },
        });
        if let Some((action, reason)) = refused {
            view["availability"] =
                serde_json::json!({ action: { "allowed": false, "reasonCode": reason } });
        }
        view
    }

    /// The server queue tray's three affordances: Send now and discard put
    /// their `_zcode/queue/*` command on the tab's wire for the active
    /// session (the pump adds `sessionId`), and edit hands the item's text
    /// to the composer AS it deletes the item upstream.
    #[tokio::test]
    async fn server_queue_commands_ride_the_tab_wire_and_edit_prefills_the_composer() {
        let (mut d, mut ev_rx) = driver_with_events();
        let tab = connected_tab(&mut d, "i1", "s1");
        d.tab_mut(tab).unwrap().core.on_queue_view(
            0,
            "s1",
            &queue_view("enqueue", &[("q_a", "first"), ("q_b", "second")], None),
        );
        let command = |d: &mut super::Driver| -> (String, serde_json::Value) {
            match d.tab_mut(tab).unwrap().core.take_wire().as_slice() {
                [super::WireRequest::QueueCommand { method, params, .. }] => {
                    (method.clone(), params.clone())
                }
                other => panic!("expected one queue command, got {other:?}"),
            }
        };

        d.handle_cmd(
            super::UiCommand::QueueSendNow {
                queue_item_id: "q_b".to_string(),
            },
            0,
        );
        assert_eq!(
            command(&mut d),
            (
                "_zcode/queue/sendNow".to_string(),
                serde_json::json!({ "queueItemId": "q_b" })
            )
        );
        assert_eq!(d.toast.current(), None);

        d.handle_cmd(
            super::UiCommand::QueueDiscard {
                queue_item_id: "q_a".to_string(),
            },
            0,
        );
        assert_eq!(
            command(&mut d),
            (
                "_zcode/queue/delete".to_string(),
                serde_json::json!({ "queueItemId": "q_a" })
            )
        );

        // Edit acquires the in-place lock; once the lock settles, the item's
        // text prefills the composer and Send submits `_zcode/queue/edit`.
        let editor_id = d.queue_editor_id.clone();
        d.handle_cmd(
            super::UiCommand::QueueEdit {
                queue_item_id: "q_b".to_string(),
            },
            0,
        );
        assert_eq!(
            command(&mut d),
            (
                "_zcode/queue/lockEdit".to_string(),
                serde_json::json!({ "queueItemId": "q_b", "editorId": editor_id })
            )
        );
        let edit_seq = d.tab(tab).unwrap().queue_edit_seq;
        d.handle_loop_event(
            LoopEvent::QueueLockEditResult {
                tab,
                seq: edit_seq,
                session_id: "s1".to_string(),
                queue_item_id: "q_b".to_string(),
                result: Ok(serde_json::json!({
                    "ack": { "status": "accepted" },
                    "view": {
                        "queue": {
                            "items": [
                                { "queueItemId": "q_a", "kind": "sendText", "text": "first" },
                                {
                                    "queueItemId": "q_b",
                                    "kind": "sendText",
                                    "text": "second",
                                    "editLock": { "editorId": editor_id }
                                }
                            ],
                            "autoDrain": true
                        },
                        "inputRouting": { "mode": "enqueue" }
                    }
                })),
            },
            1,
        );
        match ev_rx.try_recv() {
            Ok(super::RuntimeEvent::ComposerPrefill(draft)) => {
                assert_eq!(draft.text, "second");
                assert!(draft.images.is_empty());
            }
            _ => panic!("locking an item prefills the composer with its text"),
        }

        // Submitting text while editing rewrites the locked item in place.
        d.handle_cmd(
            super::UiCommand::SendPrompt {
                text: "second revised".to_string(),
                images: vec![],
            },
            2,
        );
        assert_eq!(
            command(&mut d),
            (
                "_zcode/queue/edit".to_string(),
                serde_json::json!({
                    "queueItemId": "q_b",
                    "newText": "second revised",
                    "editorId": editor_id,
                })
            )
        );
        d.handle_loop_event(
            LoopEvent::QueueSaveEditResult {
                tab,
                seq: edit_seq,
                session_id: "s1".to_string(),
                queue_item_id: "q_b".to_string(),
                text: "second revised".to_string(),
                result: Ok(serde_json::json!({
                    "ack": { "status": "accepted" },
                    "view": queue_view("enqueue", &[("q_a", "first"), ("q_b", "second revised")], None),
                })),
            },
            3,
        );
        assert!(d.tab(tab).unwrap().queue_editing.is_none());

        // Extended session/item commands: reorder, setAutoDrain, setMode, releaseEdit.
        d.handle_cmd(
            super::UiCommand::QueueReorder {
                queue_item_id: "q_b".to_string(),
                direction: -1,
            },
            4,
        );
        assert_eq!(
            command(&mut d),
            (
                "_zcode/queue/reorder".to_string(),
                serde_json::json!({ "queueItemId": "q_b", "beforeQueueItemId": "q_a" })
            )
        );
        d.handle_cmd(super::UiCommand::QueueSetAutoDrain { auto_drain: false }, 5);
        assert_eq!(
            command(&mut d),
            (
                "_zcode/queue/setAutoDrain".to_string(),
                serde_json::json!({ "autoDrain": false })
            )
        );
        d.handle_cmd(super::UiCommand::QueueSetFollowupMode { guide: true }, 6);
        assert_eq!(
            command(&mut d),
            (
                "_zcode/queue/setMode".to_string(),
                serde_json::json!({ "mode": "guide" })
            )
        );
        d.handle_cmd(
            super::UiCommand::QueueReleaseEdit {
                queue_item_id: "q_b".to_string(),
            },
            7,
        );
        assert_eq!(
            command(&mut d),
            (
                "_zcode/queue/releaseEdit".to_string(),
                serde_json::json!({ "queueItemId": "q_b" })
            )
        );

        // Orphan edit locks held by our editor id with no active editing state
        // are automatically released once a queue view announces them.
        d.handle_loop_event(
            LoopEvent::QueueChanged {
                tab,
                session_id: "s1".to_string(),
                view: serde_json::json!({
                    "queue": {
                        "items": [
                            {
                                "queueItemId": "q_orphan",
                                "kind": "sendText",
                                "text": "leftover",
                                "editLock": { "editorId": editor_id }
                            }
                        ],
                        "autoDrain": true
                    },
                    "inputRouting": { "mode": "enqueue" }
                }),
            },
            8,
        );
        assert_eq!(
            command(&mut d),
            (
                "_zcode/queue/releaseEdit".to_string(),
                serde_json::json!({ "queueItemId": "q_orphan" })
            )
        );

        // What the tray lists: the stored view's items, in queue order.
        let view = super::Driver::tab_view(d.tab(tab).unwrap());
        assert_eq!(
            view.server_queue
                .iter()
                .map(|item| item.queue_item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["q_orphan"]
        );
    }

    /// A queue command upstream refuses up front (its availability says no)
    /// never reaches the wire — and the button says so instead of doing
    /// nothing. An action upstream still allows goes out with no toast.
    #[tokio::test]
    async fn a_queue_command_upstream_refuses_says_so_instead_of_doing_nothing() {
        let mut d = driver();
        let tab = connected_tab(&mut d, "i1", "s1");
        d.tab_mut(tab).unwrap().core.on_queue_view(
            0,
            "s1",
            &queue_view(
                "enqueue",
                &[("q_a", "first")],
                Some(("sendQueuedNow", "queue.paused")),
            ),
        );

        d.handle_cmd(
            super::UiCommand::QueueSendNow {
                queue_item_id: "q_a".to_string(),
            },
            0,
        );
        assert!(
            d.tab_mut(tab).unwrap().core.take_wire().is_empty(),
            "nothing left the tab"
        );
        let toast = d
            .toast
            .current()
            .expect("the refusal is not silent")
            .text
            .clone();
        assert!(
            toast.contains("queue.paused"),
            "names upstream's reason: {toast}"
        );

        d.toast.dismiss();
        d.handle_cmd(
            super::UiCommand::QueueDiscard {
                queue_item_id: "q_a".to_string(),
            },
            0,
        );
        assert!(matches!(
            d.tab_mut(tab).unwrap().core.take_wire().as_slice(),
            [super::WireRequest::QueueCommand { .. }]
        ));
        assert_eq!(d.toast.current(), None, "an allowed action toasts nothing");
    }

    /// A queue command the bridge refuses on the wire is answered with a
    /// toast naming the reason (the user is waiting on a command); a refused
    /// background re-read says nothing. Without a reason code the error's own
    /// wording stands in.
    #[tokio::test]
    async fn a_refused_queue_command_toasts_and_a_refused_reread_stays_quiet() {
        let mut d = driver();
        let tab = connected_tab(&mut d, "i1", "s1");

        d.handle_loop_event(
            LoopEvent::QueueResult {
                tab,
                session_id: "s1".to_string(),
                result: Err(wire_err("stale watermark")),
                command: false,
            },
            0,
        );
        assert_eq!(
            d.toast.current(),
            None,
            "a re-read's refusal is background noise"
        );

        d.handle_loop_event(
            LoopEvent::QueueResult {
                tab,
                session_id: "s1".to_string(),
                result: Err(protocol::acp_client::AcpRequestError(
                    "the queue moved".to_string(),
                    Some(serde_json::json!({
                        "type": "zcode_command_rejected",
                        "reasonCode": "queue.itemGone",
                    })),
                    None,
                )),
                command: true,
            },
            0,
        );
        let toast = d
            .toast
            .current()
            .expect("the command's refusal is an answer")
            .text
            .clone();
        assert!(toast.contains("queue.itemGone"), "{toast}");

        d.toast.dismiss();
        d.handle_loop_event(
            LoopEvent::QueueResult {
                tab,
                session_id: "s1".to_string(),
                result: Err(wire_err("unknown session")),
                command: true,
            },
            0,
        );
        let toast = d.toast.current().expect("still answered").text.clone();
        assert!(toast.contains("unknown session"), "{toast}");
    }

    /// A send into a paused server queue with waiting items (`InputRouting::Choice`)
    /// opens the held-queue choice dialog; choosing a disposition sends the prompt
    /// carrying `heldQueueDisposition` and `expectedHeldQueueItemIds`, a stale
    /// confirmation re-opens the dialog with a toast, and Cancel returns the draft
    /// to the composer.
    #[tokio::test]
    async fn a_send_held_by_the_paused_server_queue_opens_choice_dialog_and_handles_stale() {
        let (mut d, mut ev_rx) = driver_with_events();
        let tab = connected_tab(&mut d, "i1", "s1");
        d.tab_mut(tab).unwrap().core.on_queue_view(
            0,
            "s1",
            &queue_view("choice", &[("q_a", "stuck")], None),
        );

        d.handle_cmd(
            super::UiCommand::SendPrompt {
                text: "after this".to_string(),
                images: vec![],
            },
            0,
        );
        assert!(
            d.tab_mut(tab).unwrap().core.take_wire().is_empty(),
            "nothing is sent before the user answers the choice dialog"
        );
        let choice = super::Driver::tab_view(d.tab(tab).unwrap())
            .held_queue_choice
            .expect("held-queue choice dialog opens");
        assert_eq!(choice.session_id, "s1");
        assert_eq!(choice.draft_text, "after this");
        assert_eq!(choice.queue_item_ids, vec!["q_a".to_string()]);

        // Answering Keep sends the prompt with both `_meta.zcode` hints.
        d.handle_cmd(
            super::UiCommand::AnswerHeldQueueChoice {
                disposition: Some(protocol::session::HeldQueueDisposition::KeepQueueAndSend),
            },
            1,
        );
        assert!(super::Driver::tab_view(d.tab(tab).unwrap()).held_queue_choice.is_none());
        let req = match d.tab_mut(tab).unwrap().core.take_wire().pop() {
            Some(super::WireRequest::Prompt(req)) => req,
            other => panic!("expected prompt wire request, got {other:?}"),
        };
        assert_eq!(
            req.params().pointer("/_meta/zcode/heldQueueDisposition"),
            Some(&serde_json::json!("keepQueueAndSend"))
        );
        assert_eq!(
            req.params().pointer("/_meta/zcode/expectedHeldQueueItemIds"),
            Some(&serde_json::json!(["q_a"]))
        );

        // If the queue moved before upstream processed our choice, upstream
        // answers `guard.heldQueueConfirmationStale`: the dialog re-opens
        // against the current queue with a toast.
        d.tab_mut(tab).unwrap().core.on_queue_view(
            2,
            "s1",
            &queue_view("choice", &[("q_a", "stuck"), ("q_b", "newer")], None),
        );
        d.handle_loop_event(
            LoopEvent::PromptResult {
                tab,
                req,
                result: Err(protocol::acp_client::AcpRequestError(
                    "stale confirmation".to_string(),
                    Some(serde_json::json!({ "reasonCode": "guard.heldQueueConfirmationStale" })),
                    None,
                )),
            },
            3,
        );
        let reopened = super::Driver::tab_view(d.tab(tab).unwrap())
            .held_queue_choice
            .expect("stale confirmation reopens the dialog");
        assert_eq!(
            reopened.queue_item_ids,
            vec!["q_a".to_string(), "q_b".to_string()]
        );
        assert!(d.toast.current().is_some(), "stale confirmation raises toast");

        // Cancelling closes the dialog and prefills the composer so the user
        // does not lose their draft.
        d.handle_cmd(
            super::UiCommand::AnswerHeldQueueChoice { disposition: None },
            4,
        );
        assert!(super::Driver::tab_view(d.tab(tab).unwrap()).held_queue_choice.is_none());
        match ev_rx.try_recv() {
            Ok(super::RuntimeEvent::ComposerPrefill(draft)) => {
                assert_eq!(draft.text, "after this");
            }
            _ => panic!("expected ComposerPrefill on cancel"),
        }
    }

    /// Regression checks for three server-queue driver edge cases:
    /// 1. A `Held` rejection arriving against a stale/empty local queue cache
    ///    backfills `held_choice.queue_item_ids` once the accompanying queue
    ///    refresh lands (without mutating an already-settled dialog).
    /// 2. When an in-place edit target disappears, submitting with images falls
    ///    back to a normal send carrying the images instead of refusing them.
    /// 3. Equal-length rewrites of a queued item's text change `fingerprint()`.
    #[tokio::test]
    async fn queue_edge_cases_refresh_held_ids_fallback_images_and_equal_length_fingerprint() {
        let (mut d, _ev_rx) = driver_with_events();
        let tab = connected_tab(&mut d, "i1", "s1");

        // (1) Local queue cache is empty -> send goes straight on the wire ->
        // server rejects with `heldQueueDispositionRequired` -> refresh fills ids.
        d.handle_cmd(
            super::UiCommand::SendPrompt {
                text: "need choice".to_string(),
                images: vec![],
            },
            0,
        );
        let req = match d.tab_mut(tab).unwrap().core.take_wire().pop() {
            Some(super::WireRequest::Prompt(req)) => req,
            other => panic!("expected prompt wire request, got {other:?}"),
        };
        d.handle_loop_event(
            LoopEvent::PromptResult {
                tab,
                req,
                result: Err(protocol::acp_client::AcpRequestError(
                    "held".to_string(),
                    Some(serde_json::json!({ "reasonCode": "heldQueueDispositionRequired" })),
                    None,
                )),
            },
            1,
        );
        assert!(
            super::Driver::tab_view(d.tab(tab).unwrap())
                .held_queue_choice
                .as_ref()
                .expect("dialog opened")
                .queue_item_ids
                .is_empty(),
            "before refresh settles, cache has no ids yet"
        );
        let _ = d.tab_mut(tab).unwrap().core.take_wire();
        // Refresh returns the real waiting items: dialog backfills once.
        d.handle_loop_event(
            LoopEvent::QueueResult {
                tab,
                session_id: "s1".to_string(),
                result: Ok(serde_json::json!({
                    "view": queue_view("choice", &[("q_x", "first"), ("q_y", "second")], None)
                })),
                command: false,
            },
            2,
        );
        assert_eq!(
            super::Driver::tab_view(d.tab(tab).unwrap())
                .held_queue_choice
                .as_ref()
                .unwrap()
                .queue_item_ids,
            vec!["q_x".to_string(), "q_y".to_string()]
        );
        // A later unrelated push must not silently rewrite the confirmed list.
        d.handle_loop_event(
            LoopEvent::QueueChanged {
                tab,
                session_id: "s1".to_string(),
                view: queue_view("choice", &[("q_x", "first"), ("q_z", "third")], None),
            },
            3,
        );
        assert_eq!(
            super::Driver::tab_view(d.tab(tab).unwrap())
                .held_queue_choice
                .as_ref()
                .unwrap()
                .queue_item_ids,
            vec!["q_x".to_string(), "q_y".to_string()]
        );
        d.handle_cmd(
            super::UiCommand::AnswerHeldQueueChoice { disposition: None },
            4,
        );

        // (3) Equal-length text rewrite changes the snapshot fingerprint.
        d.handle_loop_event(
            LoopEvent::QueueChanged {
                tab,
                session_id: "s1".to_string(),
                view: queue_view("queue", &[("q_1", "fix foo")], None),
            },
            5,
        );
        let sig_before = d.fingerprint();
        d.handle_loop_event(
            LoopEvent::QueueChanged {
                tab,
                session_id: "s1".to_string(),
                view: queue_view("queue", &[("q_1", "fix bar")], None),
            },
            6,
        );
        assert_ne!(
            sig_before,
            d.fingerprint(),
            "equal-length queue item text change must repaint"
        );

        // (2) In-place edit target disappears: submitting with an image exits
        // edit mode and sends as a normal prompt carrying the image.
        let editor_id = d.queue_editor_id.clone();
        d.tab_mut(tab).unwrap().queue_editing = Some(super::QueueEditingState {
            session_id: "s1".to_string(),
            queue_item_id: "q_gone".to_string(),
            phase: super::QueueEditPhase::Editing,
            lock_seen: true,
            seq: 1,
            original_text: "old".to_string(),
        });
        // Queue becomes idle & empty so the image prompt goes straight out.
        d.handle_loop_event(
            LoopEvent::QueueChanged {
                tab,
                session_id: "s1".to_string(),
                view: queue_view("startNow", &[], None),
            },
            7,
        );
        let _ = d.tab_mut(tab).unwrap().core.take_wire();
        let img = protocol::chat::AttachmentDraft {
            mime_type: "image/png".to_string(),
            data: "AAAA".to_string(),
        };
        d.handle_cmd(
            super::UiCommand::SendPrompt {
                text: "fresh prompt with pic".to_string(),
                images: vec![img],
            },
            8,
        );
        assert!(
            super::Driver::tab_view(d.tab(tab).unwrap())
                .queue_editing
                .is_none(),
            "stale edit mode must clear on fallback send"
        );
        let sent = d.tab_mut(tab).unwrap().core.take_wire();
        assert!(
            sent.iter().any(|w| matches!(w, super::WireRequest::Prompt(p) if p.prompt.len() == 2)),
            "expected normal prompt with text + image blocks, got {sent:?}"
        );
    }

    /// A dead backend revives instead of retrying forever: once a tab has
    /// burned its honest-retry budget AND its instance left discovery, the
    /// re-incubation arms (its own fetch talks to the test's bogus hub and
    /// settles elsewhere — arming is the assertion). A bridge still listed in
    /// discovery never arms. The arming must not require `ever_connected`:
    /// a tab opened right before a hub restart has never connected, yet
    /// after the restart wiped the registry it dialed the corpse id for
    /// minutes until the user closed the tab (observed 2026-10-21).
    #[tokio::test]
    async fn a_dead_instance_re_incubates_instead_of_retrying_forever() {
        let mut d = driver();
        let tab = d.open_tab("i-dead".to_string(), Some("sess_1".to_string()), "/w".to_string());
        // No `ever_connected` seed — the fresh-process shape is the regression.

        for attempt in 0..(super::TAB_REINCUBATE_ATTEMPTS - 1) {
            d.handle_loop_event(
                LoopEvent::ConnectResult {
                    tab,
                    result: Err(dial_failed()),
                },
                attempt as u64 * 10_000,
            );
        }
        assert!(
            d.tabs.iter().all(|t| t.reincubated_at.is_none()),
            "the honest-retry budget must not arm early"
        );

        d.handle_loop_event(
            LoopEvent::ConnectResult {
                tab,
                result: Err(dial_failed()),
            },
            30_000,
        );
        assert!(
            d.tabs.iter().any(|t| t.id == tab && t.reincubated_at.is_some()),
            "the instance left discovery — the revival must arm"
        );

        // The listed-bridge guard: the same burnout against an instance that
        // discovery still holds keeps the plain retry ladder.
        let mut d2 = driver();
        let tab2 = d2.open_tab("i-live".to_string(), Some("sess_2".to_string()), "/w".to_string());
        d2.instances
            .push(instance("i-live", Some("/w"), vec![session("sess_2", None)]));
        for attempt in 0..super::TAB_REINCUBATE_ATTEMPTS {
            d2.handle_loop_event(
                LoopEvent::ConnectResult {
                    tab: tab2,
                    result: Err(dial_failed()),
                },
                attempt as u64 * 10_000,
            );
        }
        assert!(
            d2.tabs.iter().all(|t| t.reincubated_at.is_none()),
            "a bridge still in discovery never re-incubates"
        );
    }

    /// The status bar's quota dock line (ADR-0021) is sticky on failure — a
    /// transient hub hiccup must not blank the resident line — and only a
    /// successful `None` (the hub says "no quota data") clears it. A result
    /// minted under a PREVIOUS lifecycle generation (a hub switch raced the
    /// read) drops whole: the old hub's account must not greet the new hub.
    #[test]
    fn quota_dock_line_is_sticky_on_failure_and_clears_on_successful_none() {
        let (loop_tx, _loop_rx) = unbounded_channel();
        let (_cmd_tx, cmd_rx) = unbounded_channel();
        let (ev_tx, _ev_rx) = unbounded_channel();
        let mut d = super::Driver::new(
            cmd_rx,
            ev_tx,
            std::sync::Arc::new(protocol::ws::TungsteniteWsFactory),
            std::sync::Arc::new(protocol::clock::TokioClock),
            loop_tx,
        );
        assert_eq!(d.quota_dock, None);
        d.on_quota_dock(0, Ok(Some("GLM coding plan · 45%".to_string())));
        assert_eq!(d.quota_dock.as_deref(), Some("GLM coding plan · 45%"));
        d.on_quota_dock(0, Err(HubApiError {
            message: "hub hiccup".to_string(),
            status: None,
            network: true,
            instance_dead: false,
        }));
        assert_eq!(
            d.quota_dock.as_deref(),
            Some("GLM coding plan · 45%"),
            "a failed refresh keeps the resident line"
        );
        // The hub-switch reset: the line clears and the generation bumps, so
        // the OLD hub's in-flight read (still gen 0) drops on arrival.
        d.quota_dock = None;
        d.quota_dock_gen += 1;
        d.on_quota_dock(0, Ok(Some("OLD HUB · 90%".to_string())));
        assert_eq!(d.quota_dock, None, "a stale-generation result drops");
        d.on_quota_dock(1, Ok(None));
        assert_eq!(d.quota_dock, None, "a successful empty clears");
        d.on_quota_dock(1, Ok(Some("NEW HUB · 10%".to_string())));
        assert_eq!(d.quota_dock.as_deref(), Some("NEW HUB · 10%"));
    }

    /// The status bar's quota dock line follows every quota usage read: the
    /// drawer / page and the resident line are the same account quota, so a
    /// manual refresh that repaints one must repaint the other — the hub
    /// caches the two endpoints separately, so only a second request gets
    /// the line fresh. Outside the hub-reachable phases neither read fires.
    #[tokio::test]
    async fn a_quota_usage_read_also_refreshes_the_dock_line() {
        let mut d = driver();
        assert!(matches!(d.phase, super::Phase::Bootstrapping));
        d.handle_cmd(super::UiCommand::RefreshQuota, 0);
        assert!(
            !d.quota_dock_loading,
            "no hub yet — the dock read must wait like the usage read"
        );

        d.phase = super::Phase::Connected;
        d.handle_cmd(super::UiCommand::RefreshQuota, 0);
        assert!(
            d.quota_dock_loading,
            "a quota refresh must also kick the dock line read"
        );
    }

    /// The idle-session dock poll (QUOTA_DOCK_POLL_MS): a tick past the
    /// cadence kicks the read once and advances the timer — the line used to
    /// move only at turn ends, so an idle session's quota sat frozen
    /// (user, 2026-11-06). Outside the hub-reachable phases the spawn no-ops
    /// but the cadence still advances (no hot-loop on reconnect).
    #[tokio::test]
    async fn the_dock_line_polls_itself_while_idle() {
        let mut d = driver();
        d.tick(super::QUOTA_DOCK_POLL_MS);
        assert!(
            !d.quota_dock_loading,
            "no hub yet — the poll must wait like every other dock read"
        );
        d.phase = super::Phase::Connected;
        d.tick(super::QUOTA_DOCK_POLL_MS * 2);
        assert!(
            d.quota_dock_loading,
            "an idle tick past the cadence must re-read the dock line"
        );
        // Back-to-back ticks inside the cadence window must not re-fire.
        d.quota_dock_loading = false;
        d.tick(super::QUOTA_DOCK_POLL_MS * 2 + 1);
        assert!(!d.quota_dock_loading, "the cadence gates repeated polls");
    }

    /// The status bar's version chip is the HUB's number, not the active
    /// tab's bridge (user, 2026-10-28: "the top-left is global"): bridges
    /// outlive a hub self-upgrade, so a tab-scoped version read 0.76.3
    /// after the hub had restarted onto 0.78.0, and swapped per tab. A
    /// successful read sets it, a failure keeps the resident number (the
    /// restart window answers nothing), and the System Status page's poll
    /// feeds the same slot.
    #[test]
    fn hub_version_chip_follows_reads_and_stays_put_on_failure() {
        let stats = |version: &str| {
            serde_json::from_value::<protocol::system_stats::SystemStatsResponse>(
                serde_json::json!({
                    "collectedAt": 1,
                    "host": { "hostname": "hub-host" },
                    "uptimeS": 2,
                    "cpu": { "cores": 8, "loadAvg": [0.0, 0.0, 0.0] },
                    "memory": { "totalBytes": 1 },
                    "storage": {},
                    "battery": { "present": false },
                    "power": { "sleepHolders": [] },
                    "network": { "addresses": [] },
                    "processes": { "hub": { "pid": 1, "rssBytes": 1 }, "bridges": [] },
                    "hub": { "version": version, "uptimeS": 9, "instances": 1 }
                }),
            )
            .unwrap()
        };
        let mut d = driver();
        assert_eq!(d.hub_version, None, "hidden until the first read lands");
        d.on_hub_version(Ok(stats("0.76.3")));
        assert_eq!(d.hub_version.as_deref(), Some("0.76.3"));
        // The reconnect cycle after a self-upgrade re-reads the new hub.
        d.on_hub_version(Ok(stats("0.78.0")));
        assert_eq!(d.hub_version.as_deref(), Some("0.78.0"));
        d.on_hub_version(Err(HubApiError {
            message: "hub restarting".to_string(),
            status: None,
            network: true,
            instance_dead: false,
        }));
        assert_eq!(
            d.hub_version.as_deref(),
            Some("0.78.0"),
            "a failed read keeps the resident number"
        );
        d.on_system_stats(Ok(stats("0.79.0")));
        assert_eq!(
            d.hub_version.as_deref(),
            Some("0.79.0"),
            "the System Status poll refreshes the chip too"
        );
    }

    #[tokio::test]
    async fn change_detail_lifecycle_guards_stale_answers_and_refreshes_on_apply() {
        use super::{
            ChangeDetailStatus, ChangeDetailView, RewindPreviewState, UiCommand, WireRequest,
        };
        use serde_json::json;

        let mut d = driver();
        let tab = d.open_tab("inst-a".to_string(), Some("sess_1".to_string()), "/w".to_string());
        {
            let t = d.tab_mut(tab).unwrap();
            t.core.conn_open = true;
            t.core.active_session_id = Some("sess_1".to_string());
        }
        let target = protocol::chat::TurnRef {
            row_id: 12,
            entity_id: "u_1".to_string(),
        };
        let stale = protocol::chat::TurnRef {
            row_id: 99,
            entity_id: "u_old".to_string(),
        };

        // Seed the modal in Loading state as OpenChangeDetail does.
        d.tab_mut(tab).unwrap().change_detail_seq = 2;
        d.tab_mut(tab).unwrap().change_detail = Some(ChangeDetailView {
            session_id: "sess_1".to_string(),
            turn_ref: target.clone(),
            status: ChangeDetailStatus::Loading,
            summary: None,
            files: Vec::new(),
            preview: RewindPreviewState::Idle,
            applying: false,
        });
        let fp_loading = d.fingerprint();

        // A stale answer for another turn OR an older generation of the same
        // turn is ignored.
        d.handle_loop_event(
            LoopEvent::ChangeDetailResult {
                tab,
                seq: 2,
                session_id: "sess_1".to_string(),
                turn_ref: stale,
                result: Ok(json!({ "files": 9, "items": [] })),
            },
            100,
        );
        d.handle_loop_event(
            LoopEvent::ChangeDetailResult {
                tab,
                seq: 1,
                session_id: "sess_1".to_string(),
                turn_ref: target.clone(),
                result: Err("old generation error".to_string()),
            },
            105,
        );
        assert_eq!(
            d.tab(tab).unwrap().change_detail.as_ref().unwrap().status,
            ChangeDetailStatus::Loading
        );

        // The matching file_changes answer moves the modal to Ready.
        d.handle_loop_event(
            LoopEvent::ChangeDetailResult {
                tab,
                seq: 2,
                session_id: "sess_1".to_string(),
                turn_ref: target.clone(),
                result: Ok(json!({
                    "files": 1,
                    "additions": 5,
                    "deletions": 2,
                    "items": [{
                        "path": "src/app.rs",
                        "additions": 5,
                        "deletions": 2,
                        "writeCount": 1,
                        "toolNames": ["Edit"],
                        "patches": [{ "lines": ["-old", "+new"] }]
                    }]
                })),
            },
            110,
        );
        let detail = d.tab(tab).unwrap().change_detail.as_ref().unwrap();
        assert_eq!(detail.status, ChangeDetailStatus::Ready);
        assert_eq!(detail.files.len(), 1);
        assert_ne!(d.fingerprint(), fp_loading);

        // Preview lands with one safe file.
        d.handle_loop_event(
            LoopEvent::RewindPreviewResult {
                tab,
                seq: 2,
                session_id: "sess_1".to_string(),
                turn_ref: target.clone(),
                result: Ok(json!({
                    "canApply": true,
                    "safeFiles": [{ "path": "src/app.rs", "action": "restore", "operationCount": 1 }],
                    "unsafeFiles": [],
                    "ignoredFiles": []
                })),
            },
            120,
        );
        assert!(matches!(
            d.tab(tab).unwrap().change_detail.as_ref().unwrap().preview,
            RewindPreviewState::Ready(ref p) if p.can_apply && p.safe_files.len() == 1
        ));

        // While applying, CloseChangeDetail is ignored.
        d.tab_mut(tab).unwrap().change_detail.as_mut().unwrap().applying = true;
        d.handle_cmd(UiCommand::CloseChangeDetail, 125);
        assert!(d.tab(tab).unwrap().change_detail.is_some());

        // A rejected apply unlocks applying and raises an error toast.
        d.handle_loop_event(
            LoopEvent::RewindApplyResult {
                tab,
                seq: 2,
                session_id: "sess_1".to_string(),
                turn_ref: target.clone(),
                result: Ok(json!({ "ack": { "status": "rejected", "message": "busy" } })),
            },
            130,
        );
        assert!(!d.tab(tab).unwrap().change_detail.as_ref().unwrap().applying);
        assert_eq!(
            d.toast.current().map(|t| t.level),
            Some(protocol::toast::ToastLevel::Error)
        );

        // An accepted apply closes the modal, raises an info toast, and queues
        // a TurnSummaries refresh.
        d.tab_mut(tab).unwrap().change_detail.as_mut().unwrap().applying = true;
        d.handle_loop_event(
            LoopEvent::RewindApplyResult {
                tab,
                seq: 2,
                session_id: "sess_1".to_string(),
                turn_ref: target,
                result: Ok(json!({ "ack": { "status": "accepted" } })),
            },
            140,
        );
        assert!(d.tab(tab).unwrap().change_detail.is_none());
        assert_eq!(
            d.toast.current().map(|t| t.level),
            Some(protocol::toast::ToastLevel::Info)
        );
        let wire = d.tab_mut(tab).unwrap().core.take_wire();
        assert!(wire.iter().any(|w| matches!(
            w,
            WireRequest::TurnSummaries { session_id } if session_id == "sess_1"
        )));
    }

    /// Discovery never opens a tab on its own (2026-10-22 decision, dropping
    /// M1 parity with appStore's cold-start auto-attach): sessions on the
    /// hub — cold start, a remote create, anything — only repaint the
    /// sidebar; a tab needs an explicit gesture (+, sidebar row, history).
    /// Amended by req 2.6 (2026-11-18): the FIRST boot snapshot may attach
    /// the newest session once — covered by the cold-start test below; this
    /// one pins the steady state after that.
    #[test]
    fn discovery_never_opens_a_tab() {
        let mut d = driver();
        d.on_discovery(
            Ok(vec![instance(
                "inst-a",
                Some("/w/a"),
                vec![session("s_latest", Some(9_000))],
            )]),
            0,
        );
        assert!(d.tabs.is_empty(), "no tab may be minted by a poll");
        assert!(
            d.discovery_note.is_none(),
            "a session exists — no landing note"
        );
        assert_eq!(
            d.instances.len(),
            1,
            "the row still lands in the sidebar list"
        );
    }

    /// Cold-start restore (req 2.6, amending the 2026-10-22 quiet rule): the
    /// FIRST snapshot with no tabs opens ONE tab on the most recently
    /// updated live session; later quiet cycles keep the explicit-gesture
    /// rule, and an already-open tab world never auto-attaches.
    #[tokio::test]
    async fn cold_start_attaches_the_newest_session_once() {
        let mut d = driver();
        d.cold_attach_done = false;
        d.on_discovery(
            Ok(vec![
                instance("inst-a", Some("/w/a"), vec![session("s_old", Some(1_000))]),
                instance("inst-b", Some("/w/b"), vec![session("s_new", Some(9_000))]),
            ]),
            0,
        );
        assert_eq!(d.tabs.len(), 1, "the boot snapshot attaches one tab");
        assert_eq!(d.tabs[0].target.as_deref(), Some("s_new"));
        assert_eq!(d.tabs[0].instance_id, "inst-b");

        // The attach is one-shot: closing it and polling again mints nothing.
        d.close_tab(d.tabs[0].id, 10);
        d.on_discovery(
            Ok(vec![
                instance("inst-a", Some("/w/a"), vec![session("s_old", Some(1_000))]),
                instance("inst-b", Some("/w/b"), vec![session("s_new", Some(9_500))]),
            ]),
            1_000,
        );
        assert!(d.tabs.is_empty(), "only the boot snapshot attaches");
    }

    /// The landing note (the TS picker's empty state): with no tab open and
    /// no session row anywhere, the status bar carries the hint — instance
    /// rows without sessions never mint a tab either. A session appearing
    /// anywhere replaces the hint with the row, and under the remote-open
    /// watch a mid-run arrival attaches to it as well.
    #[tokio::test]
    async fn sessionless_discovery_keeps_the_landing_note() {
        let mut d = driver();
        d.on_discovery(
            Ok(vec![
                instance("inst-a", Some("/w/a"), vec![]),
                instance("inst-b", Some("/w/b"), vec![]),
            ]),
            0,
        );
        assert!(d.tabs.is_empty());
        assert!(
            d.discovery_note.is_some(),
            "nothing to open — the hint shows"
        );

        d.on_discovery(
            Ok(vec![serve_instance(
                "inst-a",
                Some("/w/a"),
                vec![session("s_a", None)],
            )]),
            1_000,
        );
        assert_eq!(d.tabs.len(), 1, "the mid-run arrival attaches");
        assert_eq!(d.tabs[0].target.as_deref(), Some("s_a"));
        assert!(d.discovery_note.is_none(), "the row replaces the hint");
    }

    /// The third ladder's map fold (TS `new Map(conv.runs.map(...))`): a
    /// REPLACE keyed by run id, never a merge — a run that left the session
    /// must leave the map too, or its stale entry could pin a phantom
    /// session onto a later row.
    #[test]
    fn session_runs_map_replaces_not_merges() {
        use protocol::workflow::ConversationRunSummary;
        let summary = |run_id: &str| ConversationRunSummary {
            run_id: run_id.to_string(),
            tool_call_id: None,
            label: None,
            updated_at: None,
            status: "running".to_string(),
            stop_reason: None,
            resumed_from: None,
            superseded_by: None,
            failure_code: None,
            failure_message: None,
            resumable: false,
        };
        let first = fold_session_runs(&[summary("a"), summary("b")], "s1");
        assert_eq!(first.get("a").map(String::as_str), Some("s1"));
        assert_eq!(first.get("b").map(String::as_str), Some("s1"));
        let second = fold_session_runs(&[summary("b")], "s1");
        assert_eq!(
            second.len(),
            1,
            "a run that left the session must leave the map"
        );
    }

    // ---- quota read routing (ACP 2.16.0 `quota/status` vs REST fallback) ----

    struct QuotaWs {
        sent: std::sync::Mutex<Vec<serde_json::Value>>,
        events: tokio::sync::mpsc::Sender<protocol::ws::WsEvent>,
        capabilities: serde_json::Value,
        quota_result: Result<serde_json::Value, String>,
    }

    impl protocol::ws::WsStream for QuotaWs {
        fn send(&self, text: &str) {
            let Ok(frame) = serde_json::from_str::<serde_json::Value>(text) else {
                return;
            };
            self.sent.lock().unwrap().push(frame.clone());
            let Some(id) = frame.get("id").cloned() else {
                return;
            };
            let reply = match frame.get("method").and_then(serde_json::Value::as_str) {
                Some("initialize") => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": 2,
                        "info": { "name": "fake-bridge", "version": "0.122.0" },
                        "capabilities": self.capabilities,
                    },
                }),
                Some("quota/status") => match &self.quota_result {
                    Ok(result) => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result,
                    }),
                    Err(message) => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32603, "message": message },
                    }),
                },
                _ => return,
            };
            let _ = self.events.try_send(protocol::ws::WsEvent::Text(reply.to_string()));
        }

        fn close(&self) {}
    }

    struct QuotaWsFactory {
        capabilities: serde_json::Value,
        quota_result: Result<serde_json::Value, String>,
        current: std::sync::Mutex<Option<std::sync::Arc<QuotaWs>>>,
    }

    impl QuotaWsFactory {
        fn new(
            capabilities: serde_json::Value,
            quota_result: Result<serde_json::Value, String>,
        ) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                capabilities,
                quota_result,
                current: std::sync::Mutex::new(None),
            })
        }

        fn current(&self) -> std::sync::Arc<QuotaWs> {
            self.current.lock().unwrap().clone().expect("no fake ws created yet")
        }
    }

    impl protocol::ws::WsFactory for QuotaWsFactory {
        fn connect(
            &self,
            _url: &str,
            _bearer: &str,
        ) -> protocol::clock::BoxFuture<
            'static,
            Result<protocol::ws::WsConnect, String>,
        > {
            let (events_tx, events_rx) = tokio::sync::mpsc::channel(64);
            let ws = std::sync::Arc::new(QuotaWs {
                sent: std::sync::Mutex::new(Vec::new()),
                events: events_tx.clone(),
                capabilities: self.capabilities.clone(),
                quota_result: self.quota_result.clone(),
            });
            *self.current.lock().unwrap() = Some(std::sync::Arc::clone(&ws));
            let _ = events_tx.try_send(protocol::ws::WsEvent::Open);
            let stream: std::sync::Arc<dyn protocol::ws::WsStream> = ws;
            Box::pin(async move { Ok((stream, events_rx)) })
        }
    }

    fn driver_with_factory(
        factory: std::sync::Arc<dyn protocol::ws::WsFactory>,
    ) -> (
        super::Driver,
        tokio::sync::mpsc::UnboundedReceiver<LoopEvent>,
    ) {
        let (loop_tx, loop_rx) = unbounded_channel();
        let (_cmd_tx, cmd_rx) = unbounded_channel();
        let (ev_tx, _ev_rx) = unbounded_channel();
        let mut d = super::Driver::new(
            cmd_rx,
            ev_tx,
            factory,
            std::sync::Arc::new(protocol::clock::TokioClock),
            loop_tx,
        );
        d.cold_attach_done = true;
        (d, loop_rx)
    }

    /// Drive a tab through the fake connection handshake, handling every
    /// loop event in order (ConnHandle before ConnectResult).
    async fn connect_quota_tab(
        d: &mut super::Driver,
        loop_rx: &mut tokio::sync::mpsc::UnboundedReceiver<LoopEvent>,
    ) -> u64 {
        let tab = d.open_tab("i-quota".to_string(), Some("sess_1".to_string()), "/w".to_string());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ev = tokio::time::timeout(remaining, loop_rx.recv())
                .await
                .expect("handshake timed out")
                .expect("loop channel closed");
            let done = matches!(&ev, LoopEvent::ConnectResult { tab: t, result: Ok(_) } if *t == tab);
            d.handle_loop_event(ev, 0);
            if done {
                return tab;
            }
        }
    }

    async fn await_quota_usage(
        loop_rx: &mut tokio::sync::mpsc::UnboundedReceiver<LoopEvent>,
    ) -> LoopEvent {
        await_loop_event(loop_rx, |ev| matches!(ev, LoopEvent::QuotaUsage { .. }))
            .await
            .expect("quota usage read did not settle")
    }

    /// A loopback hub answering every request with the same JSON body and
    /// recording the paths it saw.
    async fn quota_http_server(
        body: serde_json::Value,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&paths);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let seen = std::sync::Arc::clone(&seen);
                let payload = body.to_string();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_string();
                    seen.lock().unwrap().push(path);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), paths, handle)
    }

    fn rest_quota_payload() -> serde_json::Value {
        serde_json::json!({
            "glm": { "kind": "success", "level": "pro", "items": [{ "key": "token_5h", "label": "5h", "usedPercent": 12.5 }] },
            "opencode": { "kind": "not_configured" },
        })
    }

    fn standard_quota_payload() -> serde_json::Value {
        serde_json::json!({
            "pools": [{
                "poolId": "glm",
                "label": "GLM Coding Plan",
                "description": "pro",
                "state": "available",
                "meters": [{
                    "meterId": "token_5h",
                    "label": "5h",
                    "usedPercent": 12.5,
                    "used": 125,
                    "limit": 1000,
                    "unit": "tokens",
                    "window": "PT5H",
                    "resetsAt": "2026-12-24T10:00:00.000Z",
                    "status": "ok",
                }],
            }],
            "_meta": { "zcode": { "usageStats": rest_quota_payload() } },
        })
    }

    /// An open ACP connection that declared `capabilities.quota` reads the
    /// standard `quota/status` on that socket; no REST quota request is made.
    #[tokio::test]
    async fn quota_read_uses_standard_quota_status_on_a_quota_capable_connection() {
        let factory = QuotaWsFactory::new(
            serde_json::json!({ "quota": {} }),
            Ok(standard_quota_payload()),
        );
        let (mut d, mut loop_rx) =
            driver_with_factory(std::sync::Arc::clone(&factory) as std::sync::Arc<dyn protocol::ws::WsFactory>);
        // Anything REST would fail on this unreachable hub — an Ok event
        // with pools can only have come from the ACP socket.
        d.hub_url = "http://127.0.0.1:1".to_string();
        d.token = "tok".to_string();
        d.phase = super::Phase::Connected;
        let tab = connect_quota_tab(&mut d, &mut loop_rx).await;
        assert!(d.tab(tab).unwrap().quota_capable);

        d.spawn_quota_usage();
        let ev = await_quota_usage(&mut loop_rx).await;
        d.handle_loop_event(ev, 4_242);

        assert!(!d.quota.quota_unavailable);
        assert_eq!(d.quota.usage_stats_at, Some(4_242));
        let pools = d.quota.pools.as_ref().expect("standard pools");
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].pool_id, "glm");
        assert_eq!(pools[0].meters[0].meter_id, "token_5h");
        // The answer's `_meta.zcode.usageStats` is the private form of the
        // same numbers: the standard lane does not read it.
        assert!(d.quota.usage.is_none());

        let sent = factory.current().sent.lock().unwrap().clone();
        let quota_frames: Vec<_> = sent
            .iter()
            .filter(|f| f.get("method").and_then(serde_json::Value::as_str) == Some("quota/status"))
            .collect();
        assert_eq!(quota_frames.len(), 1, "one quota/status request");
        assert_eq!(quota_frames[0].get("params"), Some(&serde_json::json!({})));
    }

    /// The standard snapshot is read ALONE: an answer without a `pools`
    /// array is no pools, and the `_meta.zcode.usageStats` beside it never
    /// stands in for them.
    #[tokio::test]
    async fn quota_status_without_pools_is_no_pools_not_the_meta_payload() {
        let factory = QuotaWsFactory::new(
            serde_json::json!({ "quota": {} }),
            Ok(serde_json::json!({
                "_meta": { "zcode": { "usageStats": rest_quota_payload() } },
            })),
        );
        let (mut d, mut loop_rx) =
            driver_with_factory(std::sync::Arc::clone(&factory) as std::sync::Arc<dyn protocol::ws::WsFactory>);
        let (hub_url, paths, server) = quota_http_server(rest_quota_payload()).await;
        d.hub_url = hub_url;
        d.token = "tok".to_string();
        d.phase = super::Phase::Connected;
        let _ = connect_quota_tab(&mut d, &mut loop_rx).await;

        d.spawn_quota_usage();
        let ev = await_quota_usage(&mut loop_rx).await;
        d.handle_loop_event(ev, 4_300);

        assert!(!d.quota.quota_unavailable);
        assert!(d.quota.pools.as_ref().is_some_and(Vec::is_empty));
        assert!(d.quota.usage.is_none());
        // Give any stray REST request a moment to land before asserting.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let paths = paths.lock().unwrap().clone();
        assert!(
            !paths.iter().any(|p| p == "/api/quota"),
            "a V2 connection never falls back to REST: {paths:?}"
        );
        server.abort();
    }

    /// With no open ACP connection the quota read stays on the hub REST
    /// `/api/quota` route.
    #[tokio::test]
    async fn quota_read_falls_back_to_rest_without_an_open_connection() {
        let (hub_url, paths, server) = quota_http_server(rest_quota_payload()).await;
        let (mut d, mut loop_rx) = driver_with_loop().await;
        d.hub_url = hub_url;
        d.token = "tok".to_string();
        d.phase = super::Phase::Connected;

        d.spawn_quota_usage();
        let ev = await_quota_usage(&mut loop_rx).await;
        d.handle_loop_event(ev, 5_000);

        assert!(!d.quota.quota_unavailable);
        assert!(d.quota.pools.is_none(), "REST carries no standard pools");
        assert_eq!(
            d.quota.usage.as_ref().and_then(|u| u.glm.level.as_deref()),
            Some("pro")
        );
        assert_eq!(d.quota.usage_stats_at, Some(5_000));
        let paths = paths.lock().unwrap().clone();
        assert!(
            paths.iter().any(|p| p == "/api/quota"),
            "the REST fallback read /api/quota: {paths:?}"
        );
        server.abort();
    }

    /// A connection that did not declare `capabilities.quota` is not asked
    /// `quota/status` — the read stays on REST.
    #[tokio::test]
    async fn quota_read_uses_rest_when_the_connection_did_not_declare_quota() {
        let factory = QuotaWsFactory::new(serde_json::json!({}), Ok(standard_quota_payload()));
        let (mut d, mut loop_rx) =
            driver_with_factory(std::sync::Arc::clone(&factory) as std::sync::Arc<dyn protocol::ws::WsFactory>);
        let (hub_url, paths, server) = quota_http_server(rest_quota_payload()).await;
        d.hub_url = hub_url;
        d.token = "tok".to_string();
        d.phase = super::Phase::Connected;
        let tab = connect_quota_tab(&mut d, &mut loop_rx).await;
        assert!(!d.tab(tab).unwrap().quota_capable);

        d.spawn_quota_usage();
        let ev = await_quota_usage(&mut loop_rx).await;
        d.handle_loop_event(ev, 6_000);
        assert!(d.quota.pools.is_none());
        assert!(d.quota.usage.is_some());
        let sent = factory.current().sent.lock().unwrap().clone();
        assert!(
            !sent
                .iter()
                .any(|f| f.get("method").and_then(serde_json::Value::as_str) == Some("quota/status")),
            "an undeclared connection is never asked quota/status"
        );
        assert!(paths.lock().unwrap().iter().any(|p| p == "/api/quota"));
        server.abort();
    }

    /// A failed `quota/status` lands in `quota_unavailable` and does NOT
    /// retry on the hub REST route.
    #[tokio::test]
    async fn failed_quota_status_marks_unavailable_without_a_rest_retry() {
        let factory = QuotaWsFactory::new(
            serde_json::json!({ "quota": {} }),
            Err("quota service exploded".to_string()),
        );
        let (mut d, mut loop_rx) =
            driver_with_factory(std::sync::Arc::clone(&factory) as std::sync::Arc<dyn protocol::ws::WsFactory>);
        let (hub_url, paths, server) = quota_http_server(rest_quota_payload()).await;
        d.hub_url = hub_url;
        d.token = "tok".to_string();
        d.phase = super::Phase::Connected;
        let _ = connect_quota_tab(&mut d, &mut loop_rx).await;

        d.spawn_quota_usage();
        let ev = await_quota_usage(&mut loop_rx).await;
        d.handle_loop_event(ev, 7_000);
        assert!(d.quota.quota_unavailable, "a failed quota/status is unavailable");
        assert!(d.quota.pools.is_none());
        assert!(d.quota.usage.is_none());
        // Give any stray REST request a moment to land before asserting.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let paths = paths.lock().unwrap().clone();
        assert!(
            !paths.iter().any(|p| p == "/api/quota"),
            "a V2 connection never falls back to REST: {paths:?}"
        );
        server.abort();
    }
}

#[cfg(test)]
mod remote_terminal_driver_tests {
    use super::{Driver, LoopEvent, PaneFact, Phase, RuntimeEvent, TerminalPaneError, UiCommand};
    use crate::terminal_panel::RemotePaneTap;
    use protocol::hub::{HubInstance, HubSessionInfo, InstanceOrigin};
    use protocol::ws::{WsEvent, WsStream};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

    /// A recording stand-in for the control socket: captures every frame
    /// the driver sends.
    struct RecordWire {
        sent: Mutex<Vec<serde_json::Value>>,
    }
    impl WsStream for RecordWire {
        fn send(&self, text: &str) {
            self.sent
                .lock()
                .unwrap()
                .push(serde_json::from_str(text).unwrap_or(serde_json::Value::Null));
        }
        fn close(&self) {}
    }

    fn session(session_id: &str) -> HubSessionInfo {
        HubSessionInfo {
            session_id: session_id.to_string(),
            title: None,
            updated_at: None,
            status: None,
            archived: None,
        }
    }

    fn instance(id: &str, workspace: &str, sessions: Vec<HubSessionInfo>) -> HubInstance {
        HubInstance {
            id: id.to_string(),
            port: Some(4900),
            pid: Some(42),
            started_at: Some(1),
            workspace: Some(workspace.to_string()),
            origin: InstanceOrigin::Serve,
            backend_kind: None,
            sessions,
            extra: Default::default(),
        }
    }

    /// A Connected driver with the control wire up and one advertised
    /// session (`s1` on instance `i1`, workspace `/w`).
    fn harness() -> (Driver, Arc<RecordWire>, UnboundedReceiver<RuntimeEvent>) {
        let (loop_tx, _loop_rx) = unbounded_channel();
        let (_cmd_tx, cmd_rx) = unbounded_channel();
        let (ev_tx, ev_rx) = unbounded_channel();
        let mut d = Driver::new(
            cmd_rx,
            ev_tx,
            Arc::new(protocol::ws::TungsteniteWsFactory),
            Arc::new(protocol::clock::TokioClock),
            loop_tx,
        );
        d.phase = Phase::Connected;
        d.hub_url = "http://127.0.0.1:9".to_string();
        d.instances.push(instance("i1", "/w", vec![session("s1")]));
        let wire = Arc::new(RecordWire {
            sent: Mutex::new(Vec::new()),
        });
        d.handle_loop_event(
            LoopEvent::TerminalControlUp {
                stream: wire.clone() as Arc<dyn WsStream>,
            },
            0,
        );
        (d, wire, ev_rx)
    }

    fn phone_frame(d: &mut Driver, body: serde_json::Value) {
        d.handle_loop_event(LoopEvent::TerminalWs(WsEvent::Text(body.to_string())), 0);
    }

    /// Terminal Mirror (2026-11-20): `panes` snapshot → inventory diff →
    /// busy markers through the tick → interrupt bytes → gone → the unknown
    /// error. One pane, one tab, both directions.
    #[tokio::test]
    async fn terminal_mirror_snapshot_inventory_interrupt_and_gone() {
        let (mut d, wire, _ev_rx) = harness();

        // The phone asks: an empty snapshot.
        phone_frame(&mut d, serde_json::json!({"v":1,"type":"panes"}));
        {
            let sent = wire.sent.lock().unwrap();
            let frame = sent.last().unwrap();
            assert_eq!(frame["type"], "panes");
            assert_eq!(frame["panes"].as_array().unwrap().len(), 0);
        }

        // The workbench reports a LOCAL pane (the tab holds s1, workspace /w).
        let tab = d.open_tab("i1".to_string(), Some("s1".to_string()), "/w".to_string());
        let (tap, sink) = RemotePaneTap::in_memory();
        d.handle_cmd(
            UiCommand::TerminalPaneInventory(vec![PaneFact {
                pane: 7,
                tab,
                remote_session: None,
                tap: tap.clone(),
            }]),
            0,
        );
        {
            let sent = wire.sent.lock().unwrap();
            let frame = sent.last().unwrap();
            assert_eq!(frame["type"], "pane");
            assert_eq!(frame["pane"]["paneId"], "p_7");
            assert_eq!(frame["pane"]["sessionId"], "s1");
            assert_eq!(frame["pane"]["cwd"], "/w");
            assert_eq!(frame["pane"]["busy"], "unknown");
        }

        // Busy markers parse through the settle tick: busy, then idle with
        // the exit (an interrupt's feedback rides on this transition).
        tap.feed_output_for_test(b"\x1b]642;npm test\x07");
        d.terminal_settle_tick(1_000);
        {
            let sent = wire.sent.lock().unwrap();
            let frame = sent.last().unwrap();
            assert_eq!(frame["pane"]["busy"], "busy");
            assert_eq!(frame["pane"]["command"], "npm test");
            assert_eq!(frame["pane"]["sinceMs"], 1_000);
        }
        tap.feed_output_for_test(b"\x1b]643;130\x07");
        d.terminal_settle_tick(2_000);
        {
            let sent = wire.sent.lock().unwrap();
            let frame = sent.last().unwrap();
            assert_eq!(frame["pane"]["busy"], "idle");
            assert_eq!(frame["pane"]["lastExit"], 130);
        }

        // The interrupt is the same byte a local Ctrl-C writes.
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"pane_interrupt","paneId":"p_7"}),
        );
        assert_eq!(&*sink.lock().unwrap(), b"\x03");

        // A pane missing from the next inventory is framed gone; the
        // follow-up interrupt on it errors.
        d.handle_cmd(UiCommand::TerminalPaneInventory(vec![]), 0);
        {
            let sent = wire.sent.lock().unwrap();
            assert_eq!(sent.last().unwrap()["pane"]["state"], "gone");
        }
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"pane_interrupt","paneId":"p_7"}),
        );
        {
            let sent = wire.sent.lock().unwrap();
            assert_eq!(sent.last().unwrap()["code"], "unknown_pane");
        }
    }

    /// A v1 remote turn's hook text carries the injection scaffolding — the
    /// mirror shows the command the user meant.
    #[tokio::test]
    async fn terminal_mirror_strips_v1_injection_from_command_text() {
        let (mut d, wire, _ev_rx) = harness();
        let tab = d.open_tab("i1".to_string(), Some("s1".to_string()), "/w".to_string());
        let (tap, _sink) = RemotePaneTap::in_memory();
        d.handle_cmd(
            UiCommand::TerminalPaneInventory(vec![PaneFact {
                pane: 8,
                tab,
                remote_session: None,
                tap: tap.clone(),
            }]),
            0,
        );
        tap.feed_output_for_test(b"\x1b]642;echo hi; printf '\\e]641;%s\\a' \"$?\"\x07");
        d.terminal_settle_tick(0);
        let sent = wire.sent.lock().unwrap();
        let frame = sent.last().unwrap();
        assert_eq!(frame["pane"]["command"], "echo hi");
    }

    /// The full happy path: open → spawn ask → bind → turn → marker →
    /// settle with audit + push (zero subscribers).
    #[tokio::test]
    async fn terminal_open_turn_settle_round_trip() {
        let (mut d, wire, mut ev_rx) = harness();

        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"s1"}),
        );
        let RuntimeEvent::TerminalSpawnPane {
            session_id,
            tab,
            cwd,
        } = ev_rx.try_recv().expect("a spawn ask")
        else {
            panic!("expected TerminalSpawnPane");
        };
        assert_eq!((session_id.as_str(), cwd.as_str()), ("s1", "/w"));
        assert!(d.tabs.iter().any(|t| t.id == tab && t.cwd == "/w"));
        // The open answer: state(opening) + events([]) — before the bind.
        {
            let sent = wire.sent.lock().unwrap();
            assert_eq!(sent[0]["type"], "state");
            assert_eq!(sent[0]["terminal"]["state"], "opening");
            assert_eq!(sent[1]["type"], "events");
        }

        // The workbench's answer carries the pane tap: ready + open event.
        let (tap, sink) = RemotePaneTap::in_memory();
        d.handle_cmd(
            UiCommand::TerminalPaneResult {
                session_id: "s1".to_string(),
                result: Ok(tap.clone()),
            },
            0,
        );
        {
            let sent = wire.sent.lock().unwrap();
            assert_eq!(sent[2]["type"], "events");
            assert_eq!(sent[2]["events"][0]["kind"], "open");
            assert_eq!(sent[3]["terminal"]["state"], "ready");
        }

        // The turn: input event + running state; the injected line lands in
        // the pane's PTY.
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"turn","sessionId":"s1","command":"echo hi"}),
        );
        {
            let sent = wire.sent.lock().unwrap();
            assert_eq!(sent[4]["events"][0]["kind"], "input");
            assert_eq!(sent[5]["terminal"]["turn"]["state"], "running");
            let written = sink.lock().unwrap().clone();
            assert_eq!(
                String::from_utf8_lossy(&written),
                "echo hi; printf '\\e]641;%s\\a' \"$?\"\r"
            );
        }

        // The shell answers: the pty ECHO of the injected line comes first
        // (carrying zsh highlight bytes), then the command's own output,
        // then the OSC 641 marker. The settle tick ships output/exit events
        // + audit + push (no subscribers) — and the echoed scaffolding must
        // NOT survive into the output tail.
        tap.feed_output_for_test(
            b"\x1b[32mecho hi; printf '\\e]641;%s\\a' \"$?\"\x1b[0m\r\n",
        );
        tap.feed_output_for_test(b"hi\r\n");
        tap.feed_output_for_test(b"\x1b]641;0\x07");
        d.tick(2_000);
        {
            let sent = wire.sent.lock().unwrap();
            let kinds: Vec<&str> = sent[6]["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["kind"].as_str().unwrap())
                .collect();
            assert_eq!(kinds, vec!["output", "exit"]);
            assert_eq!(sent[6]["events"][0]["text"], "hi");
            assert_eq!(sent[6]["events"][1]["exitCode"], 0);
            assert_eq!(sent[7]["terminal"]["turn"], serde_json::Value::Null);
            assert_eq!(sent[8]["type"], "audit");
            assert!(sent[8]["line"].as_str().unwrap().contains("echo hi"));
            assert_eq!(sent[9]["type"], "push");
            assert_eq!(sent[9]["title"], "Remote terminal");
        }

        // A second turn reuses the SAME pane (no new spawn ask).
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"turn","sessionId":"s1","command":"true"}),
        );
        assert!(ev_rx.try_recv().is_err(), "no second spawn ask");
    }

    /// A busy terminal refuses a second turn until the marker settles it.
    #[tokio::test]
    async fn terminal_turn_is_serial() {
        let (mut d, wire, _ev_rx) = harness();
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"s1"}),
        );
        let (tap, _sink) = RemotePaneTap::in_memory();
        d.handle_cmd(
            UiCommand::TerminalPaneResult {
                session_id: "s1".to_string(),
                result: Ok(tap),
            },
            0,
        );
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"turn","sessionId":"s1","command":"sleep 5"}),
        );
        let before = wire.sent.lock().unwrap().len();
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"turn","sessionId":"s1","command":"ls"}),
        );
        let sent = wire.sent.lock().unwrap();
        assert_eq!(sent.len(), before + 1);
        assert_eq!(sent[before]["code"], "busy");
    }

    /// An unadvertised session is refused without a tab or a spawn ask.
    #[tokio::test]
    async fn terminal_open_refuses_unknown_session() {
        let (mut d, wire, mut ev_rx) = harness();
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"nope"}),
        );
        let sent = wire.sent.lock().unwrap();
        assert_eq!(sent[0]["type"], "error");
        assert_eq!(sent[0]["code"], "unknown_session");
        drop(sent);
        assert!(ev_rx.try_recv().is_err());
    }

    /// The pane cap answers through the registry: error pane_full, state
    /// gone — and a later open may try again.
    #[tokio::test]
    async fn terminal_pane_cap_refusal() {
        let (mut d, wire, _ev_rx) = harness();
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"s1"}),
        );
        let before = wire.sent.lock().unwrap().len();
        d.handle_cmd(
            UiCommand::TerminalPaneResult {
                session_id: "s1".to_string(),
                result: Err(TerminalPaneError::Cap),
            },
            0,
        );
        let sent = wire.sent.lock().unwrap();
        assert_eq!(sent[before]["code"], "pane_full");
        assert_eq!(sent[before + 1]["terminal"]["state"], "gone");
    }

    /// Phone close: close event + gone state, and the workbench is asked to
    /// close the pane.
    #[tokio::test]
    async fn terminal_close_closes_the_pane() {
        let (mut d, wire, mut ev_rx) = harness();
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"s1"}),
        );
        let tab = match ev_rx.try_recv().unwrap() {
            RuntimeEvent::TerminalSpawnPane { tab, .. } => tab,
            _ => panic!("expected TerminalSpawnPane"),
        };
        let (tap, _sink) = RemotePaneTap::in_memory();
        d.handle_cmd(
            UiCommand::TerminalPaneResult {
                session_id: "s1".to_string(),
                result: Ok(tap),
            },
            0,
        );
        let before = wire.sent.lock().unwrap().len();
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"close","sessionId":"s1"}),
        );
        let sent = wire.sent.lock().unwrap();
        assert_eq!(sent[before]["events"][0]["kind"], "close");
        assert_eq!(sent[before + 1]["terminal"]["state"], "gone");
        drop(sent);
        match ev_rx.try_recv().unwrap() {
            RuntimeEvent::TerminalClosePane { tab: t } => assert_eq!(t, tab),
            _ => panic!("expected TerminalClosePane"),
        }
    }

    /// A pane whose reader hit EOF while its turn runs — the hidden-dock
    /// `exit` case: the settle tick (not the never-firing exit callback)
    /// settles the turn and asks for the pane's close.
    #[tokio::test]
    async fn terminal_dead_tap_settles_the_turn_and_closes_the_pane() {
        let (mut d, wire, mut ev_rx) = harness();
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"s1"}),
        );
        let tab = match ev_rx.try_recv().unwrap() {
            RuntimeEvent::TerminalSpawnPane { tab, .. } => tab,
            _ => panic!("expected TerminalSpawnPane"),
        };
        let (tap, _sink) = RemotePaneTap::in_memory();
        d.handle_cmd(
            UiCommand::TerminalPaneResult {
                session_id: "s1".to_string(),
                result: Ok(tap.clone()),
            },
            0,
        );
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"turn","sessionId":"s1","command":"exit"}),
        );
        // The shell dies before its OSC 641 marker: reader EOF only.
        tap.feed_eof_for_test();
        let before = wire.sent.lock().unwrap().len();
        d.tick(1_000);
        {
            let sent = wire.sent.lock().unwrap();
            let kinds: Vec<&str> = sent[before]["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["kind"].as_str().unwrap())
                .collect();
            assert_eq!(kinds, vec!["note", "close"]);
            assert_eq!(sent[before + 1]["terminal"]["state"], "gone");
        }
        assert!(!d.terminals.turn_running("s1"));
        match ev_rx.try_recv().unwrap() {
            RuntimeEvent::TerminalClosePane { tab: t } => assert_eq!(t, tab),
            _ => panic!("expected TerminalClosePane"),
        }
        // Idempotent: the next tick stays quiet.
        let quiet = wire.sent.lock().unwrap().len();
        d.tick(2_000);
        assert_eq!(wire.sent.lock().unwrap().len(), quiet);
    }

    /// The pane dying mid-turn settles the turn with a note.
    #[tokio::test]
    async fn terminal_pane_gone_settles_the_turn() {
        let (mut d, wire, _ev_rx) = harness();
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"s1"}),
        );
        let (tap, _sink) = RemotePaneTap::in_memory();
        d.handle_cmd(
            UiCommand::TerminalPaneResult {
                session_id: "s1".to_string(),
                result: Ok(tap.clone()),
            },
            0,
        );
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"turn","sessionId":"s1","command":"sleep 9"}),
        );
        let before = wire.sent.lock().unwrap().len();
        d.handle_cmd(
            UiCommand::TerminalPaneGone {
                session_id: "s1".to_string(),
            },
            0,
        );
        let sent = wire.sent.lock().unwrap();
        let kinds: Vec<&str> = sent[before]["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, vec!["note", "close"]);
        assert_eq!(sent[before + 1]["terminal"]["state"], "gone");
        assert!(!d.terminals.turn_running("s1"));
    }

    /// A control-link blip keeps the pane taps: the next open re-binds the
    /// SAME pane instead of asking for a spawn.
    #[tokio::test]
    async fn terminal_control_blip_rebinds_the_live_pane() {
        let (mut d, wire, mut ev_rx) = harness();
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"s1"}),
        );
        let (tap, _sink) = RemotePaneTap::in_memory();
        d.handle_cmd(
            UiCommand::TerminalPaneResult {
                session_id: "s1".to_string(),
                result: Ok(tap),
            },
            0,
        );
        while ev_rx.try_recv().is_ok() {}

        // The link dies and comes back (a fresh wire).
        d.handle_loop_event(LoopEvent::TerminalWs(WsEvent::Closed), 1_000);
        assert!(d.terminal_wire.is_none());
        let wire2 = Arc::new(RecordWire {
            sent: Mutex::new(Vec::new()),
        });
        d.handle_loop_event(
            LoopEvent::TerminalControlUp {
                stream: wire2.clone() as Arc<dyn WsStream>,
            },
            2_000,
        );

        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"s1"}),
        );
        assert!(
            ev_rx.try_recv().is_err(),
            "no spawn ask — the pane outlived the link"
        );
        let sent = wire2.sent.lock().unwrap();
        assert_eq!(sent[0]["terminal"]["state"], "ready", "re-bound at once");
        // Full replay: the first open, then the re-bind's open.
        assert_eq!(sent[1]["events"].as_array().unwrap().len(), 2);
        assert_eq!(sent[1]["events"][1]["kind"], "open");
        drop(sent);
        assert!(
            wire.sent.lock().unwrap().len() >= 4,
            "the old wire saw its frames too"
        );
    }

    /// A subscriber watching means no push on settle — the audit line still
    /// lands.
    #[tokio::test]
    async fn terminal_settle_pushes_only_when_unwatched() {
        let (mut d, wire, _ev_rx) = harness();
        phone_frame(&mut d, serde_json::json!({"v":1,"type":"subs","count":1}));
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"s1"}),
        );
        let (tap, _sink) = RemotePaneTap::in_memory();
        d.handle_cmd(
            UiCommand::TerminalPaneResult {
                session_id: "s1".to_string(),
                result: Ok(tap.clone()),
            },
            0,
        );
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"turn","sessionId":"s1","command":"date"}),
        );
        tap.feed_output_for_test(b"\x1b]641;0\x07");
        d.tick(10_000);
        let sent = wire.sent.lock().unwrap();
        let types: Vec<&str> = sent.iter().map(|f| f["type"].as_str().unwrap()).collect();
        assert!(types.contains(&"audit"));
        assert!(!types.contains(&"push"), "a watcher is connected — no push");
    }

    /// Interrupt writes the Ctrl-C byte to the bound pane; nothing else.
    #[tokio::test]
    async fn terminal_interrupt_writes_the_break_byte() {
        let (mut d, _wire, _ev_rx) = harness();
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"s1"}),
        );
        let (tap, sink) = RemotePaneTap::in_memory();
        d.handle_cmd(
            UiCommand::TerminalPaneResult {
                session_id: "s1".to_string(),
                result: Ok(tap),
            },
            0,
        );
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"interrupt","sessionId":"s1"}),
        );
        assert_eq!(sink.lock().unwrap().as_slice(), &[0x03]);
    }

    /// Interrupt during a RUNNING turn also writes a standalone marker
    /// line: an interactive zsh abandons the rest of the interrupted line
    /// (marker included), so without the extra line the turn would never
    /// settle and every later turn would answer `busy`.
    #[tokio::test]
    async fn terminal_interrupt_running_turn_adds_a_marker_line() {
        let (mut d, _wire, _ev_rx) = harness();
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"open","sessionId":"s1"}),
        );
        let (tap, sink) = RemotePaneTap::in_memory();
        d.handle_cmd(
            UiCommand::TerminalPaneResult {
                session_id: "s1".to_string(),
                result: Ok(tap),
            },
            0,
        );
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"turn","sessionId":"s1","command":"sleep 100"}),
        );
        phone_frame(
            &mut d,
            serde_json::json!({"v":1,"type":"interrupt","sessionId":"s1"}),
        );
        let marker = crate::remote_terminal::MARKER_PRINTF;
        let expected = format!("sleep 100; {marker}\r\x03{marker}\r");
        assert_eq!(String::from_utf8_lossy(&sink.lock().unwrap()), expected);
    }
}
