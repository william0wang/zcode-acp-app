//! The workbench window view (requirements §6): connection status bar
//! (bridge version + running-session count on the left, the hub's quota
//! dock line on the right), the left dock (ADR-0009's dock-style
//! window — a rail of panel toggles with the sessions / configuration panels
//! docked beside the chat area, resizable against it), one session's
//! streaming chat over `MessageScroller` + `TextView`, and the composer.
//! The tab strip is the multi-tab seam: it renders the single active session
//! for now; M2's one-connection-per-tab tabs slot into the same place.
//!
//! Basic desktop shortcuts (requirements §4): Enter sends (the composer's
//! `submit_on_enter`), ⌘K focuses the sessions panel's search field, ⌘1..9
//! select the tab strip's nth session tab.
//!
//! Interaction semantics follow `src/chat/ChatView.tsx`:
//! - identity cache — every markdown part owns ONE `TextViewState` entity,
//!   keyed by message id + part index; unchanged parts are never re-parsed,
//!   and the streaming tail updates through `push_str` (append-only deltas)
//!   so the incremental parse and stream fade behave like the TS convert
//!   cache (`convertCache`, ChatView.tsx:72).
//! - auto-scroll — the scroller follows its tail (`FollowMode::Tail`) and
//!   offers the jump-to-latest button: the ChatView stick-to-bottom +
//!   jump-button pair (ChatView.tsx:999,1097).
//! - composer — Enter sends, Shift+Enter breaks a line; a prompt typed while
//!   a turn is running lands in the pending queue (SessionCore semantics)
//!   and flushes itself when the turn settles.
//! - attachments — image picks (file dialog), pastes, and drops ride the
//!   ADR 0007 pipeline (`protocol::image`, the `src/lib/image.ts` port):
//!   downsample/re-encode off the main thread, capped at MAX_IMAGES, then
//!   out with the prompt as ACP image blocks (ChatView.tsx `addFiles`).
//!   A dropped NON-image file or directory never bounces — its path lands
//!   in the composer as a reference the prompt sends as text.

use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, img, px, relative, AnyElement, App, ClipboardEntry, ClipboardItem, Context, Entity,
    ExternalPaths, ImageFormat, MouseButton, PathPromptOptions, SharedString, Subscription, Window,
};
use gpui_kit::component;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::diff::{Diff, DiffHunkSeparator, DiffMode, DiffState};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::text::{TextView, TextViewMotion, TextViewState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    h_resizable, resizable_panel, v_resizable, ActiveTheme as _, Disableable as _, Icon, IconName,
    ResizableState, Selectable as _, Sizable as _,
};
use gpui_kit::TestSupportExt as _;
use gpui_kit::{assets::IconName as KitIconName, base::TextSelection, *};
use protocol::chat::{AttachmentDraft, ChatMessage, ChatPart, ChatRole};
use protocol::hub::{EngineProbe, EngineProbeStatus};
use protocol::image::{
    decode_attachment_bytes, prepare_image, sniff_mime, PrepareError, MAX_IMAGES,
};
use protocol::rewind::ChangeFile;
use protocol::session::RewindKind;
use rust_i18n::t;

use crate::approval_card::{
    render_approval_card, render_notice_banner, render_toast_strip, ApprovalCard,
};
use crate::change_detail_dialog::HunkDiffs;
use crate::diff_view::{blocks_of, hunk_blocks_of, parse_block, split_row_count, DiffBlock};
use crate::file_browser::{
    absolute_dir, is_loopback_hub, render_file_viewer, render_files_header, render_files_panel,
    FilesPanelCtx, SessionFileDrag,
};
use crate::git_diff::{GitCommit, GitDiffError, GitDiffSource};
use crate::i18n::{fill, fmt_relative, now_ms, parse_iso_ms, t_count};
use crate::models_page::ModelsForm;
use crate::quota_page::SpendStage;
use crate::runtime::{
    FsBrowseView, HistoryRow, HistorySelected, NewSessionView, Phase, ProtocolRuntime,
    RuntimeEvent, SessionRow, TabPhase, TabSummary, TabView, TerminalPaneError, UiCommand,
    PaneFact,
    WorkbenchSnapshot,
};
use crate::local_hub_form::LocalHubForm;
use crate::server_form::ServerForm;
use crate::terminal_panel;
use gpui_terminal::TerminalView;
use crate::ui_prefs::ui_text;
use crate::ui_tokens::diff_trunc_bg;
use crate::workflows_page::{WorkflowAmendForm, WorkflowMetaForm, WorkflowStartForm};
use crate::zconfig_pages::ZConfigForm;

/// An engine chip's one line under a picker (server ADR-0040): a warning
/// says what the engine wants, and the version rides along when the probe
/// read one. Empty for the default engine — it needs nothing from the user.
fn engine_detail(engine: &EngineProbe) -> String {
    if protocol::engines::is_default_engine(Some(&engine.kind)) {
        return String::new();
    }
    let warning = (engine.probe.status == EngineProbeStatus::Warning)
        .then(|| t!("engines.statusWarning").into_owned());
    [
        warning,
        engine.probe.message.clone(),
        engine.probe.version.clone(),
    ]
    .into_iter()
    .flatten()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ")
}

/// Stream-reveal timing for streamed markdown chunks (the Claude-style fade
/// TextView ships; numbers from the gpui-component defaults).
const STREAM_FADE_MS: u64 = 280;
const STREAM_FADE_STAGGER_MS: u64 = 10;

/// The left rail's fixed width — the drawer anchors flush against its right
/// edge (taffy's border-box default makes `w(px(40))` the full 40px).
const RAIL_WIDTH: f32 = 40.;
/// The overlay drawer's fixed width: wide enough for the settings entries
/// and the quota rows, narrow enough that the chat beside it stays
/// usable at typical window sizes.
const DRAWER_WIDTH: f32 = 380.;

// The `Quit` action (⌘Q / the app menu's Quit item) — `Workbench::on_quit_action`
// closes the window with it, no confirmation. `FocusSessionSearch` is ⌘K;
// `SelectTab1..9` are ⌘1..⌘9 (requirements §4's basic desktop shortcuts).
// `StopTurn` is Esc — `session/cancel` on the running turn (ChatView's
// Cancel, at keyboard distance; a pending approval card answers Esc first
// inside `on_stop_turn`). No bare-key actions: a context-less enter/digit
// binding races the composer's own key handling (Enter-to-send broke that
// way, 2026-11-19).
gpui_kit::actions!(
    workbench,
    [
        QuitApp,
        FocusSessionSearch,
        StopTurn,
        ToggleTerminal,
        ShowAbout,
        ShowPreferences,
        ReopenClosedTab,
        EditCopy,
        EditPaste,
        TerminalPaneNext,
        TerminalPanePrev,
        RelaunchApp,
        SelectTab1,
        SelectTab2,
        SelectTab3,
        SelectTab4,
        SelectTab5,
        SelectTab6,
        SelectTab7,
        SelectTab8,
        SelectTab9
    ]
);

/// One tab's Remote Terminal binding (ADR-0011): which pane in the tab's
/// dock row pairs with the phone's command-line view, and the session it
/// answers to. The registry, the event log, and the pane taps live in the
/// driver; this only routes view-side facts (pane death, restart rebind)
/// back as UiCommands.
#[derive(Debug, Clone)]
struct RemotePaneBinding {
    pane: gpui::EntityId,
    session_id: String,
}

/// Pending destructive confirmation modal (delete project or delete session).
#[derive(Debug, Clone)]
enum ConfirmAction {
    DeleteSession {
        /// `Some(id)` = sidebar live session; `None` = history dialog row.
        instance_id: Option<String>,
        session_id: String,
        workspace_path: String,
        title: String,
    },
    DeleteProject {
        workspace_path: String,
    },
}

pub struct Workbench {
    pub(crate) runtime: ProtocolRuntime,
    pub(crate) snap: WorkbenchSnapshot,
    /// The active tab's session view (the M1 chat surface; the sidebar, tab
    /// strip, and approval cards render from `snap`).
    tab: Option<TabView>,
    scroller: Entity<MessageScrollerState>,
    /// Projection of `snap.messages` — one row per message, owning the
    /// `TextViewState` entities (the identity cache).
    rows: Vec<RowModel>,
    /// The session id the rows were built for; a switch rebuilds everything.
    rows_session: Option<String>,
    /// The composer textarea. Bound to the ACTIVE session: a tab switch
    /// parks the outgoing tab's draft in [`Self::tab_drafts`] and adopts
    /// the incoming one's, so text typed for one conversation can never
    /// ride into another (send targets the active tab).
    composer: Entity<TextareaState>,
    /// The composer's clear-on-send, applied during render (set_value is
    /// window-gated and the Enter subscription has no window).
    clear_composer: bool,
    /// A queued draft returned for editing (RuntimeEvent::ComposerPrefill —
    /// ChatView `editPending`): applied during render like clear_composer,
    /// then dropped. Text re-enters the composer; drafts re-stage with their
    /// decoded rasters so the strip shows the same thumbnails a paste would.
    composer_prefill: Option<protocol::chat::PromptDraft>,
    /// A dropped non-image file or directory, as path references waiting to
    /// append to the composer text — parked for the render pass because
    /// `set_value` needs a window (the composer_prefill route).
    composer_append: Option<String>,
    /// The inline edit-and-resend state (requirements 0.1, rewind spec):
    /// the row being edited, its rewind cursor id, and the textarea. None = no
    /// edit in flight. Resend dispatches `session/rewind` then a text prompt.
    edit_row: Option<(String, String, Entity<TextareaState>)>,
    /// The incoming tab's draft on a switch, adopted during render (the
    /// composer_prefill route: set_value needs a window).
    composer_restore: Option<(String, Vec<StagedImage>)>,
    /// Per-tab parked composer drafts (text + staged attachments), keyed by
    /// tab id — the storage behind the composer's active-session binding.
    tab_drafts: std::collections::HashMap<u64, (String, Vec<StagedImage>)>,
    /// Staged attachments waiting for the next send (ChatView `images`),
    /// capped at [`MAX_IMAGES`]. The ACTIVE tab's live set; a switch parks
    /// it into `tab_drafts`.
    staged: Vec<StagedImage>,
    /// Last attachment notice (limit / too large / unsupported) — the TS
    /// toast, at workbench density.
    notice: Option<String>,
    /// The inline approval card for the active session's pending ask
    /// (CONTEXT.md "Approval Card"), owning its interactive state; rebuilt
    /// when the request changes.
    card: Option<Entity<ApprovalCard>>,
    /// Whether the scroller's last row is the approval card.
    card_row: bool,
    /// The About modal (req 2.7) — the app menu's About target.
    about_open: bool,
    /// The last terminal-bell notice (req 2.9) — throttle only; the notice
    /// itself clears with the composer's other notices.
    bell_last_at: Option<u64>,
    /// The left dock (view-local layout, never wire state): the sessions
    /// panel's open/collapsed flag and the splitter's persisted sizes.
    dock_open: bool,
    dock_sizes: Entity<ResizableState>,
    /// Viewport width the dock states were last laid out against: a change
    /// resets both splitters (their stored PIXEL sizes belong to the OLD
    /// width and otherwise pin the chat past a narrowed window).
    last_viewport_w: Option<gpui::Pixels>,
    /// The settings overlay (ADR-0014 §1, view-local): `None` = closed. The
    /// full-width surface the old 380px settings drawer became — see
    /// `settings_overlay`.
    pub(crate) settings: Option<crate::settings_overlay::SettingsSection>,
    /// The last-visited overlay section: reopening lands here (acceptance
    /// scenario 1).
    pub(crate) settings_last: crate::settings_overlay::SettingsSection,
    /// The right quota drawer (view-local layout): the all-providers plan
    /// quota glance, floating above the surfaces below without reflowing
    /// them. The only drawer left — the settings half became the overlay.
    pub(crate) quota_drawer: bool,
    /// The right session panel: the active session's file browser and its
    /// background work. View-local like the left dock, with its own splitter.
    session_panel_open: bool,
    /// Which page the right session panel shows.
    session_panel_page: SessionPanelPage,
    /// Open background-task detail dialog (task key, e.g. `terminal:…`,
    /// `subagent:…`, `tool_call:…`). Stop and Dismiss live inside this dialog.
    background_detail: Option<String>,
    /// Expanded thought / tool-call parts inside the open subagent detail
    /// transcript, keyed by `(message_id, part_index)`.
    background_detail_expanded: std::collections::HashSet<(String, usize)>,
    /// Scroll state of the open background detail dialog's body. A fresh
    /// handle per open: offset 0 and max 0 read as "at the bottom", so a live
    /// task pins its tail from the first frame and a finished one stays at
    /// the top.
    background_detail_scroll: gpui::ScrollHandle,
    session_dock_sizes: Entity<ResizableState>,
    /// Per-tab embedded terminals (view-local, never wire state): each tab
    /// owns its own dock, spawned lazily on that tab's first open — the
    /// tab's session workspace is the shell's cwd — and kept alive across
    /// hide/show and tab switches. Closing the tab drops its dock, which
    /// kills the shell (`TerminalDock::drop`). The vec is the tab's pane
    /// row (split terminals): each pane is a full dock; the cap lives in
    /// terminal_panel (`MAX_TERMINAL_PANES`). Under test (cfg!(test)) the
    /// rail toggle never spawns (placeholder only) — `split_terminal`
    /// does, so pane logic stays testable.
    tab_terminals: std::collections::HashMap<u64, Vec<terminal_panel::TerminalDock>>,
    /// Tabs whose terminal dock is shown (`tab_terminals` keeps the shell
    /// alive while hidden — the flag only paints).
    tab_terminal_open: std::collections::HashSet<u64>,
    /// Remote Terminal pane bindings (ADR-0011): the one pane per tab that
    /// pairs with the phone's command-line view. View-local bookkeeping —
    /// the terminal registry and the pane taps live in the driver; this map
    /// only answers "which pane is remote" (× button, restart rebind, tab
    /// death) and routes spawn answers back as UiCommands.
    remote_panes: std::collections::HashMap<u64, RemotePaneBinding>,
    /// The chat ↔ terminal vertical split's sizes (shared: the panel height
    /// is a layout fact, not per-tab state).
    terminal_sizes: Entity<ResizableState>,
    /// The font ladder (TS `fontSize`): scales the reading text through the
    /// chat px pairs and every other UI role through the paint-time factor
    /// (`ui_prefs::ui_text` reads the published step).
    font_scale: crate::ui_prefs::FontScale,
    /// The session the open panel's listing was seeded FOR — a session
    /// switch under an open panel re-reads the new session's root instead of
    /// leaving the previous session's browse on screen.
    files_panel_session: Option<String>,
    /// The Git page's retained diff component state. `DiffState` owns fold,
    /// selection, scroll and mode; the app only installs parsed files.
    git_diff: Entity<DiffState>,
    _git_diff_sub: Subscription,
    /// The workspace path the current git patch was read for (`None` = no
    /// workspace, or not read yet). A workspace switch under the open page
    /// triggers a re-read.
    git_diff_workspace: Option<String>,
    git_diff_loading: bool,
    git_diff_error: Option<GitDiffError>,
    /// Bumped per read so a stale background result cannot overwrite a
    /// newer workspace's patch.
    git_diff_seq: u64,
    /// Which git slice the page shows: uncommitted, staged, unstaged, or
    /// one commit.
    git_source: GitDiffSource,
    /// Recent commits for the source selector, loaded with each read.
    git_commits: Vec<GitCommit>,
    /// Soft-wrap long diff lines. On by default: the right panel is narrow
    /// and horizontal scrolling hides most of a line.
    git_wrap: bool,
    /// Ignore whitespace-only changes in the Git page (`git diff -w`). On by
    /// default: pure reindentation is noise in a review pass.
    git_ignore_whitespace: bool,
    /// The Git page expanded over the whole workbench (view-local; the same
    /// retained `DiffState` is reused so folds, scroll and mode carry over).
    git_expanded: bool,
    /// The sessions panel's search field — the ⌘K target (TS SessionList's
    /// "Search sessions": title or workspace base name, substring).
    session_search: Entity<InputState>,
    /// The new-session chooser's known-projects filter (TS ProjectCreateDialog):
    /// matches the workspace path case-insensitively (the name is its last
    /// segment, so a name hit is a path hit).
    new_session_filter: Entity<InputState>,
    _ns_filter_sub: Subscription,
    /// The history panel's project-layer filter (TS ProjectHistoryDialog).
    history_filter: Entity<InputState>,
    _history_filter_sub: Subscription,
    _search_sub: Subscription,
    /// The Models config page's add/edit form (TS ModelForm local state):
    /// `None` = closed. Rendered INSTEAD of the page while open (the TS
    /// ConfigFormSheet replaces the section page outright).
    pub(crate) models_form: Option<ModelsForm>,
    /// Keeps the form inputs' change subscriptions alive.
    pub(crate) models_form_subs: Vec<Subscription>,
    /// The Models page's provider endpoint form (base URL / API type / key):
    /// `None` = closed. Separate from `models_form` — the two edit different
    /// files and never open together.
    pub(crate) provider_form: Option<crate::models_page::ProviderFormState>,
    pub(crate) provider_form_subs: Vec<Subscription>,
    /// The provider edit form's armed delete (the form contract's two-tap
    /// footer control), keyed by provider id.
    pub(crate) provider_delete_confirm: Option<String>,
    /// The open ZCode-config section form (batch I: MCP / hook / agent);
    /// `None` = closed. Rendered instead of the section page while open,
    /// like `models_form`.
    pub(crate) zconfig_form: Option<ZConfigForm>,
    /// Keeps the config form inputs' change subscriptions alive.
    pub(crate) zconfig_form_subs: Vec<Subscription>,
    /// The Workflows page's start sheet (batch J); `None` = closed.
    /// Rendered instead of the page while open, like `zconfig_form`.
    pub(crate) workflow_start_form: Option<WorkflowStartForm>,
    /// The run-settings amendment sheet (batch J); `None` = closed.
    pub(crate) workflow_amend_form: Option<WorkflowAmendForm>,
    /// The meta edit sheet (batch M, TS `MetaSheet`); `None` = closed.
    pub(crate) workflow_meta_form: Option<WorkflowMetaForm>,
    /// Keeps whichever workflow form's input subscriptions alive.
    pub(crate) workflow_form_subs: Vec<Subscription>,
    /// The WorkflowGate sheet (batch J) — view-local overlay.
    pub(crate) workflow_gate_sheet: bool,
    /// The detail page's script fold (batch M, TS `scriptOpen`): view-local,
    /// reset when the open workflow changes.
    pub(crate) workflow_script_open: bool,
    /// The detail page's armed delete confirm (batch M, TS `confirmDelete`).
    pub(crate) workflow_delete_confirm: bool,
    /// The detail page the script fold + delete confirm belong to (scope +
    /// name + instance): a workflow switch or close resets both.
    workflow_detail_key: Option<String>,
    /// The run page's open raw-payload toggles (batch L, TS `EventRow`'s
    /// `open` + `RawData`): the expanded raw keys, scoped to the open run —
    /// a run switch clears them (the TS key={runId} remount).
    pub(crate) workflow_raw_open: std::collections::HashSet<String>,
    /// Phase-card folds on the run page, keyed by slice index (TS
    /// `phaseOpen[i] ?? i === headSlice`: absent = only the head open).
    pub(crate) workflow_phase_open: std::collections::HashMap<usize, bool>,
    /// Expanded step rows on the run page, keyed by node key.
    pub(crate) workflow_step_open: std::collections::HashSet<String>,
    /// The run id the toggles belong to.
    workflow_raw_run: Option<String>,
    /// The Hooks page's expanded event (view-local fold, TS `open`).
    pub(crate) hooks_open_event: Option<String>,
    /// The Backups page's armed restore confirm (TS `confirm`): the
    /// (file, path) the second gesture would restore.
    pub(crate) backup_confirm: Option<(String, String)>,
    /// The Agents page's armed delete: the name whose delete has been pressed
    /// once. Deleting loses the prompt body with no undo from the app, so it
    /// takes the same two-gesture confirm as a backup restore.
    pub(crate) agent_delete_confirm: Option<String>,
    /// The Skills page's armed delete: the skill path whose delete has been
    /// pressed once — the directory removal has no undo either.
    pub(crate) skill_delete_confirm: Option<String>,
    /// The Hooks edit form's armed delete: the row key (`event/m/h`) whose
    /// delete has been pressed once — the remove write is fingerprint-guarded
    /// but still undoless from the app.
    pub(crate) hook_delete_confirm: Option<String>,
    /// The MCP page's armed delete: the server name whose delete has been
    /// pressed once — the config entry is gone with no undo.
    pub(crate) mcp_delete_confirm: Option<String>,
    /// The Models page's armed delete: `providerId/modelId` of the row whose
    /// delete has been pressed once.
    pub(crate) model_delete_confirm: Option<String>,
    /// The settings forms' armed discard (the form contract: leaving a dirty
    /// form asks). The first back/Esc on a dirty form arms it, the second
    /// closes; typing stands it back down.
    pub(crate) settings_form_confirm_discard: bool,
    /// The servers panel's armed remove (TS two-click delete): the profile
    /// id and when the 3s confirm window opened.
    pub(crate) server_remove_armed: Option<(String, std::time::Instant)>,
    /// The file viewer's markdown source toggle (TS FileViewer: preview by
    /// default, one toggle to source) — keyed by the viewed path so a new
    /// file always starts in preview.
    pub(crate) file_md_source: Option<(String, bool)>,
    /// The App Update page's armed install confirm (TS `confirm` useState):
    /// page-local, dropped when the page closes.
    pub(crate) update_confirm: bool,
    /// The quota page's spend gesture (TS `confirm` useState): which window,
    /// and whether the below-threshold warning has been answered. Lives only
    /// inside the page — a page closed under an open gesture drops it so a
    /// reopen starts clean.
    pub(crate) quota_confirm: Option<SpendStage>,
    /// The message row whose copy button just fired (the TS ActionBar's
    /// copied checkmark, E4): cleared by a short timer.
    copied_row: Option<String>,
    /// The code block whose copy check is showing (req 0.2) — keyed by a
    /// hash of the block's code, held for the same beat as `copied_row`.
    copied_code: Option<u64>,
    /// The plan/todo strip's manual fold (E3, ChatScreen PlanPanel's
    /// `<details>`): collapsed by default, reset on a session switch like
    /// the TS remount.
    plan_open: bool,
    /// The settled thought cards expanded past the preview cap (batch U),
    /// keyed by (row id, part index). The list's ScrollableMask owns the
    /// wheel while it can move, so a nested inner scroller is unreliable —
    /// a settled card clips at the cap instead and this flag lifts the cap.
    thought_full: std::collections::HashSet<(String, usize)>,
    /// Manual fold verdicts for adjacent tool-call RUNS, keyed by (row id,
    /// index of the run's first part). Absent = never toggled: collapsed,
    /// live runs included — the summary header's running glyph + label carry
    /// the progress. A present entry is the user's permanent verdict (the
    /// ThoughtCard rule, minus the auto phase).
    tool_run_open: std::collections::HashMap<(String, usize), bool>,
    /// The files panel's dotfile toggle (F1, TS FileBrowser `showHidden`):
    /// view-local like the TS component state — the entries always arrive
    /// whole from the driver, filtered here.
    files_show_hidden: bool,
    /// The rename sheet (G1, TS SessionList's action sheet → rename mode):
    /// the sidebar row it was opened for, `(instance_id, session_id)`.
    /// `None` = closed. View-local — the wire call travels a UiCommand.
    rename_target: Option<(String, String)>,
    /// The sheet's prefill (the TS `draftTitle = title ?? ""`), applied
    /// during render — `set_value` is window-gated and the menu's click
    /// closure has no window.
    rename_prefill: Option<String>,
    /// The rename sheet's single-line draft.
    rename_input: Entity<InputState>,
    _rename_sub: Subscription,
    /// Pending destructive confirmation modal (delete project or delete session).
    confirm_action: Option<ConfirmAction>,
    /// History dialog's Active / Archived filter toggle (view-local, resets
    /// whenever leaving a project or closing the history dialog).
    history_archived_only: bool,
    history_selected_workspace: Option<String>,
    /// Open change-detail modal's turn handle (for resetting per-file folds
    /// when a different turn is opened), one-shot auto-expand guard, plus the
    /// expanded file paths.
    change_detail_turn: Option<protocol::chat::TurnRef>,
    change_detail_auto_expanded: bool,
    expanded_change_files: std::collections::HashSet<String>,
    /// The open change-detail dialog's recorded hunks, per file: one rendered
    /// block per hunk with its retained diff component state (mode, folds and
    /// selection live in the component). Built at the snapshot sync point,
    /// never per frame; `change_diff_src` is what they were built from, so
    /// an unchanged dialog keeps its states.
    change_diffs: Vec<HunkDiffs>,
    change_diff_src: Vec<ChangeFile>,
    /// The composer's "/" completion menu (batch K, ChatView.tsx `Composer`):
    /// view-local highlight + Escape memory. The token and matches derive
    /// from the LIVE composer text at paint time; these fields only carry
    /// what keystrokes cannot recompute.
    slash_highlight: usize,
    /// The token the highlight belongs to — a change resets it (the TS
    /// `useEffect([token])`).
    slash_token: Option<String>,
    /// The Escape'd token: the menu stays closed until the query changes.
    slash_dismissed: Option<String>,
    /// A completion committed without a window at hand (the PressEnter
    /// subscription); applied during render like `clear_composer`.
    pending_slash_insert: Option<PendingSlashInsert>,
    /// Keeps the "/" menu's keystroke interceptor alive.
    _slash_key_sub: Subscription,
    /// The settings overlay's search palette (ADR-0014 §4): open flag,
    /// the reused input entity, and the highlighted result row. View-local.
    pub(crate) settings_search_open: bool,
    pub(crate) settings_search_input: Option<Entity<gpui_kit::component::input::InputState>>,
    pub(crate) settings_search_selected: usize,
    /// A search navigation's row highlight: (anchor, expires-at epoch-ms) —
    /// rings the mounted row ~2s without stealing focus, then expires on
    /// its own (upstream `SettingsSearchTarget`).
    pub(crate) settings_highlight: Option<(String, u64)>,
    /// Keeps the search palette's arrow-key interceptor alive.
    _settings_search_key_sub: Subscription,
    /// Keeps the terminal's keystroke interceptor alive (the shell gets keys
    /// BEFORE the app's action bindings while it owns the keyboard).
    _terminal_key_sub: Subscription,
    /// The open image lightbox (batch K): click a message image (or the file
    /// viewer's preview) to enlarge; Esc / backdrop closes. View-local — the
    /// raster is already in memory.
    lightbox: Option<Lightbox>,
    _composer_sub: Subscription,
}

/// One committed slash completion waiting for a render-pass `set_value`
/// (window-gated; the PressEnter subscription has no window).
struct PendingSlashInsert {
    text: String,
    /// lsp-style (line, character) the caret parks at — right after the
    /// inserted "/name " (the TS rAF caret park).
    position: (u32, u32),
}

/// The enlarged image overlay's payload.
struct Lightbox {
    src: Arc<gpui::Image>,
    /// Where the raster came from (a message echo or a file preview).
    caption: Option<String>,
}

/// The composer's "/" menu key events (ChatView onKeyDownCapture's set).
#[derive(Clone, Copy, PartialEq, Eq)]
enum SlashKey {
    Up,
    Down,
    Commit,
    Dismiss,
}

/// One completion menu row (req 0.7): a slash command or a filesystem
/// mention entry — the label paints, `insert` replaces the token (trailing
/// space included), `dir` marks a mention directory (Folder glyph, keeps
/// drilling with a trailing slash).
#[derive(Clone)]
struct CompleteItem {
    label: String,
    insert: String,
    desc: Option<String>,
    dir: bool,
}

/// Everything the "/" (and "@", req 0.7) menu paints or acts on, derived
/// from the LIVE composer text (value + caret) — recomputed on every
/// keystroke and every render, so no cached token can go stale.
struct SlashMenuState {
    /// The token under the caret, "/" or "@" included (e.g. "/td",
    /// "@/src/rea").
    token: String,
    /// The token's byte range in the composer text.
    start: usize,
    end: usize,
    /// Matching entries: bridge-ordered commands, or dirs-first fs entries.
    matches: Vec<CompleteItem>,
    /// False when Escape dismissed this exact query.
    open: bool,
    highlight: usize,
}

/// One staged attachment: the wire draft plus the decoded raster gpui
/// renders as the thumbnail (kept so renders never re-decode base64).
#[derive(Clone)]
struct StagedImage {
    draft: AttachmentDraft,
    render: Option<Arc<gpui::Image>>,
}

/// A raw input on its way into the pipeline (ChatView `File`): bytes plus a
/// mime when the source carried one (clipboard format, extension map).
struct StageInput {
    bytes: Vec<u8>,
    mime: String,
}

// ---------------------------------------------------------------------------
// Row projection
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum PartView {
    /// Assistant text or thought, rendered as markdown and owned by its own
    /// state entity; `last_text` drives push_str-vs-set_text. A thought also
    /// carries its ThoughtCard fold state: `None` = auto (open while it is
    /// the turn's live tail, collapsed once the answer starts — the TS
    /// card's streaming rule), `Some(_)` = the user's last manual toggle,
    /// which defers permanently.
    Markdown {
        state: Entity<TextViewState>,
        last_text: String,
        thought: bool,
        fold: Option<bool>,
        /// The thought body's scroll state (persisted per part so the
        /// streaming bottom-pin can read the LAST frame's extent).
        scroll: gpui::ScrollHandle,
    },
    /// User text — plain, never markdown-parsed (pasted code must not be
    /// reinterpreted as formatting).
    Plain { text: String },
    /// Compact tool-call row for workbench density: status glyph, name, and
    /// the head of the detail line. `detail` is the FULL body behind the
    /// expand (E2 — ChatView.tsx `<details>` ToolCard); `fold_kind` marks a
    /// replay harness fold (`context-handoff` / `tool-transcript`), whose
    /// summary row stays clean (label only; a handoff shows the localized
    /// label, not the wire title); `expanded` is the manual fold state,
    /// collapsed by default like the TS `<details>`. `diffs` holds the
    /// precomputed unified rows of the ACP diff blocks (TS ToolCard's
    /// ReactDiffViewer), computed at the snapshot sync point so a frame
    /// never pays for the LCS.
    ToolCall {
        label: SharedString,
        status: String,
        detail_head: String,
        detail: String,
        fold_kind: Option<String>,
        /// ACP tool kind (execute/edit/read/search/fetch/…) — the per-kind
        /// icon pick for the summary row (req 2.2).
        kind: Option<String>,
        /// Pretty-printed `rawInput`, shown as the body while the call is in
        /// flight with no output yet (a sub-agent dispatch carries only its
        /// prompt until completion).
        raw_input: String,
        /// The arguments as they stream (V2 `partialInput`): the body while
        /// the call is live and has neither output nor `rawInput` yet.
        partial_input: String,
        expanded: bool,
        /// The ACP source blocks — the sync point's cheap change key for
        /// recomputing `diffs`.
        diff_src: Vec<protocol::acp::AcpDiffContent>,
        diffs: Vec<DiffBlock>,
        /// One retained diff component state per block: mode (unified/split),
        /// folds, selection and scroll survive content refreshes and repaints.
        diff_states: Vec<Entity<DiffState>>,
    },
    /// A context compaction row (V2 `compaction_update`): a divider naming
    /// the outcome, a spinner while it runs. A replayed compaction carries
    /// its summary behind the label (`expanded` is the manual fold); the
    /// live completion reports the outcome alone.
    Compaction {
        status: String,
        summary: Option<String>,
        error: Option<String>,
        expanded: bool,
    },
    /// Prompt-attachment echo: the raster decoded once from the part's data
    /// URL. SVG (and anything gpui cannot rasterize) stays on the stub.
    Image { src: Arc<gpui::Image> },
    /// Attachment echo placeholder for unrasterizable payloads (SVG).
    ImageStub,
}

#[derive(Clone)]
struct RowModel {
    id: String,
    role: ChatRole,
    collapsed: bool,
    parts: Vec<PartView>,
    /// Replay-only rewind handle (bridge spec §4.3); None on live echoes and
    /// local optimistic bubbles — presence is the addressable gate.
    mid: Option<String>,
    /// V2 `_zcode_turn_summary` file-change counts on a user bubble.
    file_changes: Option<protocol::chat::TurnFileChanges>,
    /// V2 `_zcode/rewind/*` target handle for this turn's file changes.
    turn_ref: Option<protocol::chat::TurnRef>,
}

/// Per-render message-action context (requirements 0.1): the rewind gates
/// (connection capability + the tail's addressable mids) and which row is
/// mid-edit. Latest-only is the wire contract — the UI never offers an
/// action the bridge would refuse.
#[derive(Clone, Default)]
struct RowActions {
    session_id: Option<String>,
    /// The held rewind cursor (`cursorId`, anchored `messageId`): edit on the
    /// latest user message and regenerate on the latest assistant row only
    /// while set.
    rewind_cursor: Option<(String, String)>,
    last_user_id: Option<String>,
    last_assistant_id: Option<String>,
    editing: Option<String>,
}

/// Stable key for one code block's copy-check state (req 0.2): a hash of
/// the block's code. Two identical blocks sharing a key just share the
/// checkmark beat.
fn code_key(code: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    code.hash(&mut h);
    h.finish()
}

/// The per-code-block copy affordance (req 0.2 — the TS Markdown `pre`
/// override): a small ghost button rendered into the block's actions slot,
/// writing the block's source to the platform clipboard with the same
/// check-mark beat as the row copy.
fn code_copy_actions(
    wb: &WeakEntity<Workbench>,
) -> impl Fn(&gpui_kit::base::text::CodeBlock, &mut Window, &mut App) -> Button
       + Send
       + Sync
       + 'static {
    let wb = wb.clone();
    move |block, _window, cx| {
        let code = block.code();
        let key = code_key(&code);
        let copied = wb
            .upgrade()
            .is_some_and(|w| w.read(cx).copied_code == Some(key));
        Button::new(SharedString::from(format!("code-copy-{key:x}")))
            .ghost()
            .xsmall()
            .icon(if copied {
                KitIconName::Check
            } else {
                KitIconName::Copy
            })
            .tooltip(t!("chat.copyCode"))
            .on_click({
                let wb = wb.clone();
                let code = code.to_string();
                move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(code.clone()));
                    if let Some(wb) = wb.upgrade() {
                        wb.update(cx, |wb, cx| wb.mark_code_copied(key, cx));
                    }
                }
            })
    }
}

/// The chat markdown TextView wired with the code-block copy actions.
fn chat_markdown_view(
    state: &Entity<TextViewState>,
    wb: &WeakEntity<Workbench>,
) -> TextView {
    TextView::new(state).code_block_actions(code_copy_actions(wb))
}

fn stream_motion() -> TextViewMotion {
    TextViewMotion::default()
        .with_stream_fade(Duration::from_millis(STREAM_FADE_MS))
        .with_stream_fade_stagger(Duration::from_millis(STREAM_FADE_STAGGER_MS))
}

fn new_markdown_part(text: &str, thought: bool, cx: &mut Context<Workbench>) -> PartView {
    let state = cx.new(|cx| {
        let mut state = TextViewState::markdown(text, cx);
        state.set_motion(stream_motion());
        state
    });
    PartView::Markdown {
        state,
        last_text: text.to_string(),
        thought,
        fold: None,
        scroll: gpui::ScrollHandle::new(),
    }
}

/// One retained diff component state for a tool-card block. The block's rows
/// are rendered by gpui-component's `Diff`; the state owns mode, folds,
/// selection and scroll. `context_lines(None)` keeps the whole supplied file
/// visible (the block already carries the full old/new contents).
fn new_diff_state(block: &DiffBlock, cx: &mut Context<Workbench>) -> Entity<DiffState> {
    let files = parse_block(block);
    let state = cx.new(|cx| DiffState::new(files, cx).with_context_lines(None));
    cx.observe(&state, |_, _, cx| cx.notify()).detach();
    state
}

/// Brings the change-detail dialog's hunk diffs in line with its files: one
/// block and one retained component state per recorded hunk, rebuilt only
/// when the files differ from what the states were built from.
fn sync_change_diffs(
    diffs: &mut Vec<HunkDiffs>,
    src: &mut Vec<ChangeFile>,
    files: &[ChangeFile],
    cx: &mut Context<Workbench>,
) {
    if src.as_slice() == files {
        return;
    }
    *diffs = files
        .iter()
        .map(|file| {
            hunk_blocks_of(file)
                .into_iter()
                .map(|block| {
                    let state = new_diff_state(&block, cx);
                    (block, state)
                })
                .collect()
        })
        .collect();
    *src = files.to_vec();
}

fn new_part_view(part: &ChatPart, role: ChatRole, cx: &mut Context<Workbench>) -> PartView {
    match part {
        ChatPart::Text { text } => match role {
            ChatRole::User => PartView::Plain { text: text.clone() },
            ChatRole::Assistant => new_markdown_part(text, false, cx),
        },
        ChatPart::Thought { text } => new_markdown_part(text, true, cx),
        ChatPart::Image { image } => match protocol::image::parse_data_url(image)
            .as_ref()
            .and_then(render_image_of)
        {
            Some(src) => PartView::Image { src },
            None => PartView::ImageStub,
        },
        ChatPart::ToolCall(tc) => {
            let diffs = blocks_of(tc.diffs.as_deref().unwrap_or(&[]));
            let diff_states = diffs
                .iter()
                .map(|block| new_diff_state(block, cx))
                .collect();
            PartView::ToolCall {
                label: tc.tool_name.clone().into(),
                status: tc.status.clone(),
                detail_head: tool_detail_head(&tc.detail),
                detail: tc.detail.clone(),
                fold_kind: tc.fold_kind.clone(),
                kind: tc.kind.clone(),
                raw_input: tc.raw_input.clone().unwrap_or_default(),
                partial_input: tc.partial_input.clone().unwrap_or_default(),
                expanded: false,
                diff_src: tc.diffs.clone().unwrap_or_default(),
                diffs,
                diff_states,
            }
        }
        ChatPart::Compaction(c) => PartView::Compaction {
            status: c.status.clone(),
            summary: c.summary.clone(),
            error: c.error.clone(),
            expanded: false,
        },
    }
}

/// First non-empty line of a tool detail, capped for density.
fn tool_detail_head(detail: &str) -> String {
    let line = detail.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut out: String = line.chars().take(160).collect();
    if line.chars().count() > 160 {
        out.push('…');
    }
    out
}

/// The card summary's display name, forced onto ONE line: the wire title is
/// the raw command and a heredoc/`&&` chain carries real newlines — rendered
/// as-is it turns the summary into a multi-line wall. Whitespace runs collapse
/// to single spaces and the result is capped for measure cost; the row's
/// `truncate` handles the remaining width.
fn tool_display_name(tool_name: &str) -> String {
    let mut out = String::with_capacity(tool_name.len().min(240));
    let mut pending_space = false;
    for ch in tool_name.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
        if out.chars().count() >= 240 {
            out.push('…');
            break;
        }
    }
    out
}

/// The name shown in the aggregated tool-run summary: raw backend tool name
/// when present, else the segment before the first colon ("Bash: npm test" →
/// "Bash") — the TS `toolNameOf`, so a group reads like its rows.
fn tool_short_name(label: &str) -> String {
    let head = label.split(':').next().unwrap_or(label).trim();
    let name = if head.is_empty() { label.trim() } else { head };
    tool_display_name(name)
}

/// Cap on one card diff block's height: past this the `Diff` list scrolls
/// itself, so it keeps virtualizing rows instead of painting its whole file.
const TOOL_DIFF_MAX_HEIGHT: f32 = 240.;

/// One ACP diff block rendered by gpui-component's `Diff`: path header with
/// the split toggle, the capped-sides notice, then the component's rows
/// (line numbers, syntax highlight, selection and copy come from the
/// component). The card sizes the component to its row count because `Diff`
/// is a virtualized list and needs a bounded height.
fn render_diff_block(
    block: &DiffBlock,
    state: &Entity<DiffState>,
    row_id: &str,
    part_index: usize,
    block_index: usize,
    split: bool,
    wb: &WeakEntity<Workbench>,
    theme: &component::Theme,
) -> gpui::Div {
    let mut card = div()
        .min_w_0()
        .my(px(6.))
        .mx_2()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .overflow_hidden();
    // Header: the path with the split toggle at its right end.
    {
        let wb_toggle = wb.clone();
        let state_toggle = state.clone();
        card = card.child(
            div()
                .id(SharedString::from(format!(
                    "tool-diff-path-{row_id}-{part_index}-{block_index}"
                )))
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .py(px(3.))
                .bg(theme.title_bar)
                .border_b_1()
                .border_color(theme.border)
                .text_color(theme.muted_foreground)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(block.path.clone()),
                )
                .child(
                    Button::new(SharedString::from(format!(
                        "tool-diff-split-{row_id}-{part_index}-{block_index}"
                    )))
                    .ghost()
                    .xsmall()
                    .icon(KitIconName::SquareSplitHorizontal)
                    .tooltip(t!("chat.splitView"))
                    .when(split, |b| b.selected(true))
                    .toggled(split)
                    .on_click(move |_, _, cx| {
                        let next = if split { DiffMode::Unified } else { DiffMode::Split };
                        state_toggle.update(cx, |state, cx| state.set_mode(next, cx));
                        if let Some(wb) = wb_toggle.upgrade() {
                            wb.update(cx, |_, cx| cx.notify());
                        }
                    }),
                )
                .test_support(),
        );
    }
    if block.truncated {
        card = card.child(
            div()
                .id(SharedString::from(format!(
                    "tool-diff-trunc-{row_id}-{part_index}-{block_index}"
                )))
                .px_2()
                .py(px(3.))
                .bg(diff_trunc_bg())
                .text_color(theme.warning_foreground)
                .child(t!("chat.diffTruncated").to_string())
                .test_support(),
        );
    }
    // `Diff` is a virtualized list: give it the height of the rows it shows
    // (unified rows = supplied lines; split rows pair each changed run), capped
    // so the list keeps virtualizing inside the card's own scroll window.
    let rows = if split {
        split_row_count(&block.lines)
    } else {
        block.lines.len()
    };
    card = card.child(sized_diff(state, rows, TOOL_DIFF_MAX_HEIGHT, theme));
    card
}

/// The kit `Diff` for one retained state, sized to the rows it shows: the
/// component is a virtualized list and needs a bounded height, so past
/// `max_height` it scrolls itself instead of painting every row. Row metrics
/// mirror the component's `render_diff`: row height = mono size × 1.6, hunk
/// separator = 0.25rem, both off the theme rem.
pub(crate) fn sized_diff(
    state: &Entity<DiffState>,
    rows: usize,
    max_height: f32,
    theme: &component::Theme,
) -> Diff {
    let row_height = f32::from(theme.mono_font_size) * 1.6;
    let hunk_sep = f32::from(theme.font_size) * 0.25;
    let height = if rows == 0 {
        // Notice row for a block with no textual rows (empty/metadata-only).
        48.0
    } else {
        (row_height * rows as f32 + hunk_sep).min(max_height)
    };
    Diff::new(state)
        .w_full()
        .h(px(height))
        .header_visible(false)
        .line_number(true)
        .syntax_highlight(true)
        .hunk_separator(DiffHunkSeparator::Simple)
        .border_0()
}

/// TUI parity (martty stats dock, ChatScreen.tsx `fmtTokens`): `128000` ->
/// `128K`, `1500000` -> `1.5M`.
fn fmt_tokens(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    let (unit, suffix) = if n < 1_000_000 {
        (1_000u64, "K")
    } else {
        (1_000_000u64, "M")
    };
    let scaled = n as f64 / unit as f64;
    if scaled >= 100.0 {
        format!("{}{}", scaled.round(), suffix)
    } else {
        format!("{scaled:.1}{suffix}")
    }
}

/// Context gauge percent (ChatScreen.tsx `fmtContext`'s head), clamped at
/// 100; a zero window reads as full.
fn context_pct(used: u64, size: u64) -> f64 {
    if size == 0 {
        100.0
    } else {
        ((used as f64 / size as f64) * 100.0).min(100.0)
    }
}

/// Context gauge as the TUI prints it (ChatScreen.tsx `fmtContext`) —
/// `17.5%/1.0M`, a one-decimal percent of the model window, clamped at 100.
/// The composer stat composes its own enriched variant from [`context_pct`],
/// so this spelling has no caller — kept only for the clamp's TS parity test.
#[cfg(test)]
fn fmt_context(used: u64, size: u64) -> String {
    format!("{:.1}%/{}", context_pct(used, size), fmt_tokens(size))
}

/// The session row's status dot (the TS ActivityBadge ladder minus the
/// text-only finished chip): awaiting > running > idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActivityDot {
    Awaiting,
    Running,
    Idle,
}

/// SessionList.tsx:29-87: the broadcast activity entry wins; discovery's
/// REST `running` status is the heartbeat fallback (ADR-0005) ONLY for rows
/// that have no activity entry at all — a known-idle entry must not be
/// overridden by a stale REST flag.
pub(crate) fn activity_dot(sess: &SessionRow) -> ActivityDot {
    if sess.awaiting {
        ActivityDot::Awaiting
    } else if sess.running || (sess.rest_running && !sess.activity_known) {
        ActivityDot::Running
    } else {
        ActivityDot::Idle
    }
}

/// The just-finished chip's 60s window (TS `FINISHED_WINDOW_MS`).
pub(crate) fn finished_fresh(sess: &SessionRow, now: u64) -> bool {
    sess.finished_at
        .is_some_and(|at| now < at.saturating_add(60_000))
}

/// A config-option value as a MATCH key: the provider spelling normalized
/// (`account:<family>-<plan>` → `builtin:<family>-<plan>`, the same fold
/// [`protocol::config_decode::match_provider_id`] applies to the desktop's
/// own pickers), the model part untouched. The bridge builds the option
/// values from config.json (`builtin:…`) while the runtime may push a
/// mid-turn currentValue in the registry's `account:…` spelling — legal
/// wire data, just a different dialect of the same provider. Display-side
/// matching normalizes so the chip label and the menu checkmark survive
/// the push; the wire value itself stays as sent.
fn config_value_match_key(value: &str) -> String {
    match value.rfind('\\') {
        // Backslash spelling: providerId\modelId — model ids never carry `\`.
        Some(sep) => format!(
            "{}\\{}",
            protocol::config_decode::match_provider_id(Some(&value[..sep])),
            &value[sep + 1..],
        ),
        // Legacy bare modelId (and the custom:/… spelling) compares as-is.
        None => value.to_string(),
    }
}

/// One config option's picker data, shared by the composer's chip and the
/// session panel's row: the current value's display name (exact choice name,
/// else the provider-normalized choice name, else the bare model id — the
/// raw `providerId\modelId` pair is never a name; TS SessionPanel's
/// `bareModelIdFromConfigValue` fallback), `—` when unset; plus the menu
/// choices as `(value, name, active)` under the same matching.
fn config_option_view(opt: &protocol::acp::ConfigOption) -> (String, Vec<(String, String, bool)>) {
    let current_key = opt.current_value.as_deref().map(config_value_match_key);
    let current = opt
        .current_value
        .as_deref()
        .map(|v| {
            opt.options
                .as_ref()
                .and_then(|choices| {
                    choices
                        .iter()
                        .find(|c| c.value == v)
                        .or_else(|| {
                            choices
                                .iter()
                                .find(|c| current_key.as_deref() == Some(config_value_match_key(&c.value).as_str()))
                        })
                })
                .map(|c| c.name.clone())
                .unwrap_or_else(|| protocol::bare_model_id_from_config_value(v))
        })
        .unwrap_or_else(|| "—".to_string());
    let choices = opt
        .options
        .iter()
        .flatten()
        .map(|c| {
            let active = Some(c.value.as_str()) == opt.current_value.as_deref()
                || current_key.as_deref() == Some(config_value_match_key(&c.value).as_str());
            (c.value.clone(), c.name.clone(), active)
        })
        .collect();
    (current, choices)
}

/// The picker menu: every choice with a check on the active row; picking a
/// non-active row dispatches `session/set_config_option`. The builder runs
/// on every open, so it clones per run.
fn config_option_menu(
    menu: PopupMenu,
    runtime: &ProtocolRuntime,
    config_id: &str,
    choices: &[(String, String, bool)],
) -> PopupMenu {
    let mut m = menu;
    for (value, name, active) in choices.iter().cloned() {
        let runtime = runtime.clone();
        let config_id = config_id.to_string();
        // `new` (clickable Item), NOT `label` (a disabled caption).
        m = m.item(
            PopupMenuItem::new(name)
                .checked(active)
                .on_click(move |_, _, _| {
                    if !active {
                        runtime.send(UiCommand::SetConfigOption {
                            config_id: config_id.clone(),
                            value: value.clone(),
                        })
                    }
                }),
        );
    }
    m
}

/// A row's concatenated plain text (user speech) — the task-notification
/// parser's input, like the TS `parts.map(...).join("")`.
fn row_plain_text(row: &RowModel) -> String {
    let mut out = String::new();
    for part in &row.parts {
        if let PartView::Plain { text } = part {
            out.push_str(text);
        }
    }
    out
}

/// The `<status>`/`<summary>` value inside a task-notification block (the TS
/// regex `[^<]*?` — content with a nested tag does not match; empty on
/// miss).
fn tag_value(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    text.find(&open)
        .and_then(|start| {
            let inner = &text[start + open.len()..];
            inner.find(&close).map(|end| &inner[..end])
        })
        .filter(|content| !content.contains('<'))
        .map(str::trim)
        .unwrap_or_default()
        .to_string()
}

/// Harness task lifecycle notices arrive as user-role XML blocks; they are
/// system plumbing, not user speech — rendered as a centered system chip
/// (ChatView.tsx `parseTaskNotification`). Only a message that is EXACTLY
/// one notification block qualifies (the `^…$` anchor).
fn parse_task_notification(text: &str) -> Option<(String, String)> {
    const OPEN: &str = "<task-notification>";
    const CLOSE: &str = "</task-notification>";
    let t = text.trim();
    let body = t.strip_prefix(OPEN)?;
    body.strip_suffix(CLOSE)?;
    Some((tag_value(t, "status"), tag_value(t, "summary")))
}

/// The row's trailing copy affordance (E4 — ChatView.tsx:437
/// `ActionBarPrimitive.Copy`): writes the row's source text to the platform
/// clipboard; the icon flips to a checkmark for a beat after the click (the
/// TS `data-copied` swap).
fn copy_button(row: &RowModel, text: String, copied: bool, wb: &WeakEntity<Workbench>) -> Button {
    let row_id = row.id.clone();
    Button::new(SharedString::from(format!("copy-{}", row.id)))
        .ghost()
        .xsmall()
        .icon(if copied {
            KitIconName::Check
        } else {
            KitIconName::Copy
        })
        .tooltip(t!("chat.copy"))
        .on_click({
            let wb = wb.clone();
            move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                if let Some(wb) = wb.upgrade() {
                    wb.update(cx, |wb, cx| wb.mark_copied(&row_id, cx));
                }
            }
        })
}

/// The chat row's right-click menu (the E4 copy affordance as a context
/// menu): the window's LIVE text selection first, then the row's message
/// source — the same text the trailing copy button writes. The selection is
/// captured at OPEN time, not click time: this framework clears the
/// selection during a left press (the menu item IS one), so a click-time
/// read would always come back empty.
fn chat_row_menu(
    text: String,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, window, cx| {
        let mut m = menu;
        let selection = TextSelection::has_selection(window, cx)
            .then(|| TextSelection::selected_text(window, cx))
            .filter(|s| !s.trim().is_empty());
        let has_text = !text.trim().is_empty();
        if let Some(selected) = selection {
            m = m.item(
                PopupMenuItem::new(t!("chat.copySelection").into_owned()).on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(selected.clone()));
                }),
            );
            if has_text {
                m = m.separator();
            }
        }
        if has_text {
            let text = text.clone();
            m = m.item(
                PopupMenuItem::new("Copy message text").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                }),
            );
        }
        m
    }
}

/// The edit-and-resend affordance (ACP 2.16.0 rewind): opens the inline
/// editor on the latest user message while its rewind cursor is held.
fn edit_button(
    row: &RowModel,
    cursor_id: &str,
    text: String,
    wb: &WeakEntity<Workbench>,
) -> Button {
    let row_id = row.id.clone();
    let cursor_id = cursor_id.to_string();
    Button::new(SharedString::from(format!("edit-{}", row.id)))
        .ghost()
        .xsmall()
        .icon(KitIconName::Pencil)
        .tooltip(t!("chat.editMessage"))
        .on_click({
            let wb = wb.clone();
            move |_, window, cx| {
                if let Some(wb) = wb.upgrade() {
                    wb.update(cx, |wb, cx| {
                        let area = cx.new(|cx| TextareaState::new(window, cx));
                        area.update(cx, |state, cx| state.set_value(&text, window, cx));
                        wb.edit_row = Some((row_id.clone(), cursor_id.clone(), area));
                        cx.notify();
                    });
                }
            }
        })
}

/// The regenerate affordance (ACP 2.16.0 rewind): `session/rewind` over the
/// held cursor, with the original user text as the replacement prompt.
fn regenerate_button(row: &RowModel, cursor_id: &str, wb: &WeakEntity<Workbench>) -> Button {
    let cursor_id = cursor_id.to_string();
    Button::new(SharedString::from(format!("regen-{}", row.id)))
        .ghost()
        .xsmall()
        .icon(KitIconName::RotateCcw)
        .tooltip(t!("chat.regenerate"))
        .on_click({
            let wb = wb.clone();
            move |_, _, cx| {
                if let Some(wb) = wb.upgrade() {
                    let runtime = wb.read(cx).runtime.clone();
                    runtime.send(UiCommand::RetryTurn {
                        cursor_id: cursor_id.clone(),
                    });
                }
            }
        })
}

/// The ADR-0012 rewind boundary chip: a centered system pill marking where
/// the discarded tail was cut — without it the missing history reads like a
/// glitch rather than an intentional rewind. Same shape as the
/// task-notification chip.
fn render_rewind_chip(kind: RewindKind, theme: &component::Theme) -> AnyElement {
    div()
        .id("rewind-boundary-chip")
        .test_support()
        .flex()
        .min_w_0()
        .justify_center()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .min_w_0()
                .max_w(relative(0.8))
                .px_2()
                .py_1()
                .rounded_full()
                .border_1()
                .border_color(theme.border)
                .bg(theme.title_bar)
                .text_size(ui_text(12.))
                .text_color(theme.muted_foreground)
                .child(
                    Icon::new(KitIconName::Undo)
                        .small()
                        .flex_none()
                        .text_color(theme.muted_foreground),
                )
                .child(match kind {
                    RewindKind::Edit => t!("chat.rewoundResent").into_owned(),
                    RewindKind::Retry => t!("chat.regenerated").into_owned(),
                }),
        )
        .into_any_element()
}

/// Lines of a compaction summary shown behind the divider label (the TS
/// card's `max-h-64` scroll window, as a clamp: an inner scroller here hands
/// the wheel to the list, see the thought card).
const COMPACTION_SUMMARY_LINES: usize = 24;

/// A context compaction in the transcript (V2 `compaction_update`): a
/// spinner row while it runs, a divider naming the outcome once it ended. A
/// replayed compaction carries its summary, folded out behind the label; the
/// live completion reports the outcome alone.
fn render_compaction_row(
    row_id: &str,
    part_index: usize,
    view: &PartView,
    wb: &WeakEntity<Workbench>,
    theme: &component::Theme,
) -> AnyElement {
    let PartView::Compaction {
        status,
        summary,
        error,
        expanded,
    } = view
    else {
        return div().into_any_element();
    };
    let id = SharedString::from(format!("compaction-{row_id}-{part_index}"));
    let muted = theme.muted_foreground;
    if status == "in_progress" {
        return div()
            .id(id)
            .test_support()
            .flex()
            .items_center()
            .justify_center()
            .gap_2()
            .py_1()
            .text_size(ui_text(12.))
            .text_color(muted)
            .child(Spinner::new().xsmall())
            .child(t!("chat.compacting").into_owned())
            .into_any_element();
    }
    let failed = status == "failed";
    let label: SharedString = match status.as_str() {
        "failed" => t!("chat.compactionFailed").into_owned().into(),
        "cancelled" => t!("chat.compactionCancelled").into_owned().into(),
        _ => t!("chat.compacted").into_owned().into(),
    };
    let label_color = if failed { theme.danger } else { muted };
    let rule = |theme: &component::Theme| div().flex_1().h_px().bg(theme.border);
    let mut line = div()
        .flex()
        .w_full()
        .items_center()
        .gap_3()
        .child(rule(theme));
    let open = *expanded && status == "completed" && summary.is_some();
    if status == "completed" && summary.is_some() {
        let open_now = open;
        let row_id_owned = row_id.to_owned();
        let wb = wb.clone();
        line = line.child(
            div()
                .id(id.clone())
                .test_support()
                .flex()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .on_click(move |_, _window, cx| {
                    if let Some(wb) = wb.upgrade() {
                        wb.update(cx, |wb, cx| {
                            wb.set_compaction_expanded(&row_id_owned, part_index, open_now, cx)
                        });
                    }
                })
                .child(
                    Icon::new(IconName::ChevronDown)
                        .small()
                        .flex_none()
                        .when(!open_now, |icon| {
                            icon.rotate(radians(-std::f32::consts::FRAC_PI_2))
                        })
                        .text_color(muted),
                )
                .child(
                    div()
                        .text_size(ui_text(12.))
                        .text_color(label_color)
                        .child(label.clone()),
                ),
        );
    } else {
        line = line.child(
            div()
                .id(id.clone())
                .test_support()
                .text_size(ui_text(12.))
                .text_color(label_color)
                .child(label.clone()),
        );
    }
    line = line.child(rule(theme));
    let mut column = div()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .py_1()
        .w_full();
    column = column.child(line);
    if let Some(error) = error.as_ref().filter(|_| failed) {
        column = column.child(
            div()
                .text_size(ui_text(12.))
                .text_color(theme.danger)
                .child(error.clone()),
        );
    }
    if open {
        let shown = summary
            .as_deref()
            .unwrap_or_default()
            .lines()
            .take(COMPACTION_SUMMARY_LINES)
            .collect::<Vec<_>>()
            .join("\n");
        let clipped = summary.as_deref().is_some_and(|s| s.lines().count() > COMPACTION_SUMMARY_LINES);
        let row_id_footer = row_id.to_owned();
        let wb_footer = wb.clone();
        column = column.child(
            div()
                .id(SharedString::from(format!(
                    "compaction-summary-{row_id}-{part_index}"
                )))
                .test_support()
                .flex()
                .flex_col()
                .w_full()
                .mt_1()
                .rounded_lg()
                .bg(theme.secondary)
                .overflow_hidden()
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .text_size(ui_text(12.))
                        .line_height(relative(1.5))
                        .text_color(muted)
                        .child(if clipped {
                            format!("{shown}\n…")
                        } else {
                            shown
                        }),
                )
                .child(render_collapse_footer(
                    SharedString::from(format!("compaction-collapse-{row_id}-{part_index}")),
                    theme,
                    move |_window, cx| {
                        if let Some(wb) = wb_footer.upgrade() {
                            wb.update(cx, |wb, cx| {
                                wb.set_compaction_expanded(&row_id_footer, part_index, true, cx)
                            });
                        }
                    },
                )),
        );
    }
    column.into_any_element()
}

/// A page of the right session panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionPanelPage {
    Files,
    /// The active workspace's uncommitted changes, rendered by
    /// gpui-component's `Diff` (unified / split, syntax highlighting,
    /// collapse and selection come with that component).
    Git,
    /// The session's background work (ACP V2): shells, subagents, workflow
    /// runs — the target of the status bar's "in background" count.
    Background,
}

impl SessionPanelPage {
    fn label(self) -> String {
        match self {
            Self::Files => t!("chat.panelFiles").into_owned(),
            Self::Git => t!("chat.panelGit").into_owned(),
            Self::Background => t!("chat.panelBackground").into_owned(),
        }
    }
}

/// Drag-and-drop payload of one tab (strip reorder): the dragged tab's id.
/// A newtype — not a bare `u64` — so the drop targets can name exactly this
/// drag (`on_drop::<TabDragId>`), never some other u64 payload.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TabDragId(u64);

/// The pill that follows the cursor while a tab drags (gpui renders the
/// constructor's entity under the pointer; see `on_drag`).
struct TabDragPreview(SharedString);

impl Render for TabDragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .font_family(theme.mono_font_family.clone())
            .text_size(ui_text(13.))
            .text_color(theme.foreground)
            .max_w(px(240.))
            .truncate()
            .child(self.0.clone())
    }
}

/// Updates a part view in place. Returns true when its rendered content
/// changed (drives the scroller remeasure). Part kinds never transition
/// within one slot (replay appends parts; it does not rewrite kinds).
fn sync_part_view(view: &mut PartView, part: &ChatPart, cx: &mut Context<Workbench>) -> bool {
    match (view, part) {
        (
            PartView::Markdown {
                state,
                last_text,
                thought,
                ..
            },
            ChatPart::Text { text } | ChatPart::Thought { text },
        ) => {
            let _ = thought;
            if text == last_text {
                return false;
            }
            state.update(cx, |state, cx| {
                if text.starts_with(last_text.as_str()) && !last_text.is_empty() {
                    // Append-only delta — the streaming path (push_str keeps
                    // the incremental parse and the stream fade).
                    state.push_str(&text[last_text.len()..], cx);
                } else {
                    // Rewrite (replay reconcile, thought revision): parse the
                    // full replacement.
                    state.set_text(text, cx);
                }
            });
            *last_text = text.clone();
            true
        }
        (PartView::Plain { text }, ChatPart::Text { text: new_text }) => {
            if text == new_text {
                return false;
            }
            *text = new_text.clone();
            true
        }
        (
            PartView::ToolCall {
                label,
                status,
                detail_head,
                detail,
                fold_kind,
                raw_input,
                partial_input,
                diff_src,
                diffs,
                diff_states,
                ..
            },
            ChatPart::ToolCall(tc),
        ) => {
            let head = tool_detail_head(&tc.detail);
            let new_diffs = tc.diffs.as_deref().unwrap_or(&[]);
            if *status == tc.status
                && *detail_head == head
                && label.as_ref() == tc.tool_name
                && *detail == tc.detail
                && *fold_kind == tc.fold_kind
                && *raw_input == tc.raw_input.as_deref().unwrap_or("")
                && *partial_input == tc.partial_input.as_deref().unwrap_or("")
                && diff_src.as_slice() == new_diffs
            {
                return false;
            }
            *label = tc.tool_name.clone().into();
            *status = tc.status.clone();
            *detail_head = head;
            *detail = tc.detail.clone();
            *fold_kind = tc.fold_kind.clone();
            *raw_input = tc.raw_input.clone().unwrap_or_default();
            *partial_input = tc.partial_input.clone().unwrap_or_default();
            // The LCS only re-runs when the source blocks changed (plain
            // Vec compare — no diffing to decide whether to diff). The
            // retained component states follow the new block list: existing
            // blocks refresh in place (mode survives), new ones get a state.
            *diff_src = new_diffs.to_vec();
            let next = blocks_of(new_diffs);
            for (ix, block) in next.iter().enumerate() {
                match (diffs.get(ix), diff_states.get(ix)) {
                    // Same block content: keep its mode, folds and selection.
                    (Some(old), Some(_)) if old == block => {}
                    (_, Some(state)) => {
                        let files = parse_block(block);
                        state.update(cx, |state, cx| state.set_files(files, cx));
                    }
                    (_, None) => diff_states.push(new_diff_state(block, cx)),
                }
            }
            diff_states.truncate(next.len());
            *diffs = next;
            true
        }
        (PartView::Compaction { status, summary, error, .. }, ChatPart::Compaction(c)) => {
            // The fold state survives: the lifecycle end rewrites the row in
            // place, so only the outcome fields take part in the check.
            if *status == c.status && *summary == c.summary && *error == c.error {
                return false;
            }
            *status = c.status.clone();
            *summary = c.summary.clone();
            *error = c.error.clone();
            true
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Workbench
// ---------------------------------------------------------------------------

/// Serializes the window-opening UI tests process-wide: the kit's headless
/// platform keeps process-global mouse state (and some tests also flip
/// process-global env/locale), so parallel test windows can steal each
/// other's pointer mid-click. Shared with zconfig_pages' `window_lock`.
#[cfg(test)]
pub(crate) fn window_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Workbench {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        runtime: ProtocolRuntime,
        initial: WorkbenchSnapshot,
    ) -> Self {
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 4)
                .placeholder("Message the agent — Enter to send, Shift+Enter for a newline")
                .submit_on_enter(true)
        });
        let composer_sub = cx.subscribe(&composer, |this, _emitter, event, cx| {
            match event {
                InputEvent::Change => {
                    // Every edit re-derives the @-mention listing need (the
                    // "/" menu itself is render-derived and needs nothing).
                    this.sync_mention_listing(cx);
                }
                InputEvent::PressEnter {
                    secondary: false,
                    shift: false,
                } => {
                    // An open "/" or "@" menu swallows Enter as a commit (the
                    // TS capture handler beats the composer submit); only a
                    // closed menu sends.
                    if this.slash_menu(cx).is_some_and(|m| m.open) {
                        this.stage_slash_select(cx);
                        return;
                    }
                    this.submit_composer(cx);
                }
                _ => {}
            }
        });
        // The "/" menu's keyboard half (ChatView onKeyDownCapture): arrows
        // navigate, Tab/Enter commit, Escape dismisses — observed BEFORE the
        // textarea's own bindings, and consumed so the caret never moves
        // behind the menu. App-global: the composer-focus check gates it.
        let slash_weak = cx.entity().downgrade();
        let slash_key_sub = cx.intercept_keystrokes(move |event, window, cx| {
            let Some(wb) = slash_weak.upgrade() else {
                return;
            };
            let focused = wb
                .read(cx)
                .composer
                .read(cx)
                .focus_handle(cx)
                .is_focused(window);
            if !focused {
                return;
            }
            // Read-side gate first: with no OPEN menu there is nothing to
            // intercept, and the keystroke must reach the textarea's own
            // bindings untouched (no entity writes during its dispatch).
            let menu_open = wb.read(cx).slash_menu(cx).is_some_and(|m| m.open);
            if !menu_open {
                return;
            }
            let m = &event.keystroke.modifiers;
            // Platform combos (cmd/ctrl/alt) stay the platform's — only the
            // bare keys the TS handler intercepts (plus Shift+Tab, which TS
            // also commits) drive the menu.
            let platform_mod = m.control || m.alt || m.platform || m.function;
            let key = match event.keystroke.key.as_str() {
                "up" if !platform_mod => SlashKey::Up,
                "down" if !platform_mod => SlashKey::Down,
                "tab" if !platform_mod => SlashKey::Commit,
                "enter" if !platform_mod && !m.shift => SlashKey::Commit,
                "escape" if !platform_mod => SlashKey::Dismiss,
                _ => return,
            };
            let handled = wb.update(cx, |this, cx| this.on_slash_key(key, cx));
            if handled {
                cx.stop_propagation();
            }
        });
        // The settings search palette's arrows (ADR-0014 §4): while the
        // palette's input owns the keyboard, up/down move the highlight —
        // consumed so the input's caret never jumps behind the list. Enter
        // rides the input's own PressEnter event; Escape the app ladder.
        let search_weak = cx.entity().downgrade();
        let settings_search_key_sub = cx.intercept_keystrokes(move |event, window, cx| {
            let Some(wb) = search_weak.upgrade() else {
                return;
            };
            let (open, input) = {
                let wb = wb.read(cx);
                (wb.settings_search_open, wb.settings_search_input.clone())
            };
            if !open {
                return;
            }
            let focused = input
                .as_ref()
                .is_some_and(|i| i.read(cx).focus_handle(cx).is_focused(window));
            if !focused {
                return;
            }
            let m = &event.keystroke.modifiers;
            let platform_mod = m.control || m.alt || m.platform || m.function;
            let down = match event.keystroke.key.as_str() {
                "up" if !platform_mod => false,
                "down" if !platform_mod => true,
                _ => return,
            };
            wb.update(cx, |this, cx| this.move_settings_search(down, cx));
            cx.stop_propagation();
        });
        // The embedded terminal's keyboard half. gpui resolves keymap actions
        // BEFORE key listeners, and the kit's Root binds bare `tab`/`shift-tab`
        // to focus traversal while this app binds `escape` app-wide — so a
        // focused shell would lose Tab, Shift+Tab, Esc and every other key a
        // binding shadows. The interceptor runs BEFORE action dispatch: while a
        // terminal pane owns the keyboard it hands the keystroke to that pane's
        // PTY and consumes it, so the shell sees the whole keyboard. Keys the
        // terminal cannot encode (⌃`, ⌘Q, …) fall through untouched, which is
        // what keeps the app's own shortcuts alive inside the dock. Visible
        // panes only: a hidden dock keeps focus until something takes it, and
        // `terminal_focused` already gates on the open flag.
        let term_weak = cx.entity().downgrade();
        let terminal_key_sub = cx.intercept_keystrokes(move |event, window, cx| {
            let Some(wb) = term_weak.upgrade() else {
                return;
            };
            let focused = wb.read(cx).focused_terminal(window, cx);
            let Some(view) = focused else {
                return;
            };
            if view.update(cx, |view, cx| view.handle_key(&event.keystroke, cx)) {
                cx.stop_propagation();
            }
        });
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        // The sessions panel's search field (⌘K focuses it).
        let session_search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("chat.searchPlaceholder")));
        // Re-render per keystroke: the sidebar's filter reads the value.
        let search_sub = cx.subscribe(&session_search, |_, _, _: &InputEvent, cx| cx.notify());
        let new_session_filter =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("projectDialog.filter")));
        let ns_filter_sub =
            cx.subscribe(&new_session_filter, |_, _, _: &InputEvent, cx| cx.notify());
        // The history panel's project-layer filter (TS ProjectHistoryDialog
        // :413-421) — the same shape as the chooser's.
        let history_filter =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("historyDialog.filter")));
        let history_filter_sub =
            cx.subscribe(&history_filter, |_, _, _: &InputEvent, cx| cx.notify());
        // The rename sheet's draft (G1) — Enter saves when non-empty (the TS
        // sheet's disabled-Save guard), every keystroke re-renders the button.
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("chat.renamePlaceholder")));
        let rename_sub = cx.subscribe(
            &rename_input,
            |this, _, event: &InputEvent, cx| match event {
                InputEvent::PressEnter {
                    secondary: false,
                    shift: false,
                } => {
                    let can_save = !this.rename_input.read(cx).value().trim().is_empty();
                    if can_save && this.rename_target.is_some() {
                        this.submit_rename(cx);
                    }
                }
                _ => cx.notify(),
            },
        );
        let dock_sizes = cx.new(|_| ResizableState::default());
        let session_dock_sizes = cx.new(|_| ResizableState::default());
        let terminal_sizes = cx.new(|_| ResizableState::default());
        let git_diff = cx.new(|cx| DiffState::new(std::iter::empty(), cx));
        let git_diff_sub = cx.observe(&git_diff, |_, _, cx| cx.notify());
        // The composer is the primary surface — start focused.
        let focus = composer.read(cx).focus_handle(cx).clone();
        window.focus(&focus, cx);

        let mut this = Self {
            runtime,
            tab: initial.active.clone(),
            snap: initial,
            scroller,
            rows: Vec::new(),
            rows_session: None,
            settings_form_confirm_discard: false,
            composer,
            clear_composer: false,
            composer_prefill: None,
            composer_append: None,
            edit_row: None,
            composer_restore: None,
            tab_drafts: std::collections::HashMap::new(),
            staged: Vec::new(),
            notice: None,
            card: None,
            card_row: false,
            dock_open: true,
            dock_sizes,
            last_viewport_w: None,
            settings: None,
            settings_last: crate::settings_overlay::SettingsSection::General,
            quota_drawer: false,
            session_panel_open: false,
            session_panel_page: SessionPanelPage::Files,
            background_detail: None,
            background_detail_expanded: std::collections::HashSet::new(),
            background_detail_scroll: gpui::ScrollHandle::new(),
            files_panel_session: None,
            git_diff,
            _git_diff_sub: git_diff_sub,
            git_diff_workspace: None,
            git_diff_loading: false,
            git_diff_error: None,
            git_diff_seq: 0,
            git_source: GitDiffSource::Worktree,
            git_commits: Vec::new(),
            git_wrap: true,
            git_ignore_whitespace: true,
            git_expanded: false,
            tab_terminals: std::collections::HashMap::new(),
            remote_panes: std::collections::HashMap::new(),
            tab_terminal_open: std::collections::HashSet::new(),
            terminal_sizes,
            font_scale: crate::ui_prefs::load_font_size()
                .unwrap_or(crate::ui_prefs::FontScale::Medium),
            session_dock_sizes,
            session_search,
            _search_sub: search_sub,
            new_session_filter,
            _ns_filter_sub: ns_filter_sub,
            history_filter,
            _history_filter_sub: history_filter_sub,
            models_form: None,
            models_form_subs: Vec::new(),
            provider_form: None,
            provider_delete_confirm: None,
            provider_form_subs: Vec::new(),
            zconfig_form: None,
            zconfig_form_subs: Vec::new(),
            workflow_start_form: None,
            workflow_amend_form: None,
            workflow_meta_form: None,
            workflow_form_subs: Vec::new(),
            workflow_gate_sheet: false,
            workflow_script_open: false,
            workflow_delete_confirm: false,
            workflow_detail_key: None,
            workflow_raw_open: std::collections::HashSet::new(),
            workflow_phase_open: std::collections::HashMap::new(),
            workflow_step_open: std::collections::HashSet::new(),
            workflow_raw_run: None,
            hooks_open_event: None,
            backup_confirm: None,
            agent_delete_confirm: None,
            skill_delete_confirm: None,
            hook_delete_confirm: None,
            mcp_delete_confirm: None,
            model_delete_confirm: None,
            server_remove_armed: None,
            file_md_source: None,
            update_confirm: false,
            quota_confirm: None,
            copied_row: None,
            copied_code: None,
            about_open: false,
            bell_last_at: None,
            plan_open: false,
            thought_full: std::collections::HashSet::new(),
            tool_run_open: std::collections::HashMap::new(),
            files_show_hidden: false,
            rename_target: None,
            rename_prefill: None,
            rename_input,
            _rename_sub: rename_sub,
            confirm_action: None,
            history_archived_only: false,
            history_selected_workspace: None,
            change_detail_turn: None,
            change_detail_auto_expanded: false,
            expanded_change_files: std::collections::HashSet::new(),
            change_diffs: Vec::new(),
            change_diff_src: Vec::new(),
            slash_highlight: 0,
            slash_token: None,
            slash_dismissed: None,
            pending_slash_insert: None,
            _slash_key_sub: slash_key_sub,
            settings_search_open: false,
            settings_search_input: None,
            settings_search_selected: 0,
            settings_highlight: None,
            _settings_search_key_sub: settings_search_key_sub,
            _terminal_key_sub: terminal_key_sub,
            lightbox: None,
            _composer_sub: composer_sub,
        };

        this.apply_snapshot_inner(cx);
        this
    }

    /// ⌘Q (and the app menu's Quit item): close at once — no confirmation.
    /// Turns this app started keep running on the hub (turns other clients
    /// started are untouched anyway); the last window closing quits the app
    /// (QuitMode::LastWindowClosed, main.rs).
    fn on_quit_action(&mut self, _: &QuitApp, window: &mut Window, _cx: &mut Context<Self>) {
        window.remove_window();
    }

    // -- dock & shortcuts ----------------------------------------------------

    /// Rail toggle for the sessions dock: the rail icon collapses an open
    /// dock and reopens a collapsed one.
    fn toggle_dock(&mut self, cx: &mut Context<Self>) {
        self.dock_open = !self.dock_open;
        cx.notify();
    }

    // -- embedded terminal ---------------------------------------------------

    /// View-local toggle (the drawers' shape): the dock spawns lazily on
    /// the first open — in the ACTIVE tab's session workspace — and survives
    /// hide/show and tab switches; reopening never respawns a live shell.
    /// Each tab's terminal is its own (a shell in tab A never follows the
    /// switch to tab B); with no active tab there is nothing to toggle.
    /// Closing returns the keyboard to the composer when a shell view held
    /// it: a hidden handle KEEPS focus in gpui, and keys dispatched from a
    /// focus that is no longer in the rendered frame silently go nowhere —
    /// ⌃` itself would stop reopening the panel.
    pub(crate) fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.snap.active_tab else {
            return;
        };
        if self.tab_terminal_open.contains(&id) {
            self.tab_terminal_open.remove(&id);
            let focused_terminal = self.tab_terminals.values().flatten().any(|dock| {
                window.focused(cx) == Some(dock.focus.clone())
            });
            if focused_terminal {
                let composer = self.composer.read(cx).focus_handle(cx).clone();
                window.focus(&composer, cx);
            }
        } else {
            self.tab_terminal_open.insert(id);
            let no_panes = self
                .tab_terminals
                .get(&id)
                .is_none_or(|panes| panes.is_empty());
            if no_panes && !cfg!(test) {
                self.spawn_terminal(cx);
                self.report_pane_inventory();
            }
        }
        cx.notify();
    }

    /// The split button: append a pane to the ACTIVE tab's row (fresh shell
    /// in the same session workspace), up to the cap. Unlike the rail
    /// toggle this spawns under test too — pane logic stays testable; the
    /// placeholder never paints once a pane exists.
    pub(crate) fn split_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.snap.active_tab else {
            return;
        };
        if self
            .tab_terminals
            .get(&id)
            .is_some_and(|panes| panes.len() >= terminal_panel::MAX_TERMINAL_PANES)
        {
            return;
        }
        let cwd = self.active_workspace();
        let dock = terminal_panel::spawn_dock(cwd.as_deref(), cx.entity().downgrade(), cx);
        match dock {
            Ok((dock, _tap)) => {
                let focus = dock.focus.clone();
                self.tab_terminals.entry(id).or_default().push(dock);
                self.tab_terminal_open.insert(id);
                // The new pane takes the keyboard — it is what the click
                // asked for.
                window.focus(&focus, cx);
                self.report_pane_inventory();
                cx.notify();
            }
            Err(e) => self.notice = Some(format!("{}: {e}", t!("terminal.spawnFailed"))),
        }
    }

    /// One pane leaves — the shell-exit callback's deferred close AND the
    /// pane's × button (same outcome: that shell goes away). `exited` is
    /// the view that owns the shell — it may be ANY tab's pane (a parked
    /// tab's shell dying while hidden), and a shell the restart already
    /// replaced still lives in the previous frame's element tree for one
    /// draw, its late exit closing nothing. The LAST pane takes the panel
    /// with it (the old single-dock behavior).
    pub(crate) fn close_terminal(&mut self, exited: gpui::EntityId, cx: &mut Context<Self>) {
        let mut hit = None;
        for (id, panes) in self.tab_terminals.iter() {
            if let Some(ix) = panes.iter().position(|d| d.view.entity_id() == exited) {
                hit = Some((*id, ix));
                break;
            }
        }
        let Some((id, ix)) = hit else {
            return;
        };
        // A dying REMOTE pane unbinds its terminal (ADR-0011): the driver
        // settles any running turn with a note and tells the phone.
        let remote_gone = self
            .remote_panes
            .get(&id)
            .filter(|b| b.pane == exited)
            .map(|b| b.session_id.clone());
        let emptied = self.tab_terminals.get_mut(&id).is_some_and(|panes| {
            if ix < panes.len() {
                panes.remove(ix);
            }
            panes.is_empty()
        });
        if emptied {
            self.tab_terminals.remove(&id);
            self.tab_terminal_open.remove(&id);
        }
        if let Some(session_id) = remote_gone {
            self.remote_panes.remove(&id);
            self.runtime.send(UiCommand::TerminalPaneGone { session_id });
        }
        self.report_pane_inventory();
        cx.notify();
    }

    pub(crate) fn on_toggle_terminal(
        &mut self,
        _: &ToggleTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_terminal(window, cx);
        // Opening hands the keyboard to the shell at once; closing has
        // already returned the focus to the composer (toggle_terminal).
        if let Some(id) = self.snap.active_tab {
            if let Some(dock) = self
                .tab_terminals
                .get(&id)
                .filter(|_| self.tab_terminal_open.contains(&id))
                .and_then(|panes| panes.last())
            {
                window.focus(&dock.focus, cx);
            }
        }
    }

    /// Kill ONE pane's shell and spawn a fresh one in its place (same
    /// index, CURRENT session's workspace) — the point of the pane's
    /// restart button (a `cd` elsewhere in the old shell is not undone, it
    /// is abandoned).
    pub(crate) fn restart_terminal(
        &mut self,
        pane: gpui::EntityId,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.snap.active_tab else {
            return;
        };
        let Some(ix) = self
            .tab_terminals
            .get(&id)
            .and_then(|panes| panes.iter().position(|d| d.view.entity_id() == pane))
        else {
            return;
        };
        let cwd = self.active_workspace();
        let dock = terminal_panel::spawn_dock(cwd.as_deref(), cx.entity().downgrade(), cx);
        match dock {
            Ok((dock, tap)) => {
                // A restarted REMOTE pane re-binds at once (ADR-0011): the
                // pairing survives the local restart — the old PTY died with
                // the replaced dock, and the driver's next turn writes the
                // fresh one through this tap.
                if let Some(binding) = self.remote_panes.get_mut(&id) {
                    if binding.pane == pane {
                        binding.pane = dock.view.entity_id();
                        let session_id = binding.session_id.clone();
                        self.runtime
                            .send(UiCommand::TerminalPaneResult { session_id, result: Ok(tap) });
                    }
                }
                if let Some(panes) = self.tab_terminals.get_mut(&id) {
                    if ix < panes.len() {
                        // Replace in place: the assignment drops the old
                        // dock, which kills its shell.
                        panes[ix] = dock;
                    }
                }
                self.report_pane_inventory();
                cx.notify();
            }
            Err(e) => self.notice = Some(format!("{}: {e}", t!("terminal.spawnFailed"))),
        }
    }

    fn spawn_terminal(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.snap.active_tab else {
            return;
        };
        let cwd = self.active_workspace();
        let dock = terminal_panel::spawn_dock(cwd.as_deref(), cx.entity().downgrade(), cx);
        match dock {
            Ok((dock, _tap)) => {
                self.tab_terminals.entry(id).or_default().push(dock);
            }
            Err(e) => self.notice = Some(format!("{}: {e}", t!("terminal.spawnFailed"))),
        }
    }

    /// Report every open pane to the driver (Terminal Mirror, 2026-11-20):
    /// one fact per dock — the driver diffs this inventory into the mirror
    /// registry and keeps each pane's tap for busy-marker polling and
    /// interrupts. Idempotent; call after ANY `tab_terminals` mutation.
    fn report_pane_inventory(&mut self) {
        let mut facts = Vec::new();
        for (tab, panes) in &self.tab_terminals {
            for dock in panes {
                let pane = dock.view.entity_id().as_u64();
                let remote_session = self
                    .remote_panes
                    .get(tab)
                    .filter(|b| b.pane.as_u64() == pane)
                    .map(|b| b.session_id.clone());
                facts.push(PaneFact {
                    pane,
                    tab: *tab,
                    remote_session,
                    tap: dock.tap.clone(),
                });
            }
        }
        self.runtime
            .send(UiCommand::TerminalPaneInventory(facts));
    }

    /// The active tab's workspace path — the shell's cwd (the tab strip's
    /// project identity, TS parity).
    fn active_workspace(&self) -> Option<String> {
        let active = self.snap.active_tab?;
        self.snap
            .tabs
            .iter()
            .find(|t| t.id == active)?
            .workspace
            .clone()
    }

    /// Whether the embedded terminal owns the keyboard right now. The
    /// open-flag gate matters on HIDE: gpui keeps a hidden handle's
    /// focus until something else takes it, so without the gate Esc would
    /// keep yielding to an invisible shell — the whole app's Esc ladder
    /// (sheet, drawer, cancel turn) dead until the next click.
    fn terminal_focused(&self, window: &Window, cx: &App) -> bool {
        self.focused_terminal(window, cx).is_some()
    }

    /// The focused pane's view, when the embedded terminal owns the keyboard.
    /// The one place the open-flag + focus pair is resolved, shared by the
    /// Esc ladder's yield and the keystroke interceptor.
    fn focused_terminal(&self, window: &Window, cx: &App) -> Option<Entity<TerminalView>> {
        let id = self.snap.active_tab?;
        if !self.tab_terminal_open.contains(&id) {
            return None;
        }
        self.tab_terminals.get(&id)?.iter().find_map(|dock| {
            (window.focused(cx) == Some(dock.focus.clone())).then(|| dock.view.clone())
        })
    }

    /// Rail toggle for the quota drawer: view-local, seeding its read on
    /// open (TS QuotaSection's mount effect). One overlay slot — an open
    /// settings overlay folds so the drawer's rail anchor stays honest.
    fn toggle_quota_drawer(&mut self, cx: &mut Context<Self>) {
        self.quota_drawer = !self.quota_drawer;
        if self.quota_drawer {
            if self.settings.is_some() && self.settings_form_rung(cx) {
                // A settings form answered the drawer's open; the flip
                // unwinds and the user retries once the form has closed
                // (the form contract — one action never skips a level).
                self.quota_drawer = false;
                cx.notify();
                return;
            }
            if self.settings.take().is_some() {
                self.close_settings_pages();
            }
            self.runtime.send(UiCommand::RefreshQuota);
        }
        cx.notify();
    }

    /// The right session panel's toggle (TS ChatScreen's panel button).
    /// Opening seeds the file listing — the browser's mount effect: without
    /// a read the panel would show an empty body where the bridge
    /// advertises the capability.
    pub(crate) fn toggle_session_panel(&mut self, cx: &mut Context<Self>) {
        self.session_panel_open = !self.session_panel_open;
        if self.session_panel_open {
            self.seed_files_panel();
            if self.session_panel_page == SessionPanelPage::Git {
                // Reopening the Git page starts back on the default
                // (worktree) slice instead of the commit/slice picked last
                // time, which may not exist in the current repo.
                self.git_source = GitDiffSource::Worktree;
                self.refresh_git_diff(cx);
            }
        } else {
            self.git_expanded = false;
        }
        cx.notify();
    }

    /// The workspace the Git page reads: the active tab's workspace, or the
    /// files listing's root when the tab has none.
    fn git_workspace(&self) -> Option<String> {
        self.active_workspace()
            .or_else(|| self.snap.files.listing.as_ref().map(|l| l.root.clone()))
    }

    /// Switches the Git page to another slice (uncommitted / staged /
    /// unstaged / one commit) and re-reads it.
    pub(crate) fn select_git_source(&mut self, source: GitDiffSource, cx: &mut Context<Self>) {
        if self.git_source != source {
            self.git_source = source;
            self.refresh_git_diff(cx);
        }
    }

    /// Toggles soft-wrapping of long diff lines.
    pub(crate) fn toggle_git_wrap(&mut self, cx: &mut Context<Self>) {
        self.git_wrap = !self.git_wrap;
        cx.notify();
    }

    /// Toggles whitespace-insensitive reading (`git diff -w`) and re-reads
    /// the current slice.
    pub(crate) fn toggle_git_ignore_whitespace(&mut self, cx: &mut Context<Self>) {
        self.git_ignore_whitespace = !self.git_ignore_whitespace;
        self.refresh_git_diff(cx);
    }

    /// Expands the Git page over the whole workbench or collapses it back
    /// into the right panel.
    pub(crate) fn toggle_git_expanded(&mut self, cx: &mut Context<Self>) {
        self.git_expanded = !self.git_expanded;
        cx.notify();
    }

    /// Reads the selected slice's patch plus the recent-commit list off the
    /// main thread and installs the parsed files into the retained `DiffState`
    /// (fold, selection, scroll and mode survive the refresh).
    pub(crate) fn refresh_git_diff(&mut self, cx: &mut Context<Self>) {
        self.git_diff_seq = self.git_diff_seq.wrapping_add(1);
        let seq = self.git_diff_seq;
        let Some(dir) = self.git_workspace() else {
            self.git_diff_workspace = None;
            self.git_diff_loading = false;
            self.git_diff_error = None;
            self.git_commits.clear();
            self.git_diff
                .update(cx, |state, cx| state.set_files(Vec::new(), cx));
            cx.notify();
            return;
        };
        let source = self.git_source.clone();
        let ignore_whitespace = self.git_ignore_whitespace;
        self.git_diff_workspace = Some(dir.clone());
        self.git_diff_loading = true;
        self.git_diff_error = None;
        cx.notify();
        let load = cx.background_executor().spawn(async move {
            let patch = crate::git_diff::read_patch(&dir, &source, ignore_whitespace);
            let commits = crate::git_diff::list_commits(&dir, crate::git_diff::MAX_COMMITS);
            (patch, commits)
        });
        cx.spawn(async move |this, cx| {
            let (result, commits) = load.await;
            if let Some(entity) = this.upgrade() {
                let _ = cx.update_entity(&entity, |this, cx| {
                    if this.git_diff_seq != seq {
                        return;
                    }
                    this.git_diff_loading = false;
                    if let Ok(list) = commits {
                        this.git_commits = list;
                    }
                    match result {
                        Ok(patch) => match crate::git_diff::parse_patch(&patch) {
                            Ok(files) => {
                                this.git_diff_error = None;
                                this.git_diff
                                    .update(cx, |state, cx| state.set_files(files, cx));
                            }
                            Err(e) => this.git_diff_error = Some(e),
                        },
                        Err(e) => this.git_diff_error = Some(e),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Refreshes the Git page when the workspace it displays is not the one
    /// last read (a session switch under the open page). A selected commit
    /// belongs to the previous repo, so the new workspace starts on the
    /// default slice.
    fn ensure_git_diff(&mut self, cx: &mut Context<Self>) {
        if self.git_workspace() != self.git_diff_workspace {
            self.git_source = GitDiffSource::Worktree;
            self.refresh_git_diff(cx);
        }
    }

    /// Opens the right panel on its background page (the status bar's
    /// "in background" count and the composer's chip lead here).
    pub(crate) fn open_background_panel(&mut self, cx: &mut Context<Self>) {
        if !self.session_panel_open {
            self.session_panel_open = true;
            self.seed_files_panel();
        }
        self.session_panel_page = SessionPanelPage::Background;
        self.git_expanded = false;
        cx.notify();
    }

    /// Read the active session's directory into the panel unless the listing
    /// on screen already belongs to it: a reopen keeps the directory the
    /// user browsed to (the listing survives a panel close), while a switch
    /// to another session starts back at that session's root.
    fn seed_files_panel(&mut self) {
        let Some(session) = self.snap.active.as_ref().and_then(|t| t.session_id.clone()) else {
            // Nothing to browse — the panel paints its no-session note.
            self.files_panel_session = None;
            return;
        };
        if !self.tab.as_ref().is_some_and(|t| t.fs_capable) {
            self.files_panel_session = Some(session);
            return;
        }
        let same = self.files_panel_session.as_deref() == Some(session.as_str());
        self.files_panel_session = Some(session);
        if same && self.snap.files.listing.is_some() {
            return;
        }
        let path = if same {
            self.snap.files.path.clone()
        } else {
            String::new()
        };
        self.runtime.send(UiCommand::FilesNavigate { path });
    }

    /// The files panel's dotfile toggle (F1): the TS `showHidden` flip.
    pub(crate) fn toggle_files_hidden(&mut self, cx: &mut Context<Self>) {
        self.files_show_hidden = !self.files_show_hidden;
        cx.notify();
    }

    /// A local-shell failure from the files panel (e.g. the Finder open) —
    /// the same ephemeral notice slot the attachment pipeline uses.
    pub(crate) fn files_notice(&mut self, text: &str, cx: &mut Context<Self>) {
        self.notice = Some(text.to_string());
        cx.notify();
    }

    /// ⌘K: inside the settings overlay it opens the settings search
    /// palette (ADR-0014 §4); otherwise it docks the sessions panel and
    /// focuses its search field. The quota drawer replaces nothing — the
    /// session search works underneath it.
    fn on_focus_search(
        &mut self,
        _: &FocusSessionSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.is_some() {
            if !self.settings_search_open {
                self.open_settings_search(window, cx);
            }
            return;
        }
        self.dock_open = true;
        // Defer the focus so the newly docked panel's input paints first
        // (same discipline as the composer's clear-on-send).
        let search = self.session_search.clone();
        window.defer(cx, move |window, cx| {
            let handle = search.read(cx).focus_handle(cx).clone();
            window.focus(&handle, cx);
        });
        cx.notify();
    }

    /// Any open settings form's dirty verdict (the discard gate's question).
    /// The workflow sheets ride the same contract (ADR-0014 §3).
    fn settings_form_dirty(&self, cx: &Context<Self>) -> bool {
        self.provider_form_dirty(cx)
            || self.models_form_dirty(cx)
            || self.zconfig_form_dirty(cx)
            || self.workflow_form_dirty(cx)
    }

    /// Close the open settings form — or, when it is DIRTY, ask first: the
    /// first request arms the discard confirm, the second closes (typing
    /// stands the arm down). The form contract's "leaving a dirty form asks".
    pub(crate) fn request_close_settings_form(&mut self, cx: &mut Context<Self>) {
        let _ = self.close_open_settings_form(cx);
    }

    /// Esc's form rung (ADR-0014 §3 ladder): the open add/edit form closes
    /// before its page, before the overlay — one keystroke never skips a
    /// level. A DIRTY form answers the first Esc by arming the discard
    /// confirm instead of closing; the second Esc closes. True when a form
    /// was open (the rung fired).
    pub(crate) fn close_open_settings_form(&mut self, cx: &mut Context<Self>) -> bool {
        let form_open = self.provider_form.is_some()
            || self.models_form.is_some()
            || self.zconfig_form.is_some()
            || self.workflow_start_form.is_some()
            || self.workflow_amend_form.is_some()
            || self.workflow_meta_form.is_some();
        if form_open && self.settings_form_dirty(cx) && !self.settings_form_confirm_discard {
            self.settings_form_confirm_discard = true;
            cx.notify();
            return true;
        }
        self.settings_form_confirm_discard = false;
        if self.provider_form.is_some() {
            self.close_provider_form(cx);
        } else if self.models_form.is_some() {
            self.close_models_form(cx);
        } else if self.zconfig_form.is_some() {
            self.close_zconfig_form(cx);
        } else if self.workflow_start_form.is_some()
            || self.workflow_amend_form.is_some()
            || self.workflow_meta_form.is_some()
        {
            self.close_workflow_form(cx);
        } else {
            return false;
        }
        true
    }

    /// The form rung for overlay-level closes (the form contract: leaving a
    /// dirty form asks). True when an open settings form answered the
    /// request — armed the discard confirm (dirty, first request) or just
    /// closed (second) — so the caller's own close must wait: one action
    /// never skips a level, the Esc ladder's rule.
    pub(crate) fn settings_form_rung(&mut self, cx: &mut Context<Self>) -> bool {
        let settings_form_open = self.provider_form.is_some()
            || self.models_form.is_some()
            || self.zconfig_form.is_some()
            || self.workflow_start_form.is_some()
            || self.workflow_amend_form.is_some()
            || self.workflow_meta_form.is_some();
        settings_form_open && self.close_open_settings_form(cx)
    }

    /// The visible half of the discard confirm (ADR-0014 §3): a strip under
    /// the open form's header while the next back/Esc/close will discard it
    /// — without it the arming press reads as a dead key. The strip's button
    /// IS that second press: clicking discards right away.
    pub(crate) fn discard_armed_strip(
        &self,
        theme: &component::Theme,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if !self.settings_form_confirm_discard {
            return None;
        }
        let wb = cx.entity();
        Some(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_4()
                .py(px(6.))
                .flex_none()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.title_bar)
                .child(
                    Button::new("discard-armed")
                        .danger()
                        .xsmall()
                        .label(t!("zconfig.discardArmed").into_owned())
                        .on_click(move |_, _, cx| {
                            wb.update(cx, |this, cx| {
                                let _ = this.close_open_settings_form(cx);
                            });
                        }),
                ),
        )
        .map(|el| el.into_any_element())
    }

    /// Esc: close the topmost layer first — the lightbox (K2), the rename
    /// sheet, the new-session sheet (the
    /// TS back-handler stack, `creating` guard included via the command's
    /// no-op-while-busy); then the settings ladder (ADR-0014 §3): the gate
    /// sheet → an open form → the overlay itself; the quota drawer; then an
    /// approval card or ChatView's Cancel — `session/cancel` on the running
    /// turn. (The "/" menu's Escape never reaches here: the keystroke
    /// interceptor consumes it before the global binding.)
    pub(crate) fn on_stop_turn(
        &mut self,
        _: &StopTurn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The embedded terminal owns the keyboard while focused: Esc is the
        // shell's (vim's mode switch), never this app's unwind ladder.
        if self.terminal_focused(window, cx) {
            return;
        }
        if self.about_open {
            self.about_open = false;
        } else if self.lightbox.take().is_some() {
            // View-local — closing it is purely ours.
        } else if self.confirm_action.take().is_some() {
            // Destructive confirmation sheet is view-local — Esc cancels.
        } else if self.background_detail.take().is_some() {
            // Background task detail dialog is view-local — Esc closes it.
            self.background_detail_expanded.clear();
            self.background_detail_scroll = gpui::ScrollHandle::new();
        } else if self.rename_target.take().is_some() {
            // The rename sheet is view-local — closing it is purely ours.
        } else if self
            .snap
            .active
            .as_ref()
            .and_then(|t| t.held_queue_choice.as_ref())
            .is_some()
        {
            // Held-queue choice modal: Esc cancels and returns the draft.
            self.runtime
                .send(UiCommand::AnswerHeldQueueChoice { disposition: None });
        } else if self
            .snap
            .active
            .as_ref()
            .and_then(|t| t.change_detail.as_ref())
            .is_some()
        {
            // The change-detail modal (V2 `_zcode/rewind/*`): Esc dismisses
            // unless a restore is currently applying.
            self.runtime.send(UiCommand::CloseChangeDetail);
        } else if self.snap.new_session.is_some() {
            self.runtime.send(UiCommand::NewSessionToggle);
        } else if self.snap.history.open {
            // The history dialog rides above the chooser, below the file
            // viewer (mount order in render).
            self.runtime.send(UiCommand::HistoryToggle);
        } else if self.snap.files.viewing.is_some() {
            // The file viewer is the topmost layer (mounted after every
            // page) — Esc unwinds it before anything it covers.
            self.runtime.send(UiCommand::FilesCloseView);
        } else if self.settings_search_open {
            // The palette's Esc (upstream): clear the query first, close
            // second.
            let query = self
                .settings_search_input
                .as_ref()
                .is_some_and(|i| !i.read(cx).value().trim().is_empty());
            if query {
                if let Some(input) = self.settings_search_input.clone() {
                    input.update(cx, |s, cx| s.set_value("", window, cx));
                }
                self.settings_search_selected = 0;
            } else {
                self.settings_search_open = false;
            }
        } else if self.workflow_gate_sheet {
            // The settings Esc ladder (ADR-0014 §3): the gate sheet is a
            // modal inside the overlay — it unwinds first.
            self.workflow_gate_sheet = false;
        } else if self.close_open_settings_form(cx) {
            // …then an open add/edit form (form → page → overlay, never a
            // level skipped — Esc on a form used to close the whole page).
        } else if let Some(cmd) = self
            .snap
            .workflows_page
            .as_ref()
            .and_then(crate::workflows_page::workflows_crumb)
            .map(|(_, back)| back)
        {
            // …then the Workflows section's own layers (run → detail),
            // unwinding one level per press like its breadcrumb bar.
            self.runtime.send(cmd);
        } else if self.settings.is_some() {
            // …then the settings overlay (which retires the section page it
            // hosts).
            self.close_settings(cx);
        } else if self.quota_drawer {
            // The quota drawer is view-local — closing it is purely ours.
            self.quota_drawer = false;
        } else if self.git_expanded {
            // The Git page expanded over the content region (under the
            // settings overlay and quota drawer, above tabs): Esc collapses
            // it back into the right panel.
            self.git_expanded = false;
        } else if let Some(cmd) = self
            .card
            .as_ref()
            .and_then(|card| card.read(cx).escape_command())
        {
            // A pending approval card owns Esc before the turn cancel (req
            // 0.3): the reject-kind option, or a declined elicitation.
            self.runtime.send(cmd);
        } else if self
            .tab
            .as_ref()
            .and_then(|t| t.queue_editing.as_ref())
            .is_some()
        {
            // In-place queue edit: Esc releases the edit lock before falling
            // through to cancelling a running turn.
            self.runtime.send(UiCommand::QueueCancelEdit);
        } else if self.tab.as_ref().is_some_and(|t| t.running) {
            self.runtime.send(UiCommand::CancelTurn);
        }
        cx.notify();
    }

    /// The app menu's About (req 2.7): the About modal.
    pub(crate) fn on_show_about(
        &mut self,
        _: &ShowAbout,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.about_open = true;
        cx.notify();
    }

    /// The app menu's Preferences (req 2.7): the settings overlay, the same
    /// surface the rail gear opens (⌘,).
    pub(crate) fn on_show_preferences(
        &mut self,
        _: &ShowPreferences,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_settings(cx);
    }

    /// The File menu's reopen (req 2.5): the last closed tab, back as a tab.
    pub(crate) fn on_reopen_closed_tab(
        &mut self,
        _: &ReopenClosedTab,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.runtime.send(UiCommand::ReopenClosedTab);
    }

    /// One-tap update restart (req 2.14): the swap already landed on disk
    /// (the update page's "done" stage), so spawn the new binary detached
    /// and close this one — no manual quit-and-reopen.
    pub(crate) fn on_relaunch_app(
        &mut self,
        _: &RelaunchApp,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe).spawn();
        }
        window.remove_window();
    }

    /// The Edit menu's Copy (req 2.7): the window's live text selection —
    /// the same text a row's context menu would copy, without the right
    /// click. Inputs own their ⌘C natively; this is the no-input fallback.
    pub(crate) fn on_edit_copy(
        &mut self,
        _: &EditCopy,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let selected = TextSelection::selected_text(window, _cx);
        if !selected.trim().is_empty() {
            _cx.write_to_clipboard(ClipboardItem::new_string(selected));
        }
    }

    /// The Edit menu's Paste (req 2.7): clipboard images stage as
    /// attachments, text lands in the composer (the textarea's own ⌘V
    /// already covers the focused case; this serves the menu).
    pub(crate) fn on_edit_paste(
        &mut self,
        _: &EditPaste,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        if let Some(inputs) = paste_inputs(&item) {
            self.stage_inputs(inputs, cx);
            return;
        }
        if let Some(text) = item.text().filter(|t| !t.is_empty()) {
            let composer = self.composer.clone();
            let cur = composer.read(cx).value().to_string();
            let next = if cur.is_empty() {
                text
            } else {
                format!("{cur}\n{text}")
            };
            composer.update(cx, |state, cx| state.set_value(&next, window, cx));
        }
    }

    /// Pane focus cycling (req 2.11): ⌘⌥←/→ walk the active tab's terminal
    /// panes round-robin. No panes (or none focused and one pane) is a no-op.
    fn on_cycle_terminal_pane(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.snap.active_tab else {
            return;
        };
        let Some(panes) = self.tab_terminals.get(&tab) else {
            return;
        };
        if panes.len() < 2 {
            return;
        }
        let focused = window.focused(cx);
        let current = panes
            .iter()
            .position(|p| focused.as_ref() == Some(&p.focus))
            .unwrap_or(0);
        let next = if forward {
            (current + 1) % panes.len()
        } else {
            (current + panes.len() - 1) % panes.len()
        };
        let handle = panes[next].focus.clone();
        window.focus(&handle, cx);
    }

    /// Open the rename sheet for a sidebar row (G1). The prefill lands
    /// during render (the caller — a menu click — has no window).
    fn open_rename(
        &mut self,
        instance_id: String,
        session_id: String,
        title: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.rename_target = Some((instance_id, session_id));
        self.rename_prefill = Some(title.filter(|t| !t.is_empty()).unwrap_or_default());
        cx.notify();
    }

    /// The rename sheet's Save (TS `submitRename`): dispatch and close — the
    /// driver owns the trim/cap/no-op guard, the toast owns the outcome.
    fn submit_rename(&mut self, cx: &mut Context<Self>) {
        if let Some((instance_id, session_id)) = self.rename_target.take() {
            let title = self.rename_input.read(cx).value().to_string();
            self.runtime.send(UiCommand::RenameSession {
                instance_id,
                session_id,
                title,
            });
        }
        cx.notify();
    }

    fn open_confirm(&mut self, action: ConfirmAction, cx: &mut Context<Self>) {
        self.confirm_action = Some(action);
        cx.notify();
    }

    fn submit_confirm(&mut self, cx: &mut Context<Self>) {
        if let Some(action) = self.confirm_action.take() {
            match action {
                ConfirmAction::DeleteProject { workspace_path } => {
                    self.runtime.send(UiCommand::DeleteProject { workspace_path });
                }
                ConfirmAction::DeleteSession {
                    instance_id: Some(instance_id),
                    session_id,
                    workspace_path,
                    ..
                } => {
                    self.runtime.send(UiCommand::DeleteSession {
                        instance_id,
                        session_id,
                        workspace_path,
                    });
                }
                ConfirmAction::DeleteSession {
                    instance_id: None,
                    session_id,
                    ..
                } => {
                    self.runtime
                        .send(UiCommand::DeleteHistorySession { session_id });
                }
            }
        }
        cx.notify();
    }

    /// ⌘1..9: select the tab strip's nth tab (0-based `index`), if open.
    fn select_tab_at(&mut self, index: usize, _cx: &mut Context<Self>) {
        if let Some(tab) = self.snap.tabs.get(index) {
            self.runtime.send(UiCommand::SelectTab { id: tab.id });
        }
    }

    fn on_select_tab1(&mut self, _: &SelectTab1, _: &mut Window, cx: &mut Context<Self>) {
        self.select_tab_at(0, cx);
    }

    fn on_select_tab2(&mut self, _: &SelectTab2, _: &mut Window, cx: &mut Context<Self>) {
        self.select_tab_at(1, cx);
    }

    fn on_select_tab3(&mut self, _: &SelectTab3, _: &mut Window, cx: &mut Context<Self>) {
        self.select_tab_at(2, cx);
    }

    fn on_select_tab4(&mut self, _: &SelectTab4, _: &mut Window, cx: &mut Context<Self>) {
        self.select_tab_at(3, cx);
    }

    fn on_select_tab5(&mut self, _: &SelectTab5, _: &mut Window, cx: &mut Context<Self>) {
        self.select_tab_at(4, cx);
    }

    fn on_select_tab6(&mut self, _: &SelectTab6, _: &mut Window, cx: &mut Context<Self>) {
        self.select_tab_at(5, cx);
    }

    fn on_select_tab7(&mut self, _: &SelectTab7, _: &mut Window, cx: &mut Context<Self>) {
        self.select_tab_at(6, cx);
    }

    fn on_select_tab8(&mut self, _: &SelectTab8, _: &mut Window, cx: &mut Context<Self>) {
        self.select_tab_at(7, cx);
    }

    fn on_select_tab9(&mut self, _: &SelectTab9, _: &mut Window, cx: &mut Context<Self>) {
        self.select_tab_at(8, cx);
    }

    /// Entry point for the runtime event pump (main.rs).
    pub fn on_runtime_event(&mut self, event: RuntimeEvent, cx: &mut Context<Self>) {
        match event {
            RuntimeEvent::Snapshot(snap) => {
                self.tab = snap.active.clone();
                // The composer is bound to the ACTIVE session: a switch parks
                // the outgoing tab's draft and adopts the incoming one's
                // during the next render. Without this, text typed for one
                // conversation rides into whichever session the switch lands
                // on — the send path targets the active tab.
                if self.snap.active_tab != snap.active_tab {
                    if let Some(old) = self.snap.active_tab {
                        // A clear-on-send still pending means the text
                        // already left (the clear lags a frame) — park empty.
                        let text = if self.clear_composer {
                            String::new()
                        } else {
                            self.composer.read(cx).value().to_string()
                        };
                        let draft = (text, std::mem::take(&mut self.staged));
                        self.tab_drafts.insert(old, draft);
                    }
                    // Also on the switch-to-nothing (last tab closed): the
                    // composer must not keep the closed session's text.
                    self.composer_restore = Some(
                        snap.active_tab
                            .and_then(|new| self.tab_drafts.remove(&new))
                            .unwrap_or_default(),
                    );
                }
                self.snap = snap;
                // Closed tabs' parked drafts go with them — the decoded
                // rasters they hold are not small — and their terminals
                // too: dropping the dock kills the shell.
                let live: std::collections::HashSet<u64> =
                    self.snap.tabs.iter().map(|t| t.id).collect();
                self.tab_drafts.retain(|id, _| live.contains(id));
                let panes_before: usize =
                    self.tab_terminals.values().map(Vec::len).sum::<usize>();
                self.tab_terminals.retain(|id, _| live.contains(id));
                self.tab_terminal_open.retain(|id| live.contains(id));
                // Tabs that died take their remote pane bindings with them —
                // the driver marks those terminals gone (ADR-0011).
                let dead_remote: Vec<String> = self
                    .remote_panes
                    .iter()
                    .filter(|(id, _)| !live.contains(id))
                    .map(|(_, b)| b.session_id.clone())
                    .collect();
                if !dead_remote.is_empty() {
                    self.remote_panes.retain(|id, _| live.contains(id));
                    for session_id in dead_remote {
                        self.runtime.send(UiCommand::TerminalPaneGone { session_id });
                    }
                }
                // Any pane that died with its tab (remote OR local) leaves
                // the Remote Terminal Mirror — report when the retain dropped any.
                let panes_after: usize =
                    self.tab_terminals.values().map(Vec::len).sum::<usize>();
                if panes_before != panes_after {
                    self.report_pane_inventory();
                }
                // The form lives only inside the page (TS ConfigFormSheet
                // unmounts with it); a page closed under an open form drops
                // it so a reopen starts clean. The provider form follows the
                // same contract, its armed delete included.
                if self.snap.models_page.is_none() && self.models_form.is_some() {
                    self.models_form = None;
                    self.models_form_subs.clear();
                }
                if self.snap.models_page.is_none() && self.provider_form.is_some() {
                    self.provider_form = None;
                    self.provider_form_subs.clear();
                    self.provider_delete_confirm = None;
                }
                if self.snap.config_section_page.is_none() {
                    // Same contract for the section form, plus the page-local
                    // gestures (the hooks fold, the armed confirms).
                    self.zconfig_form = None;
                    self.zconfig_form_subs.clear();
                    self.hooks_open_event = None;
                    self.backup_confirm = None;
                    self.skill_delete_confirm = None;
                    self.hook_delete_confirm = None;
                    self.mcp_delete_confirm = None;
                    self.agent_delete_confirm = None;
                }
                // The workflows forms live only inside the page (the TS
                // sheets unmount with it); a page closed under an open form
                // drops it so a reopen starts clean. The GATE sheet is
                // deliberately not touched: its entry lives in the config
                // panel (rendered only with the page CLOSED), so "page is
                // None" is its NORMAL state, not a close signal.
                if self.snap.workflows_page.is_none() {
                    self.workflow_start_form = None;
                    self.workflow_amend_form = None;
                    self.workflow_meta_form = None;
                    self.workflow_form_subs.clear();
                }
                // The detail page's view-local gestures (batch M): the
                // script fold and the armed delete confirm reset with the
                // workflow (the TS component's local state).
                let detail_key = self
                    .snap
                    .workflows_page
                    .as_ref()
                    .and_then(|p| p.detail.as_ref())
                    .map(|d| format!("{:?}/{}/{}", d.scope, d.name, d.instance_id));
                if detail_key != self.workflow_detail_key {
                    self.workflow_detail_key = detail_key;
                    self.workflow_script_open = false;
                    self.workflow_delete_confirm = false;
                }
                // The run page's raw toggles are run-local state (the TS
                // remount drops them with the view); a run switch or close
                // clears, a supersede re-point included.
                let raw_run = self
                    .snap
                    .workflows_page
                    .as_ref()
                    .and_then(|p| p.run.as_ref())
                    .map(|r| r.run_id.clone());
                if raw_run != self.workflow_raw_run {
                    self.workflow_raw_open.clear();
                    // The phase/step folds are run-local state too (the TS
                    // remount drops them with the view).
                    self.workflow_phase_open.clear();
                    self.workflow_step_open.clear();
                    self.workflow_raw_run = raw_run;
                }
                // The spend gesture is page-local state (TS useState); a
                // page closed under an open confirm dialog drops it.
                if self.snap.quota_page.is_none() {
                    self.quota_confirm = None;
                }
                // The files panel belongs to the session it was seeded for:
                // a session switch under the open panel re-reads the new
                // session's root (the TS FileBrowser's mount effect); with
                // no session left there is nothing to browse, so the panel
                // closes.
                if self.session_panel_open {
                    let panel_session =
                        self.snap.active.as_ref().and_then(|t| t.session_id.clone());
                    if panel_session != self.files_panel_session {
                        self.session_panel_open = panel_session.is_some();
                        if !self.session_panel_open {
                            // The expanded Git overlay is panel-local too.
                            self.git_expanded = false;
                        }
                        self.seed_files_panel();
                    }
                    if self.session_panel_page == SessionPanelPage::Git {
                        self.ensure_git_diff(cx);
                    }
                }
                // Same for the App Update page's install confirm.
                if !matches!(
                    self.snap.config_section_page.as_ref().map(|p| p.kind),
                    Some(crate::runtime::ConfigPageKind::AppUpdate)
                ) {
                    self.update_confirm = false;
                }
                self.apply_snapshot_inner(cx);
            }
            RuntimeEvent::ModelWriteResult { ok } => {
                // The TS form's `if (ok) onClose()`: a successful upsert
                // closes the form (the section reload lands via the
                // snapshot); a failure keeps it open for editing.
                if ok && self.models_form.is_some() {
                    self.models_form = None;
                    self.models_form_subs.clear();
                }
                cx.notify();
            }
            RuntimeEvent::ConfigWriteResult { ok } => {
                // The same contract for the section forms (batch I): a
                // switch or restore has no form and simply ignores this.
                if ok && self.zconfig_form.is_some() {
                    self.zconfig_form = None;
                    self.zconfig_form_subs.clear();
                    // A footer delete left armed must not survive into the
                    // next form (same rule as close_zconfig_form).
                    self.mcp_delete_confirm = None;
                    self.agent_delete_confirm = None;
                    self.hook_delete_confirm = None;
                }
                cx.notify();
            }
            RuntimeEvent::ComposerPrefill(draft) => {
                // editPending's return path: applied on the next render pass
                // (set_value is window-gated), then consumed.
                self.composer_prefill = Some(draft);
                cx.notify();
            }
            RuntimeEvent::TerminalSpawnPane { session_id, tab, cwd } => {
                // Remote Terminal (ADR-0011): the phone opened the session's
                // terminal — spawn (or replace) the tab's remote pane and
                // answer the driver with its tap.
                self.ensure_remote_pane(session_id, tab, cwd, cx);
            }
            RuntimeEvent::TerminalClosePane { tab } => {
                // The phone closed the terminal: its pane goes too (same path
                // as the pane's × button — gone-reporting rides along).
                if let Some(binding) = self.remote_panes.get(&tab) {
                    let pane = binding.pane;
                    self.close_terminal(pane, cx);
                }
            }
        }
    }

    /// Spawn-or-replace the tab's Remote Terminal pane (ADR-0011). The pane
    /// is a regular dock pane — visible, locally typable, killable — whose
    /// tap the driver writes turns through. A stale binding from a previous
    /// driver lifecycle is replaced, not reused (its tap is driver-side and
    /// gone with that lifecycle).
    fn ensure_remote_pane(
        &mut self,
        session_id: String,
        tab: u64,
        cwd: String,
        cx: &mut Context<Self>,
    ) {
        // Close a stale remote pane first: two panes for one phone pairing
        // would race over the same terminal record.
        if let Some(binding) = self.remote_panes.get(&tab) {
            let stale = binding.pane;
            self.close_terminal(stale, cx);
        }
        if self
            .tab_terminals
            .get(&tab)
            .is_some_and(|panes| panes.len() >= terminal_panel::MAX_TERMINAL_PANES)
        {
            self.runtime.send(UiCommand::TerminalPaneResult {
                session_id,
                result: Err(TerminalPaneError::Cap),
            });
            return;
        }
        // Under test the memory-dock rule applies (no PTY threads in the
        // gpui scheduler); a sink-backed tap carries the registry flow.
        #[cfg(test)]
        let spawned: Result<
            (terminal_panel::TerminalDock, terminal_panel::RemotePaneTap),
            TerminalPaneError,
        > = Ok((
            terminal_panel::spawn_memory_dock(cx),
            terminal_panel::RemotePaneTap::in_memory_for_test(),
        ));
        #[cfg(not(test))]
        let spawned: Result<
            (terminal_panel::TerminalDock, terminal_panel::RemotePaneTap),
            TerminalPaneError,
        > = terminal_panel::spawn_dock(Some(&cwd), cx.entity().downgrade(), cx)
            .map_err(TerminalPaneError::Failed);
        match spawned {
            Ok((dock, tap)) => {
                let pane = dock.view.entity_id();
                self.tab_terminals.entry(tab).or_default().push(dock);
                // Show the dock: a hidden pane defeats the point (the user
                // walks up to the Mac and continues typing).
                self.tab_terminal_open.insert(tab);
                self.remote_panes.insert(
                    tab,
                    RemotePaneBinding { pane, session_id: session_id.clone() },
                );
                self.runtime.send(UiCommand::TerminalPaneResult {
                    session_id,
                    result: Ok(tap),
                });
                self.report_pane_inventory();
                cx.notify();
            }
            Err(e) => {
                self.runtime.send(UiCommand::TerminalPaneResult {
                    session_id,
                    result: Err(e),
                });
            }
        }
    }

    /// Reconcile the row projection with the active tab's messages. This is
    /// the identity-cache port: rows are keyed by message id; only new
    /// messages build new state entities, and only changed parts update.
    fn apply_snapshot_inner(&mut self, cx: &mut Context<Self>) {
        // The approval card rides as the LAST row: take it off first so the
        // reset/append bookkeeping below only ever deals with message rows
        // (render's reconcile_card puts the current card back at the end).
        if self.card_row {
            let count = self.rows.len() + 1;
            self.scroller
                .update(cx, |state, cx| state.splice(count - 1..count, 0, cx));
            self.card_row = false;
        }
        let messages = self
            .tab
            .as_mut()
            .map(|t| std::mem::take(&mut t.messages))
            .unwrap_or_default();
        // Reset expanded file rows when the change-detail modal opens on a
        // different turn or closes; auto-expand a single-file turn once ready.
        let open_turn = self
            .tab
            .as_ref()
            .and_then(|t| t.change_detail.as_ref())
            .map(|d| d.turn_ref.clone());
        if self.change_detail_turn != open_turn {
            self.change_detail_turn = open_turn;
            self.change_detail_auto_expanded = false;
            self.expanded_change_files.clear();
        }
        // Reset the history dialog's Active/Archived filter whenever the dialog
        // closes or drills into a different project.
        let history_ws = if self.snap.history.open {
            self.snap
                .history
                .selected
                .as_ref()
                .map(|s| s.workspace_path.clone())
        } else {
            None
        };
        if self.history_selected_workspace != history_ws {
            self.history_selected_workspace = history_ws;
            self.history_archived_only = false;
        }
        if !self.change_detail_auto_expanded {
            if let Some(detail) = self.tab.as_ref().and_then(|t| t.change_detail.as_ref()) {
                if detail.status == crate::runtime::ChangeDetailStatus::Ready {
                    self.change_detail_auto_expanded = true;
                    if detail.files.len() == 1 {
                        self.expanded_change_files
                            .insert(detail.files[0].path.clone());
                    }
                }
            }
        }
        // The dialog's hunks become diff component states once per content
        // change (the fields are passed separately: `files` borrows the tab).
        let change_files: &[ChangeFile] =
            match self.tab.as_ref().and_then(|t| t.change_detail.as_ref()) {
                Some(detail) if detail.status == crate::runtime::ChangeDetailStatus::Ready => {
                    &detail.files
                }
                _ => &[],
            };
        sync_change_diffs(
            &mut self.change_diffs,
            &mut self.change_diff_src,
            change_files,
            cx,
        );
        let session_id = self.tab.as_ref().and_then(|t| t.session_id.clone());
        let session_changed = self.rows_session != session_id;
        if session_changed {
            self.rows.clear();
            self.rows_session = session_id;
            // The plan strip folds back on a session switch (the TS screen
            // remounts, so its uncontrolled `<details>` resets).
            self.plan_open = false;
            self.edit_row = None;
            self.background_detail = None;
            self.background_detail_expanded.clear();
            self.background_detail_scroll = gpui::ScrollHandle::new();
            self.scroller.update(cx, |state, cx| state.reset(0, cx));
        } else if let Some(ref open_key) = self.background_detail {
            let still_present = self
                .tab
                .as_ref()
                .is_some_and(|t| t.background.iter().any(|item| item.key() == *open_key));
            if !still_present {
                self.background_detail = None;
                self.background_detail_expanded.clear();
                self.background_detail_scroll = gpui::ScrollHandle::new();
            }
        }

        // Prefix stability: any id mismatch inside the existing range means a
        // replay rewrote history — or an older page PREPENDED (load-earlier):
        // the old rows still appear, shifted right by k. Build the k new rows
        // and PREPEND them, preserving the scroll anchor (ChatView's prepend
        // anchoring); a seam merge rewrites the boundary row's id, which
        // falls through to the full rebuild.
        let prefix_stable = !session_changed
            && self
                .rows
                .iter()
                .zip(messages.iter())
                .all(|(row, msg)| row.id == msg.id);
        if !prefix_stable && !session_changed && messages.len() > self.rows.len() {
            let k = messages.len() - self.rows.len();
            let suffix_stable = !self.rows.is_empty()
                && self
                    .rows
                    .iter()
                    .zip(messages[k..].iter())
                    .all(|(row, msg)| row.id == msg.id);
            if suffix_stable {
                let mut head: Vec<RowModel> =
                    messages[..k].iter().map(|m| new_row(m, cx)).collect();
                head.append(&mut self.rows);
                self.rows = head;
                self.scroller.update(cx, |state, cx| {
                    state.prepend(k, cx);
                });
            } else {
                self.rows.clear();
                for msg in &messages {
                    self.rows.push(new_row(msg, cx));
                }
                self.scroller
                    .update(cx, |state, cx| state.reset(messages.len(), cx));
            }
        } else if !prefix_stable {
            self.rows.clear();
            for msg in &messages {
                self.rows.push(new_row(msg, cx));
            }
            self.scroller
                .update(cx, |state, cx| state.reset(messages.len(), cx));
        }

        // Append new messages as rows.
        if messages.len() > self.rows.len() {
            let added = messages.len() - self.rows.len();
            for msg in &messages[self.rows.len()..] {
                self.rows.push(new_row(msg, cx));
            }
            self.scroller.update(cx, |state, cx| {
                state.append(added, cx);
            });
        }

        // Sync part views in place. Streaming lands on the last message, but
        // on V2 an update PATCHES its entity wherever it sits — a tool card
        // created earlier that settles after a later one, a compaction row
        // that ends after the user already sent the next prompt — so every
        // row is checked; an unchanged part compares equal and costs nothing.
        let mut changed_rows: Vec<usize> = Vec::new();
        for (index, (row, msg)) in self.rows.iter_mut().zip(messages.iter()).enumerate() {
            let mut changed = false;
            if row.mid != msg.mid {
                row.mid = msg.mid.clone();
                changed = true;
            }
            if row.file_changes != msg.file_changes {
                row.file_changes = msg.file_changes.clone();
                changed = true;
            }
            if row.turn_ref != msg.turn_ref {
                row.turn_ref = msg.turn_ref.clone();
                changed = true;
            }
            for (view, part) in row.parts.iter_mut().zip(msg.parts.iter()) {
                changed |= sync_part_view(view, part, cx);
            }
            if msg.parts.len() > row.parts.len() {
                for part in &msg.parts[row.parts.len()..] {
                    row.parts.push(new_part_view(part, msg.role, cx));
                }
                changed = true;
            }
            if changed {
                changed_rows.push(index);
            }
        }

        if !changed_rows.is_empty() {
            self.scroller.update(cx, |state, cx| {
                for index in changed_rows {
                    state.remeasure_items(index..index + 1, cx);
                }
            });
        }
        if let Some(tab) = self.tab.as_mut() {
            tab.messages = messages;
        }
        // An edit in flight whose row vanished (the rewind already rewrote
        // the tail, or the reload dropped it) is stale — drop it.
        if let Some((id, _, _)) = self.edit_row.as_ref() {
            if !self.rows.iter().any(|r| &r.id == id) {
                self.edit_row = None;
            }
        }
        cx.notify();
    }

    /// Rebuilds the approval card entity when the pending ask changed
    /// (request id + channel) and keeps the scroller's trailing card row in
    /// place. Runs in render: the card's Textarea/TextView state entities
    /// need a window to be created.
    fn reconcile_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use protocol::approval::PendingAsk;
        let key = self
            .tab
            .as_ref()
            .and_then(|t| t.approval.as_ref())
            .map(|a| (a.request_id(), matches!(a, PendingAsk::Elicitation(_))));
        let current = self.card.as_ref().map(|c| c.read(cx).key());
        if key != current {
            self.card = self
                .tab
                .as_ref()
                .and_then(|t| t.approval.clone())
                .map(|ask| cx.new(|cx| ApprovalCard::new(window, ask, cx)));
        }
        if self.card.is_some() && !self.card_row {
            self.scroller.update(cx, |state, cx| state.append(1, cx));
            self.card_row = true;
        }
    }

    fn submit_composer(&mut self, cx: &mut Context<Self>) {
        let value = self.composer.read(cx).value().to_string();
        let text = value.trim().to_string();
        // The outbox's drafts plus the server queue's items at rest — what
        // the tray lists (a press with an empty outbox promotes the server
        // queue's first item).
        let pending = self
            .tab
            .as_ref()
            .map(|t| {
                t.pending.len()
                    + t.server_queue
                        .iter()
                        .filter(|item| item.at_rest() && !item.edit_locked)
                        .count()
            })
            .unwrap_or(0);
        if text.is_empty() && self.staged.is_empty() {
            // The agent-client convention (ChatView.tsx:679): an EMPTY
            // composer with queued follow-ups force-sends the queue head,
            // interrupting the running turn. Never hijack an empty press while
            // rewriting a queued item in place.
            let editing_queue = self
                .tab
                .as_ref()
                .and_then(|t| t.queue_editing.as_ref())
                .is_some();
            if pending > 0 && !editing_queue {
                self.runtime.send(UiCommand::ForceSendPending);
            }
            return;
        }
        // set_value needs a window; the clear is applied on the next render
        // pass (see Render::render). The prompt leaves now — SessionCore
        // queues the draft when a turn is running (the ChatView pending
        // flow), so the composer clearing a frame later loses nothing.
        self.clear_composer = true;
        let images = self.take_staged();
        self.runtime.send(UiCommand::SendPrompt { text, images });
        cx.notify();
    }

    // -- "/" completion menu (batch K, ChatView.tsx `Composer`) -------------

    /// The menu derived from the LIVE composer text: the word under the
    /// caret, its matching entries ("/" → bridge commands, "@" → the fs
    /// listing of the token's directory, req 0.7), the dismissal memory,
    /// and the clamped highlight. `None` when there is neither token.
    fn slash_menu(&self, cx: &App) -> Option<SlashMenuState> {
        let state = self.composer.read(cx);
        let value = state.value();
        let caret = state.cursor();
        let (start, end) = slash_token_range(&value, caret)
            .or_else(|| mention_token_range(&value, caret))?;
        let token = value[start..end].to_string();
        let matches = if token.starts_with('@') {
            mention_items(&token, &self.snap.mention_listings)
        } else {
            let commands = self.tab.as_ref()?.available_commands.clone();
            slash_matches(&token, &commands)
                .into_iter()
                .map(|c| {
                    // The TS row composes `description — hint`; fold the
                    // hint in here so the menu stays one shape.
                    let mut desc = c.description.clone().unwrap_or_default();
                    if let Some(hint) = c.input.as_ref().and_then(|i| i.hint.as_deref()) {
                        if !hint.is_empty() {
                            if desc.is_empty() {
                                desc = hint.to_string();
                            } else {
                                desc = format!("{desc} — {hint}");
                            }
                        }
                    }
                    CompleteItem {
                        label: c.name.clone(),
                        insert: format!("/{} ", c.name),
                        desc: (!desc.is_empty()).then_some(desc),
                        dir: false,
                    }
                })
                .collect()
        };
        if matches.is_empty() {
            return None;
        }
        let open = self.slash_dismissed.as_deref() != Some(token.as_str());
        let highlight = self.slash_highlight.min(matches.len() - 1);
        Some(SlashMenuState {
            token,
            start,
            end,
            matches,
            open,
            highlight,
        })
    }

    /// The @-mention fetch trigger (req 0.7): called on every composer
    /// edit — a directory the snapshot does not hold (and is not already
    /// in flight) gets one listing request; cache hits cost nothing.
    /// In-flight dedupe rides the driver's session-scoped `mention_pending`
    /// (mirrored into the snapshot): a FAILED listing leaves neither a
    /// cache entry nor a pending guard, so the next keystroke retries —
    /// and a request from one session can never wedge another's guard.
    fn sync_mention_listing(&mut self, cx: &App) {
        let state = self.composer.read(cx);
        let value = state.value();
        let caret = state.cursor();
        let Some((start, end)) = mention_token_range(&value, caret) else {
            return;
        };
        let token = &value[start..end];
        self.sync_mention_listing_for(token);
    }

    fn sync_mention_listing_for(&mut self, token: &str) {
        let dir = mention_dir_of(token);
        if self.snap.mention_listings.contains_key(&dir) {
            return;
        }
        if self.snap.mention_pending.as_deref() == Some(dir.as_str()) {
            return; // in flight
        }
        self.runtime.send(UiCommand::MentionList { path: dir });
    }

    /// One intercepted keystroke while the menu is open (the TS capture
    /// handler): arrows clamp, Tab/Enter commit, Escape dismisses until the
    /// query changes. Returns whether the key was consumed.
    fn on_slash_key(&mut self, key: SlashKey, cx: &mut Context<Self>) -> bool {
        let Some(menu) = self.slash_menu(cx) else {
            return false;
        };
        if !menu.open {
            return false;
        }
        match key {
            SlashKey::Up => self.slash_highlight = menu.highlight.saturating_sub(1),
            SlashKey::Down => {
                self.slash_highlight = (menu.highlight + 1).min(menu.matches.len() - 1)
            }
            SlashKey::Commit => {
                self.stage_slash_select(cx);
                return true;
            }
            SlashKey::Dismiss => {
                // Stay closed for THIS query; any edit reopens (TS
                // `dismissedToken !== token`).
                self.slash_dismissed = Some(menu.token);
            }
        }
        cx.notify();
        true
    }

    /// Commits one menu entry into the draft (TS `select`): the token is
    /// replaced by the entry's insert text ("/name " for a command,
    /// "@/dir/name/" for a mention directory, "@/dir/name " for a file),
    /// the caret parks right after it, and the inserted token joins the
    /// dismissal memory so the menu does not instantly reopen.
    fn stage_slash_select(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = self.slash_menu(cx) else {
            return;
        };
        self.stage_slash_select_at(menu.highlight, cx);
    }

    fn stage_slash_select_at(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(menu) = self.slash_menu(cx) else {
            return;
        };
        let Some(item) = menu.matches.get(index) else {
            return;
        };
        let inserted = item.insert.clone();
        let is_dir = item.dir;
        let value = self.composer.read(cx).value().to_string();
        let mut text = String::with_capacity(value.len() + inserted.len());
        text.push_str(&value[..menu.start]);
        text.push_str(&inserted);
        text.push_str(value[menu.end..].trim_start());
        let caret = menu.start + inserted.len();
        self.pending_slash_insert = Some(PendingSlashInsert {
            text: text.clone(),
            position: caret_position_of(&text, caret),
        });
        // Directory mentions keep drilling: keep the menu open and fetch the
        // selected subdirectory's listing immediately. Leaf entries dismiss
        // the menu for what just landed.
        if is_dir {
            self.slash_dismissed = None;
            self.sync_mention_listing_for(&inserted);
        } else {
            self.slash_dismissed = Some(inserted.trim_end().to_string());
        }
        self.slash_highlight = 0;
        self.slash_token = None;
        cx.notify();
    }

    /// Opens the image lightbox (K2): a message echo or a file preview hands
    /// over its decoded raster.
    pub(crate) fn open_lightbox(
        &mut self,
        src: Arc<gpui::Image>,
        caption: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.lightbox = Some(Lightbox { src, caption });
        cx.notify();
    }

    /// The drafts to put on the wire for `text`, or None when nothing to
    /// send (TS: the send button disables on `!value.trim() && !images`).
    fn outgoing_prompt(&self, text: &str) -> Option<(String, Vec<AttachmentDraft>)> {
        let text = text.trim().to_string();
        if text.is_empty() && self.staged.is_empty() {
            return None;
        }
        let images = self.staged.iter().map(|s| s.draft.clone()).collect();
        Some((text, images))
    }

    fn take_staged(&mut self) -> Vec<AttachmentDraft> {
        std::mem::take(&mut self.staged)
            .into_iter()
            .map(|s| s.draft)
            .collect()
    }

    // -- attachment staging (ChatView addFiles / onPaste / drag-drop) ------

    pub(crate) fn insert_session_file_reference(
        &mut self,
        path: &str,
        is_dir: bool,
        cx: &mut Context<Self>,
    ) {
        if self
            .snap
            .active
            .as_ref()
            .and_then(|t| t.session_id.as_ref())
            .is_none()
        {
            return;
        }
        self.append_to_composer(format_session_file_reference(path, is_dir), cx);
    }

    fn append_to_composer(&mut self, tail: String, cx: &mut Context<Self>) {
        if tail.is_empty() {
            return;
        }
        match &mut self.composer_append {
            Some(existing) => {
                if !existing.is_empty() && !existing.ends_with(char::is_whitespace) {
                    existing.push(' ');
                }
                existing.push_str(&tail);
            }
            None => self.composer_append = Some(tail),
        }
        cx.notify();
    }

    fn on_session_file_dropped(&mut self, drag: &SessionFileDrag, cx: &mut Context<Self>) {
        self.insert_session_file_reference(
            &drag.path,
            drag.kind == protocol::hub::FsEntryKind::Dir,
            cx,
        );
    }

    /// Runs one batch of raw inputs through the pipeline off the main
    /// thread and stages the survivors, enforcing the MAX_IMAGES cap with a
    /// notice (TS `chat.attachLimit`).
    fn stage_inputs(&mut self, inputs: Vec<StageInput>, cx: &mut Context<Self>) {
        if inputs.is_empty() {
            return;
        }
        let budget = MAX_IMAGES.saturating_sub(self.staged.len());
        if budget == 0 {
            self.notice = Some(t!("chat.attachLimit").into_owned());
            cx.notify();
            return;
        }
        let mut inputs = inputs;
        if inputs.len() > budget {
            inputs.truncate(budget);
            self.notice = Some(t!("chat.attachLimit").into_owned());
        }
        let prepare = cx.background_executor().spawn(async move {
            inputs
                .into_iter()
                .map(|i| (prepare_image(&i.bytes, &i.mime), i.mime))
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let results = prepare.await;
            if let Some(entity) = this.upgrade() {
                let _ = cx.update_entity(&entity, |this, cx| this.apply_prepared(results, cx));
            }
        })
        .detach();
    }

    /// Lands prepared drafts on the main thread: stage the good ones, note
    /// the failures (TS `imageTooLarge` / `attachFailed` toasts).
    fn apply_prepared(
        &mut self,
        results: Vec<(Result<AttachmentDraft, PrepareError>, String)>,
        cx: &mut Context<Self>,
    ) {
        for (result, mime) in results {
            match result {
                Ok(draft) => {
                    self.staged.push(StagedImage {
                        render: render_image_of(&draft),
                        draft,
                    });
                }
                Err(PrepareError::TooLarge) => {
                    self.notice = Some(format!("{mime} is too large (over 5 MB passthrough cap)"));
                }
                Err(PrepareError::Unsupported) => {
                    self.notice = Some(format!("{}: {mime}", t!("chat.attachFailed")));
                }
            }
        }
        cx.notify();
    }

    /// Removes one staged image (the thumbnail's ×).
    fn remove_staged(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.staged.len() {
            self.staged.remove(index);
            cx.notify();
        }
    }

    /// One thought card's manual toggle (ThoughtCard `touched` + `setOpen`):
    /// the new state is the NEGATION of what the click visually toggled —
    /// `open_now` is the fold state the card rendered with (auto or manual),
    /// so the first click on an auto-open streaming card collapses it and
    /// keeps it that way even after the stream moves on.
    fn set_thought_fold(
        &mut self,
        row_id: &str,
        part_index: usize,
        open_now: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.rows.iter_mut().find(|r| r.id == row_id) else {
            return;
        };
        if let Some(PartView::Markdown {
            thought: true,
            fold,
            ..
        }) = row.parts.get_mut(part_index)
        {
            *fold = Some(!open_now);
            cx.notify();
        }
    }

    /// A settled thought card's "show all" toggle (batch U): lifts (or
    /// restores) the preview cap for that one card.
    fn toggle_thought_full(&mut self, row_id: &str, part_index: usize, cx: &mut Context<Self>) {
        let key = (row_id.to_string(), part_index);
        if !self.thought_full.remove(&key) {
            self.thought_full.insert(key);
        }
        cx.notify();
    }

    /// One tool card's expand toggle (E2 — the TS `<details>` summary click):
    /// flips the part's manual fold.
    fn set_tool_expanded(
        &mut self,
        row_id: &str,
        part_index: usize,
        expanded_now: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.rows.iter_mut().find(|r| r.id == row_id) else {
            return;
        };
        if let Some(PartView::ToolCall { expanded, .. }) = row.parts.get_mut(part_index) {
            *expanded = !expanded_now;
            cx.notify();
        }
    }

    /// A compaction divider's summary fold (see [`render_compaction_row`]).
    fn set_compaction_expanded(
        &mut self,
        row_id: &str,
        part_index: usize,
        expanded_now: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.rows.iter_mut().find(|r| r.id == row_id) else {
            return;
        };
        if let Some(PartView::Compaction { expanded, .. }) = row.parts.get_mut(part_index) {
            *expanded = !expanded_now;
            cx.notify();
        }
    }

    /// Pin one aggregated tool-run card open or shut (the TS ToolRunCard's
    /// `open` state; runs are collapsed by default).
    fn set_tool_run_open(
        &mut self,
        row_id: &str,
        start_index: usize,
        open_now: bool,
        cx: &mut Context<Self>,
    ) {
        self.tool_run_open
            .insert((row_id.to_string(), start_index), open_now);
        cx.notify();
    }

    /// A row copy landed (E4 — ActionBarPrimitive.Copy): hold the row's
    /// checkmark for a beat, then clear it. The clipboard write itself
    /// happens at the click site (`App::write_to_clipboard`).
    fn mark_copied(&mut self, row_id: &str, cx: &mut Context<Self>) {
        self.copied_row = Some(row_id.to_string());
        cx.notify();
        let row_id = row_id.to_string();
        let clear = cx.background_executor().timer(Duration::from_millis(1400));
        cx.spawn(async move |this, cx| {
            clear.await;
            if let Some(entity) = this.upgrade() {
                let _ = cx.update_entity(&entity, |wb, cx| {
                    if wb.copied_row.as_deref() == Some(&row_id) {
                        wb.copied_row = None;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Same beat for a code block's copy check (req 0.2).
    fn mark_code_copied(&mut self, key: u64, cx: &mut Context<Self>) {
        self.copied_code = Some(key);
        cx.notify();
        let clear = cx.background_executor().timer(Duration::from_millis(1400));
        cx.spawn(async move |this, cx| {
            clear.await;
            if let Some(entity) = this.upgrade() {
                let _ = cx.update_entity(&entity, |wb, cx| {
                    if wb.copied_code == Some(key) {
                        wb.copied_code = None;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// A terminal pane rang its bell (req 2.9): no sound — the OS owns that
    /// surface — a notice says so, throttled to one per window so a bell
    /// storm does not spam the composer line. The notice is transient: it
    /// expires on its own (the composer's clear-on-send used to be the ONLY
    /// way out, pinning a red line over a quiet composer). The text guard
    /// leaves a NEWER notice (attach error, spawn failure) untouched.
    pub(crate) fn terminal_bell(&mut self, cx: &mut Context<Self>) {
        let now = now_ms();
        if self.bell_last_at.is_some_and(|at| now.saturating_sub(at) < 10_000) {
            return;
        }
        self.bell_last_at = Some(now);
        let text = t!("chat.terminalBell").into_owned();
        self.notice = Some(text.clone());
        cx.notify();
        let clear = cx.background_executor().timer(Duration::from_secs(8));
        cx.spawn(async move |this, cx| {
            clear.await;
            if let Some(entity) = this.upgrade() {
                let _ = cx.update_entity(&entity, |wb, cx| {
                    if wb.notice.as_deref() == Some(text.as_str()) {
                        wb.notice = None;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    // -- sections ----------------------------------------------------------

    fn render_status_bar(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (dot_color, label) = match &self.snap.phase {
            Phase::Connected => (theme.accent, self.snap.phase.label()),
            phase @ (Phase::Bootstrapping
            | Phase::Discovering
            | Phase::Reconnecting
            | Phase::TokenGuide { .. }) => (theme.muted_foreground, phase.label()),
            Phase::Failed(_) => (theme.danger, self.snap.phase.label()),
        };

        // Left cluster (batch U — user: "the left side carried nothing
        // actionable"): the hub's version while connected (the phase label
        // only while there is no hub to name), the running-session count
        // or the active turn, then any transient
        // note. The hub address left the bar — it lives in the settings
        // drawer's server book, where it can be acted on. The number is the
        // HUB's, not the active tab's bridge: bridges outlive a hub
        // self-upgrade (they re-register by heartbeat), so a tab-scoped
        // version read stale right after an upgrade and swapped per tab —
        // a global bar wants a global number (user, 2026-10-28).
        let hub = self
            .snap
            .hub_version
            .as_deref()
            .filter(|_| matches!(self.snap.phase, Phase::Connected))
            .map(|v| format!("hub {v}"));
        let activity = if self.snap.running_session_count > 0 {
            Some(format!(
                "{} session{} running",
                self.snap.running_session_count,
                if self.snap.running_session_count == 1 {
                    ""
                } else {
                    "s"
                }
            ))
        } else if self.tab.as_ref().is_some_and(|t| t.running) {
            Some("turn running".to_string())
        } else {
            None
        };
        // Background work (V2) rides the same segment: "2 sessions running ·
        // 3 in background". While nothing runs in the foreground it opens the
        // segment on its own — that is the session page's other thing going
        // on, and the only number a stop button would otherwise hide.
        let background = self.snap.background_count;
        let activity = match (activity, background) {
            (None, 0) => None,
            (None, n) => Some(crate::i18n::fill(
                &t!("chat.activityBackgroundCount"),
                &[("count", &n.to_string())],
            )),
            (Some(text), 0) => Some(text),
            (Some(text), n) => Some(format!(
                "{} · {}",
                text,
                crate::i18n::fill(&t!("chat.activityBackgroundCount"), &[("count", &n.to_string())])
            )),
        };
        let mut bar = div()
            .flex()
            .items_center()
            .gap_3()
            .h_9()
            .px_3()
            .flex_none()
            .relative()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .child(div().size_2().flex_none().rounded_full().bg(dot_color))
            // The left cluster owns the slack: every segment truncates so a
            // long note can never push the right cluster off-screen.
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .id("status-hub")
                            .test_support()
                            .min_w_0()
                            .truncate()
                            .text_size(ui_text(10.))
                            .text_color(theme.foreground)
                            .child(hub.unwrap_or_else(|| label.to_string())),
                    )
                    .when_some(activity, |this, text| {
                        let picks_background = background > 0;
                        let wb = cx.entity();
                        this.child(
                            div()
                                .id("status-activity")
                                .test_support()
                                .flex_none()
                                .text_size(ui_text(10.))
                                .text_color(if picks_background {
                                    theme.muted_foreground
                                } else {
                                    theme.accent
                                })
                                .when(picks_background, |this| {
                                    // Jumps to the session page's background
                                    // section — the number is a way in.
                                    this.cursor_pointer().on_click(move |_, _window, cx| {
                                        wb.update(cx, |this, cx| this.open_background_panel(cx));
                                    })
                                })
                                .child(text),
                        )
                    })
                    .when_some(self.snap.bootstrap_note.clone(), |this, note| {
                        this.child(
                            div()
                                .id("status-bar-note")
                                .test_support()
                                .min_w_0()
                                .truncate()
                                .text_size(ui_text(10.))
                                .text_color(theme.muted_foreground)
                                .child(note),
                        )
                    }),
            );

        if let Phase::Failed(message) = &self.snap.phase {
            bar = bar.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(ui_text(10.))
                    .text_color(theme.danger)
                    .child(message.clone()),
            );
            let runtime = self.runtime.clone();
            bar = bar.child(
                Button::new("retry")
                    .secondary()
                    .small()
                    .label(t!("common.retry").into_owned())
                    .on_click(move |_, _, _| runtime.send(UiCommand::Retry)),
            );
        }

        // Right cluster: the hub's preformatted quota dock line (ADR-0021) —
        // byte-identical to the TUI's bottom dock and the mobile title bar's
        // tail segment, refreshed at connect and each turn end. Global account
        // state, so it sits opposite the bridge/activity cluster. It takes
        // whatever width the left cluster leaves free (no pixel cap — the
        // line used to clip while half the bar stood empty) and only
        // truncates past 60% of the bar, so an absurd line still cannot
        // push the left cluster off-screen.
        let mut right = div()
            .flex()
            .items_center()
            .gap_3()
            .ml_auto()
            .flex_none()
            .min_w_0()
            .max_w(relative(0.6));
        if let Some(dock) = self.snap.quota_dock.clone() {
            right = right.child(
                div()
                    .id("status-quota-dock")
                    .test_support()
                    .min_w_0()
                    .truncate()
                    .text_size(ui_text(10.))
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground)
                    .child(dock),
            );
        }
        bar = bar.child(right);
        bar.into_any_element()
    }

    // -- dock ----------------------------------------------------------------

    /// The left dock (ADR-0009's dock-style window): a rail of toggles plus
    /// the docked sessions panel, resizable against the chat area through
    /// the splitter (`ResizableState` keeps the dragged width across
    /// collapse/expand and config-page round trips). Collapsed, the rail
    /// alone remains. Settings and quota are NOT docked panels — they open
    /// the right overlay drawer (`Self::render_drawer`), leaving this layout
    /// untouched underneath.
    fn render_dock(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        // The rail: the sessions dock toggle, then the two drawer toggles.
        let mut rail = div()
            .w(px(RAIL_WIDTH))
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .p_1()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.title_bar);
        rail = rail.child(self.render_rail_button(
            "sessions",
            KitIconName::MessageSquare,
            "Sessions — live sessions, history, and the ⌘K search",
            cx,
        ));
        rail = rail.child(self.render_rail_settings(cx));
        rail = rail.child(self.render_rail_quota(cx));
        // The terminal's visible door: the ⌃` binding alone left the dock
        // undiscoverable. Painted as selected while the ACTIVE tab's
        // terminal is open (the dock is per-tab, the door is one slot).
        rail = rail.child(self.render_rail_terminal(cx));

        if !self.dock_open {
            // Collapsed: the rail plus the chat area at full width.
            return div()
                .flex()
                .flex_1()
                .min_h_0()
                // min_w_0: without it the row lays out at its min-content
                // (a wide dock + the chat floor) instead of the window —
                // the whole point of the shrink bug.
                .min_w_0()
                .child(rail)
                .child(self.render_chat_area(cx))
                .into_any_element();
        }
        let panel = self.render_sidebar(cx);
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(rail)
            .child(
                div().flex().flex_1().min_w_0().min_h_0().child(
                    h_resizable("dock-split")
                        .with_state(&self.dock_sizes)
                        .child(
                            resizable_panel()
                                .size(px(280.))
                                .size_range(px(200.)..px(520.))
                                // flex_none (shrink 0) kept the dragged
                                // width while the window shrank, pushing
                                // the chat column past the right edge
                                // (2026-10-21): the dock still never
                                // GROWS, but under pressure it yields
                                // down to its 200px floor and the chat
                                // keeps a usable width.
                                .flex_grow_0()
                                .flex_shrink_1()
                                .child(panel),
                        )
                        .child(resizable_panel().child(self.render_chat_area(cx))),
                ),
            )
            .into_any_element()
    }

    /// The chat area: the chat column alone, or split against the right
    /// session panel while it is open (its own splitter — the left dock's
    /// sizes are a different pair).
    fn render_chat_area(&self, cx: &Context<Self>) -> AnyElement {
        if !self.session_panel_open {
            return self.render_chat_column(cx);
        }
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(
                h_resizable("session-split")
                    .with_state(&self.session_dock_sizes)
                    .child(resizable_panel().child(self.render_chat_column(cx)))
                    .child(
                        resizable_panel()
                            .size(px(320.))
                            .size_range(px(280.)..px(480.))
                            // Same pressure rule as the dock split's panel.
                            .flex_grow_0()
                            .flex_shrink_1()
                            .child(self.render_session_panel(cx)),
                    ),
            )
            .into_any_element()
    }

    /// The chat column both dock states share: tab strip, the scroller, the
    /// tab's standing notice, the ephemeral toast strip, and the composer.
    fn render_chat_column(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let runtime = self.runtime.clone();
        // The guided setup card replaces the column while it is up
        // (requirements §3.1): there is no hub to chat with yet, and the
        // exact write needs full-width visibility.
        if let Phase::TokenGuide {
            path,
            preview,
            error,
        } = &self.snap.phase
        {
            return self.render_token_guide(path, preview, error.as_deref(), cx);
        }
        let toast = self.snap.toast.clone();
        // The tab's standing notice (a rejected prompt's reason, a failed
        // turn's; TS `notice` on those paths). Resolved at paint, so a locale
        // switch repaints it.
        let notice = self.tab.as_ref().and_then(|t| t.notice.as_ref()).map(|n| {
            n.text.clone().unwrap_or_else(|| {
                crate::i18n::fill(
                    &t!("notice.promptRejected"),
                    &[("reason", n.reason.as_str())],
                )
            })
        });
        // The chat stack (everything above the terminal dock): tab strip,
        // plan bar, scroller, notice, toast, composer — the v_resizable
        // split's top panel while the terminal is open.
        let chat_stack = div()
            .id("chat-drop-zone")
            .test_support()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            // The hard width guarantee (2026-10-21): narrow windows CLIP the
            // stack's wide min-contents instead of pushing the column past
            // the window's right edge.
            .overflow_hidden()
            .border_1()
            .border_color(theme.background.opacity(0.0))
            .drag_over::<SessionFileDrag>(|this, _, _, cx| {
                this.border_color(cx.theme().accent)
                    .bg(cx.theme().accent.opacity(0.05))
            })
            .on_drop(cx.listener(|this, drag: &SessionFileDrag, _window, cx| {
                this.on_session_file_dropped(drag, cx);
            }))
            .child(self.render_tab_strip(cx))
            // The plan/todo strip (E3 — ChatScreen's PlanPanel above the
            // chat): only with entries from the active session's `plan`
            // update.
            .when_some(
                self.tab
                    .as_ref()
                    .and_then(|t| t.plan_entries.clone())
                    .filter(|entries| !entries.is_empty()),
                |this, entries| this.child(self.render_plan_bar(&entries, cx)),
            )
            .child(self.render_chat(cx))
            // The tab's standing notice outlasts the toast below it: it
            // stays until the dismiss click or a later prompt goes out.
            .when_some(notice, |this, text| {
                this.child(render_notice_banner(&runtime, &text, &theme))
            })
            // The ephemeral toast strip (notify-toast semantics: approval
            // requested in a non-active session, attachment notices…),
            // tinted by its level.
            .when_some(toast, |this, toast| {
                this.child(render_toast_strip(&runtime, &toast, &theme))
            })
            .child(self.render_composer(cx));
        // The active tab's terminal dock: per-tab open flag, per-tab shell
        // (a dock exists while hidden too — the flag only paints).
        let open_terminal = self
            .snap
            .active_tab
            .filter(|id| self.tab_terminal_open.contains(id));
        if open_terminal.is_none() {
            // The plain column: the stack fills it as before.
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(chat_stack)
                .into_any_element();
        }
        // The terminal dock: a v_resizable split under the chat stack (the
        // left dock's h_resizable pattern turned vertical). Sizes are
        // view-local and reset on a viewport-width change like the others.
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(
                v_resizable("terminal-split")
                    .with_state(&self.terminal_sizes)
                    .child(
                        resizable_panel()
                            .size(px(420.))
                            .size_range(px(160.)..px(6000.))
                            .flex_shrink_1()
                            .child(chat_stack),
                    )
                    .child(
                        resizable_panel()
                            .size(px(240.))
                            .size_range(px(80.)..px(2000.))
                            .child(terminal_panel::render_terminal_panel(
                                open_terminal
                                    .and_then(|id| self.tab_terminals.get(&id))
                                    .map(|panes| panes.as_slice()),
                                open_terminal,
                                self.active_workspace()
                                    .as_deref()
                                    .map(crate::file_browser::root_name)
                                    .as_deref(),
                                cx,
                            )),
                    ),
            )
            .into_any_element()
    }

    /// The guided remote-access setup card (Phase::TokenGuide): the exact
    /// file write a confirmation performs, shown in full before any button
    /// can trigger it (requirements §3.1 — never silently).
    fn render_token_guide(
        &self,
        path: &str,
        preview: &str,
        error: Option<&str>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let runtime = self.runtime.clone();
        let mut card = div()
            .flex()
            .flex_col()
            .gap_3()
            .max_w(px(640.))
            .w_full()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .child(
                div()
                    .text_size(ui_text(14.))
                    .text_color(theme.foreground)
                    .child(t!("connect.enableRemote").into_owned()),
            )
            .child(
                div()
                    .text_size(ui_text(13.))
                    .text_color(theme.muted_foreground)
                    .child(
                        "No hub is running and the config has no access token. Confirming \
                         writes the token below into your zcode-acp config, then starts the hub.",
                    ),
            )
            .child(
                div()
                    .text_size(ui_text(13.))
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.foreground)
                    .child(path.to_string()),
            )
            .child(
                div()
                    .id("token-preview")
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .w_full()
                    .p_3()
                    .rounded_md()
                    .bg(theme.border)
                    .text_size(ui_text(12.))
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground)
                    .child(preview.to_string()),
            );
        if let Some(err) = error {
            card = card.child(
                div()
                    .text_size(ui_text(13.))
                    .text_color(theme.danger)
                    .child(err.to_string()),
            );
        }
        card = card.child(
            div()
                .flex()
                .gap_2()
                .child(
                    Button::new("token-write")
                        .primary()
                        .label(t!("connect.writeAndConnect").into_owned())
                        .on_click({
                            let runtime = runtime.clone();
                            move |_, _, _| runtime.send(UiCommand::ConfirmTokenWrite)
                        }),
                )
                .child(
                    Button::new("token-regenerate")
                        .secondary()
                        .label(t!("connect.regenerate").into_owned())
                        .on_click({
                            let runtime = runtime.clone();
                            move |_, _, _| runtime.send(UiCommand::Retry)
                        }),
                ),
        );
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .justify_center()
            .p_8()
            .child(card)
            .into_any_element()
    }

    /// The parked tab of a pre-V2 bridge ([`TabPhase::Unsupported`]): the
    /// backend on that machine needs an update before this client can talk
    /// to it (app ADR-0011 — no V1 fallback); Retry re-handshakes once it
    /// has one.
    fn render_bridge_too_old(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let runtime = self.runtime.clone();
        let tab_id = self.snap.active_tab;
        let card = div()
            .id("bridge-too-old")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .max_w(px(440.))
            .w_full()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .child(
                div()
                    .text_size(ui_text(14.))
                    .text_color(theme.foreground)
                    .child(t!("chat.backendTooOldTitle").into_owned()),
            )
            .child(
                div()
                    .text_size(ui_text(13.))
                    .text_color(theme.muted_foreground)
                    .child(t!("chat.backendTooOldBody").into_owned()),
            )
            .child(
                div().flex().gap_2().child(
                    Button::new("bridge-too-old-retry")
                        .primary()
                        .label(t!("common.retry").into_owned())
                        .on_click(move |_, _, _| {
                            if let Some(id) = tab_id {
                                runtime.send(UiCommand::RetryTab { id });
                            }
                        }),
                ),
            );
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .items_center()
            .justify_center()
            .p_8()
            .child(card)
            .into_any_element()
    }

    fn render_rail_button(
        &self,
        key: &'static str,
        icon: impl Into<gpui_kit::component::Icon> + Clone,
        tooltip: &str,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let active = self.dock_open;
        let color = if active {
            theme.foreground
        } else {
            theme.muted_foreground
        };
        let label = tooltip.to_string();
        div()
            .id(SharedString::from(format!("dock-rail-{key}")))
            .flex()
            .items_center()
            .justify_center()
            .size_8()
            .rounded_md()
            .cursor_pointer()
            .when(active, |this| this.bg(theme.secondary))
            .hover(|this| this.bg(crate::ui_tokens::hover_bg()))
            .child(Icon::new(icon).size_4().text_color(color))
            .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
            .test_support()
            .on_click(move |_, _, cx| {
                wb.update(cx, |wb, cx| wb.toggle_dock(cx));
            })
    }

    /// A rail toggle for the ACTIVE tab's terminal dock —
    /// `render_rail_button`'s shape with the terminal's own state and
    /// action (the dock is a chat-column surface, not the sessions dock).
    fn render_rail_terminal(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let active = self
            .snap
            .active_tab
            .is_some_and(|id| self.tab_terminal_open.contains(&id));
        let color = if active {
            theme.foreground
        } else {
            theme.muted_foreground
        };
        let label = t!("terminal.toggle").into_owned();
        div()
            .id("dock-rail-terminal")
            .flex()
            .items_center()
            .justify_center()
            .size_8()
            .rounded_md()
            .cursor_pointer()
            .when(active, |this| this.bg(theme.secondary))
            .hover(|this| this.bg(crate::ui_tokens::hover_bg()))
            .child(Icon::new(KitIconName::Terminal).size_4().text_color(color))
            .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
            .test_support()
            .on_click(move |_, window, cx| {
                wb.update(cx, |wb, cx| wb.toggle_terminal(window, cx));
            })
    }

    /// The rail's settings gear: opens/closes the full-width settings
    /// overlay (ADR-0014 §1), painted as selected while it is open.
    fn render_rail_settings(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let active = self.settings.is_some();
        let color = if active {
            theme.foreground
        } else {
            theme.muted_foreground
        };
        div()
            .id("dock-rail-settings")
            .flex()
            .items_center()
            .justify_center()
            .size_8()
            .rounded_md()
            .cursor_pointer()
            .when(active, |this| this.bg(theme.secondary))
            .hover(|this| this.bg(crate::ui_tokens::hover_bg()))
            .child(Icon::new(IconName::Settings2).size_4().text_color(color))
            .tooltip(move |window, cx| {
                Tooltip::new("Settings — connections, models, agents, usage, system status")
                    .build(window, cx)
            })
            .test_support()
            .on_click(move |_, _, cx| {
                wb.update(cx, |wb, cx| wb.toggle_settings(cx));
            })
    }

    /// The rail's quota gauge: opens/closes the all-providers quota drawer.
    fn render_rail_quota(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let active = self.quota_drawer;
        let color = if active {
            theme.foreground
        } else {
            theme.muted_foreground
        };
        div()
            .id("dock-rail-quota")
            .flex()
            .items_center()
            .justify_center()
            .size_8()
            .rounded_md()
            .cursor_pointer()
            .when(active, |this| this.bg(theme.secondary))
            .hover(|this| this.bg(crate::ui_tokens::hover_bg()))
            .child(Icon::new(KitIconName::Gauge).size_4().text_color(color))
            .tooltip(move |window, cx| {
                Tooltip::new("Plan quota — allowance windows and reset cards").build(window, cx)
            })
            .test_support()
            .on_click(move |_, _, cx| {
                wb.update(cx, |wb, cx| wb.toggle_quota_drawer(cx));
            })
    }

    /// The Servers section of the settings drawer — the Connection Profile book
    /// (CONTEXT.md): the implicit local hub, every saved remote hub, and the
    /// Add button. Add and Edit open the `ServerForm` dialog, so the section
    /// stays a list; switching restarts the dial on the new target.
    pub(crate) fn render_servers_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let runtime = self.runtime.clone();
        let mut column = div().flex().flex_col().gap_1();

        {
            let runtime = runtime.clone();
            column = column.child(
                div()
                    .flex()
                    .items_center()
                    .px_2()
                    .child(
                        div()
                            .text_size(ui_text(12.))
                            .text_color(theme.muted_foreground)
                            .child(t!("connect.savedServers").into_owned()),
                    )
                    .child(
                        div().ml_auto().child(
                            Button::new("server-add")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Plus)
                                .tooltip(t!("connect.addServer").into_owned())
                                .on_click(move |_, window, cx| {
                                    ServerForm::open(None, runtime.clone(), window, cx)
                                }),
                        ),
                    ),
            );
        }

        // The implicit local entry: Hub Bootstrap dials (and spawns when
        // dark). No book record — `active_server_id: None` IS this entry.
        let local_active = self.snap.active_server_id.is_none();
        let mut local_row = div()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_md()
            .child(
                div()
                    .size_2()
                    .flex_none()
                    .rounded_full()
                    .bg(if local_active {
                        theme.accent
                    } else {
                        theme.border
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .text_size(ui_text(13.))
                            .text_color(theme.foreground)
                            .child(t!("connect.localHub").into_owned()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(ui_text(12.))
                            .text_color(theme.muted_foreground)
                            .child(t!("connect.localHubHint").into_owned()),
                    ),
            );
        if !local_active {
            let runtime = runtime.clone();
            local_row = local_row.child(
                Button::new("server-local-switch")
                    .ghost()
                    .xsmall()
                    .icon(KitIconName::Plug)
                    .tooltip(t!("connect.switchLocalHub"))
                    .on_click(move |_, _, _| runtime.send(UiCommand::SwitchProfile { id: None })),
            );
        }
        // The local entry's Edit: unlike the book rows the target is the
        // config FILE, not a saved record. Prefill comes from the snapshot's
        // last local bootstrap; a remote-active run never dialed local, so
        // fall back to a live read of the same file (the server's live-config
        // doctrine).
        {
            let runtime = runtime.clone();
            let prefill = self.snap.local_hub.clone().unwrap_or_else(|| {
                protocol::bootstrap::assess_local_hub(&protocol::bootstrap::BootstrapEnv::from_env())
                    .config
            });
            local_row = local_row.child(
                Button::new("server-edit-local")
                    .ghost()
                    .xsmall()
                    .icon(KitIconName::Pencil)
                    .tooltip(t!("connect.editLocalHub"))
                    .on_click(move |_, window, cx| {
                        LocalHubForm::open(Some(&prefill), runtime.clone(), window, cx)
                    }),
            );
        }
        column = column.child(local_row);

        for server in &self.snap.servers {
            let active = self.snap.active_server_id.as_deref() == Some(server.id.as_str());
            // Icon-only actions: the dock panel is narrow, and three text
            // buttons pushed each other out of the row.
            let mut row = div()
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .py_1()
                .rounded_md()
                .child(
                    div()
                        .size_2()
                        .flex_none()
                        .mr_1()
                        .rounded_full()
                        .bg(if active { theme.accent } else { theme.border }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(ui_text(13.))
                                .text_color(theme.foreground)
                                .child(server.name.clone()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(ui_text(12.))
                                .text_color(theme.muted_foreground)
                                .font_family(theme.mono_font_family.clone())
                                .child(server.hub_url.clone()),
                        ),
                );
            if !active {
                let runtime = runtime.clone();
                let id = server.id.clone();
                row = row.child(
                    Button::new(SharedString::from(format!("server-switch-{}", server.id)))
                        .ghost()
                        .xsmall()
                        .icon(KitIconName::Plug)
                        .tooltip(t!("connect.switchHub"))
                        .on_click(move |_, _, _| {
                            runtime.send(UiCommand::SwitchProfile {
                                id: Some(id.clone()),
                            })
                        }),
                );
            }
            // Edit (TS connect.editServer): the dialog opens prefilled from
            // the record; Save keeps the active id and only re-dials when
            // the EDITED server was the active one (the driver's rule).
            {
                let runtime = runtime.clone();
                let server = server.clone();
                row = row.child(
                    Button::new(SharedString::from(format!("server-edit-{}", server.id)))
                        .ghost()
                        .xsmall()
                        .icon(KitIconName::Pencil)
                        .tooltip(t!("common.edit"))
                        .on_click(move |_, window, cx| {
                            ServerForm::open(Some(&server), runtime.clone(), window, cx)
                        }),
                );
            }
            let runtime_remove = runtime.clone();
            let remove_id = server.id.clone();
            // Two-click delete (TS ConnectScreen:46-54): the first click
            // arms a 3s confirm window; the re-click validates the window
            // at CLICK time, so a stale armed label can never delete.
            let armed = matches!(&self.server_remove_armed, Some((id, at))
                if *id == server.id && at.elapsed() < std::time::Duration::from_secs(3));
            let wb_arm = cx.entity();
            let arm_id = server.id.clone();
            let remove =
                Button::new(SharedString::from(format!("server-remove-{}", server.id))).xsmall();
            let remove = if armed {
                remove.danger().label(t!("connect.confirmRemove").into_owned())
            } else {
                remove.ghost().icon(KitIconName::Trash).tooltip(t!("common.remove"))
            };
            row = row.child(remove.on_click(move |_, _, cx| {
                let arm_id = arm_id.clone();
                let confirmed = wb_arm.update(cx, |wb, cx| {
                    let fresh = matches!(&wb.server_remove_armed, Some((id, at))
                        if *id == arm_id
                            && at.elapsed() < std::time::Duration::from_secs(3));
                    wb.server_remove_armed = if fresh {
                        None
                    } else {
                        Some((arm_id.clone(), std::time::Instant::now()))
                    };
                    cx.notify();
                    fresh
                });
                if confirmed {
                    runtime_remove.send(UiCommand::RemoveServer {
                        id: remove_id.clone(),
                    });
                }
            }));
            column = column.child(row);
        }

        column.into_any_element()
    }

    // -- language (batch H3) ---------------------------------------------------

    /// Apply the settings panel's language pick: flip the process-global
    /// rust-i18n locale, persist the choice (the TS `saveLang` key's
    /// counterpart), and repaint — every chrome string resolves through
    /// `t!()` at paint time, so one notify switches the whole window (and
    /// gpui-kit's own component strings, which ride the same global).
    fn switch_locale(&mut self, locale: &'static str, cx: &mut Context<Self>) {
        if &*rust_i18n::locale() == locale {
            return;
        }
        rust_i18n::set_locale(locale);
        crate::ui_prefs::store_locale(locale);
        cx.notify();
    }

    /// The settings panel's language segment (SidePanel.tsx:167-187): two
    /// native-named options in one kit ButtonGroup, the active one selected.
    /// The catalogs carry exactly `en` + `zh-CN` (i18n.rs collapsed any zh*
    /// system locale already), so the segment never needs a third option.
    pub(crate) fn render_language_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let zh = rust_i18n::locale().starts_with("zh");
        div()
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .child(
                div()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(t!("panel.language").into_owned()),
            )
            .child(
                ButtonGroup::new("lang-segment")
                    .small()
                    .flex_1()
                    .min_w_0()
                    .child(Button::new("lang-en").label("English").selected(!zh))
                    .child(Button::new("lang-zh").label("中文").selected(zh))
                    .on_click(move |clicks, _, cx| {
                        // Single-select group: the click's index is the pick.
                        if let Some(&ix) = clicks.first() {
                            let locale = if ix == 0 {
                                crate::ui_prefs::LOCALE_EN
                            } else {
                                crate::ui_prefs::LOCALE_ZH
                            };
                            wb.update(cx, |wb, cx| wb.switch_locale(locale, cx));
                        }
                    }),
            )
            .into_any_element()
    }

    // -- font size -------------------------------------------------------------

    /// Apply the settings panel's font-size pick: persist (the TS
    /// `saveFontSize`), publish the chrome factor, and repaint — every text
    /// role reads the ladder at paint time (chat px pairs direct, the rest
    /// through `ui_prefs::ui_text`), so one notify rescales the window.
    fn set_font_scale(&mut self, scale: crate::ui_prefs::FontScale, cx: &mut Context<Self>) {
        if self.font_scale == scale {
            return;
        }
        self.font_scale = scale;
        crate::ui_prefs::store_font_size(scale.key());
        crate::ui_prefs::set_current_ui_scale(scale);
        crate::apply_font_scale_theme(scale, cx);
        cx.notify();
    }

    /// The settings panel's font-size segment (SidePanel.tsx:189-210): the
    /// three ladder steps in one kit ButtonGroup, the active one selected.
    /// A global preference, so it sits in the left dock beside the language
    /// segment — not in the session panel.
    pub(crate) fn render_font_size_section(&self, cx: &Context<Self>) -> AnyElement {
        use crate::ui_prefs::FontScale;
        let theme = cx.theme();
        let wb = cx.entity();
        let current = self.font_scale;
        div()
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .child(
                div()
                    .text_size(ui_text(13.))
                    .text_color(theme.muted_foreground)
                    .child(t!("panel.fontSize").into_owned()),
            )
            .child(
                ButtonGroup::new("font-segment")
                    .small()
                    .flex_1()
                    .min_w_0()
                    .child(
                        Button::new("font-small")
                            .label(t!("panel.fontSizeSmall").into_owned())
                            .selected(current == FontScale::Small),
                    )
                    .child(
                        Button::new("font-medium")
                            .label(t!("panel.fontSizeMedium").into_owned())
                            .selected(current == FontScale::Medium),
                    )
                    .child(
                        Button::new("font-large")
                            .label(t!("panel.fontSizeLarge").into_owned())
                            .selected(current == FontScale::Large),
                    )
                    .on_click(move |clicks, _, cx| {
                        // Single-select group: the click's index is the pick.
                        let scale = match clicks.first() {
                            Some(0) => FontScale::Small,
                            Some(1) => FontScale::Medium,
                            Some(2) => FontScale::Large,
                            _ => return,
                        };
                        wb.update(cx, |wb, cx| wb.set_font_scale(scale, cx));
                    }),
            )
            .into_any_element()
    }

    // -- terminal OSC 52 read --------------------------------------------------

    /// Apply the settings panel's OSC 52 read pick: persist, publish the
    /// process global (new panes seed from it), and push the value into
    /// every LIVE pane across all tabs — the flip is immediate, no pane
    /// restart. Fail-closed both ends: the default is off, and an unwired
    /// view never answers.
    fn set_osc52_read(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if crate::ui_prefs::terminal_osc52_read() == enabled {
            return;
        }
        crate::ui_prefs::store_terminal_osc52_read(enabled);
        crate::ui_prefs::set_terminal_osc52_read(enabled);
        for pane in self.tab_terminals.values().flatten() {
            pane.view.update(cx, |view, _| view.set_clipboard_read_enabled(enabled));
        }
        cx.notify();
    }

    /// The settings panel's OSC 52 read segment: a two-step on/off
    /// ButtonGroup beside the appearance picks. The hint spells the trust
    /// boundary — a pane's programs (ssh forwards escape sequences
    /// verbatim) would receive the host clipboard while this is on.
    pub(crate) fn render_osc52_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let on = crate::ui_prefs::terminal_osc52_read();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .child(
                div()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(t!("panel.clipboardRead").into_owned()),
            )
            .child(
                div()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(t!("panel.clipboardReadHint").into_owned()),
            )
            .child(
                ButtonGroup::new("osc52-segment")
                    .small()
                    .flex_1()
                    .min_w_0()
                    .child(
                        Button::new("osc52-off")
                            .label(t!("panel.clipboardReadOff").into_owned())
                            .selected(!on),
                    )
                    .child(
                        Button::new("osc52-on")
                            .label(t!("panel.clipboardReadOn").into_owned())
                            .selected(on),
                    )
                    .on_click(move |clicks, _, cx| {
                        // Single-select group: the click's index is the pick.
                        if let Some(&ix) = clicks.first() {
                            wb.update(cx, |wb, cx| wb.set_osc52_read(ix == 1, cx));
                        }
                    }),
            )
            .into_any_element()
    }

    /// The hub staleness check (TS SettingsPanel `checkHubUpgrade`): one
    /// button, busy while POST /api/upgrade flies, the verdict note under
    /// it. The hub alone decides whether to restart; discovery's poll and
    /// the tabs' reconnect ride out a respawn. Lives in the overlay's
    /// General pane (ADR-0014 §1).
    pub(crate) fn render_hub_upgrade_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let runtime = self.runtime.clone();
        let busy = self.snap.hub_upgrade_busy;
        let mut block = div().flex().flex_col().gap_1().min_w_0().child(
            Button::new("hub-upgrade-check")
                .secondary()
                .small()
                .w_full()
                .label(
                    if busy {
                        t!("panel.upgradeBusy")
                    } else {
                        t!("panel.upgrade")
                    }
                    .into_owned(),
                )
                .disabled(busy)
                .on_click(move |_, _, _| runtime.send(UiCommand::UpgradeHub)),
        );
        if let Some(note) = self.snap.hub_upgrade_note.as_deref() {
            block = block.child(
                div()
                    .id("hub-upgrade-note")
                    .test_support()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(note.to_string()),
            );
        }
        block.into_any_element()
    }

    /// The machine-level workflow switch (J2, bridge ≥0.53) row — ALWAYS
    /// visible in the overlay's General pane: with the remote verdict off
    /// this override is the only way in (the Workflows rail row hides
    /// while disabled), so it must not hide either. The subtitle names the
    /// switch's current position (auto until a probe or a write says
    /// otherwise — fail-closed, never "off").
    pub(crate) fn render_workflow_gate_entry(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let wb_gate = cx.entity();
        let gate_label = crate::workflows_page::gate_position_label(
            crate::workflows_page::gate_position(self.snap.workflow_gate.as_ref()),
        );
        div()
            .id("config-entry-Workflow switch")
            .test_support()
            .flex()
            .items_start()
            .gap_2()
            .px_2()
            .py_2()
            .rounded_md()
            .hover(|this| this.bg(crate::ui_tokens::hover_bg()))
            .cursor_pointer()
            .child(
                Icon::new(KitIconName::Workflow)
                    .size_4()
                    .flex_none()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .min_w_0()
                    .child(
                        div()
                            .text_size(ui_text(13.))
                            .text_color(theme.foreground)
                            .child(t!("zconfig.workflowGate").into_owned()),
                    )
                    .child(
                        div()
                            .text_size(ui_text(10.))
                            .text_color(theme.muted_foreground)
                            .child(gate_label),
                    ),
            )
            .on_click(move |_, _, cx| {
                // Opening the sheet also seeds the verdict probe (the
                // position label is only honest once read).
                wb_gate.update(cx, |this, cx| {
                    this.workflow_gate_sheet = true;
                    if this.snap.workflow_gate.is_none() {
                        this.runtime.send(UiCommand::ProbeWorkflowGate);
                    }
                    cx.notify();
                });
            })
            .into_any_element()
    }

    // -- session panel (right) ----------------------------------------------

    /// The right panel IS the active session's file browser: a header strip
    /// (open with / dotfiles / refresh) plus the breadcrumb and one directory
    /// level. Session config, turn stats, the workflow entry and the quota
    /// card all live elsewhere (composer chips, tab strip, quota drawer,
    /// status bar), so this panel carries nothing else.
    fn render_session_panel(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let wb_close = cx.entity();
        let files_ctx = FilesPanelCtx {
            runtime: self.runtime.clone(),
            wb: cx.entity(),
            show_hidden: self.files_show_hidden,
            hub_addr: self.snap.hub_addr.as_deref(),
            fs_capable: self.tab.as_ref().is_some_and(|t| t.fs_capable),
        };
        // The page switcher: the files page keeps its own affordances beside
        // it. That box clips: the kit buttons never shrink, so a panel too
        // narrow for them (small width, large scale, long tab labels) gives
        // up the leftmost affordance instead of spilling over the close
        // button, and a clipped button is not clickable either.
        let wb_pages = cx.entity();
        let page_button = |page: SessionPanelPage| {
            let active = self.session_panel_page == page;
            let wb = wb_pages.clone();
            Button::new(SharedString::from(format!(
                "session-panel-page-{}",
                match page {
                    SessionPanelPage::Files => "files",
                    SessionPanelPage::Git => "git",
                    SessionPanelPage::Background => "background",
                }
            )))
            .ghost()
            .xsmall()
            .label(page.label())
            .when(active, |b| b.selected(true))
            .aria_selected(active)
            .on_click(move |_, _, cx| {
                wb.update(cx, |this, cx| {
                    if this.session_panel_page != page {
                        this.session_panel_page = page;
                        if page == SessionPanelPage::Git {
                            // Entering the Git page starts on the default
                            // worktree slice.
                            this.git_source = GitDiffSource::Worktree;
                            this.refresh_git_diff(cx);
                        } else {
                            this.git_expanded = false;
                        }
                        cx.notify();
                    }
                });
            })
        };
        div()
            .id("session-panel")
            .test_support()
            .h_full()
            .w_full()
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .h_9()
                    .px_2()
                    .flex_none()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(page_button(SessionPanelPage::Files))
                    .child(page_button(SessionPanelPage::Git))
                    .child(page_button(SessionPanelPage::Background))
                    .when(self.session_panel_page == SessionPanelPage::Files, |this| {
                        this.child(
                            div()
                                .id("session-panel-files-header")
                                .test_support()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .child(render_files_header(&self.snap.files, &files_ctx)),
                        )
                    })
                    .when(
                        self.session_panel_page != SessionPanelPage::Files,
                        |this| this.child(div().flex_1()),
                    )
                    .child(
                        Button::new("session-panel-close")
                            .ghost()
                            .xsmall()
                            .icon(KitIconName::X)
                            .tooltip(t!("files.close"))
                            .on_click(move |_, _, cx| {
                                wb_close.update(cx, |this, cx| this.toggle_session_panel(cx));
                            }),
                    ),
            )
            .child(match self.session_panel_page {
                SessionPanelPage::Files => div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .when(
                        // No session, nothing to browse: the capability note
                        // would otherwise read as "bridge too old".
                        self.snap
                            .active
                            .as_ref()
                            .is_none_or(|t| t.session_id.is_none()),
                        |this| {
                            this.child(
                                div()
                                    .id("session-panel-empty")
                                    .test_support()
                                    .p_3()
                                    .text_size(ui_text(13.))
                                    .text_color(theme.muted_foreground)
                                    .child(t!("chat.noSession").into_owned()),
                            )
                        },
                    )
                    .when(
                        self.snap
                            .active
                            .as_ref()
                            .is_some_and(|t| t.session_id.is_some()),
                        |this| this.child(render_files_panel(&self.snap.files, &files_ctx, cx)),
                    )
                    .into_any_element(),
                SessionPanelPage::Git => {
                    if self.git_expanded {
                        // The expanded overlay owns the diff and every
                        // control; the panel beneath paints nothing that
                        // would duplicate ids or respond to input.
                        div().flex_1().min_h_0().min_w_0().into_any_element()
                    } else {
                        self.render_git_page(cx, true)
                    }
                }
                SessionPanelPage::Background => self.render_background_page(cx),
            })
            .into_any_element()
    }

    /// The Git page's strip controls: source picker, split/unified mode,
    /// soft-wrap, whole-file fold, next/previous change, refresh, and the
    /// full-window expand toggle (the overlay header owns the close button,
    /// so `in_overlay` drops the expand toggle).
    fn render_git_header_controls(&self, cx: &Context<Self>, in_overlay: bool) -> AnyElement {
        let split = self.git_diff.read(cx).mode() == DiffMode::Split;
        let wb_refresh = cx.entity();
        let wb_split = cx.entity();
        let diff_for_split = self.git_diff.clone();
        let wb_wrap = cx.entity();
        let wb_ignore_ws = cx.entity();
        let wb_expand = cx.entity();
        let wb_source = cx.entity();
        let diff_next = self.git_diff.clone();
        let diff_prev = self.git_diff.clone();
        let diff_collapse = self.git_diff.clone();
        let source_label = self.git_source_label();
        let source = self.git_source.clone();
        let commits = self.git_commits.clone();

        div()
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .child(
                Button::new("git-source-picker")
                    .ghost()
                    .xsmall()
                    .label(source_label)
                    .tooltip(t!("git.source"))
                    .dropdown_menu(move |menu, _, _| {
                        let wb = wb_source.clone();
                        let mut menu = menu.max_h(px(420.)).scrollable(true);
                        for (label, chosen) in [
                            (t!("git.sourceWorktree").into_owned(), GitDiffSource::Worktree),
                            (t!("git.sourceStaged").into_owned(), GitDiffSource::Staged),
                            (t!("git.sourceUnstaged").into_owned(), GitDiffSource::Unstaged),
                        ] {
                            let wb = wb.clone();
                            let chosen_for_click = chosen.clone();
                            menu = menu.item(
                                PopupMenuItem::new(label)
                                    .checked(source == chosen)
                                    .on_click(move |_, _, cx| {
                                        wb.update(cx, |this, cx| {
                                            this.select_git_source(chosen_for_click.clone(), cx)
                                        });
                                    }),
                            );
                        }
                        menu = menu
                            .separator()
                            .item(PopupMenuItem::label(t!("git.sourceCommits").into_owned()));
                        for commit in &commits {
                            let wb = wb.clone();
                            let hash = commit.hash.clone();
                            let selected = source == GitDiffSource::Commit(commit.hash.clone());
                            menu = menu.item(
                                PopupMenuItem::new(format!(
                                    "{}  {}",
                                    commit.short_hash, commit.subject
                                ))
                                .checked(selected)
                                .on_click(move |_, _, cx| {
                                    wb.update(cx, |this, cx| {
                                        this.select_git_source(
                                            GitDiffSource::Commit(hash.clone()),
                                            cx,
                                        )
                                    });
                                }),
                            );
                        }
                        menu
                    }),
            )
            .child(
                Button::new("git-refresh")
                    .ghost()
                    .xsmall()
                    .icon(KitIconName::RefreshCw)
                    .tooltip(t!("git.refresh"))
                    .on_click(move |_, _, cx| {
                        wb_refresh.update(cx, |this, cx| this.refresh_git_diff(cx));
                    }),
            )
            .child(
                Button::new("git-wrap-toggle")
                    .ghost()
                    .xsmall()
                    .icon(KitIconName::TextWrap)
                    .tooltip(t!("git.wrap"))
                    .when(self.git_wrap, |b| b.selected(true))
                    .toggled(self.git_wrap)
                    .on_click(move |_, _, cx| {
                        wb_wrap.update(cx, |this, cx| this.toggle_git_wrap(cx));
                    }),
            )
            .child(
                Button::new("git-ignore-whitespace")
                    .ghost()
                    .xsmall()
                    .icon(KitIconName::Space)
                    .tooltip(t!("git.ignoreWhitespace"))
                    .when(self.git_ignore_whitespace, |b| b.selected(true))
                    .toggled(self.git_ignore_whitespace)
                    .on_click(move |_, _, cx| {
                        wb_ignore_ws
                            .update(cx, |this, cx| this.toggle_git_ignore_whitespace(cx));
                    }),
            )
            .child(
                Button::new("git-split-toggle")
                    .ghost()
                    .xsmall()
                    .icon(KitIconName::Columns2)
                    .tooltip(t!("chat.splitView"))
                    .when(split, |b| b.selected(true))
                    .toggled(split)
                    .on_click(move |_, _, cx| {
                        let next = if split { DiffMode::Unified } else { DiffMode::Split };
                        diff_for_split.update(cx, |state, cx| state.set_mode(next, cx));
                        wb_split.update(cx, |_, cx| cx.notify());
                    }),
            )
            .child(
                Button::new("git-prev-change")
                    .ghost()
                    .xsmall()
                    .icon(KitIconName::ArrowUp)
                    .tooltip(t!("git.prevChange"))
                    .on_click(move |_, _, cx| {
                        diff_prev.update(cx, |state, cx| state.previous_change(cx));
                    }),
            )
            .child(
                Button::new("git-next-change")
                    .ghost()
                    .xsmall()
                    .icon(KitIconName::ArrowDown)
                    .tooltip(t!("git.nextChange"))
                    .on_click(move |_, _, cx| {
                        diff_next.update(cx, |state, cx| state.next_change(cx));
                    }),
            )
            .when(!in_overlay, |this| {
                this.child(
                    Button::new("git-expand-toggle")
                        .ghost()
                        .xsmall()
                        .icon(KitIconName::Maximize2)
                        .tooltip(t!("git.expand"))
                        .on_click(move |_, _, cx| {
                            wb_expand.update(cx, |this, cx| this.toggle_git_expanded(cx));
                        }),
                )
            })
            .when(!self.git_diff.read(cx).files().is_empty(), |this| {
                let diff_all = self.git_diff.clone();
                this.child(
                    Button::new("git-expand-unchanged")
                        .ghost()
                        .xsmall()
                        .icon(KitIconName::UnfoldVertical)
                        .tooltip(t!("git.expandUnchanged"))
                        .on_click(move |_, _, cx| {
                            diff_all.update(cx, |state, cx| state.expand_unchanged(cx));
                        }),
                )
                .child(
                    Button::new("git-collapse-unchanged")
                        .ghost()
                        .xsmall()
                        .icon(KitIconName::FoldVertical)
                        .tooltip(t!("git.collapseUnchanged"))
                        .on_click(move |_, _, cx| {
                            diff_collapse.update(cx, |state, cx| state.collapse_unchanged(cx));
                        }),
                )
            })
            .into_any_element()
    }

    fn git_source_label(&self) -> String {
        match &self.git_source {
            GitDiffSource::Worktree => t!("git.sourceWorktree").into_owned(),
            GitDiffSource::Staged => t!("git.sourceStaged").into_owned(),
            GitDiffSource::Unstaged => t!("git.sourceUnstaged").into_owned(),
            GitDiffSource::Commit(hash) => self
                .git_commits
                .iter()
                .find(|c| &c.hash == hash)
                .map(|c| format!("{}  {}", c.short_hash, c.subject))
                .unwrap_or_else(|| hash.chars().take(7).collect()),
        }
    }

    /// The Git page body: the toolbar (in the right panel, where the strip
    /// has no room for it — it wraps inside the page instead), then the
    /// active workspace's selected diff rendered by gpui-component's `Diff`
    /// (virtualized list, syntax highlight, folds, line selection and copy
    /// come from the component).
    fn render_git_page(&self, cx: &Context<Self>, with_toolbar: bool) -> AnyElement {
        let theme = cx.theme();
        let toolbar = with_toolbar.then(|| {
            div()
                .id("git-toolbar")
                .test_support()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .px_2()
                .py_1()
                .flex_none()
                .border_b_1()
                .border_color(theme.border)
                .child(self.render_git_header_controls(cx, false))
        });
        let body = if let Some(err) = &self.git_diff_error {
            let message = match err {
                GitDiffError::NotRepo => t!("git.notRepo").into_owned(),
                GitDiffError::Failed(msg) | GitDiffError::Parse(msg) => {
                    format!("{}: {msg}", t!("git.readFailed"))
                }
            };
            div()
                .id("git-error")
                .test_support()
                .p_3()
                .text_size(ui_text(12.))
                .text_color(theme.danger)
                .child(message)
                .into_any_element()
        } else if self.git_workspace().is_none() {
            div()
                .id("git-no-workspace")
                .test_support()
                .p_3()
                .text_size(ui_text(12.))
                .text_color(theme.muted_foreground)
                .child(t!("chat.noSession").into_owned())
                .into_any_element()
        } else if self.git_diff_loading && self.git_diff.read(cx).files().is_empty() {
            div()
                .id("git-loading")
                .test_support()
                .p_3()
                .text_size(ui_text(12.))
                .text_color(theme.muted_foreground)
                .child(t!("git.loading").into_owned())
                .into_any_element()
        } else if self.git_diff.read(cx).files().is_empty() {
            div()
                .id("git-clean")
                .test_support()
                .p_3()
                .text_size(ui_text(12.))
                .text_color(theme.muted_foreground)
                .child(t!("git.noChanges").into_owned())
                .into_any_element()
        } else {
            div()
                .id("git-diff")
                .test_support()
                .flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(
                    Diff::new(&self.git_diff)
                        .size_full()
                        .line_number(true)
                        .syntax_highlight(true)
                        .soft_wrap(self.git_wrap)
                        .header_visible(true),
                )
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .when_some(toolbar, |this, toolbar| this.child(toolbar))
            .child(body)
            .into_any_element()
    }

    /// The Git page expanded over the whole content region: same retained
    /// `DiffState`, its own header with the source picker and controls, and
    /// Esc collapses it back into the right panel.
    fn render_git_overlay(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        div()
            .id("git-overlay")
            .test_support()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_scroll(|_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h_9()
                    .px_2()
                    .flex_none()
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(theme.title_bar)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(ui_text(13.))
                            .text_color(theme.foreground)
                            .child(t!("git.title").into_owned()),
                    )
                    .child(self.render_git_header_controls(cx, true))
                    .child(
                        Button::new("git-overlay-close")
                            .ghost()
                            .xsmall()
                            .icon(KitIconName::X)
                            .tooltip(t!("common.closeDialog"))
                            .on_click({
                                let wb = cx.entity();
                                move |_, _, cx| {
                                    wb.update(cx, |this, cx| this.toggle_git_expanded(cx));
                                }
                            }),
                    ),
            )
            .child(self.render_git_page(cx, false))
            .into_any_element()
    }

    pub(crate) fn open_background_detail(&mut self, key: String, cx: &mut Context<Self>) {
        if self.background_detail.as_deref() != Some(key.as_str()) {
            self.background_detail = Some(key);
            self.background_detail_expanded.clear();
            // Fresh handle per open: offset 0 + max 0 is "at the bottom", so
            // the live task's first render pins the tail, while a finished
            // task never pins and stays at the top.
            self.background_detail_scroll = gpui::ScrollHandle::new();
        }
        cx.notify();
    }

    pub(crate) fn close_background_detail(&mut self, cx: &mut Context<Self>) {
        if self.background_detail.take().is_some() {
            self.background_detail_expanded.clear();
            self.background_detail_scroll = gpui::ScrollHandle::new();
            cx.notify();
        }
    }

    pub(crate) fn toggle_background_detail_part(
        &mut self,
        key: (String, usize),
        cx: &mut Context<Self>,
    ) {
        if !self.background_detail_expanded.remove(&key) {
            self.background_detail_expanded.insert(key);
        }
        cx.notify();
    }

    pub(crate) fn open_workflow_run_from_background(
        &mut self,
        instance_id: String,
        session_id: String,
        run_id: String,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.background_detail = None;
        self.background_detail_expanded.clear();
        self.background_detail_scroll = gpui::ScrollHandle::new();
        self.open_settings(crate::settings_overlay::SettingsSection::Workflows, cx);
        self.runtime.send(UiCommand::OpenWorkflowRun {
            instance_id,
            session_id,
            run_id,
            name: Some(name),
        });
    }

    /// The session's background work (ACP V2): one clickable row per shell,
    /// subagent and workflow run. Clicking opens the detail modal where full
    /// output, subagent transcripts, workflow jump and Stop/Dismiss live.
    fn render_background_page(&self, cx: &Context<Self>) -> AnyElement {
        use protocol::background::BackgroundTask;
        let theme = cx.theme();
        let active = self.snap.active.as_ref();
        let tasks: Vec<BackgroundTask> = active
            .map(|t| t.background.clone())
            .unwrap_or_default();
        let mut list = div()
            .id("background-list")
            .test_support()
            .flex()
            .flex_col()
            .min_w_0();
        if tasks.is_empty() {
            list = list.child(
                div()
                    .id("background-empty")
                    .test_support()
                    .p_3()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(t!("chat.backgroundNone").into_owned()),
            );
        }
        // Newest first: finished items linger until dismissed, so in arrival
        // order the newest — the one still running — sat at the far end of the
        // scroller. The id keeps the stored index: it names the task, not its
        // slot on screen.
        for (index, task) in tasks.iter().enumerate().rev() {
            let key = task.key();
            let live = task.is_live();
            let (kind_label, icon, title, state) =
                crate::background_detail_dialog::task_display_meta(task);
            let row_id = SharedString::from(format!("background-row-{index}"));
            let wb = cx.entity();
            let open_key = key.clone();
            let head = div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .px_2()
                .py_1p5()
                .child(
                    Icon::new(icon)
                        .small()
                        .flex_none()
                        .text_color(if live { theme.accent } else { theme.muted_foreground }),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(ui_text(10.))
                        .text_color(theme.muted_foreground)
                        .child(kind_label),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(ui_text(13.))
                        .text_color(theme.foreground)
                        .child(title),
                )
                .child(div().flex_none().ml_auto().when(live, |this| {
                    this.child(Spinner::new().xsmall())
                }))
                .child(
                    div()
                        .flex_none()
                        .text_size(ui_text(10.))
                        .text_color(theme.muted_foreground)
                        .child(state),
                )
                .child(
                    Icon::new(IconName::ChevronRight)
                        .xsmall()
                        .flex_none()
                        .text_color(theme.muted_foreground),
                );
            let mut row = div()
                .id(row_id.clone())
                .test_support()
                .flex()
                .flex_col()
                .min_w_0()
                .cursor_pointer()
                .hover(|s| s.bg(theme.list_hover))
                .border_b_1()
                .border_color(theme.border)
                .on_click(move |_, _window, cx| {
                    wb.update(cx, |this, cx| {
                        this.open_background_detail(open_key.clone(), cx);
                    });
                })
                .child(head);
            // A shell's 1-line last-output preview (full tail opens in detail).
            if let BackgroundTask::Terminal(terminal) = task {
                let preview: String = terminal
                    .output
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| t!("chat.backgroundNoOutput").into_owned());
                row = row.child(
                    div()
                        .id(SharedString::from(format!("background-output-{index}")))
                        .test_support()
                        .px_2()
                        .pb_1p5()
                        .min_w_0()
                        .truncate()
                        .text_size(ui_text(12.))
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.muted_foreground)
                        .child(preview),
                );
            }
            list = list.child(row);
        }
        div()
            .h_full()
            .w_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("background-body")
                    .test_support()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scroll()
                    .overflow_x_hidden()
                    .child(list),
            )
            .into_any_element()
    }

    // -- sessions panel ------------------------------------------------------

    /// The sessions dock panel: the search field (⌘K), discovery's live
    /// session list (Session Activity badges), and the Session History
    /// browser (ProjectHistoryDialog port).
    fn render_sidebar(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut column = div().flex().flex_col().gap_2().p_2();

        // The session search — the TS SessionList filter (⌘K focuses it).
        let query = self.session_search.read(cx).value().trim().to_lowercase();
        column = column.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    // NOTE: kit icon sizing goes through Sizable (.small()),
                    // never Styled's size_3_5() — this gpui fork generates
                    // fractional tailwind suffixes as RELATIVE lengths
                    // (3_5 = 60% of the parent), so a style-sized icon in a
                    // wide row renders giant.
                    Icon::new(IconName::Search)
                        .small()
                        .flex_none()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    Input::new(&self.session_search)
                        .small()
                        .bordered(false)
                        .appearance(false)
                        .flex_1()
                        .min_w_0(),
                ),
        );

        // Section header: sessions + new + refresh. The `+` mirrors the tab
        // strip's new-tab (same NewSessionToggle chooser) — the list is the
        // sessions home, so starting one belongs here too.
        let runtime = self.runtime.clone();
        let runtime_new = self.runtime.clone();
        column = column.child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .text_size(ui_text(12.))
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.muted_foreground)
                        .child(t!("chat.sessions").to_uppercase()),
                )
                .child(div().flex_1())
                .child(
                    Button::new("sessions-new")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .tooltip(t!("chat.newSessionHint"))
                        .on_click(move |_, _, _| runtime_new.send(UiCommand::NewSessionToggle)),
                )
                .child(
                    Button::new("refresh-sessions")
                        .ghost()
                        .xsmall()
                        .icon(IconName::RefreshCw)
                        .tooltip(t!("picker.refreshHint"))
                        .on_click(move |_, _, _| runtime.send(UiCommand::RefreshSessions)),
                ),
        );

        // Live session rows (discovery), grouped by workspace heading. With a
        // query, only matching sessions render (their headings collapse away).
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut last_workspace: Option<&str> = None;
        for sess in &self.snap.sessions {
            if !query.is_empty() && !session_matches(sess, &query) {
                continue;
            }
            if last_workspace != Some(sess.workspace.as_str()) {
                last_workspace = Some(sess.workspace.as_str());
                // The heading is the project's LEAF name, not its path — a
                // deep workspace made the heading run past the panel's width
                // and ellipsize mid-directory (user feedback, 2026-10-21).
                // The full path stays one hover away.
                let group_ws = sess.workspace.clone();
                let mut group_row = div()
                    .id(SharedString::from(format!(
                        "session-group-{}",
                        sess.workspace
                    )))
                    .test_support()
                    .mt_1()
                    .flex()
                    .items_center()
                    .gap_1()
                    .min_w_0()
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "session-group-label-{}",
                                sess.workspace
                            )))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(ui_text(10.))
                            .text_color(theme.muted_foreground)
                            .child(if sess.workspace.is_empty() {
                                "(no workspace)".to_string()
                            } else {
                                project_name(&sess.workspace)
                            })
                            .tooltip({
                                let full = sess.workspace.clone();
                                move |window, cx| Tooltip::new(full.clone()).build(window, cx)
                            }),
                    );
                if !group_ws.is_empty() {
                    let wb = cx.entity();
                    let delete_ws = group_ws.clone();
                    group_row = group_row.child(
                        Button::new(SharedString::from(format!(
                            "session-group-menu-{}",
                            group_ws
                        )))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Ellipsis)
                        .tooltip(t!("historyDialog.deleteProject"))
                        .dropdown_menu(move |menu, _, _| {
                            let wb = wb.clone();
                            let ws = delete_ws.clone();
                            menu.item(
                                PopupMenuItem::new(t!("historyDialog.deleteProject").into_owned())
                                    .danger()
                                    .on_click(move |_, _, cx| {
                                        wb.update(cx, |wb, cx| {
                                            wb.open_confirm(
                                                ConfirmAction::DeleteProject {
                                                    workspace_path: ws.clone(),
                                                },
                                                cx,
                                            )
                                        });
                                    }),
                            )
                        }),
                    );
                }
                rows.push(group_row.into_any_element());
            }
            rows.push(self.render_session_row(sess, cx).into_any_element());
        }
        if rows.is_empty() {
            rows.push(
                div()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(if query.is_empty() {
                        "No live sessions — start one from the editor, or browse history below."
                            .to_string()
                    } else {
                        "No matching sessions".to_string()
                    })
                    .into_any_element(),
            );
        }
        for row in rows {
            column = column.child(row);
        }

        // Session history lives in its own overlay dialog (the TS
        // ProjectHistoryDialog shape): inline, it drowned between the live
        // sessions AND shared this panel's single scroller — the sessions
        // scrolled away before any history row moved. The sidebar keeps
        // only the entry point.
        let runtime_hist = self.runtime.clone();
        column = column.child(
            div().mt_2().child(
                Button::new("history-open")
                    .ghost()
                    .xsmall()
                    .label(t!("historyDialog.title").into_owned())
                    .tooltip(t!("historyDialog.hint"))
                    .on_click(move |_, _, _| runtime_hist.send(UiCommand::HistoryToggle)),
            ),
        );

        div()
            .id("sessions-panel")
            .test_support()
            .h_full()
            .w_full()
            .min_w_0()
            .flex_none()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            // Rows truncate INSIDE: x must clip here or wide titles push the
            // whole panel past the resizable split into the chat area.
            .overflow_y_scroll()
            .overflow_x_hidden()
            .child(column)
            .into_any_element()
    }

    fn render_session_row(&self, sess: &SessionRow, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let runtime = self.runtime.clone();
        let title = sess
            .title
            .clone()
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| short_id(&sess.session_id, "session"));
        let active = self.snap.active_tab == sess.open_tab && sess.open_tab.is_some();
        // 6px status dot (absolute — size_1_5() is RELATIVE here, see the
        // search-icon note).
        // The TS ActivityBadge ladder (SessionList.tsx:29-87): awaiting >
        // running > just-finished (60s) > idle; the discovery row's REST
        // `running` status is the heartbeat fallback (ADR-0005) for rows
        // with NO broadcast activity entry. The finished window's lapse
        // needs no timer — discovery's 4s poll repaints the rows anyway.
        let finished_fresh = finished_fresh(sess, now_ms());
        let mut dot = div().size(px(6.)).flex_none().rounded_full();
        dot = match activity_dot(sess) {
            ActivityDot::Awaiting => dot.border_1().border_color(theme.warning_foreground),
            ActivityDot::Running => dot.bg(theme.accent),
            ActivityDot::Idle => dot.bg(theme.muted_foreground.opacity(0.4)),
        };
        let instance_id = sess.instance_id.clone();
        let session_id = sess.session_id.clone();
        // The row's "…" actions (G-light): the TS long-press sheet as a
        // desktop dropdown — Rename and End session (mobile's sheet pair for
        // discovery rows; the tombstone delete lives on history rows).
        let wb = cx.entity();
        let menu_instance = sess.instance_id.clone();
        let menu_session = sess.session_id.clone();
        let menu_prefill = sess.title.clone();
        let menu_pinned = sess.pinned;
        let menu_runtime = self.runtime.clone();
        // Rename is the row's bridge to serve (server ADR-0040): an engine
        // whose bridge did not advertise it shows no entry.
        let can_rename = sess.ops.title;
        let actions = div()
            .id(SharedString::from(format!(
                "session-menu-wrap-{}",
                sess.session_id
            )))
            .flex_none()
            // The trigger's click must not ALSO open the session (the row's
            // own on_click sits above in the bubble path).
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                Button::new(SharedString::from(format!(
                    "session-menu-{}",
                    sess.session_id
                )))
                .ghost()
                .xsmall()
                .icon(IconName::Ellipsis)
                .tooltip(t!("chat.sessionActions"))
                .dropdown_menu(move |menu, _, _| {
                    let mut m = menu;
                    // The builder runs on every open — fresh captures.
                    let (wb_rename, inst, sid, prefill) = (
                        wb.clone(),
                        menu_instance.clone(),
                        menu_session.clone(),
                        menu_prefill.clone(),
                    );
                    let pinned = menu_pinned;
                    if can_rename {
                        m = m.item(
                            PopupMenuItem::new(t!("chat.renameSession").into_owned()).on_click(
                                move |_, _, cx| {
                                    wb_rename.update(cx, |wb, cx| {
                                        wb.open_rename(
                                            inst.clone(),
                                            sid.clone(),
                                            prefill.clone(),
                                            cx,
                                        )
                                    });
                                },
                            ),
                        );
                    }
                    // Pin (req 0.4, the TS swipe action as a desktop menu
                    // item): local display order, persisted.
                    let (runtime, sid) = (menu_runtime.clone(), menu_session.clone());
                    let pin_label = if pinned {
                        t!("chat.unpin").into_owned()
                    } else {
                        t!("chat.pin").into_owned()
                    };
                    m = m.item(PopupMenuItem::new(pin_label).on_click(move |_, _, _| {
                        runtime.send(UiCommand::ToggleSessionPin {
                            session_id: sid.clone(),
                        });
                    }));
                    let (runtime, inst, sid) = (
                        menu_runtime.clone(),
                        menu_instance.clone(),
                        menu_session.clone(),
                    );
                    m = m.item(
                        PopupMenuItem::new(t!("chat.archiveSession").into_owned()).on_click(
                            move |_, _, _| {
                                runtime.send(UiCommand::ArchiveSession {
                                    instance_id: inst.clone(),
                                    session_id: sid.clone(),
                                    archived: true,
                                });
                            },
                        ),
                    );
                    let (runtime, inst, sid) = (
                        menu_runtime.clone(),
                        menu_instance.clone(),
                        menu_session.clone(),
                    );
                    m = m.item(
                        PopupMenuItem::new(t!("chat.endSession").into_owned())
                            .danger()
                            .on_click(move |_, _, _| {
                                runtime.send(UiCommand::CloseSession {
                                    instance_id: inst.clone(),
                                    session_id: sid.clone(),
                                });
                            }),
                    );
                    m
                }),
            );
        // The hover carries the full title — the row ellipsizes it away. The
        // workspace path is deliberately OUT: the heading above already names
        // the project (its leaf), and a deep path made the tooltip wider than
        // the panel (user feedback, 2026-10-21).
        let hover_label = title.clone();
        div()
            .id(SharedString::from(format!(
                "session-row-{}",
                sess.session_id
            )))
            .test_support()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_md()
            .when(active, |this| this.bg(theme.secondary))
            .hover(|this| this.bg(crate::ui_tokens::hover_bg()))
            .cursor_pointer()
            .child(dot)
            .when(sess.pinned, |this| {
                // The pin marker (req 0.4): pinned rows also float to the
                // top of their group (the runtime's sort).
                this.child(
                    Icon::new(KitIconName::Pin)
                        .xsmall()
                        .flex_none()
                        .text_color(theme.muted_foreground),
                )
            })
            .child(
                div()
                    .id(SharedString::from(format!(
                        "session-row-title-{}",
                        sess.session_id
                    )))
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(ui_text(13.))
                    .text_color(theme.foreground)
                    .child(title)
                    .tooltip(move |window, cx| Tooltip::new(hover_label.clone()).build(window, cx)),
            )
            .when_some(sess.engine.as_deref(), |this, engine| {
                // The engine tag (server ADR-0040): rows of several engines
                // share one project heading, so another engine than the
                // default one is named on its rows.
                this.child(
                    div()
                        .id(SharedString::from(format!(
                            "session-engine-{}",
                            sess.session_id
                        )))
                        .test_support()
                        .flex_none()
                        .text_size(ui_text(10.))
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.muted_foreground)
                        .child(engine.to_string()),
                )
            })
            .when(sess.unread > 0, |this| {
                // The unread badge (req 0.4): turns that ended while another
                // session was on screen; entering the session clears it.
                this.child(
                    div()
                        .id(SharedString::from(format!(
                            "session-unread-{}",
                            sess.session_id
                        )))
                        .test_support()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .min_w(px(16.))
                        .h(px(16.))
                        .px_1()
                        .rounded_full()
                        .bg(theme.accent)
                        .text_size(ui_text(10.))
                        .text_color(theme.accent_foreground)
                        .child(if sess.unread > 99 {
                            "99+".to_string()
                        } else {
                            sess.unread.to_string()
                        }),
                )
            })
            .when(finished_fresh, |this| {
                // The TS just-finished badge: text only, no dot (the dot
                // above stays idle-colored while this chip shows).
                this.child(
                    div()
                        .id(SharedString::from(format!(
                            "session-finished-{}",
                            sess.session_id
                        )))
                        .test_support()
                        .flex_none()
                        .text_size(ui_text(10.))
                        .text_color(theme.accent)
                        .child(t!("chat.activityFinished").into_owned()),
                )
            })
            .when(sess.open_tab.is_some(), |this| {
                this.child(
                    div()
                        .text_size(ui_text(10.))
                        .text_color(theme.muted_foreground)
                        .child(t!("chat.sessionOpen").into_owned()),
                )
            })
            .child(actions)
            .on_click(move |_, _, _| {
                runtime.send(UiCommand::OpenSession {
                    instance_id: instance_id.clone(),
                    session_id: session_id.clone(),
                });
            })
    }

    /// The session-history overlay dialog (TS ProjectHistoryDialog port): a
    /// centered card with its OWN scroller, opened from the sidebar entry.
    /// Mounted as a late root sibling — above the dock's sessions panel in
    /// paint order, so this scroller takes the wheel before the panel's
    /// does; the backdrop closes, the card swallows its own clicks.
    fn render_history_dialog(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let runtime = self.runtime.clone();

        // Header: back (a project is open), title/path, close.
        let selected = self.snap.history.selected.as_ref();
        let mut header = div()
            .flex()
            .items_center()
            .gap_1()
            .h_9()
            .px_2()
            .flex_none()
            .border_b_1()
            .border_color(theme.border);
        if selected.is_some() {
            let runtime_back = runtime.clone();
            header = header.child(
                Button::new("history-back")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ArrowLeft)
                    .tooltip(t!("historyDialog.allProjects"))
                    .on_click(move |_, _, _| runtime_back.send(UiCommand::HistoryBack)),
            );
        }
        let title = match selected {
            Some(sel) => sel.workspace_path.clone(),
            None => t!("historyDialog.title").into_owned(),
        };
        header = header
            .child(
                div()
                    .id("history-title")
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_size(ui_text(13.))
                    .text_color(theme.foreground)
                    .child(title),
            )
            .child(
                Button::new("history-close")
                    .ghost()
                    .xsmall()
                    .icon(KitIconName::X)
                    .tooltip(t!("common.closeDialog"))
                    .on_click(move |_, _, _| runtime.send(UiCommand::HistoryToggle)),
            );

        let card = div()
            .id("history-dialog")
            .test_support()
            .flex()
            .flex_col()
            .max_w(px(760.))
            .w(relative(0.8))
            .max_h(relative(0.8))
            .overflow_hidden()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .shadow_lg()
            // The card swallows clicks inside it — the backdrop click below
            // closes; neither may fall through to the surface beneath. The
            // wheel gets the same containment, and the card OCCLUDES: gpui's
            // scroll containers never stop propagation, so a wheel at the
            // list's end used to chain into the sessions panel behind. A
            // BlockMouse hitbox ends the hit test at itself, so every surface
            // behind reports should_handle_scroll() == false; the card's own
            // deeper hitboxes are collected first and keep scrolling.
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_scroll(|_, _, cx| {
                cx.stop_propagation();
            })
            .occlude()
            .child(header)
            .child(
                div()
                    .id("history-dialog-body")
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .overflow_x_hidden()
                    .p_3()
                    .child(self.render_history_content(cx)),
            );

        let runtime_bg = self.runtime.clone();
        div()
            .id("history-backdrop")
            .test_support()
            .flex()
            .items_start()
            .justify_center()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .pt(px(48.))
            .bg(gpui::black().opacity(0.5))
            // Outside the card the backdrop swallows the wheel too: nothing
            // behind a modal answers a scroll through it (same reasoning as
            // the card; parent hitboxes are inserted before their children,
            // so the card's own scrollers stay live).
            .occlude()
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                cx.stop_propagation();
                runtime_bg.send(UiCommand::HistoryToggle);
            })
            .child(card)
            .into_any_element()
    }

    /// The history dialog's body column: the project chooser, or the
    /// selected project's paged session rows.
    fn render_history_content(&self, cx: &Context<Self>) -> gpui::Div {
        let theme = cx.theme();
        let mut column = div().flex().flex_col().gap_1();

        let Some(selected) = self.snap.history.selected.as_ref() else {
            // Project chooser.
            match (
                &self.snap.history.projects,
                &self.snap.history.projects_error,
            ) {
                (None, None) => {
                    column = column.child(
                        div()
                            .text_size(ui_text(12.))
                            .text_color(theme.muted_foreground)
                            .child(t!("historyDialog.loading").into_owned()),
                    );
                }
                (None, Some(err)) => {
                    column = column.child(
                        div()
                            .text_size(ui_text(12.))
                            .text_color(theme.danger)
                            .child(err.clone()),
                    );
                }
                (Some(list), _) => {
                    // The project-layer filter (TS ProjectHistoryDialog
                    // :413-421): case-insensitive path match, the same
                    // shape as the chooser's.
                    column =
                        column.child(div().px_1().child(Input::new(&self.history_filter).small()));
                    let q = self.history_filter.read(cx).value().trim().to_lowercase();
                    let shown: Vec<_> = list
                        .iter()
                        .filter(|p| q.is_empty() || p.workspace_path.to_lowercase().contains(&q))
                        .collect();
                    if shown.is_empty() {
                        column = column.child(
                            div()
                                .text_size(ui_text(12.))
                                .text_color(theme.muted_foreground)
                                .child(if list.is_empty() {
                                    "No known projects yet.".to_string()
                                } else {
                                    t!("historyDialog.empty").into_owned()
                                }),
                        );
                    }
                    for p in shown {
                        let runtime = self.runtime.clone();
                        let wb = cx.entity();
                        let workspace = p.workspace_path.clone();
                        let hover_path = workspace.clone();
                        let delete_ws = workspace.clone();
                        let deleting = self.snap.history.deleting_project.as_deref()
                            == Some(workspace.as_str());
                        let project_actions = div()
                            .id(SharedString::from(format!(
                                "history-project-menu-wrap-{}",
                                workspace
                            )))
                            .flex_none()
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(
                                Button::new(SharedString::from(format!(
                                    "history-project-menu-{}",
                                    workspace
                                )))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Ellipsis)
                                .tooltip(t!("historyDialog.deleteProject"))
                                .disabled(self.snap.history.deleting_project.is_some())
                                .dropdown_menu(move |menu, _, _| {
                                    let wb = wb.clone();
                                    let ws = delete_ws.clone();
                                    menu.item(
                                        PopupMenuItem::new(
                                            t!("historyDialog.deleteProject").into_owned(),
                                        )
                                        .danger()
                                        .on_click(
                                            move |_, _, cx| {
                                                wb.update(cx, |wb, cx| {
                                                    wb.open_confirm(
                                                        ConfirmAction::DeleteProject {
                                                            workspace_path: ws.clone(),
                                                        },
                                                        cx,
                                                    )
                                                });
                                            },
                                        ),
                                    )
                                }),
                            );
                        column = column.child(
                            div()
                                .id(SharedString::from(format!("history-project-{}", workspace)))
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .hover(|this| this.bg(crate::ui_tokens::hover_bg()))
                                .cursor_pointer()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(ui_text(13.))
                                        .text_color(theme.foreground)
                                        .child(project_name(&p.workspace_path)),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(ui_text(10.))
                                        .text_color(theme.muted_foreground)
                                        // TS ProjectHistoryDialog:529 — count
                                        // plus fmtRelative(lastActive).
                                        .child(if deleting {
                                            "deleting…".to_string()
                                        } else {
                                            project_meta_line(p.sessions, p.last_active)
                                        }),
                                )
                                .child(project_actions)
                                // The chooser shows only the leaf name — the
                                // hover disambiguates same-named projects with
                                // the full workspace path.
                                .tooltip(move |window, cx| {
                                    Tooltip::new(hover_path.clone()).build(window, cx)
                                })
                                .on_click(move |_, _, _| {
                                    runtime.send(UiCommand::HistoryOpenProject {
                                        workspace_path: workspace.clone(),
                                    });
                                }),
                        );
                    }
                }
            }
            return column;
        };

        // The selected project's paged rows.
        self.render_history_list(selected, cx, column)
    }

    fn render_history_list(
        &self,
        selected: &HistorySelected,
        cx: &Context<Self>,
        mut column: gpui::Div,
    ) -> gpui::Div {
        let theme = cx.theme();
        if let Some(err) = &selected.error {
            column = column.child(
                div()
                    .text_size(ui_text(12.))
                    .text_color(theme.danger)
                    .child(err.clone()),
            );
        }
        if selected.loading_page {
            column = column.child(
                div()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(t!("historyDialog.waking").into_owned()),
            );
        }
        let archived_count = selected.rows.iter().filter(|r| r.archived).count();
        if archived_count > 0 || self.history_archived_only {
            let wb_all = cx.entity();
            let wb_arch = cx.entity();
            let archived_label = crate::i18n::fill(
                &t!("historyDialog.filterArchived"),
                &[("n", &archived_count.to_string())],
            );
            let mut all_btn = Button::new("history-filter-all")
                .xsmall()
                .label(t!("historyDialog.filterAll").into_owned())
                .on_click(move |_, _, cx| {
                    wb_all.update(cx, |wb, cx| {
                        wb.history_archived_only = false;
                        cx.notify();
                    });
                });
            all_btn = if !self.history_archived_only {
                all_btn.primary()
            } else {
                all_btn.secondary()
            };
            let mut arch_btn = Button::new("history-filter-archived")
                .xsmall()
                .label(archived_label)
                .on_click(move |_, _, cx| {
                    wb_arch.update(cx, |wb, cx| {
                        wb.history_archived_only = true;
                        cx.notify();
                    });
                });
            arch_btn = if self.history_archived_only {
                arch_btn.primary()
            } else {
                arch_btn.secondary()
            };
            column = column.child(
                div()
                    .id("history-filter-bar")
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_1()
                    .pb_1()
                    .child(all_btn)
                    .child(arch_btn),
            );
        }
        // The engine switch (server ADR-0040): another engine's history is
        // reachable only while that engine may be picked. It rides above the
        // rows in every state — a page still waking (or one that failed) is
        // exactly when the other engine is the way out.
        if self.snap.engines.offered.len() > 1 {
            let busy = selected.resuming.is_some() || selected.deleting.is_some();
            let mut bar = div()
                .id("history-engine-bar")
                .test_support()
                .flex()
                .items_center()
                .gap_1()
                .pb_1()
                .child(
                    div()
                        .text_size(ui_text(10.))
                        .text_color(theme.muted_foreground)
                        .child(t!("engines.label").into_owned()),
                );
            for engine in &self.snap.engines.offered {
                let runtime = self.runtime.clone();
                let kind = engine.kind.clone();
                let workspace_path = selected.workspace_path.clone();
                let picked = kind == selected.picked_kind();
                let mut btn = Button::new(SharedString::from(format!("history-engine-{}", kind)))
                    .xsmall()
                    .label(engine.label.clone())
                    .disabled(busy)
                    .on_click(move |_, _, _| {
                        runtime.send(UiCommand::HistorySwitchEngine {
                            workspace_path: workspace_path.clone(),
                            engine: Some(kind.clone()),
                        });
                    });
                btn = if picked {
                    btn.primary()
                } else {
                    btn.secondary()
                };
                bar = bar.child(btn);
            }
            column = column.child(bar);
        }
        let visible_rows: Vec<&HistoryRow> = selected
            .rows
            .iter()
            .filter(|r| {
                if self.history_archived_only {
                    r.archived
                } else {
                    !r.archived
                }
            })
            .collect();
        if visible_rows.is_empty() && !selected.loading_page {
            column = column.child(
                div()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(if self.history_archived_only {
                        t!("historyDialog.archivedEmpty").into_owned()
                    } else {
                        t!("historyDialog.listEmpty").into_owned()
                    }),
            );
        }
        for row in &visible_rows {
            column = column.child(self.render_history_row(&selected.workspace_path, row, cx));
        }
        // Load more passes the server's composite cursor back VERBATIM;
        // `nextCursor: null` is the end of history.
        if selected.next_cursor.is_some() {
            let runtime3 = self.runtime.clone();
            column = column.child(
                Button::new("history-more")
                    .secondary()
                    .xsmall()
                    .w_full()
                    .label(if selected.loading_more {
                        t!("historyDialog.loadingMore").into_owned()
                    } else {
                        t!("historyDialog.loadMore").into_owned()
                    })
                    .disabled(selected.loading_more)
                    .on_click(move |_, _, _| runtime3.send(UiCommand::HistoryLoadMore)),
            );
        } else if !visible_rows.is_empty() && !selected.loading_page {
            column = column.child(
                div()
                    .text_size(ui_text(10.))
                    .text_color(theme.muted_foreground)
                    .child(t!("historyDialog.end").into_owned()),
            );
        }
        column
    }

    fn render_history_row(
        &self,
        workspace_path: &str,
        row: &HistoryRow,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let runtime = self.runtime.clone();
        let title = row
            .title
            .clone()
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| short_id(&row.session_id, "session"));
        let selected = self.snap.history.selected.as_ref();
        let resuming = selected
            .and_then(|s| s.resuming.as_ref())
            .map(|r| r == &row.session_id)
            .unwrap_or(false);
        let deleting = selected
            .and_then(|s| s.deleting.as_ref())
            .map(|r| r == &row.session_id)
            .unwrap_or(false);
        let archiving = selected
            .and_then(|s| s.archiving.as_ref())
            .map(|r| r == &row.session_id)
            .unwrap_or(false);
        let workspace = workspace_path.to_string();
        let session_id = row.session_id.clone();
        // The row's "…" actions: Archive/Unarchive + Delete from history
        // (with confirmation modal).
        let wb = cx.entity();
        let menu_runtime = self.runtime.clone();
        let menu_session = row.session_id.clone();
        let menu_workspace = workspace.clone();
        let menu_title = title.clone();
        let row_archived = row.archived;
        // Delete from history is the listing's bridge to serve (server
        // ADR-0040): an engine that did not advertise it shows no entry —
        // archive stays, it is every bridge's own.
        let can_delete = selected.is_some_and(|s| s.ops.delete);
        let actions = div()
            .id(SharedString::from(format!(
                "history-menu-wrap-{}",
                row.session_id
            )))
            .flex_none()
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                Button::new(SharedString::from(format!(
                    "history-menu-{}",
                    row.session_id
                )))
                .ghost()
                .xsmall()
                .icon(IconName::Ellipsis)
                .tooltip(t!("chat.sessionActions"))
                .dropdown_menu(move |menu, _, _| {
                    let mut m = menu;
                    let (runtime, sid) = (menu_runtime.clone(), menu_session.clone());
                    let archive_label = if row_archived {
                        t!("chat.unarchiveSession").into_owned()
                    } else {
                        t!("chat.archiveSession").into_owned()
                    };
                    m = m.item(PopupMenuItem::new(archive_label).on_click(move |_, _, _| {
                        runtime.send(UiCommand::ArchiveHistorySession {
                            session_id: sid.clone(),
                            archived: !row_archived,
                        });
                    }));
                    if can_delete {
                        let (wb_del, sid, ws, display_title) = (
                            wb.clone(),
                            menu_session.clone(),
                            menu_workspace.clone(),
                            menu_title.clone(),
                        );
                        m = m.item(
                            PopupMenuItem::new(t!("chat.deleteSession").into_owned())
                                .danger()
                                .on_click(
                                move |_, _, cx| {
                                    wb_del.update(cx, |wb, cx| {
                                        wb.open_confirm(
                                            ConfirmAction::DeleteSession {
                                                instance_id: None,
                                                session_id: sid.clone(),
                                                workspace_path: ws.clone(),
                                                title: display_title.clone(),
                                            },
                                            cx,
                                        )
                                    });
                                },
                            ),
                        );
                    }
                    m
                }),
            );
        div()
            .id(SharedString::from(format!(
                "history-row-{}",
                row.session_id
            )))
            .test_support()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_md()
            .hover(|this| this.bg(crate::ui_tokens::hover_bg()))
            .cursor_pointer()
            .child(
                div()
                    .id(SharedString::from(format!(
                        "history-row-title-{}",
                        row.session_id
                    )))
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(ui_text(13.))
                    .text_color(theme.foreground)
                    .child(title.clone())
                    // The row ellipsizes; the hover carries the full title.
                    .tooltip(move |window, cx| Tooltip::new(title.clone()).build(window, cx)),
            )
            .child(
                div()
                    .text_size(ui_text(10.))
                    .font_family(theme.mono_font_family.clone())
                    .text_color(if row.live {
                        theme.accent
                    } else {
                        theme.muted_foreground
                    })
                    .child(if resuming {
                        "resuming…".to_string()
                    } else if deleting {
                        "deleting…".to_string()
                    } else if archiving {
                        if row.archived {
                            "unarchiving…".to_string()
                        } else {
                            "archiving…".to_string()
                        }
                    } else if row.live {
                        "live".to_string()
                    } else {
                        // TS SessionList:185 — fmtRelative(updatedAt); the
                        // history rows carry ISO stamps, so parse first and
                        // fall back to the raw text when the shape is odd.
                        row.updated_at
                            .as_deref()
                            .map(|iso| {
                                parse_iso_ms(iso)
                                    .map(|ms| fmt_relative(ms, now_ms()))
                                    .unwrap_or_else(|| iso.to_string())
                            })
                            .unwrap_or_default()
                    }),
            )
            .child(actions)
            .on_click(move |_, _, _| {
                runtime.send(UiCommand::OpenHistorySession {
                    workspace_path: workspace.clone(),
                    session_id: session_id.clone(),
                });
            })
            .into_any_element()
    }

    // -- tabs --------------------------------------------------------------

    /// One tab per attached session (one WS connection each, requirements
    /// §4); the `+` boots a fresh `session/new` tab.
    fn render_tab_strip(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut strip = div()
            .flex()
            .items_end()
            .gap_1()
            .h_8()
            .px_2()
            .flex_none()
            // A wide tab plus the trailing buttons floor ~275px of
            // min-content — clip instead of pushing the chat column past a
            // narrowed window.
            .min_w_0()
            .overflow_hidden()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.title_bar);

        for tab in &self.snap.tabs {
            strip = strip.child(self.render_tab(tab, cx));
        }
        if self.snap.tabs.is_empty() {
            strip = strip.child(
                div()
                    .px_3()
                    .pt_1()
                    .pb_1()
                    .text_size(ui_text(13.))
                    .text_color(theme.muted_foreground)
                    .child(t!("chat.noSessionOpen").into_owned()),
            );
        }

        let runtime = self.runtime.clone();
        strip = strip.child(
            Button::new("new-tab")
                .ghost()
                .xsmall()
                .icon(IconName::Plus)
                .tooltip(t!("chat.newSessionHint"))
                .on_click(move |_, _, _| runtime.send(UiCommand::NewSessionToggle)),
        );

        // The strip's drop tail: releasing a dragged tab past the last slot
        // (over the `+`'s trailing space) moves it to the END of the strip.
        let tail_runtime = self.runtime.clone();
        strip = strip.child(
            div()
                .id("tab-strip-drop-tail")
                .flex_none()
                .w_8()
                .h_full()
                .drag_over::<TabDragId>(|this, _, _, cx| this.rounded_md().bg(cx.theme().secondary))
                .on_drop(move |drag: &TabDragId, _, _| {
                    tail_runtime.send(UiCommand::MoveTab {
                        id: drag.0,
                        before_id: None,
                    });
                }),
        );

        // The tab strip stays global (sessions only): the model/mode/thought
        // chips moved down to the composer (batch S — the TUI keeps its
        // switchers at the input), and the manage-workflows entry moved to
        // the left rail (2026-12-03) — the machine-level page belongs with
        // the rail's global doors, not a session-bound strip slot.
        // The right side panel's toggle (TS ChatScreen's files button): the
        // panel is the session's file browser, so it needs a session.
        let wb_toggle = cx.entity();
        let toggle = Button::new("session-panel-toggle")
            .ghost()
            .xsmall()
            .icon(KitIconName::PanelRight)
            .selected(self.session_panel_open)
            .toggled(self.session_panel_open)
            .tooltip(t!("files.title").into_owned())
            .on_click(move |_, _, cx| {
                wb_toggle.update(cx, |this, cx| this.toggle_session_panel(cx));
            });
        strip = strip.child(
            div()
                .ml_auto()
                .flex()
                .items_center()
                .gap_1()
                .min_w_0()
                .pr_1()
                .child(toggle),
        );
        strip.into_any_element()
    }

    /// One model/mode/thought chip (the TS ConfigSheet as a composer-side
    /// dropdown, batch S): the current value's display name labels the
    /// button, the menu lists every choice with a check on the active row;
    /// picking a non-active row dispatches `session/set_config_option` and
    /// the menu dismisses itself (the popover follows its DismissEvent).
    fn render_config_chip(
        &self,
        opt: &protocol::acp::ConfigOption,
        _cx: &Context<Self>,
    ) -> AnyElement {
        let runtime = self.runtime.clone();
        let title = opt.name.clone().unwrap_or_else(|| opt.id.clone());
        let config_id = opt.id.clone();
        let (current, choices) = config_option_view(opt);
        Button::new(SharedString::from(format!("cfg-{}", opt.id)))
            .ghost()
            .xsmall()
            .label(current)
            .tooltip(format!("{title}: pick the session's {title}"))
            .dropdown_menu(move |menu, _, _| {
                config_option_menu(menu, &runtime, &config_id, &choices)
            })
            .into_any_element()
    }

    /// The plan/todo strip (E3 — ChatScreen.tsx `PlanPanel`): a collapsed
    /// `Plan · done/total` summary above the chat that expands to the entry
    /// list — ✓ completed (struck out), › active, ○ pending.
    fn render_plan_bar(
        &self,
        entries: &[protocol::replay::PlanEntry],
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let open = self.plan_open;
        let done = entries
            .iter()
            .filter(|e| e.status.as_deref() == Some("completed"))
            .count();
        let mut bar = div()
            .flex()
            .flex_col()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.title_bar);
        bar = bar.child(
            div()
                .id("plan-toggle")
                .flex()
                .items_center()
                .gap_1()
                .px_3()
                .py(px(6.))
                .cursor_pointer()
                .hover(|h| h.bg(crate::ui_tokens::hover_bg()))
                .on_click(move |_, _, cx| {
                    wb.update(cx, |wb, cx| {
                        wb.plan_open = !wb.plan_open;
                        cx.notify();
                    });
                })
                .child(
                    Icon::new(IconName::ChevronDown)
                        .small()
                        .flex_none()
                        .when(!open, |icon| {
                            icon.rotate(radians(-std::f32::consts::FRAC_PI_2))
                        })
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(ui_text(12.))
                        .text_color(theme.muted_foreground)
                        .child(format!("{} · {}/{}", t!("chat.plan"), done, entries.len())),
                )
                .test_support(),
        );
        if open {
            bar = bar.child(
                div()
                    .id("plan-entries")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_3()
                    .pb_2()
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .children(entries.iter().enumerate().map(|(i, e)| {
                        let status = e.status.as_deref();
                        let (glyph, color) = match status {
                            Some("completed") => ("✓", theme.accent),
                            Some("active") => ("›", theme.foreground),
                            _ => ("○", theme.muted_foreground),
                        };
                        div()
                            .id(SharedString::from(format!("plan-entry-{i}")))
                            .flex()
                            .items_start()
                            .gap_2()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(ui_text(12.))
                                    .text_color(color)
                                    .child(glyph),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(ui_text(13.))
                                    .when(status == Some("completed"), |this| {
                                        this.line_through().text_color(theme.muted_foreground)
                                    })
                                    .when(status != Some("completed"), |this| {
                                        this.text_color(theme.muted_foreground)
                                    })
                                    .child(e.content.clone()),
                            )
                            .test_support()
                    })),
            );
            let wb_footer = cx.entity();
            bar = bar.child(render_collapse_footer(
                SharedString::from("plan-collapse"),
                theme,
                move |_window, cx| {
                    wb_footer.update(cx, |wb, cx| {
                        wb.plan_open = false;
                        cx.notify();
                    });
                },
            ));
        }
        bar.into_any_element()
    }

    fn render_tab(&self, tab: &TabSummary, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let active = self.snap.active_tab == Some(tab.id);
        // The strip shows the session's NAME (discovery's title — the rename
        // target); the short id is only the fallback before discovery names
        // it, never the steady state.
        let title = match (&tab.session_id, &tab.phase) {
            (Some(_), _) => tab.session_title.clone().unwrap_or_else(|| {
                short_id(tab.session_id.as_deref().unwrap_or("session"), "session")
            }),
            (None, TabPhase::Failed(_)) => "failed".to_string(),
            (None, _) => "new session".to_string(),
        };
        // Owned copies for the 'static click closures — `tab` borrows the
        // snapshot and must not escape into them.
        let tab_id = tab.id;
        let phase_label = match &tab.phase {
            TabPhase::Connecting | TabPhase::Reconnecting => Some(tab.phase.label()),
            _ => None,
        };
        // Hover carries the FULL title — it ellipsizes on the strip — over
        // the project's LEAF name, not its path. A deep workspace path made
        // the tooltip a line of directories (user feedback, 2026-10-21); the
        // tab already shows that same leaf as its prefix.
        let hover_label = tab
            .workspace
            .as_deref()
            .filter(|w| !w.is_empty() && *w != "/")
            .map(|w| format!("{title} · {}", project_name(w)))
            .unwrap_or_else(|| title.clone());

        let runtime = self.runtime.clone();
        let mut tab_view = div()
            .id(("tab", tab.id))
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .px_3()
            .pt_1()
            .pb_1()
            .rounded_t_md()
            // Proportional UI font (requirements 2.5): the mono family read
            // as terminal chrome, not a document tab. Mono slots (paths, the
            // quota dock line) keep their own family.
            .text_size(ui_text(13.))
            .cursor_pointer()
            .when(active, |this| {
                this.bg(theme.secondary).text_color(theme.foreground)
            })
            .when(!active, |this| {
                this.text_color(theme.muted_foreground)
                    .hover(|h| h.bg(crate::ui_tokens::hover_bg()))
            })
            .on_click(move |_, _, _| runtime.send(UiCommand::SelectTab { id: tab_id }));

        // Drag-reorder (strip): press-and-move starts the drag — gpui
        // suppresses the click when one starts — and the dragged id rides
        // the drag payload. Releasing over a TAB inserts before it (the
        // accent left edge marks the slot); the strip's tail zone takes
        // the end slot.
        let drag_title = title.clone();
        tab_view = tab_view.on_drag(TabDragId(tab.id), move |_, _, _, cx| {
            cx.stop_propagation();
            cx.new(|_| TabDragPreview(drag_title.clone().into()))
        });
        let drop_runtime = self.runtime.clone();
        let target_id = tab.id;
        tab_view = tab_view
            .drag_over::<TabDragId>(|this, _, _, cx| {
                this.border_l_2().border_color(cx.theme().accent)
            })
            .on_drop(move |drag: &TabDragId, _, _| {
                drop_runtime.send(UiCommand::MoveTab {
                    id: drag.0,
                    before_id: Some(target_id),
                });
            });

        // Session Activity badges: running dot / awaiting ring / pending
        // count; a non-connected phase shows its state instead.
        match phase_label {
            Some(label) => {
                tab_view = tab_view.child(
                    div()
                        .text_size(ui_text(10.))
                        .text_color(theme.muted_foreground)
                        .child(label),
                );
            }
            None if matches!(tab.phase, TabPhase::Failed(_)) => {
                tab_view = tab_view.child(
                    div()
                        .text_size(ui_text(10.))
                        .text_color(theme.danger)
                        .child(t!("chat.tabError").into_owned()),
                );
            }
            // A pre-V2 bridge: parked, not retried (the tab's card says what
            // to do) — an error color, not the muted "retrying" labels.
            None if tab.phase == TabPhase::Unsupported => {
                tab_view = tab_view.child(
                    div()
                        .text_size(ui_text(10.))
                        .text_color(theme.danger)
                        .child(tab.phase.label()),
                );
            }
            None if tab.running => {
                tab_view = tab_view.child(
                    div()
                        .size(px(6.))
                        .flex_none()
                        .rounded_full()
                        .bg(theme.accent),
                );
            }
            None if tab.awaiting => {
                tab_view = tab_view.child(
                    div()
                        .size(px(6.))
                        .flex_none()
                        .rounded_full()
                        .border_1()
                        .border_color(theme.warning_foreground),
                );
            }
            // The session's foreground is idle while shells, subagents or
            // workflow runs keep going (V2): a hollow muted dot and the count.
            None if tab.background > 0 => {
                tab_view = tab_view.child(
                    div()
                        .id(("tab-background", tab.id))
                        .test_support()
                        .flex()
                        .items_center()
                        .gap_1()
                        .flex_none()
                        .child(
                            div()
                                .size(px(6.))
                                .flex_none()
                                .rounded_full()
                                .border_1()
                                .border_color(theme.muted_foreground),
                        )
                        .when(tab.background > 1, |this| {
                            this.child(
                                div()
                                    .text_size(ui_text(10.))
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{}", tab.background)),
                            )
                        }),
                );
            }
            None => {}
        }
        tab_view = tab_view.child(
            div()
                .id(("tab-title", tab.id))
                .test_support()
                .flex()
                .items_center()
                .min_w_0()
                // A long session name must not stretch its tab unboundedly:
                // the cap bounds the pair so the ellipsis engages (and
                // crowded strips share the slack — the tab itself min_w_0s).
                .max_w(px(240.))
                // The CLI composer-cap shape, on a tab: the project name
                // first (a same-titled session in another repo is the
                // misread this must prevent), then the session title —
                // which yields all the slack to the ellipsis. A root-only
                // fallback workspace ("/") paints no prefix.
                .when_some(
                    tab.workspace
                        .as_deref()
                        .filter(|w| !w.is_empty() && *w != "/")
                        .map(project_name),
                    |this, project| {
                        this.child(
                            div()
                                .flex_none()
                                .max_w(px(120.))
                                .truncate()
                                .text_color(theme.muted_foreground)
                                .child(project),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme.muted_foreground)
                                .child(" · "),
                        )
                    },
                )
                .child(div().min_w_0().truncate().child(title))
                .tooltip(move |window, cx| Tooltip::new(hover_label.clone()).build(window, cx)),
        );
        if tab.pending > 0 {
            tab_view = tab_view.child(
                div()
                    .text_size(ui_text(10.))
                    .text_color(theme.muted_foreground)
                    .child(format!("+{}", tab.pending)),
            );
        }

        // The tab's close control (closing a tab only drops that tab's
        // connection — the session keeps running on the bridge).
        let runtime2 = self.runtime.clone();
        let close_id = tab.id;
        tab_view = tab_view.child(
            Button::new(("tab-close", tab.id))
                .ghost()
                .xsmall()
                .icon(IconName::CircleX)
                .tooltip(t!("chat.closeTabHint"))
                .on_click(move |_, _, _| runtime2.send(UiCommand::CloseTab { id: close_id })),
        );

        // Right-click (the tab's context menu): the standard trio. The
        // disabled flags are read at render and captured fresh — the menu
        // builder runs per open, and every open follows a render.
        let menu_runtime = self.runtime.clone();
        let has_others = self.snap.tabs.iter().any(|t| t.id != tab.id);
        let has_right = self
            .snap
            .tabs
            .iter()
            .position(|t| t.id == tab.id)
            .is_some_and(|at| at + 1 < self.snap.tabs.len());
        let menu_id = tab.id;
        let with_menu = tab_view.context_menu(move |menu, _, _| {
            let mut m = menu;
            let (runtime, id) = (menu_runtime.clone(), menu_id);
            m = m.item(
                PopupMenuItem::new(t!("chat.closeTab").into_owned())
                    .on_click(move |_, _, _| runtime.send(UiCommand::CloseTab { id })),
            );
            let (runtime, id) = (menu_runtime.clone(), menu_id);
            m = m.item(
                PopupMenuItem::new("Close other tabs")
                    .disabled(!has_others)
                    .on_click(move |_, _, _| runtime.send(UiCommand::CloseOtherTabs { id })),
            );
            let (runtime, id) = (menu_runtime.clone(), menu_id);
            m = m.item(
                PopupMenuItem::new("Close tabs to the right")
                    .disabled(!has_right)
                    .on_click(move |_, _, _| runtime.send(UiCommand::CloseRightTabs { id })),
            );
            m
        });
        with_menu.into_any_element()
    }
    fn render_chat(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut column = div().flex().flex_col().flex_1().min_h_0().min_w_0();

        // A bridge too old for this client (a pre-V2 handshake): the tab is
        // parked, not retried — the card names the fix and offers the
        // re-handshake.
        if self
            .tab
            .as_ref()
            .is_some_and(|t| t.phase == TabPhase::Unsupported)
        {
            return self.render_bridge_too_old(cx);
        }

        // The load-earlier control (ChatView.tsx:1067): remaining count when
        // the bridge reported totalMessages, generic otherwise. The page
        // PREPENDS with the stored cursor passed back verbatim.
        if self.tab.as_ref().is_some_and(|t| t.has_more) {
            let runtime = self.runtime.clone();
            let loading = self.tab.as_ref().is_some_and(|t| t.loading_earlier);
            let remaining = self.tab.as_ref().and_then(|t| {
                t.total_messages
                    .map(|total| total.saturating_sub(self.rows.len() as u64))
            });
            let label = if loading {
                t!("chat.loadingEarlier").into_owned()
            } else {
                match remaining {
                    // The catalog carries the plural form only (the TS page
                    // uses the same key for every count).
                    Some(n) if n > 0 => fill(&t!("chat.loadEarlier"), &[("n", &n.to_string())]),
                    _ => t!("chat.loadEarlierGeneric").into_owned(),
                }
            };
            column = column.child(
                div().flex().justify_center().flex_none().py_2().child(
                    Button::new("load-earlier")
                        .secondary()
                        .small()
                        .label(label)
                        .disabled(loading)
                        .tooltip(t!("chat.loadEarlierHint"))
                        .on_click(move |_, _, _| runtime.send(UiCommand::LoadEarlier)),
                ),
            );
        }

        if self.rows.is_empty() && self.card.is_none() {
            let message = if self.snap.tabs.is_empty() {
                "No session open — pick one from the sidebar or start a new tab.".to_string()
            } else if self.tab.as_ref().is_some_and(|t| t.loading_session) {
                t!("chat.loadingSession").into_owned()
            } else if matches!(
                self.tab.as_ref().map(|t| &t.phase),
                Some(TabPhase::Reconnecting)
            ) {
                t!("chat.reconnecting").into_owned()
            } else if matches!(
                self.tab.as_ref().map(|t| &t.phase),
                Some(TabPhase::Failed(_))
            ) {
                "This tab failed — close it and open the session again.".to_string()
            } else if self
                .tab
                .as_ref()
                .and_then(|t| t.session_id.as_deref())
                .is_some()
            {
                "Empty session — say something below.".to_string()
            } else {
                "Waiting for a session to attach…".to_string()
            };
            column = column.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .id("chat-empty-state")
                            .test_support()
                            .text_color(theme.muted_foreground)
                            .text_size(ui_text(13.))
                            .child(message),
                    ),
            );
            return column.into_any_element();
        }

        let rows = self.rows.clone();
        let card = self.card.clone();
        let runtime = self.runtime.clone();
        let weak = cx.weak_entity();
        let running = self.tab.as_ref().is_some_and(|t| t.running);
        let copied = self.copied_row.clone();
        let weak_rows = weak.clone();
        let scroller = self.scroller.clone();
        let fade = theme.background;
        // The (user, agent) chat text sizes off the font ladder — the rows
        // read them at paint time so the segment's pick rescales everything.
        let chat_font = self.font_scale.chat_px();
        let thought_full = self.thought_full.clone();
        let tool_run_open = self.tool_run_open.clone();
        // Message-action context (requirements 0.1): latest-role targets and
        // the rewind gates. The loop leaves the LAST user/assistant row in
        // each slot — the wire's latest-only contract.
        let mut actions = RowActions {
            session_id: self.tab.as_ref().and_then(|t| t.session_id.clone()),
            rewind_cursor: self.tab.as_ref().and_then(|t| {
                t.rewind_cursor
                    .as_ref()
                    .map(|c| (c.cursor_id.clone(), c.message_id.clone()))
            }),
            editing: self.edit_row.as_ref().map(|(id, _, _)| id.clone()),
            ..RowActions::default()
        };
        let anchored_index = actions.rewind_cursor.as_ref().and_then(|(_, msg_id)| {
            self.rows
                .iter()
                .position(|r| r.id == *msg_id || r.mid.as_deref() == Some(msg_id.as_str()))
        });
        for (index, row) in self.rows.iter().enumerate() {
            match row.role {
                ChatRole::User => actions.last_user_id = Some(row.id.clone()),
                // Regenerate rides the latest assistant row only while it
                // comes AFTER the anchored user message: a turn that gave no
                // reply offers nothing on an older reply row.
                ChatRole::Assistant
                    if anchored_index.is_some_and(|user_index| index > user_index) =>
                {
                    actions.last_assistant_id = Some(row.id.clone());
                }
                ChatRole::Assistant => {}
            }
        }
        let edit_row = self.edit_row.clone();
        // Other sessions' pending asks ride the card render (req 2.16).
        let approval_queue = self.tab.as_ref().map(|t| t.approval_queue).unwrap_or(0);
        // ADR-0012 boundary chip: anchors at the reload's message count; a
        // stale index past the row count (history shrank underneath) is
        // clamped to ride after the last row instead of vanishing.
        let rewind_mark = self.tab.as_ref().and_then(|t| t.rewind_mark);
        let rewind_at = rewind_mark.map(|(_, at)| at.min(rows.len()));
        column
            .child(
                MessageScroller::new("chat", scroller, move |index, _window, cx| {
                    let is_last_row = index + 1 == rows.len();
                    let chip_kind = rewind_mark
                        .filter(|(_, at)| {
                            (*at).min(rows.len()) == index || (*at > index && is_last_row)
                        })
                        .map(|(kind, _)| kind);
                    let element = if let Some(row) = rows.get(index) {
                        // The inline edit-and-resend editor replaces the row.
                        if actions.editing.as_deref() == Some(row.id.as_str()) {
                            render_edit_row(row, &edit_row, &runtime, &weak_rows, cx)
                        } else {
                            render_row(
                                row,
                                is_last_row,
                                running,
                                copied.as_deref(),
                                &actions,
                                &runtime,
                                &weak_rows,
                                chat_font,
                                &thought_full,
                                &tool_run_open,
                                cx,
                            )
                        }
                    } else if let Some(card) = card.as_ref() {
                        // The trailing approval card row (inline in the stream —
                        // requirements §2). A boundary index AT the row count
                        // (nothing streamed yet) rides above the card.
                        if rewind_at == Some(index) {
                            let theme = cx.theme();
                            return div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .min_w_0()
                                .child(render_rewind_chip(
                                    rewind_mark.map(|(kind, _)| kind).unwrap_or(RewindKind::Edit),
                                    &theme,
                                ))
                                .child(render_approval_card(
                                    card, &runtime, &weak, approval_queue, cx,
                                ))
                                .into_any_element();
                        }
                        render_approval_card(card, &runtime, &weak, approval_queue, cx)
                    } else {
                        div().into_any_element()
                    };
                    match chip_kind {
                        // Above the boundary row…
                        Some(kind) if rewind_at == Some(index) => {
                            let theme = cx.theme();
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .min_w_0()
                                .child(render_rewind_chip(kind, &theme))
                                .child(element)
                                .into_any_element()
                        }
                        // …or below the last row when the boundary sits past
                        // the list end (nothing streamed yet).
                        Some(kind) => {
                            let theme = cx.theme();
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .min_w_0()
                                .child(element)
                                .child(render_rewind_chip(kind, &theme))
                                .into_any_element()
                        }
                        None => element,
                    }
                })
                .with_bottom_fade(fade)
                .with_list_style(gpui::StyleRefinement::default().px(px(12.)))
                .flex_1()
                .min_h_0()
                // min_w_0: a flex item's automatic minimum is its content's
                // min-content width — one unwrappable row (long code line)
                // otherwise floors the WHOLE chat area and shrinking the
                // window just pushes it off-screen instead of reflowing.
                .min_w_0(),
            )
            .into_any_element()
    }

    fn render_composer(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        // flex_none: the message list shrinks, never the composer — the
        // input stays visible whatever the stream above is doing.
        // min_w_0: the column may be narrower than its widest row.
        let mut column = div().flex().flex_col().gap_1().flex_none().min_w_0();
        // The pending queue, one row per draft (ChatView's pending bubbles):
        // semi-transparent, text + image count, with the three affordances —
        // Send now (hidden while replaying/disconnected), Edit (back into
        // the composer), and discard.
        if let Some(t) = self.tab.as_ref() {
            // TS ChatView:932 — Send now needs connState "open" AND the
            // replay finished; the phase flips Connected before load_session
            // runs, so loading_session alone would leave a dead button up
            // through the whole replay (force_send refuses while loading).
            let connected = matches!(t.phase, TabPhase::Connected) && !t.loading_session;
            for (index, draft) in t.pending.iter().enumerate() {
                let runtime = self.runtime.clone();
                let mut row = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(theme.secondary)
                    .opacity(0.85);
                row = row.child(
                    div()
                        .flex_none()
                        .text_size(ui_text(10.))
                        .text_color(theme.muted_foreground)
                        .child(t!("chat.pending").into_owned()),
                );
                row = row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(ui_text(13.))
                        .text_color(theme.foreground)
                        .child(if draft.text.is_empty() {
                            "(images only)".to_string()
                        } else {
                            crate::held_queue_dialog::one_line(&draft.text)
                        }),
                );
                if draft.images > 0 {
                    row = row.child(
                        div()
                            .flex_none()
                            .text_size(ui_text(10.))
                            .text_color(theme.muted_foreground)
                            .child(format!("{} img", draft.images)),
                    );
                }
                if connected {
                    row = row.child(
                        Button::new(("pending-send", index))
                            .ghost()
                            .xsmall()
                            .label(t!("chat.sendNow").into_owned())
                            .tooltip(t!("chat.sendNowHint"))
                            .on_click(move |_, _, _| {
                                runtime.send(UiCommand::ForceSendPendingAt { index })
                            }),
                    );
                }
                let runtime = self.runtime.clone();
                row = row.child(
                    Button::new(("pending-edit", index))
                        .ghost()
                        .xsmall()
                        .label(t!("chat.editPending").into_owned())
                        .tooltip(t!("chat.editPendingHint"))
                        .on_click(move |_, _, _| runtime.send(UiCommand::EditPending { index })),
                );
                let runtime = self.runtime.clone();
                row = row.child(
                    Button::new(("pending-discard", index))
                        .ghost()
                        .xsmall()
                        .icon(IconName::CircleX)
                        .tooltip(t!("chat.discard"))
                        .on_click(move |_, _, _| runtime.send(UiCommand::DiscardPending { index })),
                );
                column = column.child(row);
            }
            // Upstream's prompt queue (ACP V2 `_zcode/queue_changed`), one row
            // per item AFTER the outbox's. When auto-drain is paused with items
            // waiting, show the pause reason and a Resume control above them;
            // when active, offer a compact Pause control in the footer hint.
            let queue_meta = &t.server_queue_meta;
            if !queue_meta.auto_drain && !t.server_queue.is_empty() {
                let resume_runtime = self.runtime.clone();
                let reason =
                    crate::held_queue_dialog::paused_reason_label(queue_meta.pause_reason.as_deref());
                column = column.child(
                    div()
                        .id("server-queue-paused-row")
                        .test_support()
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .child(
                            Icon::new(IconName::Square)
                                .size_3()
                                .text_color(crate::ui_tokens::warning_text()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(ui_text(10.))
                                .text_color(theme.muted_foreground)
                                .child(reason),
                        )
                        .child(
                            Button::new("server-queue-resume-btn")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Play)
                                .label(t!("chat.queueResume").into_owned())
                                .disabled(!connected)
                                .on_click(move |_, _, _| {
                                    resume_runtime.send(UiCommand::QueueSetAutoDrain {
                                        auto_drain: true,
                                    });
                                }),
                        ),
                );
            }
            let total_server = t.server_queue.len();
            for (index, item) in t.server_queue.iter().enumerate() {
                let runtime = self.runtime.clone();
                let queue_item_id = item.queue_item_id.clone();
                let compact = item.kind.as_deref() == Some("compact");
                let leaving = !item.at_rest();
                let editing_here = t
                    .queue_editing
                    .as_ref()
                    .is_some_and(|e| e.queue_item_id == item.queue_item_id);
                let locked_elsewhere = item.edit_locked && !editing_here;
                let status = if !queue_meta.auto_drain {
                    t!("chat.queuePausedShort").into_owned()
                } else if leaving {
                    t!("chat.queueSending").into_owned()
                } else {
                    t!("chat.queueWaiting").into_owned()
                };
                let tag = format!("#{} · {}", index + 1, status);
                let label = crate::held_queue_dialog::queue_item_label(item);
                let mut row = div()
                    .id(SharedString::from(format!("server-queue-row-{index}")))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(theme.secondary)
                    .opacity(0.85);
                row = row
                    .child(
                        div()
                            .flex_none()
                            .text_size(ui_text(10.))
                            .text_color(theme.muted_foreground)
                            .child(tag),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(ui_text(13.))
                            .text_color(theme.foreground)
                            .child(label),
                    );
                if item.attachments_count > 0 {
                    row = row.child(
                        div()
                            .flex_none()
                            .text_size(ui_text(10.))
                            .text_color(theme.muted_foreground)
                            .child(format!("{} img", item.attachments_count)),
                    );
                }
                if editing_here {
                    row = row.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .flex_none()
                            .text_size(ui_text(10.))
                            .text_color(theme.muted_foreground)
                            .child(Icon::new(KitIconName::Pencil).size_3())
                            .child(t!("chat.queueEditingBelow").into_owned()),
                    );
                } else if locked_elsewhere {
                    row = row.child(
                        div()
                            .flex_none()
                            .text_size(ui_text(10.))
                            .text_color(theme.muted_foreground)
                            .child(t!("chat.queueLockedElsewhere").into_owned()),
                    );
                    if connected {
                        let unlock_runtime = runtime.clone();
                        let id = queue_item_id.clone();
                        row = row.child(
                            Button::new(("server-queue-unlock", index))
                                .ghost()
                                .xsmall()
                                .label(t!("chat.queueUnlock").into_owned())
                                .on_click(move |_, _, _| {
                                    unlock_runtime.send(UiCommand::QueueReleaseEdit {
                                        queue_item_id: id.clone(),
                                    })
                                }),
                        );
                    }
                } else if connected && !leaving {
                    if queue_meta.can_send_now {
                        let send_runtime = runtime.clone();
                        let id = queue_item_id.clone();
                        row = row.child(
                            Button::new(("server-queue-send", index))
                                .ghost()
                                .xsmall()
                                .label(t!("chat.sendNow").into_owned())
                                .tooltip(t!("chat.sendNowHint"))
                                .on_click(move |_, _, _| {
                                    send_runtime.send(UiCommand::QueueSendNow {
                                        queue_item_id: id.clone(),
                                    })
                                }),
                        );
                    }
                    if item.is_editable() && queue_meta.can_edit && !compact {
                        let edit_runtime = runtime.clone();
                        let id = queue_item_id.clone();
                        row = row.child(
                            Button::new(("server-queue-edit", index))
                                .ghost()
                                .xsmall()
                                .label(t!("chat.editPending").into_owned())
                                .tooltip(t!("chat.editQueued"))
                                .on_click(move |_, _, _| {
                                    edit_runtime.send(UiCommand::QueueEdit {
                                        queue_item_id: id.clone(),
                                    })
                                }),
                        );
                    }
                    if queue_meta.can_edit {
                        let up_runtime = runtime.clone();
                        let up_id = queue_item_id.clone();
                        row = row.child(
                            Button::new(("server-queue-up", index))
                                .ghost()
                                .xsmall()
                                .icon(IconName::ArrowUp)
                                .disabled(index == 0)
                                .tooltip(t!("chat.queueMoveUp"))
                                .on_click(move |_, _, _| {
                                    up_runtime.send(UiCommand::QueueReorder {
                                        queue_item_id: up_id.clone(),
                                        direction: -1,
                                    })
                                }),
                        );
                        let down_runtime = runtime.clone();
                        let down_id = queue_item_id.clone();
                        row = row.child(
                            Button::new(("server-queue-down", index))
                                .ghost()
                                .xsmall()
                                .icon(IconName::ArrowDown)
                                .disabled(index + 1 >= total_server)
                                .tooltip(t!("chat.queueMoveDown"))
                                .on_click(move |_, _, _| {
                                    down_runtime.send(UiCommand::QueueReorder {
                                        queue_item_id: down_id.clone(),
                                        direction: 1,
                                    })
                                }),
                        );
                        let id = queue_item_id;
                        row = row.child(
                            Button::new(("server-queue-discard", index))
                                .ghost()
                                .xsmall()
                                .icon(IconName::CircleX)
                                .tooltip(t!("chat.discard"))
                                .on_click(move |_, _, _| {
                                    runtime.send(UiCommand::QueueDiscard {
                                        queue_item_id: id.clone(),
                                    })
                                }),
                        );
                    }
                }
                column = column.child(row);
            }
            // Prompts of ours still on the wire behind the running turn: a
            // row each, with no controls — nothing can be done to them until
            // the bridge's answer queues them or starts their turn.
            for (index, draft) in t.sending.iter().enumerate() {
                let row = div()
                    .id(SharedString::from(format!("sending-row-{index}")))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(theme.secondary)
                    .opacity(0.85)
                    .child(
                        div()
                            .flex_none()
                            .text_size(ui_text(10.))
                            .text_color(theme.muted_foreground)
                            .child(t!("chat.queueSending").into_owned()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(ui_text(13.))
                            .text_color(theme.foreground)
                            .child(if draft.text.is_empty() {
                                "(images only)".to_string()
                            } else {
                                crate::held_queue_dialog::one_line(&draft.text)
                            }),
                    );
                column = column.child(row);
            }
            if !t.pending.is_empty() || !t.server_queue.is_empty() || !t.sending.is_empty() {
                let mut hint_row = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(ui_text(10.))
                            .text_color(theme.muted_foreground)
                            .child(t!("chat.queuedHint").into_owned()),
                    );
                if connected && queue_meta.auto_drain && !t.server_queue.is_empty() {
                    let pause_runtime = self.runtime.clone();
                    hint_row = hint_row.child(
                        Button::new("server-queue-pause-btn")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Square)
                            .label(t!("chat.queuePausedShort").into_owned())
                            .tooltip(t!("panel.queueAutoDrain"))
                            .on_click(move |_, _, _| {
                                pause_runtime
                                    .send(UiCommand::QueueSetAutoDrain { auto_drain: false });
                            }),
                    );
                }
                column = column.child(hint_row);
            }
            if let Some(editing) = t
                .queue_editing
                .as_ref()
                .filter(|e| e.phase != crate::runtime::QueueEditPhase::Locking)
            {
                let cancel_runtime = self.runtime.clone();
                let banner_text = if editing.target_gone {
                    t!("chat.queueEditTargetGone").into_owned()
                } else {
                    t!("chat.queueEditingQueued").into_owned()
                };
                column = column.child(
                    div()
                        .id("queue-edit-banner")
                        .test_support()
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .child(
                            Icon::new(KitIconName::Pencil)
                                .size_3()
                                .text_color(theme.accent),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(ui_text(12.))
                                .text_color(theme.foreground)
                                .child(banner_text),
                        )
                        .child(
                            Button::new("queue-edit-cancel-btn")
                                .ghost()
                                .xsmall()
                                .label(t!("common.cancel").into_owned())
                                .on_click(move |_, _, _| {
                                    cancel_runtime.send(UiCommand::QueueCancelEdit);
                                }),
                        ),
                );
            }
        }
        if let Some(notice) = &self.notice {
            // Click-to-dismiss: the notice used to clear only on the next
            // send, which pinned error/bell notices over a quiet composer
            // with no way out. The bell notice also self-expires (see
            // `terminal_bell`); this row covers every other producer.
            let wb = cx.entity();
            column = column.child(
                div()
                    .id("composer-notice")
                    .text_size(ui_text(12.))
                    .text_color(theme.danger)
                    .child(notice.clone())
                    .on_click(move |_, _, cx| {
                        wb.update(cx, |this, cx| {
                            this.notice = None;
                            cx.notify();
                        });
                    }),
            );
        }
        // Staged thumbnails (ChatView's strip): raster + remove button.
        if !self.staged.is_empty() {
            let wb = cx.entity();
            let mut strip = div().flex().items_center().gap_2();
            for (index, staged) in self.staged.iter().enumerate() {
                let wb = wb.clone();
                let thumb = match &staged.render {
                    Some(src) => img(src.clone())
                        .size_16()
                        .flex_none()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border)
                        .object_fit(gpui::ObjectFit::Cover)
                        .into_any_element(),
                    None => div()
                        .size_16()
                        .flex_none()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(ui_text(10.))
                        .text_color(theme.muted_foreground)
                        .child("svg")
                        .into_any_element(),
                };
                strip = strip.child(
                    div().relative().flex_none().child(thumb).child(
                        div().absolute().top_0().right_0().child(
                            Button::new(("remove-attachment", index))
                                .ghost()
                                .xsmall()
                                .icon(IconName::CircleX)
                                .tooltip(t!("chat.removeAttachment"))
                                .on_click(move |_, _, cx| {
                                    wb.update(cx, |this, cx| this.remove_staged(index, cx));
                                }),
                        ),
                    ),
                );
            }
            let count = self.staged.len();
            strip = strip.child(
                div()
                    .text_size(ui_text(10.))
                    .text_color(theme.muted_foreground)
                    .child(format!("{count}/{MAX_IMAGES}")),
            );
            column = column.child(strip);
        }
        // The "/" completion menu (K1): mounted through the deferred layer
        // anchored to the textarea's top-left, growing upward (mobile's
        // above-composer listbox). Input-bounds lag one frame — acceptable:
        // the composer does not move while typing.
        if let Some(menu) = self.slash_menu(cx).filter(|m| m.open) {
            let anchor = self.composer.read(cx).input_bounds().origin;
            column = column.child(
                deferred(
                    anchored()
                        .anchor(Anchor::BottomLeft)
                        .position(anchor)
                        .child(render_slash_menu(&menu, &cx.entity().downgrade(), &theme)),
                )
                .with_priority(1),
            );
        }
        // The clip zeroes the row's min-content contribution: without it the
        // textarea's intrinsic width floors the composer, the composer floors
        // the chat panel, and a shrunken window leaves the chat at its old
        // width running past the right edge (2026-10-21). The buttons keep
        // their size; the textarea narrows and scrolls internally.
        let mut controls = div().flex().items_end().gap_2().min_w_0().overflow_hidden();
        // The gallery pick (ChatView's ImagePlus): native file dialog.
        let wb = cx.entity();
        controls = controls.child(
            Button::new("attach")
                .ghost()
                .small()
                .icon(KitIconName::ImagePlus)
                .tooltip(t!("chat.attachHint"))
                .on_click({
                    let wb = wb.clone();
                    move |_, _window, cx| {
                        // Fn closures may fire repeatedly; hand the async
                        // task its own clone.
                        let wb = wb.clone();
                        let rx = cx.prompt_for_paths(PathPromptOptions {
                            files: true,
                            directories: false,
                            multiple: true,
                            prompt: Some(t!("chat.chooseImages").into_owned().into()),
                        });
                        cx.spawn(async move |cx| {
                            let Ok(Ok(Some(paths))) = rx.await else {
                                return;
                            };
                            let load = cx
                                .background_executor()
                                .spawn(async move { read_image_files(paths) });
                            let inputs = load.await;
                            let _ = cx.update_entity(&wb, |wb, cx| wb.stage_inputs(inputs, cx));
                        })
                        .detach();
                    }
                }),
        );
        // Auto-grow (1..=4 visual rows via TextareaState::auto_grow):
        // tracks both soft-wrapped lines and explicit newlines, then scrolls
        // internally once the draft exceeds 4 rows.
        controls = controls.child(
            Textarea::new(&self.composer)
                .min_h(px(36.))
                .flex_1()
                // min_w_0: the area's intrinsic width otherwise floors the
                // controls row (and with it the composer) in a narrow chat.
                .min_w_0()
                // Desktop paste: clipboard rasters and copied files ride
                // the same pipeline as picks (ChatView onPaste).
                .on_paste({
                    let wb = cx.entity();
                    move |item: &ClipboardItem, _window, cx| {
                        paste_inputs(item)
                            .map(|inputs| {
                                wb.update(cx, |wb, cx| wb.stage_inputs(inputs, cx));
                            })
                            .is_some()
                    }
                }),
        );
        // Background work still going (V2) — subagents included — shows its
        // count whether or not the foreground turn is running: the count
        // leads to the background page. Spelled out, not a bare number: the
        // status bar's segment sums every tab, so this is the one count that
        // names its own session.
        if let Some(count) = self
            .tab
            .as_ref()
            .map(|t| t.background.iter().filter(|task| task.is_live()).count())
            .filter(|&count| count > 0)
        {
            let wb = cx.entity();
            controls = controls.child(
                Button::new("composer-background")
                    .ghost()
                    .small()
                    .icon(KitIconName::Terminal)
                    .label(crate::i18n::fill(
                        &t!("chat.activityBackgroundCount"),
                        &[("count", &count.to_string())],
                    ))
                    .on_click(move |_, _, cx| {
                        wb.update(cx, |this, cx| this.open_background_panel(cx));
                    }),
            );
        }
        if self.tab.as_ref().is_some_and(|t| t.running) {
            let runtime = self.runtime.clone();
            controls = controls.child(
                Button::new("stop")
                    .secondary()
                    .small()
                    .icon(IconName::Square)
                    .tooltip(t!("chat.cancelTurn"))
                    .on_click(move |_, _, _| runtime.send(UiCommand::CancelTurn)),
            );
        }
        // (One-tap compact removed 2026-11-19: the composer's "/compact"
        // slash command covers it — the button added nothing.)
        let runtime = self.runtime.clone();
        let composer = self.composer.clone();
        let wb = cx.entity();
        let can_send = !self.staged.is_empty() || !self.composer.read(cx).value().trim().is_empty();
        controls = controls.child(
            Button::new("send")
                .primary()
                .small()
                .label(t!("chat.send").into_owned())
                .disabled(!can_send)
                .tooltip(t!("chat.enterQueues"))
                .on_click(move |_, window, cx| {
                    let text = composer.read(cx).value().to_string();
                    let Some((text, images)) = wb.read(cx).outgoing_prompt(&text) else {
                        return;
                    };
                    composer.update(cx, |state, cx| state.set_value("", window, cx));
                    wb.update(cx, |this, cx| {
                        this.staged.clear();
                        this.notice = None;
                        cx.notify();
                    });
                    runtime.send(UiCommand::SendPrompt { text, images });
                }),
        );
        column = column.child(controls);
        // The composer's footer line (batch T): the session's readouts on the
        // left (E1 — ChatScreen's header line `context 17.5%/1.0M` plus the
        // absolute pair, bare cache percent, `tok/s`, and the last turn's
        // tokens · wall time), and the config chips tucked into the SAME
        // row's right end — one line for both beats a dedicated chips row
        // (the TUI keeps its switchers at the input; a separate strip above
        // the textarea cost vertical space for a glance-level affordance).
        // The full-width pickers stay in the session panel.
        {
            let tab = self.tab.as_ref();
            let usage = tab.and_then(|t| t.usage).filter(|u| u.size > 0);
            let has_stats = usage.is_some()
                || tab.is_some_and(|t| {
                    t.cache_hit.is_some() || t.turn_stats.is_some() || t.live_tps.is_some()
                });
            let connected_tab = tab.filter(|t| matches!(t.phase, TabPhase::Connected));
            let chip_opts: &[protocol::acp::ConfigOption] = connected_tab
                .map(|t| t.config_options.as_slice())
                .filter(|opts| !opts.is_empty())
                .unwrap_or(&[]);
            let show_followup_chip = connected_tab.is_some();
            if has_stats || !chip_opts.is_empty() || show_followup_chip {
                // Left group first: the readouts clip (never wrap — the
                // whole point of the shared line is saving the vertical
                // space) when a narrow composer cannot hold everything.
                let mut stats = div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_w_0()
                    .overflow_hidden()
                    .text_size(ui_text(12.))
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground);
                if let Some(usage) = usage {
                    stats = stats.child(
                        div()
                            .id("stat-context")
                            .flex_none()
                            // The enriched variant (TUI's `fmtContext` head
                            // plus the absolute pair) — `fmt_context` itself
                            // already embeds the denominator, so composing
                            // would print the window size twice.
                            .child(format!(
                                "ctx {:.1}% · {}/{}",
                                context_pct(usage.used, usage.size),
                                fmt_tokens(usage.used),
                                fmt_tokens(usage.size)
                            ))
                            .test_support(),
                    );
                }
                if let Some(hit) = tab.and_then(|t| t.cache_hit) {
                    stats = stats.child(
                        div()
                            .id("stat-cache")
                            .flex_none()
                            .child(format!("cache {hit}%"))
                            .test_support(),
                    );
                }
                // The rate of the turn under way, once the bridge has one
                // (bridge ADR-0037, 2026-12-11), stands in for the last
                // turn's; the last turn's token count and duration stay
                // until this one ends.
                let shown_tps = tab
                    .and_then(|t| t.live_tps)
                    .or_else(|| tab.and_then(|t| t.turn_stats).map(|turn| turn.tps));
                if let Some(tps) = shown_tps {
                    stats = stats.child(
                        div()
                            .id("stat-tps")
                            .flex_none()
                            .child(format!("{tps} tok/s"))
                            .test_support(),
                    );
                }
                if let Some(turn) = tab.and_then(|t| t.turn_stats) {
                    stats = stats.child(
                        div()
                            .id("stat-turn")
                            .flex_none()
                            .child(format!(
                                "{} tok · {:.1}s",
                                fmt_tokens(turn.output_tokens),
                                turn.seconds
                            ))
                            .test_support(),
                    );
                }
                let mut chips = div()
                    .id("composer-chips")
                    .test_support()
                    .ml_auto()
                    .flex()
                    .items_center()
                    .gap_2()
                    .children(
                        chip_opts
                            .iter()
                            .map(|opt| self.render_config_chip(opt, cx))
                            .collect::<Vec<_>>(),
                    );
                if let Some(t) = connected_tab {
                    let meta = &t.server_queue_meta;
                    let next_guide = !meta.followup_guide;
                    let followup_label = if meta.followup_guide {
                        t!("panel.followupGuide").into_owned()
                    } else {
                        t!("panel.followupQueue").into_owned()
                    };
                    let runtime = self.runtime.clone();
                    chips = chips.child(
                        Button::new("composer-chip-followup")
                            .ghost()
                            .xsmall()
                            .label(followup_label)
                            .disabled(!meta.can_set_followup_mode)
                            .tooltip(t!("panel.followupHint"))
                            .on_click(move |_, _, _| {
                                runtime.send(UiCommand::QueueSetFollowupMode {
                                    guide: next_guide,
                                });
                            }),
                    );
                }
                let row = div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_w_0()
                    .child(stats)
                    .child(chips);
                column = column.child(row);
            }
        }

        let mut composer = div()
            .id("composer")
            .test_support()
            .flex_none()
            // min_w_0 + clip: without them the composer's content floor
            // (chips, buttons) became the chat column's floor — a window
            // shrink pushed the whole composer past the right edge instead
            // of narrowing it.
            .min_w_0()
            .overflow_hidden()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .p_3()
            .child(column);
        // Context progress hairline (ChatScreen's header-bottom gauge,
        // riding the composer's top edge now): clamped at 100%, inside the
        // composer's own bounds so no sibling can overpaint it.
        if let Some(usage) = self
            .tab
            .as_ref()
            .and_then(|t| t.usage)
            .filter(|u| u.size > 0)
        {
            let pct = (((usage.used as f32 / usage.size as f32) * 100.0).min(100.0) / 100.0) as f32;
            composer = composer.relative().child(
                div()
                    .id("context-progress")
                    .absolute()
                    .top_0()
                    .left_0()
                    .h(px(2.))
                    .w(relative(pct))
                    .bg(theme.accent)
                    .test_support(),
            );
        }
        composer.into_any_element()
    }
}

fn new_row(msg: &ChatMessage, cx: &mut Context<Workbench>) -> RowModel {
    let mut parts = Vec::with_capacity(msg.parts.len());
    for part in &msg.parts {
        parts.push(new_part_view(part, msg.role, cx));
    }
    RowModel {
        id: msg.id.clone(),
        role: msg.role,
        collapsed: msg.collapsed.unwrap_or(false),
        parts,
        mid: msg.mid.clone(),
        file_changes: msg.file_changes.clone(),
        turn_ref: msg.turn_ref.clone(),
    }
}

// ---------------------------------------------------------------------------
// Attachment helpers
// ---------------------------------------------------------------------------

/// Decodes a draft into the raster gpui renders (thumbnails, echo parts).
/// SVG keeps no raster — the pipeline passes those through untouched and
/// gpui cannot rasterize vector bytes, so callers fall back to a chip.
fn render_image_of(draft: &AttachmentDraft) -> Option<Arc<gpui::Image>> {
    let format = ImageFormat::from_mime_type(&draft.mime_type)?;
    if format == ImageFormat::Svg {
        return None;
    }
    let bytes = decode_attachment_bytes(draft)?;
    Some(Arc::new(gpui::Image::from_bytes(format, bytes)))
}

// -- "/" completion pure units (batch K, ChatView.tsx:576-635) --------------

/// The whitespace-delimited word around the caret (byte range), ChatView's
/// token scan: scan back/forward while the neighboring char is not
/// whitespace. A caret resting exactly on a following word's start edge
/// counts as no word (`tokenStart === caret && tokenEnd > caret` → "").
fn word_token_range(value: &str, caret: usize) -> Option<(usize, usize)> {
    let bytes = value.as_bytes();
    let caret = caret.min(bytes.len());
    // Snap the caret onto a char boundary (defensive; cursor() is a byte
    // offset but a malformed selection could park mid-char).
    let mut caret = caret;
    while caret > 0 && !value.is_char_boundary(caret) {
        caret -= 1;
    }
    let is_ws = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c');
    let mut start = caret;
    while start > 0 && !is_ws(bytes[start - 1]) {
        start -= 1;
        while start > 0 && !value.is_char_boundary(start) {
            start -= 1;
        }
    }
    let mut end = caret;
    while end < bytes.len() && !is_ws(bytes[end]) {
        end += 1;
        while end < bytes.len() && !value.is_char_boundary(end) {
            end += 1;
        }
    }
    if start == caret && end > caret {
        return None; // the caret sits on the NEXT word's start edge
    }
    Some((start, end))
}

/// [`word_token_range`] gated on a "/" prefix — the command token.
fn slash_token_range(value: &str, caret: usize) -> Option<(usize, usize)> {
    let (start, end) = word_token_range(value, caret)?;
    if value[start..].starts_with('/') {
        Some((start, end))
    } else {
        None
    }
}

/// Bridge-ordered prefix matches (TS `matches`): the query is the token
/// after "/", lowercased; skill commands ride a "$" grouping prefix that is
/// stripped on BOTH sides so "/td" matches "$tdd" and "/$tdd" does too.
fn slash_matches(
    token: &str,
    commands: &[protocol::acp::SlashCommand],
) -> Vec<protocol::acp::SlashCommand> {
    let q = strip_dollar(&token[1..]).to_lowercase();
    commands
        .iter()
        .filter(|c| strip_dollar(&c.name.to_lowercase()).starts_with(&q))
        .cloned()
        .collect()
}

/// Skill commands ride a "$" grouping prefix ("/$tdd" on the wire); the
/// completion query strips it on BOTH sides so "/td" matches "$tdd".
fn strip_dollar(s: &str) -> &str {
    s.strip_prefix('$').unwrap_or(s)
}

/// The @-mention token under the caret (req 0.7): the same whitespace word
/// scan as the slash token, "@"-prefixed — "/" inside the word is a path
/// segment, not a boundary, so "@/src/rea" is one token.
fn mention_token_range(value: &str, caret: usize) -> Option<(usize, usize)> {
    let (start, end) = word_token_range(value, caret)?;
    if value[start..].starts_with('@') {
        Some((start, end))
    } else {
        None
    }
}

/// Splits a mention token (`@src/rea`, `@/src/rea`, `@.env`) into its
/// session-root-relative directory and trailing segment.
fn mention_dir_and_seg(token: &str) -> (String, String) {
    let body = token.strip_prefix('@').unwrap_or(token).trim_start_matches('/');
    match body.rfind('/') {
        Some(ix) => (body[..ix].to_string(), body[ix + 1..].to_string()),
        None => (String::new(), body.to_string()),
    }
}

/// The directory part of a mention token: `@src/rea` → `src`, `@` → `""`.
fn mention_dir_of(token: &str) -> String {
    mention_dir_and_seg(token).0
}

/// The mention entries for a token (req 0.7): the token's directory's
/// listing, filtered by the last segment (case-insensitive), dirs first —
/// the server already sorts dirs-first in byte order, the filter keeps
/// that order. Includes hidden/dot files (sorted after normal files unless
/// the query starts with `.`) and ignored directories returned by `/fs/list`.
/// Directories insert with a trailing "/" so the next keystroke drills in.
fn mention_items(
    token: &str,
    listings: &std::collections::HashMap<String, protocol::hub::FsListing>,
) -> Vec<CompleteItem> {
    let (dir, seg) = mention_dir_and_seg(token);
    let seg_lower = seg.to_lowercase();
    let Some(listing) = listings.get(&dir) else {
        return Vec::new();
    };
    let slash_dir = if dir.is_empty() {
        String::new()
    } else {
        format!("{}/", dir.trim_end_matches('/'))
    };
    let mut visible = Vec::new();
    let mut hidden = Vec::new();
    for e in &listing.entries {
        let is_dot = e.name.starts_with('.');
        let name_lower = e.name.to_lowercase();
        let matches = if seg_lower.is_empty() {
            true
        } else if seg_lower.starts_with('.') {
            name_lower.starts_with(&seg_lower)
        } else {
            name_lower.starts_with(&seg_lower)
                || (is_dot && name_lower[1..].starts_with(&seg_lower))
        };
        if !matches {
            continue;
        }
        let dir_entry = e.kind == protocol::hub::FsEntryKind::Dir;
        let insert = if dir_entry {
            format!("@{slash_dir}{}/", e.name)
        } else {
            format!("@{slash_dir}{} ", e.name)
        };
        let item = CompleteItem {
            label: e.name.clone(),
            insert,
            desc: None,
            dir: dir_entry,
        };
        if is_dot && !seg_lower.starts_with('.') {
            hidden.push(item);
        } else {
            visible.push(item);
        }
    }
    visible.extend(hidden);
    visible
}

/// lsp-style (line, character) of a byte offset — parks the caret after a
/// committed command (the TS `setSelectionRange` park; `set_value` resets a
/// multi-line selection to 0..0, so the park must follow it).
fn caret_position_of(text: &str, byte_offset: usize) -> (u32, u32) {
    let mut line = 0u32;
    let mut character = 0u32;
    for (i, ch) in text.char_indices() {
        if i >= byte_offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            character = 0;
        } else {
            character += 1;
        }
    }
    (line, character)
}

/// Reads dropped/picked files off the main thread, keeping only images
/// (TS `!f.type.startsWith("image/") continue`) — the mime comes from the
/// bytes when the extension says nothing.
fn read_image_files(paths: Vec<std::path::PathBuf>) -> Vec<StageInput> {
    paths
        .into_iter()
        .filter_map(|path| {
            let bytes = std::fs::read(&path).ok()?;
            let mime = sniff_mime(&bytes)?.to_string();
            Some(StageInput { bytes, mime })
        })
        .collect()
}

/// A drop's split (the TS app bounces non-images; the desktop keeps them as
/// references): files that decode stage as image attachments, while a
/// non-image file or a directory becomes its path, appended to the composer
/// text so the prompt can point the agent at it — the drop always lands.
fn read_dropped_paths(paths: Vec<std::path::PathBuf>) -> (Vec<StageInput>, Option<String>) {
    let mut inputs = Vec::new();
    let mut refs = Vec::new();
    for path in paths {
        if path.is_dir() {
            refs.push(quoted_drop_path(&path));
            continue;
        }
        match std::fs::read(&path)
            .ok()
            .and_then(|bytes| sniff_mime(&bytes).map(|mime| (bytes, mime)))
        {
            Some((bytes, mime)) => inputs.push(StageInput {
                bytes,
                mime: mime.to_string(),
            }),
            None => refs.push(quoted_drop_path(&path)),
        }
    }
    let tail = (!refs.is_empty()).then(|| refs.join(" "));
    (inputs, tail)
}

/// Formats a session-relative file or directory path for composer insertion
/// (drag-drop from Session Files or FileViewer insert). Normal paths use the
/// `@path ` mention form; whitespace-carrying paths quote so tokens don't split.
fn format_session_file_reference(path: &str, is_dir: bool) -> String {
    let trimmed = path.trim_start_matches('/');
    let rel = if is_dir {
        format!("{}/", trimmed.trim_end_matches('/'))
    } else {
        trimmed.to_string()
    };
    if rel.chars().any(char::is_whitespace) {
        format!("{rel:?} ")
    } else {
        format!("@{rel} ")
    }
}

/// The drop reference form: the absolute path verbatim, debug-quoted only
/// when it carries whitespace (a bare space would split the reference).
fn quoted_drop_path(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    if text.chars().any(char::is_whitespace) {
        format!("{text:?}")
    } else {
        text
    }
}

#[cfg(test)]
mod drop_ref_tests {
    use super::read_dropped_paths;

    /// A dropped plain file, a directory, and an unreadable path never
    /// bounce: each lands in the composer tail as a path reference
    /// (whitespace-carrying paths quoted), and nothing stages as an image.
    #[test]
    fn non_images_and_directories_become_path_references() {
        let dir = std::env::temp_dir().join(format!("zcode-drop-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("notes.txt"), b"plain text").unwrap();
        std::fs::write(dir.join("with space.md"), b"markdown").unwrap();

        let (inputs, tail) = read_dropped_paths(vec![
            dir.join("notes.txt"),
            dir.join("nested"),
            dir.join("with space.md"),
            dir.join("missing.bin"),
        ]);
        assert!(inputs.is_empty(), "nothing here decodes as an image");
        let tail = tail.expect("the non-images land as references");
        assert!(tail.contains("notes.txt"), "tail: {tail}");
        assert!(tail.contains("nested"), "tail: {tail}");
        assert!(
            tail.contains("missing.bin"),
            "an unreadable file still references: {tail}"
        );
        assert!(
            tail.contains(&format!(
                "{:?}",
                dir.join("with space.md").display().to_string()
            )),
            "a whitespace path stays one quoted reference: {tail}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod mention_and_file_drop_tests {
    use super::{format_session_file_reference, mention_dir_and_seg, mention_items};
    use protocol::hub::{FsEntry, FsEntryKind, FsListing};
    use std::collections::HashMap;

    fn entry(name: &str, kind: FsEntryKind) -> FsEntry {
        FsEntry {
            name: name.to_string(),
            kind,
            size: 10,
            mtime: Some(1),
        }
    }

    #[test]
    fn mention_dir_and_seg_splits_root_hidden_and_subdirectories() {
        assert_eq!(mention_dir_and_seg("@"), (String::new(), String::new()));
        assert_eq!(mention_dir_and_seg("@/"), (String::new(), String::new()));
        assert_eq!(mention_dir_and_seg("@.env"), (String::new(), ".env".to_string()));
        assert_eq!(
            mention_dir_and_seg("@src/rea"),
            ("src".to_string(), "rea".to_string())
        );
        assert_eq!(
            mention_dir_and_seg("@/src/rea"),
            ("src".to_string(), "rea".to_string())
        );
        assert_eq!(
            mention_dir_and_seg("@.zcode/docs/"),
            (".zcode/docs".to_string(), String::new())
        );
    }

    #[test]
    fn mention_items_include_hidden_ignored_and_subdirectories() {
        let mut listings = HashMap::new();
        listings.insert(
            String::new(),
            FsListing {
                root: "/repo".to_string(),
                entries: vec![
                    entry(".zcode", FsEntryKind::Dir),
                    entry("node_modules", FsEntryKind::Dir),
                    entry("src", FsEntryKind::Dir),
                    entry(".env", FsEntryKind::File),
                    entry(".gitignore", FsEntryKind::File),
                    entry("README.md", FsEntryKind::File),
                    entry("env.ts", FsEntryKind::File),
                ],
                truncated: false,
            },
        );
        listings.insert(
            "src".to_string(),
            FsListing {
                root: "/repo".to_string(),
                entries: vec![
                    entry(".hidden.rs", FsEntryKind::File),
                    entry("main.rs", FsEntryKind::File),
                ],
                truncated: false,
            },
        );
        listings.insert(
            ".zcode".to_string(),
            FsListing {
                root: "/repo".to_string(),
                entries: vec![
                    entry("docs", FsEntryKind::Dir),
                    entry("config.json", FsEntryKind::File),
                ],
                truncated: false,
            },
        );

        // `@` lists non-dotfiles (including ignored dirs like node_modules) first,
        // followed by hidden dotfiles so everything is selectable.
        let root_all: Vec<_> = mention_items("@", &listings)
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(
            root_all,
            vec![
                "node_modules",
                "src",
                "README.md",
                "env.ts",
                ".zcode",
                ".env",
                ".gitignore",
            ]
        );

        // `@.` filters straight to hidden entries.
        let dot_items: Vec<_> = mention_items("@.", &listings)
            .into_iter()
            .map(|i| (i.label, i.insert, i.dir))
            .collect();
        assert_eq!(
            dot_items,
            vec![
                (".zcode".to_string(), "@.zcode/".to_string(), true),
                (".env".to_string(), "@.env ".to_string(), false),
                (".gitignore".to_string(), "@.gitignore ".to_string(), false),
            ]
        );

        // `@env` matches both `env.ts` and `.env`.
        let env_items: Vec<_> = mention_items("@env", &listings)
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(env_items, vec!["env.ts", ".env"]);

        // Subdirectory drill-down works for both normal (`@src/ma`) and hidden (`@.zcode/`) dirs.
        let src_ma: Vec<_> = mention_items("@src/ma", &listings)
            .into_iter()
            .map(|i| i.insert)
            .collect();
        assert_eq!(src_ma, vec!["@src/main.rs "]);

        let zcode_dir: Vec<_> = mention_items("@.zcode/", &listings)
            .into_iter()
            .map(|i| i.insert)
            .collect();
        assert_eq!(zcode_dir, vec!["@.zcode/docs/", "@.zcode/config.json "]);
    }

    #[test]
    fn format_session_file_reference_quotes_spaces_and_marks_dirs() {
        assert_eq!(
            format_session_file_reference("src/main.rs", false),
            "@src/main.rs "
        );
        assert_eq!(format_session_file_reference(".env", false), "@.env ");
        assert_eq!(format_session_file_reference("src", true), "@src/ ");
        assert_eq!(
            format_session_file_reference("docs/my notes.md", false),
            "\"docs/my notes.md\" "
        );
    }
}

/// Extracts paste-able image payloads from a clipboard item: rasters carry
/// their format, copied files go through the same read-and-sniff as drops.
fn paste_inputs(item: &ClipboardItem) -> Option<Vec<StageInput>> {
    let mut inputs = Vec::new();
    let mut paths = Vec::new();
    for entry in &item.entries {
        match entry {
            ClipboardEntry::Image(image) => inputs.push(StageInput {
                bytes: image.bytes.clone(),
                mime: image.format.mime_type().to_string(),
            }),
            ClipboardEntry::ExternalPaths(files) => paths.extend(files.paths().iter().cloned()),
            ClipboardEntry::String(_) => {}
        }
    }
    if inputs.is_empty() && paths.is_empty() {
        return None; // plain text paste falls through to the textarea
    }
    inputs.extend(read_image_files(paths));
    if inputs.is_empty() {
        None
    } else {
        Some(inputs)
    }
}

/// One attachment echo in the chat stream: bounded raster, ring, contain.
/// Clicking opens the lightbox (K2) — the row hands its raster over.
fn render_attachment_echo(
    src: &Arc<gpui::Image>,
    theme: &component::Theme,
    wb: &WeakEntity<Workbench>,
    id: SharedString,
) -> AnyElement {
    let open_src = src.clone();
    let wb = wb.clone();
    div()
        .p_1()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .id(id)
        .test_support()
        .on_click(move |_, _, cx| {
            let _ = wb.update(cx, |this, cx| {
                this.open_lightbox(open_src.clone(), None, cx)
            });
        })
        .child(
            img(src.clone())
                .w(px(240.))
                .h(px(240.))
                .rounded_sm()
                .object_fit(gpui::ObjectFit::Contain),
        )
        .into_any_element()
}

/// The completion menu surface (K2, ChatView's listbox): one row per match
/// — a "/command" with its truncated description (and the input hint, TS
/// `description — hint`), or a "@-mention" entry with a Folder glyph on
/// directories. Mounted by the composer through `deferred(anchored(...))`,
/// so it floats above the workbench.
fn render_slash_menu(
    menu: &SlashMenuState,
    wb: &WeakEntity<Workbench>,
    theme: &component::Theme,
) -> AnyElement {
    let mention = menu.token.starts_with('@');
    let mut list = div()
        .id("slash-menu")
        .test_support()
        .flex()
        .flex_col()
        .w(px(420.))
        .max_h(px(224.))
        .overflow_y_scroll()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.title_bar);
    for (ix, item) in menu.matches.iter().enumerate() {
        let selected = ix == menu.highlight;
        let row = div()
            .id(SharedString::from(format!("slash-row-{ix}")))
            .test_support()
            .flex()
            .items_baseline()
            .gap_2()
            .px_3()
            .py_1()
            .min_w_0()
            .when(selected, |this| this.bg(theme.secondary))
            .hover(|this| this.bg(crate::ui_tokens::hover_bg()))
            .cursor_pointer()
            .on_click({
                let wb = wb.clone();
                move |_, _, cx| {
                    let _ = wb.update(cx, |this, cx| this.stage_slash_select_at(ix, cx));
                }
            })
            .when(item.dir, |this| {
                this.child(
                    Icon::new(KitIconName::Folder)
                        .xsmall()
                        .flex_none()
                        .text_color(theme.muted_foreground),
                )
            })
            .when(mention && !item.dir, |this| {
                this.child(
                    Icon::new(KitIconName::FileText)
                        .xsmall()
                        .flex_none()
                        .text_color(theme.muted_foreground),
                )
            })
            .child(
                div()
                    .flex_none()
                    .text_size(ui_text(13.))
                    .text_color(if selected {
                        theme.foreground
                    } else {
                        theme.muted_foreground
                    })
                    .child(if mention {
                        item.label.clone()
                    } else {
                        format!("/{}", item.label)
                    }),
            )
            .when_some(item.desc.clone().filter(|d| !d.is_empty()), |this, d| {
                this.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(ui_text(12.))
                        .text_color(theme.muted_foreground)
                        .child(d),
                )
            });
        list = list.child(row);
    }
    list.into_any_element()
}

fn short_id(id: &str, fallback: &str) -> String {
    if id.is_empty() {
        fallback.to_string()
    } else {
        format!("{}…", &id[..id.len().min(8)])
    }
}

/// ProjectHistoryDialog's `projectName`: the last path segment.
/// `{count} sessions · {relative}` — the TS project rows' meta line
/// (`t("…sessionCount", {count})` + `fmtRelative(lastActive)`, both the
/// chooser and the history dialog); the relative half drops when the
/// stamp is absent.
fn project_meta_line(sessions: u64, last_active: u64) -> String {
    let count = fill(
        &t_count("projectDialog.sessionCount", sessions),
        &[("count", &sessions.to_string())],
    );
    let rel = fmt_relative(last_active, now_ms());
    if rel.is_empty() {
        count
    } else {
        format!("{count} · {rel}")
    }
}

fn project_name(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string()
}

/// The TS session-list filter (SessionList.tsx `filtered`): a session matches
/// when its title OR workspace base name contains the (already lowercased,
/// trimmed) query.
fn session_matches(sess: &SessionRow, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    sess.title
        .as_deref()
        .unwrap_or_default()
        .to_lowercase()
        .contains(query)
        || project_name(&sess.workspace).to_lowercase().contains(query)
}

fn render_row(
    row: &RowModel,
    is_last_row: bool,
    running: bool,
    copied: Option<&str>,
    actions: &RowActions,
    runtime: &ProtocolRuntime,
    wb: &WeakEntity<Workbench>,
    chat_font: (f32, f32),
    thought_full: &std::collections::HashSet<(String, usize)>,
    tool_run_open: &std::collections::HashMap<(String, usize), bool>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    match row.role {
        ChatRole::User => {
            render_user_row(row, copied, actions, runtime, wb, chat_font, theme).into_any_element()
        }
        ChatRole::Assistant => render_assistant_row(
            row,
            is_last_row,
            running,
            copied,
            actions,
            wb,
            chat_font,
            thought_full,
            tool_run_open,
            cx,
            theme,
        )
        .into_any_element(),
    }
}

/// The inline edit-and-resend editor (requirements 0.1): replaces the user
/// row while open — the message text in a textarea with Resend / Cancel.
/// Resend dispatches `session/rewind` + a text-only `session/prompt`; the
/// truncation and boundary chip ride `session_rewound` (SessionCore owns it).
fn render_edit_row(
    row: &RowModel,
    edit_row: &Option<(String, String, Entity<TextareaState>)>,
    runtime: &ProtocolRuntime,
    wb: &WeakEntity<Workbench>,
    cx: &App,
) -> AnyElement {
    let Some((_, cursor_id, area)) = edit_row else {
        return div().into_any_element();
    };
    let theme = cx.theme();
    let runtime = runtime.clone();
    let wb_resend = wb.clone();
    let area_resend = area.clone();
    let cursor_resend = cursor_id.clone();
    div()
        .id(SharedString::from(format!("edit-row-{}", row.id)))
        .test_support()
        .flex()
        .justify_end()
        .min_w_0()
        .child(
            div()
                .flex()
                .flex_col()
                .items_end()
                .flex_none()
                .max_w(relative(0.85))
                .px_3()
                .py_2()
                .rounded_lg()
                .bg(theme.accent.opacity(0.18))
                .border_1()
                .border_color(theme.accent.opacity(0.45))
                .child(
                    div().w_full().child(Textarea::new(area).small()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .pt_1()
                        .child(
                            Button::new("edit-resend")
                                .primary()
                                .small()
                                .label(t!("chat.resend").into_owned())
                                .on_click(move |_, _, cx| {
                                    let text = area_resend.read(cx).value().to_string();
                                    if !text.trim().is_empty() {
                                        runtime.send(UiCommand::EditUserMessage {
                                            cursor_id: cursor_resend.clone(),
                                            new_text: text,
                                        });
                                    }
                                    if let Some(wb) = wb_resend.upgrade() {
                                        wb.update(cx, |wb, cx| {
                                            wb.edit_row = None;
                                            cx.notify();
                                        });
                                    }
                                }),
                        )
                        .child(
                            Button::new("edit-cancel")
                                .secondary()
                                .small()
                                .label(t!("common.cancel").into_owned())
                                .on_click({
                                    let wb = wb.clone();
                                    move |_, _, cx| {
                                        if let Some(wb) = wb.upgrade() {
                                            wb.update(cx, |wb, cx| {
                                                wb.edit_row = None;
                                                cx.notify();
                                            });
                                        }
                                    }
                                }),
                        ),
                ),
        )
        .into_any_element()
}

fn render_user_row(
    row: &RowModel,
    copied: Option<&str>,
    actions: &RowActions,
    runtime: &ProtocolRuntime,
    wb: &WeakEntity<Workbench>,
    chat_font: (f32, f32),
    theme: &component::Theme,
) -> AnyElement {
    // Harness task lifecycle notices are system plumbing, not user speech
    // (E5 — ChatView.tsx `parseTaskNotification`): a centered chip with the
    // summary and status, no bubble, no copy affordance.
    if let Some((status, summary)) = parse_task_notification(&row_plain_text(row)) {
        let mut chip = div()
            .id(SharedString::from(format!("notice-{}", row.id)))
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .max_w(relative(0.8))
            .justify_center()
            .px_2()
            .py_1()
            .rounded_full()
            .border_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .text_size(ui_text(12.))
            .text_color(theme.muted_foreground)
            .child(
                Icon::new(KitIconName::Bell)
                    .small()
                    .flex_none()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div().min_w_0().truncate().child(
                    summary
                        .is_empty()
                        .then(|| t!("chat.taskNotice").into_owned())
                        .unwrap_or(summary),
                ),
            );
        if !status.is_empty() {
            chip = chip.child(
                div()
                    .flex_none()
                    .child(format!("· {}", status.to_uppercase())),
            );
        }
        return div()
            .flex()
            .min_w_0()
            .justify_center()
            .child(chip.test_support())
            .into_any_element();
    }
    if row.collapsed {
        // Replay harness fold (`_meta.zcode.collapsed`): the wall of context
        // text collapses to a chip, like ChatView's collapsed ids.
        return div()
            .flex()
            .gap_3()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(theme.secondary)
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(t!("chat.contextHandoff").into_owned()),
            )
            .into_any_element();
    }
    let mut bubble = div().flex().flex_col().gap_2().min_w_0();
    for (part_index, part) in row.parts.iter().enumerate() {
        bubble = match part {
            PartView::Plain { text } => bubble.child(
                div()
                    .text_size(px(chat_font.0))
                    .line_height(relative(1.45))
                    .text_color(theme.foreground)
                    .child(text.clone()),
            ),
            PartView::ImageStub => bubble.child(render_image_stub(
                theme,
                SharedString::from(format!("img-stub-{}-{part_index}", row.id)),
            )),
            // Click to enlarge (K2) — one stable id per row part.
            PartView::Image { src } => bubble.child(render_attachment_echo(
                src,
                theme,
                wb,
                SharedString::from(format!("msg-image-{}-{part_index}", row.id)),
            )),
            // TextView resolves its body size off the wrapper's text_size —
            // the ladder rides that inheritance. The line height matches the
            // plain branch (requirements 2.6 — one reading rhythm).
            PartView::Markdown { state, .. } => bubble.child(
                div()
                    .text_size(px(chat_font.0))
                    .line_height(relative(1.45))
                    .p_2()
                    .rounded_md()
                    .bg(theme.background)
                    .child(chat_markdown_view(state, wb)),
            ),
            PartView::ToolCall { .. } | PartView::Compaction { .. } => bubble,
        };
    }
    let text = row_plain_text(row);
    // The user side hangs RIGHT in a tinted, bordered bubble; the assistant
    // side below stays full-width, borderless and unpainted. Alignment ALONE
    // was not enough (user feedback, 2026-10-21): a message long enough to
    // fill its 85% cap starts at almost the same x as the agent's row, so
    // the two read alike. The fill and the hairline edge differ on every
    // line, however wide the message gets — `secondary` alone (0x1e1e22) sits
    // too close to the canvas (0x0d0d0f) to carry that on its own, so the
    // accent tint and the border do the work.
    // (ChatView.tsx UserMessage `items-end max-w-[85%]` vs AssistantMessage.)
    let mut side = div()
        .flex()
        .flex_col()
        .items_end()
        .flex_none()
        .max_w(relative(0.85));
    side = side.child(
        div()
            .id(SharedString::from(format!("user-bubble-{}", row.id)))
            .test_support()
            .min_w_0()
            .px_3()
            .py_2()
            .rounded_lg()
            .bg(theme.accent.opacity(0.18))
            .border_1()
            .border_color(theme.accent.opacity(0.45))
            .child(bubble),
    );
    if !text.trim().is_empty() {
        side = side.child(copy_button(
            row,
            text.clone(),
            copied == Some(row.id.as_str()),
            wb,
        ));
        // Edit exists only on the latest user message while a rewind cursor
        // anchored to it is held (ACP 2.16.0 rewind); regenerate rides the
        // reply row below it.
        if !row.collapsed {
            if let Some((cursor_id, _)) = actions.rewind_cursor.as_ref().filter(|(_, msg_id)| {
                actions.last_user_id.as_deref() == Some(row.id.as_str())
                    && (row.id == *msg_id || row.mid.as_deref() == Some(msg_id.as_str()))
            }) {
                side = side.child(edit_button(row, cursor_id, text.clone(), wb));
            }
        }
    }
    if let (Some(session_id), Some(fc), Some(turn_ref)) = (
        actions.session_id.as_ref(),
        row.file_changes.as_ref(),
        row.turn_ref.as_ref(),
    ) {
        if crate::change_detail_dialog::has_visible_turn_changes(fc) {
            side = side.child(crate::change_detail_dialog::render_turn_changes_chip(
                &row.id,
                session_id.clone(),
                fc,
                turn_ref.clone(),
                runtime,
                theme,
            ));
        }
    }
    div()
        .id(SharedString::from(format!("user-row-{}", row.id)))
        .test_support()
        .flex()
        .justify_end()
        .min_w_0()
        .child(side)
        .context_menu(chat_row_menu(text))
        .into_any_element()
}

/// The settled thought card's collapsed cap, in body lines (the TS
/// ThoughtCard's max-h-52 ≈ 208px ≈ 10 lines at the default ladder; a line
/// cap follows the font scale).
const THOUGHT_CLAMP_LINES: usize = 10;

fn render_assistant_row(
    row: &RowModel,
    is_last_row: bool,
    running: bool,
    copied: Option<&str>,
    actions: &RowActions,
    wb: &WeakEntity<Workbench>,
    chat_font: (f32, f32),
    thought_full: &std::collections::HashSet<(String, usize)>,
    tool_run_open: &std::collections::HashMap<(String, usize), bool>,
    cx: &App,
    theme: &component::Theme,
) -> AnyElement {
    let mut column = div().flex().flex_col().gap_2().min_w_0();
    let last_part = row.parts.len().saturating_sub(1);
    let mut part_index = 0;
    while part_index < row.parts.len() {
        let part = &row.parts[part_index];
        // Adjacent tool calls with no text between them are one unit of agent
        // work. A long turn produces dozens of context-free cards (name +
        // output head, nothing to read them against), so the run folds into
        // ONE collapsed summary card — the TS `group-tools` case. A lone call
        // keeps its own card: a one-item wrapper would be pure chrome.
        if matches!(part, PartView::ToolCall { .. }) {
            let start = part_index;
            while part_index < row.parts.len()
                && matches!(row.parts[part_index], PartView::ToolCall { .. })
            {
                part_index += 1;
            }
            let run = &row.parts[start..part_index];
            column = column.child(if run.len() > 1 {
                // Collapsed by default, live runs included — a long turn's
                // calls are the wall the fold exists to avoid, and the
                // summary header's running glyph + label carry the progress.
                // Nothing auto-opens anymore, so the between-calls status
                // gap (one result in, next request not yet) can no longer
                // flap the card; a manual verdict is permanent.
                let open = tool_run_open
                    .get(&(row.id.clone(), start))
                    .copied()
                    .unwrap_or(false);
                render_tool_run(&row.id, start, run, open, wb, theme, cx)
            } else {
                render_tool_card(&row.id, start, &run[0], wb, theme, cx)
            });
            continue;
        }
        column = match part {
            PartView::Markdown {
                state,
                thought: true,
                fold,
                scroll,
                ..
            } => {
                // ThoughtCard (ChatView.tsx:264): auto-open while it is the
                // turn's live tail, auto-collapse once the answer starts;
                // a manual toggle (fold = Some) defers permanently. Content
                // scrolls inside a capped window like the TS max-h-52.
                let streaming = running && is_last_row && part_index == last_part;
                let open = fold.unwrap_or(streaming);
                let label = if streaming {
                    t!("chat.thinking").into_owned()
                } else {
                    t!("chat.thought").into_owned()
                };
                let mut card = div()
                    .flex()
                    .flex_col()
                    .my_1()
                    .rounded_lg()
                    .bg(theme.secondary)
                    .overflow_hidden();
                let row_id = row.id.clone();
                let open_now = open;
                card = card.child(
                    div()
                        .id(SharedString::from(format!("thought-{}", row.id)))
                        .test_support()
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_3()
                        .py(px(6.))
                        .cursor_pointer()
                        .hover(|h| h.bg(crate::ui_tokens::hover_bg()))
                        .on_click({
                            let wb = wb.clone();
                            move |_, _window, cx| {
                                if let Some(wb) = wb.upgrade() {
                                    wb.update(cx, |wb, cx| {
                                        wb.set_thought_fold(&row_id, part_index, open_now, cx)
                                    });
                                }
                            }
                        })
                        .child(
                            Icon::new(IconName::ChevronDown)
                                .small()
                                .flex_none()
                                .when(!open, |icon| {
                                    icon.rotate(radians(-std::f32::consts::FRAC_PI_2))
                                })
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .text_size(ui_text(12.))
                                .text_color(theme.muted_foreground)
                                .child(label),
                        ),
                );
                if open && streaming {
                    // TS ChatView:282-287 — while streaming AND open, pin
                    // the capped body to its bottom every render so the
                    // newest tokens stay in view. The handle carries the
                    // previous frame's extent (one-frame lag, like the TS
                    // post-render effect). The inner scroller is fine HERE:
                    // the pin owns the viewport anyway.
                    scroll.scroll_to_bottom();
                    card = card.child(
                        div()
                            .id(SharedString::from(format!("thought-body-{}", row.id)))
                            .test_support()
                            .track_scroll(scroll)
                            .max_h(px(208.))
                            .overflow_y_scroll()
                            .px_3()
                            .pb_2()
                            .text_size(px(chat_font.1))
                            .text_color(theme.muted_foreground)
                            .child(chat_markdown_view(state, wb)),
                    );
                } else if open {
                    // A SETTLED card gets no nested scroller (batch U): the
                    // chat list's ScrollableMask takes the wheel in the
                    // capture phase whenever the list can still move, so an
                    // inner scroll window only worked at the list's edges
                    // ("sometimes the session scrolls, sometimes the
                    // thought"). The clamp rides the view itself
                    // (max_lines): whole lines stay visible and
                    // TextViewState::is_clamped reports whether anything is
                    // hidden — the "Show all" affordance appears ONLY when
                    // content was actually clipped away, so a short thought
                    // carries no dead button.
                    let full = thought_full.contains(&(row.id.clone(), part_index));
                    card = card.child(
                        div()
                            .id(SharedString::from(format!("thought-body-{}", row.id)))
                            .test_support()
                            .px_3()
                            .pb_1()
                            .text_size(px(chat_font.1))
                            .text_color(theme.muted_foreground)
                            .child(
                                chat_markdown_view(state, wb)
                                    .when(!full, |view| view.max_lines(THOUGHT_CLAMP_LINES)),
                            ),
                    );
                    if full || state.read(cx).is_clamped() {
                        let row_id = row.id.clone();
                        let wb = wb.clone();
                        card = card.child(
                            div().flex().justify_end().px_2().pb_1().child(
                                Button::new(SharedString::from(format!("thought-more-{}", row.id)))
                                    .ghost()
                                    .xsmall()
                                    .label(if full {
                                        t!("chat.collapseOutput").into_owned()
                                    } else {
                                        t!("chat.expandOutput").into_owned()
                                    })
                                    .on_click(move |_, _window, cx| {
                                        if let Some(wb) = wb.upgrade() {
                                            wb.update(cx, |wb, cx| {
                                                wb.toggle_thought_full(&row_id, part_index, cx)
                                            });
                                        }
                                    }),
                            ),
                        );
                    }
                }
                if open {
                    let row_id_footer = row.id.clone();
                    let wb_footer = wb.clone();
                    card = card.child(render_collapse_footer(
                        SharedString::from(format!("thought-collapse-{}-{}", row.id, part_index)),
                        theme,
                        move |_window, cx| {
                            if let Some(wb) = wb_footer.upgrade() {
                                wb.update(cx, |wb, cx| {
                                    wb.set_thought_fold(&row_id_footer, part_index, true, cx)
                                });
                            }
                        },
                    ));
                }
                column.child(card)
            }
            // TextView resolves its body size off the wrapper's text_size —
            // the ladder rides that inheritance (no wrapper = the window's
            // 16px default, which is the Medium step). The line height
            // matches the plain branch (requirements 2.6).
            PartView::Markdown { state, .. } => {
                column.child(
                    div()
                        .text_size(px(chat_font.1))
                        .line_height(relative(1.55))
                        .child(chat_markdown_view(state, wb)),
                )
            }
            PartView::Plain { text } => column.child(
                div()
                    .text_size(px(chat_font.1))
                    .line_height(relative(1.55))
                    .text_color(theme.foreground)
                    .child(text.clone()),
            ),
            // Tool calls are handled by the run branch above.
            PartView::ToolCall { .. } => column,
            PartView::Compaction { .. } => column.child(render_compaction_row(
                &row.id,
                part_index,
                part,
                wb,
                theme,
            )),
            PartView::ImageStub => column.child(render_image_stub(
                theme,
                SharedString::from(format!("img-stub-{}-{part_index}", row.id)),
            )),
            PartView::Image { src } => column.child(render_attachment_echo(
                src,
                theme,
                wb,
                SharedString::from(format!("msg-image-{}-{part_index}", row.id)),
            )),
        };
        part_index += 1;
    }
    // The trailing copy affordance (E4): the message's markdown source —
    // text parts only, thoughts and tool cards stay out (the TS ActionBar
    // copies the text blocks).
    let text = row
        .parts
        .iter()
        .filter_map(|p| match p {
            PartView::Markdown {
                thought: false,
                last_text,
                ..
            } => Some(last_text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    div()
        .id(SharedString::from(format!("agent-row-{}", row.id)))
        .test_support()
        .flex()
        .gap_3()
        .child(div().flex_1().min_w_0().child(column))
        .when(!text.trim().is_empty(), |this| {
            this.child(copy_button(
                row,
                text.clone(),
                copied == Some(row.id.as_str()),
                wb,
            ))
        })
        // Regenerate rides the latest assistant row after the anchored user
        // message while its rewind cursor is held (ACP 2.16.0 rewind).
        .when(
            actions.last_assistant_id.as_deref() == Some(row.id.as_str()),
            |this| match actions.rewind_cursor.as_ref() {
                Some((cursor_id, _)) => this.child(regenerate_button(row, cursor_id, wb)),
                None => this,
            },
        )
        .context_menu(chat_row_menu(text))
        .into_any_element()
}

/// Placeholder card for an unrasterizable image echo (req 2.3): SVG and
/// corrupt payloads cannot thumbnail, so they read as a labeled chip
/// instead of the raw "[image attachment]" plumbing text.
fn render_image_stub(theme: &component::Theme, id: SharedString) -> AnyElement {
    div()
        .id(id)
        .test_support()
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .text_size(ui_text(12.))
        .text_color(theme.muted_foreground)
        .child(
            Icon::new(KitIconName::Image)
                .small()
                .flex_none()
                .text_color(theme.muted_foreground),
        )
        .child(t!("chat.imageStub").into_owned())
        .into_any_element()
}

/// Per-kind icon for the tool card's summary row (req 2.2 — the TS per-tool
/// cards' glyphs): the ACP kind decides; unknown kinds fall back to braces.
fn tool_kind_icon(kind: Option<&str>) -> KitIconName {
    match kind {
        Some("execute") => KitIconName::SquareTerminal,
        Some("edit") => KitIconName::FilePen,
        Some("read") => KitIconName::FileSearch,
        Some("search") => KitIconName::Search,
        Some("fetch") => KitIconName::Globe,
        Some("switch_mode") => KitIconName::RefreshCw,
        _ => KitIconName::Braces,
    }
}

/// One tool call's card (the TS ToolCard `<details>`): the summary row
/// (glyph, name, detail head) is the toggle; the body is the FULL detail in
/// a capped, scrollable window. Replay folds (`context-handoff` /
/// `tool-transcript`) keep the summary clean — a handoff shows the localized
/// label (the wire title is English-only plumbing), the body behind expand.
fn render_tool_card(
    row_id: &str,
    part_index: usize,
    view: &PartView,
    wb: &WeakEntity<Workbench>,
    theme: &component::Theme,
    cx: &App,
) -> AnyElement {
    let PartView::ToolCall {
        label,
        status,
        detail_head,
        detail,
        fold_kind,
        kind,
        raw_input,
        partial_input,
        expanded,
        diff_src: _,
        diffs,
        diff_states,
    } = view
    else {
        return div().into_any_element();
    };
    let done = status == "completed";
    let live = *status == "pending" || *status == "in_progress";
    let color = if done {
        theme.muted_foreground
    } else if status == "failed" {
        theme.danger
    } else {
        theme.accent
    };
    // Per-kind glyph (req 2.2): a spinner while the call is in flight (the
    // TS 1.3 breathing row), the kind icon once settled.
    let glyph: AnyElement = if live {
        Spinner::new().xsmall().into_any_element()
    } else {
        Icon::new(tool_kind_icon(kind.as_deref()))
            .small()
            .flex_none()
            .text_color(color)
            .into_any_element()
    };
    // The wire title is the raw command: a heredoc/`&&` chain carries real
    // newlines, which rendered as-is turned the one-line summary into a wall.
    let display: SharedString = match fold_kind.as_deref() {
        Some("context-handoff") => t!("chat.contextHandoff").into_owned().into(),
        _ => tool_display_name(label).into(),
    };
    let open_now = *expanded;
    let row_id_owned = row_id.to_string();
    let mut card = div()
        .flex()
        .flex_col()
        .my_1()
        .min_w_0()
        .rounded_lg()
        .bg(theme.secondary)
        .overflow_hidden();
    card = card.child(
        div()
            .id(SharedString::from(format!(
                "tool-{}-{}",
                row_id, part_index
            )))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .cursor_pointer()
            .overflow_hidden()
            .hover(|h| h.bg(crate::ui_tokens::hover_bg()))
            .on_click({
                let wb = wb.clone();
                move |_, _window, cx| {
                    if let Some(wb) = wb.upgrade() {
                        wb.update(cx, |wb, cx| {
                            wb.set_tool_expanded(&row_id_owned, part_index, open_now, cx)
                        });
                    }
                }
            })
            .child(div().flex_none().child(glyph))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(ui_text(12.))
                    .text_color(theme.foreground)
                    .child(display),
            )
            .when(fold_kind.is_none() && !detail_head.is_empty(), |this| {
                this.child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(ui_text(12.))
                        .text_color(theme.muted_foreground)
                        .child(detail_head.clone()),
                )
            })
            // On-card copy (req 2.2 — the right-click menu kept, the button
            // made visible): the output once there is one, else the command.
            // Stop-propagation keeps the row's expand toggle out of the click.
            .when(!detail.trim().is_empty(), |this| {
                let output = detail.clone();
                this.child(
                    div().ml_auto().flex_none().child(
                        Button::new(SharedString::from(format!(
                            "tool-copy-{}-{}",
                            row_id, part_index
                        )))
                        .ghost()
                        .xsmall()
                        .icon(KitIconName::Copy)
                        .tooltip(t!("chat.copy"))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            cx.write_to_clipboard(ClipboardItem::new_string(output.clone()));
                        }),
                    ),
                )
            })
            .child(
                div().flex_none().child(
                    Icon::new(IconName::ChevronDown)
                        .small()
                        .flex_none()
                        .when(!*expanded, |icon| {
                            icon.rotate(radians(-std::f32::consts::FRAC_PI_2))
                        })
                        .text_color(theme.muted_foreground),
                ),
            )
            .test_support(),
    );
    if *expanded {
        // TS ToolCard body order: the diff blocks first, then the plain
        // detail under them (ChatView.tsx DiffBlock → detail).
        let mut body = div()
            .id(SharedString::from(format!(
                "tool-detail-{}-{}",
                row_id, part_index
            )))
            .max_h(px(256.))
            .overflow_y_scroll()
            .min_w_0()
            .border_t_1()
            .border_color(theme.border)
            .font_family(theme.mono_font_family.clone())
            .text_size(ui_text(12.))
            .line_height(relative(1.45));
        // A completed call's args (TS 1.1) ride the fold head: a replayed
        // call's rawInput is the only record of what it was invoked with.
        // Harness folds stay clean (their rawInput is plumbing).
        if !live && !raw_input.is_empty() && fold_kind.is_none() {
            body = body.child(
                div()
                    .id(SharedString::from(format!(
                        "tool-input-{}-{}",
                        row_id, part_index
                    )))
                    .test_support()
                    .px_2()
                    .pt(px(6.))
                    .text_color(theme.muted_foreground)
                    .whitespace_normal()
                    .child(format!("{}:\n{}", t!("chat.toolInput"), raw_input)),
            );
        }
        for (bi, block) in diffs.iter().enumerate() {
            let Some(state) = diff_states.get(bi) else {
                continue;
            };
            let split = state.read(cx).mode() == DiffMode::Split;
            body = body.child(render_diff_block(
                block, state, row_id, part_index, bi, split, wb, theme,
            ));
        }
        // A live call with no output yet: the input is all there is to show —
        // a sub-agent dispatch streams nothing until it finishes, so without
        // this its expanded card is an empty fold (TS `liveInput`). While
        // the arguments themselves are still streaming (V2 `partialInput`)
        // the JSON received so far stands in for them.
        let body_text = if !detail.is_empty() {
            detail.clone()
        } else if live && !raw_input.is_empty() {
            raw_input.clone()
        } else if live && !partial_input.is_empty() {
            partial_input.clone()
        } else if live {
            format!("{}…", t!("chat.activityRunning"))
        } else {
            "…".to_string()
        };
        body = body.child(
            div()
                .px_2()
                .py(px(6.))
                .text_color(theme.muted_foreground)
                .whitespace_normal()
                .child(body_text),
        );
        card = card.child(body.test_support());
        let row_id_footer = row_id.to_string();
        let wb_footer = wb.clone();
        card = card.child(render_collapse_footer(
            SharedString::from(format!("tool-collapse-{}-{}", row_id, part_index)),
            theme,
            move |_window, cx| {
                if let Some(wb) = wb_footer.upgrade() {
                    wb.update(cx, |wb, cx| {
                        wb.set_tool_expanded(&row_id_footer, part_index, true, cx)
                    });
                }
            },
        ));
    }
    // Right-click on the card (run members included): copy the raw command
    // line, or the full output behind the fold. The right-mouse stop keeps
    // the enclosing run/row menus out — bubble dispatch is reverse paint
    // order, so this card's own menu listener has already run.
    let menu_command = label.to_string();
    let menu_output = detail.clone();
    card.id(SharedString::from(format!(
        "tool-card-{}-{}",
        row_id, part_index
    )))
    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
    .context_menu(move |menu, _, _| {
        let mut m = menu;
        let command = menu_command.clone();
        m = m.item(
            PopupMenuItem::new(t!("chat.copyCommand").into_owned()).on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(command.clone()));
            }),
        );
        let empty = menu_output.trim().is_empty();
        let output = menu_output.clone();
        m = m.item(
            PopupMenuItem::new(t!("chat.copyOutput").into_owned())
                .disabled(empty)
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(output.clone()));
                }),
        );
        m
    })
    .into_any_element()
}

/// The aggregated summary of an adjacent tool run (the TS `summarizeToolRun`):
/// distinct short names in first-seen order, plus the running/failed fold. A
/// call still pending or in flight keeps the whole run live; a failed call
/// marks it failed without pretending it is live.
fn tool_run_summary(run: &[PartView]) -> (Vec<String>, bool, bool) {
    let mut names: Vec<String> = Vec::new();
    let mut running = false;
    let mut failed = false;
    for view in run {
        if let PartView::ToolCall { label, status, .. } = view {
            let name = tool_short_name(label);
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
            if status == "pending" || status == "in_progress" {
                running = true;
            } else if status == "failed" {
                failed = true;
            }
        }
    }
    (names, running, failed)
}

/// Full-width bottom seam that folds an expanded card shut without scrolling
/// back up to its header toggle (shared across chat cards and chat dialogs).
pub(crate) fn render_collapse_footer(
    id: SharedString,
    theme: &component::Theme,
    on_collapse: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .test_support()
        .flex()
        .items_center()
        .justify_center()
        .gap_1()
        .px_2()
        .py_1()
        .border_t_1()
        .border_color(theme.border)
        .cursor_pointer()
        .hover(|h| h.bg(crate::ui_tokens::hover_bg()))
        .on_click(move |_, window, cx| on_collapse(window, cx))
        .child(
            Icon::new(IconName::ChevronDown)
                .small()
                .flex_none()
                .rotate(radians(std::f32::consts::PI))
                .text_color(theme.muted_foreground),
        )
        .child(
            div()
                .text_size(ui_text(12.))
                .text_color(theme.muted_foreground)
                .child(t!("chat.toolRunCollapse").into_owned()),
        )
        .into_any_element()
}

/// A run of ADJACENT tool calls folds into one collapsed card (the TS
/// ToolRunCard): without surrounding text each row is context-free noise,
/// and a long turn produces dozens — the wall this card replaces. The
/// individual cards stay inside, each still expandable.
fn render_tool_run(
    row_id: &str,
    start_index: usize,
    run: &[PartView],
    open: bool,
    wb: &WeakEntity<Workbench>,
    theme: &component::Theme,
    cx: &App,
) -> AnyElement {
    let (names, running, failed) = tool_run_summary(run);
    // Same palette as the single card's glyph: accent while live, danger on
    // failure, muted once settled.
    let color = if running {
        theme.accent
    } else if failed {
        theme.danger
    } else {
        theme.muted_foreground
    };
    let label = fill(
        &t_count("chat.toolRun", run.len() as u64),
        &[("count", &run.len().to_string())],
    );
    let row_id_owned = row_id.to_string();
    let mut card = div()
        .flex()
        .flex_col()
        .my_1()
        .min_w_0()
        .rounded_lg()
        .bg(theme.secondary)
        .overflow_hidden();
    card = card.child(
        div()
            .id(SharedString::from(format!(
                "tool-run-{}-{}",
                row_id, start_index
            )))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .cursor_pointer()
            .overflow_hidden()
            .hover(|h| h.bg(crate::ui_tokens::hover_bg()))
            .on_click({
                let wb = wb.clone();
                move |_, _window, cx| {
                    if let Some(wb) = wb.upgrade() {
                        wb.update(cx, |wb, cx| {
                            wb.set_tool_run_open(&row_id_owned, start_index, !open, cx)
                        });
                    }
                }
            })
            .child(
                div()
                    .flex_none()
                    .text_size(ui_text(12.))
                    .text_color(color)
                    .child(if running { "◆" } else { "◇" }),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(ui_text(12.))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(label),
            )
            // The live run folds shut now, so the header itself must say
            // "still executing" — accent label riding the glyph's color.
            .when(running, |this| {
                this.child(
                    div()
                        .flex_none()
                        .text_size(ui_text(12.))
                        .text_color(color)
                        .child(format!("{}…", t!("chat.activityRunning"))),
                )
            })
            .when(!names.is_empty(), |this| {
                this.child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(ui_text(12.))
                        .text_color(theme.muted_foreground)
                        .child(names.join(" · ")),
                )
            })
            .child(
                div().ml_auto().flex_none().child(
                    Icon::new(IconName::ChevronDown)
                        .small()
                        .flex_none()
                        .when(!open, |icon| {
                            icon.rotate(radians(-std::f32::consts::FRAC_PI_2))
                        })
                        .text_color(theme.muted_foreground),
                ),
            )
            .test_support(),
    );
    if open {
        let mut body = div()
            .flex()
            .flex_col()
            .gap_1()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(theme.border);
        for (i, view) in run.iter().enumerate() {
            body = body.child(render_tool_card(
                row_id,
                start_index + i,
                view,
                wb,
                theme,
                cx,
            ));
        }
        card = card.child(body);
        // Bottom seam (the TS footer button): a long run's body pushes the
        // header's toggle far offscreen, so the foot of the card folds it
        // shut without the scroll back up.
        let row_id_footer = row_id.to_string();
        let wb_footer = wb.clone();
        card = card.child(render_collapse_footer(
            SharedString::from(format!("tool-run-collapse-{}-{}", row_id, start_index)),
            theme,
            move |_window, cx| {
                if let Some(wb) = wb_footer.upgrade() {
                    wb.update(cx, |wb, cx| {
                        wb.set_tool_run_open(&row_id_footer, start_index, false, cx)
                    });
                }
            },
        ));
    }
    // Right-click on the run's chrome (summary row, the gaps between member
    // cards — the members themselves carry their own menus): copy every
    // command of the run, or every output joined. The same reverse-paint
    // stop as the member cards keeps the row menu out.
    let commands = run
        .iter()
        .filter_map(|p| match p {
            PartView::ToolCall { label, .. } => Some(label.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let outputs = run
        .iter()
        .filter_map(|p| match p {
            PartView::ToolCall { detail, .. } => Some(detail.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    card.id(SharedString::from(format!(
        "tool-run-card-{}-{}",
        row_id, start_index
    )))
    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
    .context_menu(move |menu, _, _| {
        let mut m = menu;
        let commands = commands.clone();
        m = m.item(
            PopupMenuItem::new(t!("chat.copyCommands").into_owned()).on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(commands.clone()));
            }),
        );
        let empty = outputs.trim().is_empty();
        let outputs = outputs.clone();
        m = m.item(
            PopupMenuItem::new(t!("chat.copyOutput").into_owned())
                .disabled(empty)
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(outputs.clone()));
                }),
        );
        m
    })
    .into_any_element()
}

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A window resize leaves both resizable splits holding their stored
        // PIXEL sizes from the old width — taffy's shrink can recover some
        // of it, but the chat column then overflows a narrowed window until
        // a dock toggle happens to re-lay the tree (observed 2026-10-21).
        // Reset both dock states whenever the viewport width changes so the
        // panels re-derive from the current window; the user's drag sizes
        // are the price of correctness here.
        let viewport_w = window.viewport_size().width;
        if self.last_viewport_w != Some(viewport_w) {
            self.last_viewport_w = Some(viewport_w);
            let dock = self.dock_sizes.clone();
            let session = self.session_dock_sizes.clone();
            window.defer(cx, move |_, cx| {
                dock.update(cx, |state, cx| {
                    state.clear();
                    cx.notify();
                });
                session.update(cx, |state, cx| {
                    state.clear();
                    cx.notify();
                });
            });
        }
        if self.clear_composer {
            self.clear_composer = false;
            let composer = self.composer.clone();
            window.defer(cx, move |window, cx| {
                composer.update(cx, |state, cx| state.set_value("", window, cx));
            });
        }
        // The incoming tab's adopted draft (a switch parked the outgoing
        // one — see on_runtime_event): text and staged attachments re-enter
        // together, after any pending clear so a just-sent draft cannot
        // resurrect. Same parked-flag discipline as the prefill below.
        if let Some((text, staged)) = self.composer_restore.take() {
            let composer = self.composer.clone();
            window.defer(cx, move |window, cx| {
                composer.update(cx, |state, cx| state.set_value(&text, window, cx));
            });
            self.staged = staged;
        }
        // The rename sheet's prefill (open_rename deferred it here — the
        // menu click that opened the sheet had no window for set_value).
        if let Some(text) = self.rename_prefill.take() {
            let input = self.rename_input.clone();
            window.defer(cx, move |window, cx| {
                input.update(cx, |state, cx| state.set_value(&text, window, cx));
            });
        }
        if let Some(draft) = self.composer_prefill.take() {
            // editPending's prefill (ChatView `prefill`): text re-enters the
            // composer; drafts re-stage with decoded rasters so the strip
            // shows what a paste would. Enforces the MAX_IMAGES cap the same
            // way stage_inputs does.
            let composer = self.composer.clone();
            let text = draft.text.clone();
            let staged: Vec<StagedImage> = draft
                .images
                .into_iter()
                .take(MAX_IMAGES)
                .map(|d| StagedImage {
                    render: render_image_of(&d),
                    draft: d,
                })
                .collect();
            window.defer(cx, move |window, cx| {
                composer.update(cx, |state, cx| state.set_value(&text, window, cx));
            });
            self.staged = staged;
        }
        // A dropped non-image file or directory appends its path reference
        // to the composer text — read at apply time, so typing since the
        // drop survives — and focuses the composer with the caret at the end.
        if let Some(tail) = self.composer_append.take() {
            let composer = self.composer.clone();
            window.defer(cx, move |window, cx| {
                let focus = composer.update(cx, |state, cx| {
                    let mut text = state.value().to_string();
                    if !text.is_empty() && !text.ends_with(char::is_whitespace) {
                        text.push(' ');
                    }
                    text.push_str(&tail);
                    let (line, character) = caret_position_of(&text, text.len());
                    state.set_value(&text, window, cx);
                    state.set_cursor_position(
                        gpui_kit::base::input::Position::new(line, character),
                        window,
                        cx,
                    );
                    state.focus_handle(cx).clone()
                });
                window.focus(&focus, cx);
            });
        }
        // A committed "/" completion lands the same windowless way: swap the
        // draft, then park the caret right after the inserted command (the
        // TS rAF park — set_value alone would strand it at offset 0).
        if let Some(insert) = self.pending_slash_insert.take() {
            let composer = self.composer.clone();
            window.defer(cx, move |window, cx| {
                composer.update(cx, |state, cx| {
                    state.set_value(insert.text, window, cx);
                    let (line, character) = insert.position;
                    state.set_cursor_position(
                        gpui_kit::base::input::Position::new(line, character),
                        window,
                        cx,
                    );
                });
            });
        }
        // The "/" menu's highlight resets when the query token changes (TS
        // `useEffect([token])`); the token itself is paint-derived, so the
        // compare happens here where &mut self exists.
        let live_token = self.slash_menu(cx).map(|m| m.token);
        if self.slash_token.as_deref() != live_token.as_deref() {
            self.slash_token = live_token;
            self.slash_highlight = 0;
        }
        // The inline approval card reconciles here: its interactive state
        // entities need a window (see reconcile_card).
        self.reconcile_card(window, cx);
        let runtime = self.runtime.clone();
        // The settings overlay (ADR-0014 §1) replaces the workbench
        // surfaces below the status bar, hosting every config page in its
        // content pane. Built before the chain: it needs the window for the
        // rail's collapse verdict.
        let settings_overlay = self
            .settings
            .map(|_| self.render_settings_overlay(window, cx));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .font_family(cx.theme().font_family.clone())
            // Dragged files land anywhere in the workbench: read + sniff off
            // the main thread, stage what decodes (the third entry point
            // after the attach dialog and clipboard paste); what does NOT
            // decode — a plain file, a directory — appends its path to the
            // composer as a reference instead of bouncing.
            .on_drop(cx.listener(|_this, paths: &ExternalPaths, _window, cx| {
                let paths = paths.paths().to_vec();
                let load = cx
                    .background_executor()
                    .spawn(async move { read_dropped_paths(paths) });
                cx.spawn(async move |this, cx| {
                    let (inputs, tail) = load.await;
                    if let Some(entity) = this.upgrade() {
                        let _ = cx.update_entity(&entity, |this, cx| {
                            this.stage_inputs(inputs, cx);
                            if tail.is_some() {
                                this.composer_append = tail;
                                cx.notify();
                            }
                        });
                    }
                })
                .detach();
            }))
            // ⌘Q (and the app menu's Quit item) lands here to close the
            // window; so do ⌘K (session search) and ⌘1..9 (tab selection) —
            // the shortcuts fire from any focus inside the workbench tree.
             .on_action(cx.listener(Self::on_quit_action))
             .on_action(cx.listener(Self::on_focus_search))
             .on_action(cx.listener(Self::on_stop_turn))
             .on_action(cx.listener(Self::on_toggle_terminal))
             .on_action(cx.listener(Self::on_show_about))
             .on_action(cx.listener(Self::on_show_preferences))
             .on_action(cx.listener(Self::on_reopen_closed_tab))
             .on_action(cx.listener(Self::on_relaunch_app))
             .on_action(cx.listener(Self::on_edit_copy))
             .on_action(cx.listener(Self::on_edit_paste))
             .on_action(cx.listener(|this, _: &TerminalPaneNext, window, cx| {
                 this.on_cycle_terminal_pane(true, window, cx)
             }))
             .on_action(cx.listener(|this, _: &TerminalPanePrev, window, cx| {
                 this.on_cycle_terminal_pane(false, window, cx)
             }))
             .on_action(cx.listener(Self::on_select_tab1))
            .on_action(cx.listener(Self::on_select_tab2))
            .on_action(cx.listener(Self::on_select_tab3))
            .on_action(cx.listener(Self::on_select_tab4))
            .on_action(cx.listener(Self::on_select_tab5))
            .on_action(cx.listener(Self::on_select_tab6))
            .on_action(cx.listener(Self::on_select_tab7))
            .on_action(cx.listener(Self::on_select_tab8))
            .on_action(cx.listener(Self::on_select_tab9))
            .child(self.render_status_bar(cx))
            // The content region: the current surface — the dock and chat,
            // or the settings overlay replacing them (every config page
            // lives in its content pane, ADR-0014 §1) — plus the quota
            // drawer riding ON TOP of it. `relative` anchors the drawer;
            // later root siblings (sheets, viewer, dialogs) still paint
            // above it.
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .when_some(
                        if self.settings.is_none() {
                            Some(self.render_dock(cx))
                        } else {
                            None
                        },
                        |this, content| this.child(content),
                    )
                    // The settings overlay: one full-width surface hosting
                    // every section (the driver-side page views below it
                    // feed its content pane).
                    .when_some(settings_overlay, |this, overlay| {
                        this.child(overlay)
                    })
                    // The Git page expanded over the whole content region
                    // (view-local): the same retained `DiffState`, laid out
                    // wide instead of squeezed into the right panel. The
                    // settings overlay replaces it while open.
                    .when(self.git_expanded && self.settings.is_none(), |this| {
                        this.child(self.render_git_overlay(cx))
                    })
                    // The quota drawer floats above whichever surface is
                    // current — the all-providers quota display.
                    .when(self.quota_drawer, |this| {
                        this.child(self.render_quota_drawer(cx))
                    }),
            )
            // The WorkflowGate sheet (J2) sits above the config surfaces —
            // the TS bottom sheet is the topmost layer while open.
            .when(self.workflow_gate_sheet, |this| {
                this.child(self.render_workflow_gate_sheet(cx))
            })
            // The new-session chooser rides ON TOP of whatever surface is
            // below (the TS dialog is a fixed full-screen overlay).
            .when_some(self.snap.new_session.clone(), |this, view| {
                this.child(self.render_new_session(&view, cx))
            })
            // The rename sheet (G1) sits above the chooser — the TS action
            // sheet is the topmost layer while open.
            .when(self.rename_target.is_some(), |this| {
                this.child(self.render_rename_sheet(cx))
            })
            // The session-history dialog (its entry lives in the sessions
            // panel): above the dock and drawers; the file viewer and
            // lightbox stay above it.
            .when(self.snap.history.open, |this| {
                this.child(self.render_history_dialog(cx))
            })
            // Destructive confirmation sheet (delete project / delete session):
            // sits above the history dialog so confirmations opened from inside
            // it render on top.
            .when_some(self.confirm_action.clone(), |this, action| {
                this.child(self.render_confirm_sheet(&action, cx))
            })
            // The per-turn file-change detail and rewind dialog (V2
            // `_zcode/rewind/*`): rides above the history dialog, below the
            // file viewer and lightbox.
            .when_some(
                self.snap.active.as_ref().and_then(|t| t.change_detail.clone()),
                |this, detail| {
                    this.child(crate::change_detail_dialog::render_change_detail_dialog(
                        &detail,
                        &self.expanded_change_files,
                        &self.change_diffs,
                        &runtime,
                        &cx.entity().downgrade(),
                        cx.theme(),
                    ))
                },
            )
            // Background task detail dialog (Shell output / Subagent transcript /
            // Workflow status + Stop/Dismiss controls).
            .when_some(
                self.background_detail.as_deref().and_then(|open_key| {
                    self.snap.active.as_ref().and_then(|tab| {
                        tab.background
                            .iter()
                            .find(|item| item.key() == open_key)
                            .cloned()
                            .map(|task| {
                                let child_messages = match &task {
                                    protocol::background::BackgroundTask::Subagent(sub) => tab
                                        .child_transcripts
                                        .get(&sub.session_id)
                                        .cloned()
                                        .unwrap_or_default(),
                                    _ => Vec::new(),
                                };
                                (
                                    task,
                                    child_messages,
                                    tab.instance_id.clone(),
                                    tab.session_id.clone(),
                                )
                            })
                    })
                }),
                |this, (task, child_messages, instance_id, session_id)| {
                    this.child(
                        crate::background_detail_dialog::render_background_detail_dialog(
                            &task,
                            &child_messages,
                            instance_id.as_deref(),
                            session_id.as_deref(),
                            &self.background_detail_expanded,
                            &self.background_detail_scroll,
                            &runtime,
                            &cx.entity().downgrade(),
                            cx.theme(),
                        ),
                    )
                },
            )
            // The held-queue choice modal (V2 `InputRouting::Choice` /
            // `heldQueueDispositionRequired`): asks clear-or-keep when a prompt
            // lands on a paused queue with waiting items.
            .when_some(
                self.snap
                    .active
                    .as_ref()
                    .and_then(|t| t.held_queue_choice.clone().map(|c| (c, t.server_queue.clone()))),
                |this, (choice, items)| {
                    this.child(crate::held_queue_dialog::render_held_queue_dialog(
                        &choice,
                        &items,
                        &runtime,
                        cx.theme(),
                    ))
                },
            )
            // The file viewer (F3) is the topmost layer — the TS FileViewer
            // full-screen reader; later siblings paint above, so this goes
            // last.
            .when_some(self.snap.files.viewing.clone(), |this, view| {
                // The viewer's local affordances (mobile FileViewer header):
                // an absolute path exists only where the hub is loopback AND
                // a listing names the workspace root (the canLocal pair).
                let local_abs = self
                    .snap
                    .hub_addr
                    .as_deref()
                    .filter(|addr| is_loopback_hub(addr))
                    .zip(self.snap.files.listing.as_ref().map(|l| l.root.clone()))
                    .map(|(_, root)| absolute_dir(&root, &view.path));
                let md_source = matches!(&self.file_md_source, Some((p, true)) if *p == view.path);
                this.child(render_file_viewer(
                    &view,
                    &runtime,
                    &cx.entity().downgrade(),
                    local_abs,
                    md_source,
                    cx,
                ))
            })
            // The lightbox (K2) rides the kit's DEFERRED layer — it paints
            // above every non-deferred element regardless of tree order, so
            // no later sibling can overpaint it (the gpui-kit no-z-index
            // rule; same mechanism the kit's dialogs use).
            .when(self.lightbox.is_some(), |this| {
                this.child(self.render_lightbox(window, cx))
            })
            // The About modal (req 2.7): the lightbox's deferred overlay
            // shape.
            .when(self.about_open, |this| {
                this.child(self.render_about_dialog(window, cx))
            })
    }
}

impl Workbench {
    pub(crate) fn toggle_change_file(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.expanded_change_files.remove(&path) {
            self.expanded_change_files.insert(path);
        }
        cx.notify();
    }

    /// The overlay drawer: slides out from the LEFT, flush against the rail
    /// (its toggle stays clickable), floating over whatever surface is
    /// current WITHOUT reflowing or replacing it — the rail buttons sit
    /// beside the surface they open, so the drawer opens on their side.
    /// Non-modal by design — no backdrop, so the UI beside it stays fully
    /// interactive; the X, Esc, and the rail toggle close it. Later root
    /// siblings (sheets, file viewer) and the deferred layers (lightbox)
    /// paint above.
    /// The all-providers quota drawer (the one drawer left): slides out
    /// beside the rail, floating above the current surface. The refresh
    /// rides the header; the body is pure content from the shared card
    /// renderer.
    fn render_quota_drawer(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let refresh = self.runtime.clone();
        let header_trail = Button::new("quota-refresh")
            .ghost()
            .xsmall()
            .icon(IconName::RefreshCw)
            .tooltip(t!("quota.refresh").into_owned())
            .on_click(move |_, _, _| refresh.send(UiCommand::RefreshQuota))
            .into_any_element();
        div()
            .id("drawer-quota")
            .test_support()
            .flex()
            .flex_col()
            .absolute()
            .top_0()
            .left(px(RAIL_WIDTH))
            .bottom_0()
            .w(px(DRAWER_WIDTH))
            .flex_none()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .shadow_lg()
            // The panel swallows clicks inside it — nothing beneath reacts
            // through the drawer. Same containment for the wheel, and it
            // OCCLUDES: a scroll container never stops propagation, so a
            // wheel at the drawer list's end chained into the sessions panel
            // underneath (2026-10-21). A BlockMouse hitbox ends the hit test
            // at itself, so the panels behind stop answering scroll; the
            // drawer's own deeper scrollers are collected first and keep
            // scrolling.
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_scroll(|_, _, cx| {
                cx.stop_propagation();
            })
            .occlude()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .h_9()
                    .px_2()
                    .flex_none()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(ui_text(13.))
                            .text_color(theme.foreground)
                            .child(t!("quota.title").into_owned()),
                    )
                    .child(header_trail)
                    .child(
                        Button::new("drawer-close")
                            .ghost()
                            .xsmall()
                            .icon(KitIconName::X)
                            .tooltip(t!("panel.close"))
                            .on_click(move |_, _, cx| {
                                wb.update(cx, |wb, cx| wb.toggle_quota_drawer(cx));
                            }),
                    ),
            )
            .child(crate::quota_card::render_quota_drawer_body(
                &self.snap.quota_card,
                &theme,
            ))
            .into_any_element()
    }

    /// The image lightbox overlay (K2, ChatView's Lightbox simplified): a
    /// near-black backdrop with the raster contained, Esc or a backdrop
    /// click closes. Mounted through `deferred(anchored(...))` — the kit's
    /// overlay layer, never sibling paint order.
    fn render_lightbox(&self, window: &mut Window, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let Some(boxed) = self.lightbox.as_ref() else {
            return div().into_any_element();
        };
        let viewport = window.viewport_size();
        // Pixel caps off the viewport (relative() here resolves against the
        // auto-sized card, which has no definite size to be relative TO).
        let cap_w = (viewport.width * 0.9).max(px(120.));
        let cap_h = (viewport.height * 0.85).max(px(120.));
        // The card swallows its own click so an inspect drag does not
        // dismiss; anything else on the backdrop closes.
        let card = div()
            .id("lightbox-card")
            .test_support()
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .min_w_0()
            .max_w(cap_w)
            .max_h(cap_h)
            .p_2()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                img(boxed.src.clone())
                    .max_w(cap_w)
                    .max_h(cap_h)
                    .object_fit(gpui::ObjectFit::Contain),
            )
            .when_some(boxed.caption.clone(), |this, caption| {
                this.child(
                    div()
                        .id("lightbox-caption")
                        .test_support()
                        .min_w_0()
                        .truncate()
                        .text_size(ui_text(12.))
                        .text_color(theme.muted_foreground)
                        .child(caption),
                )
            });
        let backdrop = div()
            .id("lightbox-backdrop")
            .on_scroll(|_, _, cx| {
                cx.stop_propagation();
            })
            // A modal: nothing behind it answers a scroll through it. The
            // card's own hitboxes are inserted later (deeper), so they stay
            // live; the BlockMouse hitbox only cuts the surfaces behind.
            .occlude()
            .test_support()
            .flex()
            .items_center()
            .justify_center()
            .absolute()
            .top_0()
            .left_0()
            .w(viewport.width)
            .h(viewport.height)
            .bg(gpui::black().opacity(0.85))
            .on_mouse_down(MouseButton::Left, {
                let wb = wb.clone();
                move |_, _, cx| {
                    wb.update(cx, |this, cx| {
                        this.lightbox = None;
                        cx.notify();
                    });
                }
            })
            .child(card);
        deferred(
            anchored()
                .anchor(Anchor::TopLeft)
                .position(point(px(0.), px(0.)))
                .child(backdrop),
        )
        // Priority 2: above the slash menu's 1, so the modal backdrop both
        // covers the menu and wins its hit-tests (deferred draws sort by
        // priority ascending — the no-z-index rule's overlay discipline).
        .with_priority(2)
        .into_any_element()
    }

    /// The About modal (req 2.7): app name, version, and the hub's version —
    /// the lightbox's overlay shape.
    fn render_about_dialog(&self, window: &mut Window, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let viewport = window.viewport_size();
        let hub = self
            .snap
            .hub_version
            .as_deref()
            .filter(|_| matches!(self.snap.phase, Phase::Connected))
            .map(|v| format!(" · hub {v}"))
            .unwrap_or_default();
        let card = div()
            .id("about-dialog")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .w_full()
            .max_w(px(380.))
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .text_size(ui_text(14.))
                    .text_color(theme.foreground)
                    .child("ZCode ACP"),
            )
            .child(
                div()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(fill(
                        &t!("about.version"),
                        &[(
                            "version",
                            &format!("{}{}", env!("CARGO_PKG_VERSION"), hub),
                        )],
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .child(
                        Button::new("about-close")
                            .primary()
                            .small()
                            .label(t!("common.close").into_owned())
                            .on_click({
                                let wb = wb.clone();
                                move |_, _, cx| {
                                    wb.update(cx, |this, cx| {
                                        this.about_open = false;
                                        cx.notify();
                                    });
                                }
                            }),
                    ),
            );
        let backdrop = div()
            .id("about-backdrop")
            .occlude()
            .test_support()
            .flex()
            .items_center()
            .justify_center()
            .absolute()
            .top_0()
            .left_0()
            .w(viewport.width)
            .h(viewport.height)
            .bg(gpui::black().opacity(0.55))
            .on_mouse_down(MouseButton::Left, {
                let wb = wb.clone();
                move |_, _, cx| {
                    wb.update(cx, |this, cx| {
                        this.about_open = false;
                        cx.notify();
                    });
                }
            })
            .child(card);
        deferred(
            anchored()
                .anchor(Anchor::TopLeft)
                .position(point(px(0.), px(0.)))
                .child(backdrop),
        )
        .with_priority(2)
        .into_any_element()
    }

    /// The rename sheet (G1, TS SessionList's action sheet in rename mode):
    /// a prefilled single-line draft; Save dispatches the UiCommand and
    /// closes (the driver owns trim/cap; the toast owns the outcome). Esc
    /// and the backdrop close without sending.
    fn render_rename_sheet(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let can_save = !self.rename_input.read(cx).value().trim().is_empty();
        let card = div()
            .id("rename-card")
            .flex()
            .flex_col()
            .gap_2()
            .w_full()
            .max_w(px(420.))
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            // The card swallows the press and the click (the sheet's own
            // close): a text-selection drag that starts here and releases
            // past the card would leave only the mouse-up on the backdrop,
            // whose click handler then closes the sheet mid-selection.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(ui_text(13.))
                    .text_color(theme.foreground)
                    .child(t!("chat.renameSession").into_owned()),
            )
            .child(
                div()
                    .min_w_0()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(t!("chat.renameSessionHint").into_owned()),
            )
            .child(Input::new(&self.rename_input).small())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("rename-cancel")
                            .secondary()
                            .small()
                            .label(t!("common.cancel").into_owned())
                            .on_click({
                                let wb = wb.clone();
                                move |_, _, cx| {
                                    wb.update(cx, |wb, cx| {
                                        wb.rename_target = None;
                                        cx.notify();
                                    })
                                }
                            }),
                    )
                    .child(
                        Button::new("rename-save")
                            .primary()
                            .small()
                            .label(t!("common.save").into_owned())
                            .disabled(!can_save)
                            .on_click({
                                let wb = wb.clone();
                                move |_, _, cx| wb.update(cx, |wb, cx| wb.submit_rename(cx))
                            }),
                    ),
            );
        div()
            .id("rename-sheet")
            .test_support()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .bg(theme.background.opacity(0.65))
            // A modal — see the history dialog: the wheel must not reach the
            // surfaces behind it once the sheet's own list ends, and a
            // BlockMouse hitbox ends the hit test here (the card's deeper
            // hitboxes are collected first and stay live).
            .occlude()
            .on_click({
                let wb = wb.clone();
                move |_, _, cx| {
                    wb.update(cx, |wb, cx| {
                        wb.rename_target = None;
                        cx.notify();
                    })
                }
            })
            .child(card)
            .into_any_element()
    }

    /// Destructive confirmation sheet for deleting a project or deleting a
    /// session from history. Esc and the backdrop cancel without sending.
    fn render_confirm_sheet(&self, action: &ConfirmAction, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let wb = cx.entity();
        let (heading, subtitle, hint, confirm_label) = match action {
            ConfirmAction::DeleteProject { workspace_path } => (
                t!("historyDialog.deleteProject").into_owned(),
                Some(project_name(workspace_path)),
                t!("historyDialog.deleteProjectHint").into_owned(),
                t!("historyDialog.deleteProject").into_owned(),
            ),
            ConfirmAction::DeleteSession { title, .. } => (
                t!("chat.deleteSession").into_owned(),
                Some(title.clone()),
                t!("chat.deleteSessionHint").into_owned(),
                t!("chat.deleteSession").into_owned(),
            ),
        };
        let mut card = div()
            .id("confirm-card")
            .flex()
            .flex_col()
            .gap_2()
            .w_full()
            .max_w(px(440.))
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(ui_text(13.))
                    .text_color(theme.foreground)
                    .child(heading),
            );
        if let Some(sub) = subtitle.filter(|s| !s.is_empty()) {
            card = card.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(ui_text(12.))
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.foreground)
                    .child(sub),
            );
        }
        card = card
            .child(
                div()
                    .min_w_0()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(hint),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .justify_end()
                    .pt_1()
                    .child(
                        Button::new("confirm-cancel")
                            .secondary()
                            .small()
                            .label(t!("common.cancel").into_owned())
                            .on_click({
                                let wb = wb.clone();
                                move |_, _, cx| {
                                    wb.update(cx, |wb, cx| {
                                        wb.confirm_action = None;
                                        cx.notify();
                                    })
                                }
                            }),
                    )
                    .child(
                        Button::new("confirm-submit")
                            .danger()
                            .small()
                            .label(confirm_label)
                            .on_click({
                                let wb = wb.clone();
                                move |_, _, cx| wb.update(cx, |wb, cx| wb.submit_confirm(cx))
                            }),
                    ),
            );
        div()
            .id("confirm-sheet")
            .test_support()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .bg(theme.background.opacity(0.65))
            .occlude()
            .on_click({
                let wb = wb.clone();
                move |_, _, cx| {
                    wb.update(cx, |wb, cx| {
                        wb.confirm_action = None;
                        cx.notify();
                    })
                }
            })
            .child(card)
            .into_any_element()
    }

    /// The new-session chooser (TS ProjectCreateDialog): a modal overlay —
    /// the hub's known projects, with a browse mode walking the machine's
    /// directories. Picking incubates a serve bridge for that workspace and
    /// opens a fresh session tab in it, so a new session is never a mystery
    /// about WHICH directory it belongs to.
    fn render_new_session(&self, view: &NewSessionView, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let runtime = self.runtime.clone();
        let creating = view.creating.clone();

        let mut card = div()
            .flex()
            .flex_col()
            .gap_2()
            .w_full()
            .max_w(px(560.))
            .max_h(px(500.))
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.title_bar);

        // Header: mode title, the browse/projects switch, close.
        card = card.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(ui_text(14.))
                        .text_color(theme.foreground)
                        .child(if view.browse.is_some() {
                            t!("projectDialog.browse").into_owned()
                        } else {
                            t!("projectDialog.title").into_owned()
                        }),
                )
                .child(div().flex_1())
                .when(view.browse.is_none(), |this| {
                    this.child(
                        Button::new("ns-browse")
                            .ghost()
                            .xsmall()
                            .label(t!("projectDialog.browseBtn").into_owned())
                            .tooltip(t!("projectDialog.browseHint"))
                            .on_click({
                                let runtime = runtime.clone();
                                move |_, _, _| {
                                    runtime.send(UiCommand::NewSessionBrowse { path: None })
                                }
                            }),
                    )
                })
                .when(view.browse.is_some(), |this| {
                    this.child(
                        Button::new("ns-projects")
                            .ghost()
                            .xsmall()
                            .label(t!("projectDialog.projects").into_owned())
                            .tooltip(t!("projectDialog.backToProjects"))
                            .on_click({
                                let runtime = runtime.clone();
                                move |_, _, _| runtime.send(UiCommand::NewSessionCloseBrowse)
                            }),
                    )
                })
                .child(
                    Button::new("ns-close")
                        .ghost()
                        .xsmall()
                        .icon(IconName::CircleX)
                        .tooltip(t!("projectDialog.closeEsc"))
                        .on_click({
                            let runtime = runtime.clone();
                            move |_, _, _| runtime.send(UiCommand::NewSessionToggle)
                        }),
                ),
        );

        // The engine picker (server ADR-0040): only the engines this release
        // supports AND whose probe lets them be picked. The default engine
        // alone means no picker at all — the sheet then reads exactly as it
        // did. It never waits for the catalog: the default engine is picked
        // and creatable at once, and the picker appears when the answer lands.
        if view.offered.len() > 1 {
            let busy = view.creating.is_some();
            let mut bar = div()
                .id("ns-engine-bar")
                .test_support()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(ui_text(12.))
                        .text_color(theme.muted_foreground)
                        .child(t!("engines.label").into_owned()),
                );
            for engine in &view.offered {
                let runtime = self.runtime.clone();
                let kind = engine.kind.clone();
                let picked = kind == view.picked_kind();
                let mut btn = Button::new(SharedString::from(format!("ns-engine-{}", kind)))
                    .xsmall()
                    .label(engine.label.clone())
                    .disabled(busy)
                    .on_click(move |_, _, _| {
                        runtime.send(UiCommand::NewSessionPickEngine {
                            engine: Some(kind.clone()),
                        })
                    });
                btn = if picked {
                    btn.primary()
                } else {
                    btn.secondary()
                };
                bar = bar.child(btn);
            }
            bar = bar.child(
                Button::new("ns-engine-refresh")
                    .ghost()
                    .xsmall()
                    .icon(IconName::RefreshCw)
                    .tooltip(t!("engines.refresh"))
                    .disabled(view.engines_loading || busy)
                    .on_click({
                        let runtime = runtime.clone();
                        move |_, _, _| runtime.send(UiCommand::EnginesRefresh)
                    }),
            );
            card = card.child(bar);
            let detail = view
                .offered
                .iter()
                .find(|e| e.kind == view.picked_kind())
                .map(engine_detail)
                .unwrap_or_default();
            if !detail.is_empty() {
                card = card.child(
                    div()
                        .text_size(ui_text(10.))
                        .text_color(theme.muted_foreground)
                        .child(detail),
                );
            }
        }

        // The known-projects filter (TS ProjectCreateDialog's input) — only
        // meaningful in projects mode; browse mode walks the whole machine.
        if view.browse.is_none() {
            card = card.child(
                div()
                    .px_1()
                    .child(Input::new(&self.new_session_filter).small()),
            );
        }

        // The scrollable list: browse mode or the known-projects list builds
        // a plain column; the wrapper owns the id (scroll state).
        let content = if let Some(browse) = &view.browse {
            self.render_ns_browse(browse, creating.as_deref(), cx)
        } else {
            let mut list = div().flex().flex_col().gap_1();
            // Known projects: the hub's whitelist, one row per workspace.
            if let Some(err) = &view.error {
                list = list.child(
                    div()
                        .text_size(ui_text(12.))
                        .text_color(theme.warning_foreground)
                        .child(err.clone()),
                );
            }
            match &view.projects {
                None => {
                    list = list.child(
                        div()
                            .text_size(ui_text(13.))
                            .text_color(theme.muted_foreground)
                            .child(t!("projectDialog.loading").into_owned()),
                    );
                }
                Some(projects) if projects.is_empty() => {
                    list = list.child(
                        div()
                            .text_size(ui_text(13.))
                            .text_color(theme.muted_foreground)
                            .child(t!("projectDialog.noProjectsYet").into_owned()),
                    );
                }
                Some(projects) => {
                    let q = self
                        .new_session_filter
                        .read(cx)
                        .value()
                        .trim()
                        .to_lowercase();
                    let rows: Vec<_> = projects
                        .iter()
                        .filter(|p| q.is_empty() || p.workspace_path.to_lowercase().contains(&q))
                        .collect();
                    if rows.is_empty() {
                        list = list.child(
                            div()
                                .id("ns-no-match")
                                .test_support()
                                .text_size(ui_text(13.))
                                .text_color(theme.muted_foreground)
                                .child(format!("no project matches \"{q}\"")),
                        );
                    }
                    for p in rows {
                        let runtime = runtime.clone();
                        let workspace_path = p.workspace_path.clone();
                        let busy = creating.as_deref() == Some(workspace_path.as_str());
                        let name = workspace_path
                            .rsplit('/')
                            .next()
                            .unwrap_or(workspace_path.as_str())
                            .to_string();
                        let mut row = div()
                            .id(SharedString::from(format!("ns-project-{workspace_path}")))
                            .test_support()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py(px(6.))
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|h| h.bg(crate::ui_tokens::hover_bg()))
                            .on_click({
                                let runtime = runtime.clone();
                                let ws = workspace_path.clone();
                                move |_, _, _| {
                                    runtime.send(UiCommand::NewSessionCreate {
                                        workspace_path: ws.clone(),
                                    })
                                }
                            });
                        row = row.child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .flex_1()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(ui_text(13.))
                                        .text_color(theme.foreground)
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(ui_text(10.))
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme.muted_foreground)
                                        .child(workspace_path.clone()),
                                ),
                        );
                        row = row.child(
                            div()
                                .flex_none()
                                .text_size(ui_text(10.))
                                .text_color(if busy {
                                    theme.accent
                                } else {
                                    theme.muted_foreground
                                })
                                .child(if busy {
                                    "creating…".to_string()
                                } else {
                                    project_meta_line(p.sessions, p.last_active)
                                }),
                        );
                        list = list.child(row);
                    }
                }
            }
            list
        };
        card = card.child(
            div()
                .id("ns-body")
                .flex()
                .flex_col()
                .min_h_0()
                .overflow_y_scroll()
                .child(content),
        );

        div()
            .id("new-session-overlay")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .bg(theme.background.opacity(0.65))
            // Wheel containment, and OCCLUDE: gpui's scroll containers never
            // stop propagation, so a wheel at the card's list end used to
            // chain into the sessions panel below the overlay. The BlockMouse
            // hitbox ends the hit test at the overlay, so the surfaces behind
            // report should_handle_scroll() == false; the card's own deeper
            // scrollers are collected first and keep scrolling.
            .on_scroll(|_, _, cx| {
                cx.stop_propagation();
            })
            .occlude()
            .child(card)
            .into_any_element()
    }

    /// The browse mode's directory listing (TS ProjectCreateDialog browse):
    /// resolved path, "start here" gated on `creatable`, parent navigation,
    /// subdirectory rows, and the truncated-list note.
    fn render_ns_browse(
        &self,
        browse: &FsBrowseView,
        creating: Option<&str>,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let theme = cx.theme();
        let runtime = self.runtime.clone();
        let mut body = div().flex().flex_col().gap_1();
        body = body.child(
            div()
                .min_w_0()
                .truncate()
                .text_size(ui_text(10.))
                .font_family(theme.mono_font_family.clone())
                .text_color(theme.muted_foreground)
                .child(if browse.loading {
                    "reading…".to_string()
                } else {
                    browse.path.clone()
                }),
        );
        if let Some(err) = &browse.error {
            body = body.child(
                div()
                    .text_size(ui_text(12.))
                    .text_color(theme.warning_foreground)
                    .child(err.clone()),
            );
        }
        // Start here — only where the hub allows a session (creatable).
        let busy_here = creating == Some(browse.path.as_str());
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .py_1()
                .child(
                    Button::new("ns-start-here")
                        .primary()
                        .small()
                        .label(t!("projectDialog.startHere").into_owned())
                        .disabled(!browse.creatable || creating.is_some())
                        .tooltip(t!("projectDialog.notAllowedShort"))
                        .on_click({
                            let runtime = runtime.clone();
                            let ws = browse.path.clone();
                            move |_, _, _| {
                                runtime.send(UiCommand::NewSessionCreate {
                                    workspace_path: ws.clone(),
                                })
                            }
                        }),
                )
                .when(busy_here, |this| {
                    this.child(
                        div()
                            .text_size(ui_text(12.))
                            .text_color(theme.accent)
                            .child(t!("projectDialog.creating").into_owned()),
                    )
                })
                .when(!browse.creatable, |this| {
                    this.child(
                        div()
                            .text_size(ui_text(10.))
                            .text_color(theme.muted_foreground)
                            .child(t!("projectDialog.notAllowedRow").into_owned()),
                    )
                }),
        );
        if let Some(parent) = &browse.parent {
            let runtime = runtime.clone();
            let parent_label = parent.clone();
            let parent = parent.clone();
            body = body.child(
                div()
                    .id("ns-parent")
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|h| h.bg(crate::ui_tokens::hover_bg()))
                    .on_click(move |_, _, _| {
                        runtime.send(UiCommand::NewSessionBrowse {
                            path: Some(parent.clone()),
                        })
                    })
                    .child(
                        div()
                            .flex_none()
                            .text_size(ui_text(12.))
                            .text_color(theme.muted_foreground)
                            .child("↑"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(ui_text(12.))
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.muted_foreground)
                            .child(parent_label),
                    ),
            );
        }
        if !browse.loading && browse.entries.is_empty() && browse.error.is_none() {
            body = body.child(
                div()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(t!("projectDialog.emptyDir").into_owned()),
            );
        }
        for name in &browse.entries {
            let runtime = runtime.clone();
            let path = format!("{}/{}", browse.path.trim_end_matches('/'), name);
            body = body.child(
                div()
                    .id(SharedString::from(format!("ns-dir-{path}")))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|h| h.bg(crate::ui_tokens::hover_bg()))
                    .on_click({
                        let runtime = runtime.clone();
                        let path = path.clone();
                        move |_, _, _| {
                            runtime.send(UiCommand::NewSessionBrowse {
                                path: Some(path.clone()),
                            })
                        }
                    })
                    .child(
                        div()
                            .flex_none()
                            .text_size(ui_text(12.))
                            .text_color(theme.muted_foreground)
                            .child("▸"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(ui_text(13.))
                            .text_color(theme.foreground)
                            .child(name.clone()),
                    ),
            );
        }
        if browse.truncated {
            body = body.child(
                div()
                    .text_size(ui_text(10.))
                    .text_color(theme.muted_foreground)
                    .child(t!("projectDialog.listTruncated").into_owned()),
            );
        }
        body
    }
}

/// Pure-logic units of batch E: the TUI-parity formatters and the
/// task-notification parser.
#[cfg(test)]
mod display_unit_tests {
    // Explicit imports only (the file-root kit glob shadows #[test]).
    use super::{
        context_pct, fmt_context, fmt_tokens, parse_task_notification, PartView, RowModel,
    };
    use protocol::chat::ChatRole;

    fn plain_row(text: &str) -> RowModel {
        RowModel {
            id: "m1".to_string(),
            role: ChatRole::User,
            collapsed: false,
            parts: vec![PartView::Plain {
                text: text.to_string(),
            }],
            mid: None,
            file_changes: None,
            turn_ref: None,
        }
    }

    #[test]
    fn token_formatting_matches_the_tui_dock() {
        // ChatScreen.tsx fmtTokens: >=100 of the unit rounds to an integer
        // (`128000` -> `128K`), below keeps one decimal (`1.0M`).
        assert_eq!(fmt_tokens(999), "999");
        assert_eq!(fmt_tokens(1_000), "1.0K");
        assert_eq!(fmt_tokens(12_800), "12.8K");
        assert_eq!(fmt_tokens(128_000), "128K");
        assert_eq!(fmt_tokens(1_000_000), "1.0M");
        assert_eq!(fmt_tokens(1_500_000), "1.5M");
        assert_eq!(fmt_tokens(128_000_000), "128M");
    }

    #[test]
    fn context_gauge_clamps_and_formats() {
        assert_eq!(fmt_context(175_000, 1_000_000), "17.5%/1.0M");
        assert_eq!(fmt_context(1_200_000, 1_000_000), "100.0%/1.0M");
        // size 0 never paints on the TS side; the formatter stays total.
        assert_eq!(fmt_context(0, 0), "100.0%/0");
        // The composer stat's enriched head (batch S): the percent comes
        // from the same clamp, the absolute pair rides after it.
        assert_eq!(context_pct(175_000, 1_000_000), 17.5);
        assert_eq!(context_pct(1_200_000, 1_000_000), 100.0);
    }

    #[test]
    fn task_notification_parses_status_and_summary() {
        let (status, summary) = parse_task_notification(
            "<task-notification>\n <status> completed </status>\n <summary>build ok</summary>\n</task-notification>",
        )
        .expect("a full block parses");
        assert_eq!(status, "completed");
        assert_eq!(summary, "build ok");
        // Missing tags yield empty strings, not None.
        let (status, summary) =
            parse_task_notification("<task-notification>plain</task-notification>").unwrap();
        assert_eq!((status.as_str(), summary.as_str()), ("", ""));
    }

    #[test]
    fn non_notification_text_is_not_a_notice() {
        assert!(parse_task_notification("just a question").is_none());
        assert!(parse_task_notification(
            "prefix <task-notification><status>x</status></task-notification>"
        )
        .is_none());
        assert!(parse_task_notification(
            "<task-notification><status>x</status></task-notification> suffix"
        )
        .is_none());
        // A nested tag inside <status> breaks the TS `[^<]*?` match.
        let (status, _) = parse_task_notification(
            "<task-notification><status>a<b</status><summary>s</summary></task-notification>",
        )
        .unwrap();
        assert_eq!(status, "");
    }

    #[test]
    fn row_plain_text_concatenates_only_text_parts() {
        let mut row = plain_row("one");
        row.parts.push(PartView::ImageStub);
        row.parts.push(PartView::Plain {
            text: "two".to_string(),
        });
        // The TS join("") has no separator.
        assert_eq!(super::row_plain_text(&row), "onetwo");
    }

    #[test]
    fn tool_display_name_flattens_newlines_and_caps() {
        // A heredoc command's title carries real newlines — the summary row
        // is one line, so whitespace runs collapse.
        let flat = super::tool_display_name("Bash: cat <<'EOF'\nimport json\nEOF");
        assert!(!flat.contains('\n'));
        assert_eq!(flat, "Bash: cat <<'EOF' import json EOF");
        // Long titles cap with an ellipsis instead of measuring/rendering
        // thousands of chars every frame.
        let long = "x".repeat(400);
        let capped = super::tool_display_name(&long);
        assert!(capped.chars().count() <= 241);
        assert!(capped.ends_with('…'));
    }

    #[test]
    fn config_option_view_matches_the_normalized_spelling_and_falls_back_to_bare_ids() {
        let choice = |value: &str, name: &str| protocol::acp::ConfigOptionChoice {
            value: value.into(),
            name: name.into(),
        };
        let builtin_value = "builtin:bigmodel-coding-plan\\GLM-5.3-Flash";
        let mut opt = protocol::acp::ConfigOption {
            id: "model".into(),
            name: Some("Model".into()),
            category: None,
            current_value: Some(builtin_value.into()),
            options: Some(vec![choice(builtin_value, "GLM-5.3-Flash")]),
        };
        // A current value the choices list → the choice's name, checked.
        let (current, choices) = super::config_option_view(&opt);
        assert_eq!(current, "GLM-5.3-Flash");
        assert!(choices[0].2, "exact match is active");
        // The runtime's `account:` spelling of the SAME model (the mid-turn
        // state.updated dialect) normalizes onto the `builtin:` choice: the
        // label is the choice's name and the checkmark survives (user,
        // 2026-11-06) — display-side only, the wire value stays as sent.
        opt.current_value = Some("account:bigmodel-individual-coding-plan\\GLM-5.3-Flash".into());
        let (current, choices) = super::config_option_view(&opt);
        assert_eq!(current, "GLM-5.3-Flash");
        assert!(choices[0].2, "the provider-normalized match is active");
        // A genuinely unknown value reads as the bare model id — the raw
        // `providerId\modelId` pair is never a name.
        opt.current_value = Some("builtin:bigmodel-coding-plan\\GLM-9.9".into());
        assert_eq!(super::config_option_view(&opt).0, "GLM-9.9");
        // No choices at all → the same bare-id fallback; unset → the dash.
        opt.options = None;
        assert_eq!(super::config_option_view(&opt).0, "GLM-9.9");
        opt.current_value = None;
        assert_eq!(super::config_option_view(&opt).0, "—");
    }

    #[test]
    fn tool_run_summary_dedupes_names_and_folds_status() {
        let part = |label: &str, status: &str| PartView::ToolCall {
            label: label.into(),
            status: status.to_string(),
            detail_head: String::new(),
            detail: String::new(),
            fold_kind: None,
            kind: None,
            raw_input: String::new(),
            partial_input: String::new(),
            expanded: false,
            diff_src: Vec::new(),
            diffs: Vec::new(),
            diff_states: Vec::new(),
        };
        let run = vec![
            part("Bash: npm test", "completed"),
            part("Read: /tmp/a.ts", "completed"),
            part("Bash: ls", "completed"),
        ];
        let (names, running, failed) = super::tool_run_summary(&run);
        assert_eq!(names, vec!["Bash", "Read"]);
        assert!(!running && !failed);

        // A pending or in-flight call keeps the run live.
        let live = vec![part("Bash: x", "completed"), part("Read: y", "in_progress")];
        let (_, running, failed) = super::tool_run_summary(&live);
        assert!(running && !failed);

        // A failed call marks the run failed without faking liveness.
        let broken = vec![part("Bash: x", "completed"), part("Read: y", "failed")];
        let (_, running, failed) = super::tool_run_summary(&broken);
        assert!(!running && failed);
    }
}

/// Batch K pure units: the "/" completion's caret token scan, the "$"-aware
/// prefix matcher, and the post-commit caret park arithmetic.
#[cfg(test)]
mod slash_unit_tests {
    // Explicit imports only (the file-root kit glob shadows #[test]).
    use super::{caret_position_of, slash_matches, slash_token_range};
    use protocol::acp::SlashCommand;

    fn cmd(name: &str) -> SlashCommand {
        SlashCommand {
            name: name.to_string(),
            description: None,
            input: None,
        }
    }

    #[test]
    fn token_scan_takes_the_word_around_the_caret() {
        // Mid-word caret: the whole word.
        assert_eq!(slash_token_range("hello /wor", 10), Some((6, 10)));
        // Any word position completes — a slash mid-draft is still a token
        // (only the harness executes start-of-draft commands).
        assert_eq!(slash_token_range("run /new now", 6), Some((4, 8)));
        // A caret on the NEXT word's start edge sees no word yet ("" in TS);
        // mid-word still completes.
        assert_eq!(slash_token_range("hi /cmd", 3), None);
        assert_eq!(slash_token_range("hi /cmd", 6), Some((3, 7)));
        // Non-slash words never complete.
        assert_eq!(slash_token_range("hello", 2), None);
        // Bare "/" at the caret is a token (empty query lists everything).
        assert_eq!(slash_token_range("/", 1), Some((0, 1)));
        // The scan respects char boundaries (multibyte neighbors).
        assert_eq!(slash_token_range("哈 /tdd", 6), Some((4, 8)));
    }

    #[test]
    fn matcher_strips_the_dollar_on_both_sides_and_keeps_order() {
        let commands = vec![cmd("plan"), cmd("$tdd"), cmd("Prompt")];
        let names = |token: &str| {
            slash_matches(token, &commands)
                .into_iter()
                .map(|c| c.name)
                .collect::<Vec<_>>()
        };
        // Empty query: every command, bridge order.
        assert_eq!(names("/"), vec!["plan", "$tdd", "Prompt"]);
        // "$tdd" matches a plain "/td" (marker stripped on both sides) and
        // the explicit "/$t" spelling alike.
        assert_eq!(names("/td"), vec!["$tdd"]);
        assert_eq!(names("/$t"), vec!["$tdd"]);
        // Prefix matching is case-insensitive.
        assert_eq!(names("/PR"), vec!["Prompt"]);
        // No match: empty.
        assert!(names("/zz").is_empty());
    }

    #[test]
    fn caret_park_counts_lines_and_characters() {
        assert_eq!(caret_position_of("/cmd rest", 5), (0, 5));
        assert_eq!(caret_position_of("one\ntwo /cmd", 10), (1, 6));
        // Multibyte chars count as one character.
        assert_eq!(caret_position_of("哈\n/tdd x", 6), (1, 2));
        // Offset at 0 parks at the origin.
        assert_eq!(caret_position_of("abc", 0), (0, 0));
    }
}

/// Headless UI checks for the newest chrome — the only window tests kept
/// (the rest of the surface is judged by hand): the status bar's quota line
/// and the servers dialog.
#[cfg(test)]
mod ui_tests {
    // Explicit imports only — the file-root kit glob would shadow #[test].
    use super::Workbench;
    use crate::runtime::{
        Phase, ProtocolRuntime, RuntimeEvent, TabPhase, TabSummary, UiCommand, WorkbenchSnapshot,
    };
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::InputEvent as _;
    use gpui_kit::{
        px, AnyWindowHandle, App, AppContext as _, Bounds, Entity, Size, TestAppContext,
    };
    use protocol::chat::ChatRole;

    fn connected_snapshot() -> WorkbenchSnapshot {
        let mut snap = WorkbenchSnapshot::initial();
        snap.phase = Phase::Connected;
        snap.hub_version = Some("0.78.0".to_string());
        snap.tabs = vec![TabSummary {
            id: 7,
            session_id: Some("sess_1".to_string()),
            workspace: None,
            session_title: None,
            phase: TabPhase::Connected,
            running: false,
            pending: 0,
            awaiting: false,
            background: 0,
        }];
        snap.active_tab = Some(7);
        snap
    }

    fn open(
        cx: &mut TestAppContext,
        snap: WorkbenchSnapshot,
        width: f32,
    ) -> (AnyWindowHandle, Entity<Workbench>, ProtocolRuntime) {
        let runtime = ProtocolRuntime::inert();
        // gpui-kit 0.13 opens windows through a Task; the tests keep the old
        // synchronous shape by building what `gpui_kit::open_window` builds —
        // the workbench wrapped in the kit's `Root` — on the test context's
        // synchronous path (`TestAppContext::open_window`).
        let built = std::rc::Rc::new(std::cell::RefCell::new(None));
        let handle = cx.open_window(
            Size {
                width: px(width),
                height: px(700.),
            },
            {
                let built = built.clone();
                let runtime = runtime.clone();
                move |window, cx| {
                    let view = cx.new(|cx| Workbench::new(window, cx, runtime, snap));
                    *built.borrow_mut() = Some(view.clone());
                    gpui_kit::base::Root::new(view, window, cx)
                }
            },
        );
        let view = built.borrow_mut().take().expect("open test window");
        (handle.into(), view, runtime)
    }

    /// Fenced code blocks in the chat's markdown colour through the kit's
    /// tree-sitter grammars. The highlighter installs with the kit theme
    /// (`Theme::sync_base`) only while the `tree-sitter-*` features are on
    /// in src-gpui/Cargo.toml — dropping them would silently return every
    /// code block to plain text, so the install and the fence tags an agent
    /// reply actually uses are pinned here.
    #[gpui_kit::test]
    fn chat_code_blocks_have_a_syntax_highlighter(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            assert!(
                gpui_kit::base::TextViewDefaults::global(cx).has_code_block_highlighter(),
                "the kit's code-block highlighter must install with the theme"
            );
        });
        let registry = gpui_kit::component::highlighter::LanguageRegistry::singleton();
        for lang in [
            "rust",
            "typescript",
            "tsx",
            "javascript",
            "python",
            "go",
            "bash",
            "json",
            "yaml",
            "toml",
            "diff",
            "markdown",
        ] {
            assert!(
                registry.language(lang).is_some(),
                "fence tag `{lang}` must resolve to a compiled grammar"
            );
        }
    }

    /// The embedded terminal dock toggles under the chat column: hidden by
    /// default, the toggle mounts the panel (the test build's placeholder —
    /// `cfg!(test)` never spawns a real shell), toggling again unmounts it.
    #[gpui_kit::test]
    fn the_terminal_panel_toggles_under_the_chat(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let snap = connected_snapshot();
        let (handle, wb, _rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("terminal-panel").is_none(),
                "the dock starts hidden"
            );
            wb.update(cx, |wb, cx| wb.toggle_terminal(window, cx));
            window.draw(cx).clear(cx);
            assert!(window.find("terminal-panel").visible());
            assert!(
                window.find("terminal-placeholder").visible(),
                "the test build paints the placeholder, not a live shell"
            );
            wb.update(cx, |wb, cx| wb.toggle_terminal(window, cx));
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("terminal-panel").is_none(),
                "the second toggle unmounts the panel"
            );
        })
        .unwrap();
    }

    /// Remote Terminal pane wiring (ADR-0011): the spawn request mounts a
    /// pane in the named tab's dock and answers the driver with the tap;
    /// the phone-side close takes the pane with it and reports it gone.
    #[gpui_kit::test]
    fn remote_terminal_pane_spawn_and_close(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let snap = connected_snapshot();
        let (handle, wb, rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, cx| {
                wb.on_runtime_event(
                    RuntimeEvent::TerminalSpawnPane {
                        session_id: "sess_1".to_string(),
                        tab: 7,
                        cwd: "/w".to_string(),
                    },
                    cx,
                );
            });
            window.draw(cx).clear(cx);
            assert!(
                window.find("terminal-panel").visible(),
                "the remote pane shows its dock"
            );
            assert!(
                rt.recorded_commands().iter().any(|c| matches!(
                    c,
                    UiCommand::TerminalPaneResult { session_id, result: Ok(_) }
                        if session_id == "sess_1"
                )),
                "the spawn answer carries the pane tap"
            );

            wb.update(cx, |wb, cx| {
                wb.on_runtime_event(RuntimeEvent::TerminalClosePane { tab: 7 }, cx);
            });
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("terminal-panel").is_none(),
                "the close takes the pane with it"
            );
            assert!(
                rt.recorded_commands().iter().any(|c| matches!(
                    c,
                    UiCommand::TerminalPaneGone { session_id } if session_id == "sess_1"
                )),
                "the driver hears the pane is gone"
            );
        })
        .unwrap();
    }

    /// The rail carries the terminal's visible door, and each tab owns its
    /// OWN terminal: opening on one tab never opens another's, a switch
    /// shows the incoming tab's state, and closing a tab drops its terminal
    /// (the dock — the shell — goes with it).
    #[gpui_kit::test]
    fn each_tab_owns_its_terminal(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let two_tabs = |active: Option<u64>, keep_7: bool| {
            let mut snap = WorkbenchSnapshot::initial();
            snap.phase = Phase::Connected;
            if keep_7 {
                snap.tabs.push(TabSummary {
                    id: 7,
                    session_id: Some("sess_1".to_string()),
                    workspace: Some("/repo-a".to_string()),
                    session_title: None,
                    phase: TabPhase::Connected,
                    running: false,
                    pending: 0,
                    awaiting: false,
                    background: 0,
                });
            }
            snap.tabs.push(TabSummary {
                id: 8,
                session_id: Some("sess_8".to_string()),
                workspace: Some("/repo-b".to_string()),
                session_title: None,
                phase: TabPhase::Connected,
                running: false,
                pending: 0,
                awaiting: false,
                background: 0,
            });
            snap.active_tab = active;
            snap
        };
        let (handle, wb, _rt) = open(cx, two_tabs(Some(7), true), 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.click("dock-rail-terminal", cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find("terminal-panel").visible(),
                "the rail click opens the active tab's terminal"
            );
            // Switch to tab 8: its terminal was never opened — the dock
            // stays with tab 7, parked.
            wb.update(cx, |wb, cx| {
                wb.on_runtime_event(RuntimeEvent::Snapshot(two_tabs(Some(8), true)), cx)
            });
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("terminal-panel").is_none(),
                "the incoming tab's terminal is its own, unopened"
            );
            let mut open: Vec<u64> =
                wb.update(cx, |wb, _| wb.tab_terminal_open.iter().copied().collect());
            open.sort_unstable();
            assert_eq!(open, [7u64]);
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            // Tab 8 opens its own; both flags now live side by side.
            window.click("dock-rail-terminal", cx);
            window.draw(cx).clear(cx);
            assert!(window.find("terminal-panel").visible());
            let mut open: Vec<u64> =
                wb.update(cx, |wb, _| wb.tab_terminal_open.iter().copied().collect());
            open.sort_unstable();
            assert_eq!(open, [7u64, 8u64]);
            // Tab 7 closes: its terminal state goes with it — the shell
            // would be dropped (killed) with the dock.
            wb.update(cx, |wb, cx| {
                wb.on_runtime_event(RuntimeEvent::Snapshot(two_tabs(Some(8), false)), cx)
            });
            window.draw(cx).clear(cx);
            assert!(window.find("terminal-panel").visible());
            let mut open: Vec<u64> =
                wb.update(cx, |wb, _| wb.tab_terminal_open.iter().copied().collect());
            open.sort_unstable();
            assert_eq!(open, [8u64], "a closed tab's terminal state is pruned");
        })
        .unwrap();
    }

    /// The chat's code surfaces are neutral grays and the syntax tokens are
    /// the kit's own Default Dark set. The glare the user kept reporting as
    /// "the highlight" was never a token colour: the kit maps the
    /// inline-code chip onto the theme accent — a solid emerald rectangle
    /// behind every `code` span. `apply_quiet_dark` re-styles the installed
    /// TextViewDefaults (chip on the hairline gray, fenced panels on the
    /// muted surface) and leaves the highlight theme untouched.
    #[gpui_kit::test]
    fn quiet_dark_paints_code_surfaces_neutral(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            crate::apply_quiet_dark(cx);
            let theme = gpui_kit::component::Theme::global(cx);
            let style = crate::chat_text_view_style(theme);
            assert_ne!(
                style.inline_code().background_color,
                Some(theme.accent),
                "no accent chip behind `code` spans"
            );
            assert_eq!(
                style.inline_code().background_color,
                Some(theme.border),
                "the inline-code chip is the hairline gray"
            );
            assert_eq!(
                style.code_background(),
                theme.muted,
                "fenced panels keep the theme's muted surface"
            );
            assert_eq!(
                *theme.highlight_theme,
                *gpui_kit::component::highlighter::HighlightTheme::default_dark(),
                "the syntax tokens are the kit defaults again"
            );
        });
    }

    /// The split button grows the ACTIVE tab's pane row — real panes even
    /// under test (split_terminal spawns; only the rail toggle keeps the
    /// placeholder) — up to the cap. A pane's close takes just that pane;
    /// the last one takes the panel with it (the exit callback rides the
    /// same close path).
    #[gpui_kit::test]
    fn splitting_the_terminal_adds_side_by_side_panes(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let (handle, wb, _rt) = open(cx, connected_snapshot(), 1400.);
        cx.update_window(handle.into(), |_, window, cx| {
            fn pane_count(wb: &Entity<Workbench>, cx: &mut App) -> usize {
                wb.update(cx, |wb, _| {
                    wb.tab_terminals.get(&7).map(|p| p.len()).unwrap_or(0)
                })
            }
            // Open via the rail (test: placeholder), then split — the
            // button spawns for real.
            window.click("dock-rail-terminal", cx);
            window.draw(cx).clear(cx);
            assert!(window.find("terminal-placeholder").visible());
            window.click("terminal-split-add", cx);
            window.draw(cx).clear(cx);
            assert_eq!(
                pane_count(&wb, cx),
                1,
                "the first split spawns the first pane"
            );
            assert!(
                window.try_find("terminal-placeholder").is_none(),
                "a real pane replaces the placeholder"
            );
            // The second pane shows the per-pane strips.
            window.click("terminal-split-add", cx);
            window.draw(cx).clear(cx);
            assert_eq!(pane_count(&wb, cx), 2);
            assert!(window.find(("terminal-pane-close", 0usize)).visible());
            assert!(window.find(("terminal-pane-close", 1usize)).visible());
            // The cap: a third pane fits, a fourth does not.
            window.click("terminal-split-add", cx);
            window.draw(cx).clear(cx);
            assert_eq!(pane_count(&wb, cx), 3);
            window.click("terminal-split-add", cx);
            window.draw(cx).clear(cx);
            assert_eq!(
                pane_count(&wb, cx),
                3,
                "the row caps at MAX_TERMINAL_PANES"
            );
            // Closing one pane keeps the panel and its siblings; closing
            // them all takes the panel down.
            let second = wb.update(cx, |wb, _| wb.tab_terminals[&7][1].view.entity_id());
            wb.update(cx, |wb, cx| wb.close_terminal(second, cx));
            window.draw(cx).clear(cx);
            assert_eq!(pane_count(&wb, cx), 2);
            assert!(window.find("terminal-panel").visible());
            let all: Vec<_> = wb.update(cx, |wb, _| {
                wb.tab_terminals[&7]
                    .iter()
                    .map(|p| p.view.entity_id())
                    .collect()
            });
            for pane in all {
                wb.update(cx, |wb, cx| wb.close_terminal(pane, cx));
            }
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("terminal-panel").is_none(),
                "the last pane takes the panel with it"
            );
            assert!(
                !wb.update(cx, |wb, _| wb.tab_terminal_open.contains(&7)),
                "and clears the open flag"
            );
        })
        .unwrap();
    }

    /// ⌃` is a GLOBAL binding (main.rs, no action context): it must toggle
    /// the terminal no matter what owns the keyboard — from the rail button
    /// (a generic non-composer focus) AND from INSIDE a focused terminal
    /// pane, the strictest case (the view writes most keys to its shell).
    /// The raw dispatch_keystroke keeps the harness's observed-focus guard
    /// out of the way for the unobserved terminal focus.
    #[gpui_kit::test]
    fn ctrl_backquote_toggles_the_terminal_from_any_focus(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            crate::install_keybindings(cx);
        });
        let (handle, _wb, _rt) = open(cx, connected_snapshot(), 1000.);
        let ctrl_backquote =
            || gpui_kit::Keystroke::parse("ctrl-`").expect("the binding's own spelling parses");
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            // Focus 1: the rail button (a non-composer focus path).
            window.click("dock-rail-terminal", cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find("terminal-panel").visible(),
                "the rail click opens the terminal"
            );
            window.press("ctrl-`", cx);
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("terminal-panel").is_none(),
                "⌃` closes the terminal from a non-composer focus"
            );
            // Focus 2: a REAL pane's shell view — the deepest focus there
            // is, and the one whose on_key_down writes to the PTY.
            _wb.update(cx, |wb, cx| {
                let (dock, _tap) =
                    crate::terminal_panel::spawn_dock(None, cx.weak_entity(), cx)
                        .expect("spawn");
                wb.tab_terminals.insert(7, vec![dock]);
                wb.tab_terminal_open.insert(7);
                cx.notify();
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let focus = _wb.update(cx, |wb, cx| {
                wb.tab_terminals[&7][0].focus.clone()
            });
            window.focus(&focus, cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find("terminal-panel").visible(),
                "⌃` reopened the terminal while focus sat in the composer"
            );
            window.dispatch_keystroke(ctrl_backquote(), cx);
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("terminal-panel").is_none(),
                "⌃` closes the terminal even while the shell view owns focus"
            );
            // The close returned focus to the composer — the reopen must
            // work from there too (the lingering-hidden-focus trap).
            window.dispatch_keystroke(ctrl_backquote(), cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find("terminal-panel").visible(),
                "⌃` reopens after the close returned focus to the composer"
            );
        })
        .unwrap();
    }

    /// A REAL dock (live PTY and view, not the test placeholder) must fit
    /// its grid to the panel it sits in: the panel root carries `flex_1`
    /// because the resizable panel's root is a ROW-direction flex box — a
    /// child without it shrinks to its min-content width (the header's
    /// ~150px) and the shell wraps at the spawn-time 80 columns.
    #[gpui_kit::test]
    fn the_terminal_grid_fits_the_panel_width(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let (handle, wb, _rt) = open(cx, connected_snapshot(), 1400.);
        cx.update_window(handle.into(), |_, window, cx| {
            // The test-mode toggle mounts the placeholder only; mount the
            // real dock by hand (the production spawn path).
            wb.update(cx, |wb, cx| {
                let (dock, _tap) =
                    crate::terminal_panel::spawn_dock(None, cx.weak_entity(), cx)
                        .expect("spawn");
                wb.tab_terminals.insert(7, vec![dock]);
                wb.tab_terminal_open.insert(7);
                cx.notify();
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let panel = window.find("terminal-panel");
            let panel_w = f32::from(panel.bounds().size.width);
            let (cols, rows) = wb.update(cx, |wb, cx| {
                let pane = wb
                    .tab_terminals
                    .get(&7)
                    .expect("the dock stays mounted")
                    .first()
                    .expect("the tab keeps its pane");
                pane.view.read(cx).dimensions()
            });
            // 1400px window minus the ~280px dock + rail leaves the chat
            // column ~1080px wide — far more than the 80-column default.
            assert!(
                panel_w > 900.,
                "the panel must span the chat column, not shrink to its content (w={panel_w})"
            );
            assert!(
                cols > 100,
                "the grid must follow the panel width, not the spawn default (cols={cols})"
            );
            assert!(rows > 1, "the grid must follow the panel height too");
        })
        .unwrap();
    }

    /// The embedded shell must receive the keys a keymap binding would
    /// otherwise steal. gpui resolves actions BEFORE key listeners and the
    /// kit's Root binds bare `tab`/`shift-tab` to focus traversal while this
    /// app binds Esc app-wide, so without the workbench's keystroke
    /// interceptor those keys only moved focus or stopped the turn and never
    /// reached the PTY. This pins the interceptor: Tab / Shift+Tab must leave
    /// focus on the shell, and a ⌘ combo must still be the app's.
    #[gpui_kit::test]
    fn the_shell_keeps_tab_while_focused(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            crate::install_keybindings(cx);
        });
        let (handle, wb, _rt) = open(cx, connected_snapshot(), 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, cx| {
                // An IN-MEMORY terminal, not a spawned shell: this test only
                // pins key ROUTING, and a real PTY drags a reader thread plus
                // the dock's detached kill-on-drop thread into the gpui test
                // scheduler (which then reports "activity on another thread"
                // and fails the run at random).
                let dock = crate::terminal_panel::spawn_memory_dock(cx);
                wb.tab_terminals.insert(7, vec![dock]);
                wb.tab_terminal_open.insert(7);
                cx.notify();
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let focus = wb.update(cx, |wb, _| wb.tab_terminals[&7][0].focus.clone());
            window.focus(&focus, cx);
            window.draw(cx).clear(cx);

            window.dispatch_keystroke(
                gpui_kit::Keystroke::parse("tab").expect("tab parses"),
                cx,
            );
            window.draw(cx).clear(cx);
            assert_eq!(
                window.focused(cx),
                Some(focus.clone()),
                "Tab reaches the shell instead of tabbing a button into focus"
            );

            window.dispatch_keystroke(
                gpui_kit::Keystroke::parse("shift-tab").expect("shift-tab parses"),
                cx,
            );
            window.draw(cx).clear(cx);
            assert_eq!(
                window.focused(cx),
                Some(focus.clone()),
                "Shift+Tab (backtab) is the shell's too"
            );

            // The app's own shortcuts still win: ⌘Q is not encodable as a
            // terminal sequence, so the interceptor leaves it alone.
            assert!(
                wb.update(cx, |wb, cx| wb.tab_terminals[&7][0].view.update(cx, |view, _| {
                    !view.claims_keystroke(&gpui_kit::Keystroke::parse("cmd-q").expect("parses"))
                })),
                "⌘Q stays the app's while the shell is focused"
            );
        })
        .unwrap();
    }

    /// Quitting no longer asks (the quit dialog went away 2026-12-10): with
    /// turns THIS app started still running, ⌘Q still closes the window at
    /// once and no dialog paints — the turns keep running on the hub.
    #[gpui_kit::test]
    fn quit_closes_at_once_even_with_own_turns_running(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let mut snap = connected_snapshot();
        snap.own_running_session_count = 2;
        let (handle, wb, _rt) = open(cx, snap, 1000.);
        let outcome = cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            wb.update(cx, |wb, cx| wb.on_quit_action(&super::QuitApp, window, cx));
            window.draw(cx).clear(cx);
            window.try_find("quit-dialog").is_none()
        });
        match outcome {
            Ok(no_dialog) => assert!(no_dialog, "no quit dialog gates the close"),
            Err(_) => {} // the window already closed — the stronger outcome
        }
    }

    /// The chat column must follow the window's width: shrinking the window
    /// leaves the dock panel's stored pixels and the chat's measured content
    /// minimum fighting for space, and the loser used to be the window —
    /// the composer ran past the right edge until a dock toggle re-laid the
    /// split (observed 2026-10-21).
    #[gpui_kit::test]
    fn chat_column_follows_window_shrink(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let (handle, _wb, _rt) = open(cx, connected_snapshot(), 1200.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let wide = window.find("composer").bounds();
            assert!(
                wide.right() <= px(1200.) && wide.size.width > px(700.),
                "the composer fills the wide window (got {wide:?})"
            );
        })
        .unwrap();

        cx.simulate_window_resize(handle.into(), gpui_kit::size(px(560.), px(700.)));
        cx.update_window(handle.into(), |_, window, cx| {
            // The resizable's container adjustment lands a frame after the
            // resize; give it the settling draw.
            for _ in 0..5 {
                window.draw(cx).clear(cx);
            }
            let narrow = window.find("composer").bounds();
            assert!(
                narrow.right() <= px(560.),
                "the composer fits the 560px window (got {narrow:?})"
            );
            assert!(
                narrow.size.width >= px(200.),
                "the chat keeps a sane minimum (got {narrow:?})"
            );
        })
        .unwrap();

        // A second, harder shrink: at 480px the rail (44) + dock floor (200)
        // + the composer's clipped button row must still fit inside the
        // window — the textarea's intrinsic width no longer floors the chat.
        cx.simulate_window_resize(handle.into(), gpui_kit::size(px(480.), px(700.)));
        cx.update_window(handle.into(), |_, window, cx| {
            for _ in 0..5 {
                window.draw(cx).clear(cx);
            }
            let tiny = window.find("composer").bounds();
            assert!(
                tiny.right() <= px(480.),
                "the composer fits the 480px window (got {tiny:?})"
            );
        })
        .unwrap();
    }

    /// A queued message paints as ONE clipped line, however many lines it
    /// has. The row's `truncate` clips a long line but keeps hard newlines, so
    /// a message pasted with line breaks painted every line: the composer
    /// grew past the window and the queue's buttons (and the composer's own)
    /// fell off-screen (observed 2026-12-09).
    #[gpui_kit::test]
    fn a_multiline_queued_message_stays_one_line_and_keeps_its_actions_on_screen(
        cx: &mut TestAppContext,
    ) {
        use crate::runtime::PendingDraftView;
        use protocol::session::ServerQueueItem;

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let view = |text: String| {
            let mut view = active_view(TabPhase::Connected);
            view.pending = vec![PendingDraftView {
                text: text.clone(),
                images: 0,
            }];
            view.sending = vec![PendingDraftView {
                text: text.clone(),
                images: 0,
            }];
            view.server_queue = vec![ServerQueueItem {
                queue_item_id: "q_1".to_string(),
                kind: Some("sendText".to_string()),
                text: Some(text),
                dispatch_state: None,
                edit_locked: false,
                edit_lock_editor_id: None,
                attachments_count: 0,
            }];
            view
        };
        let mut snap = connected_snapshot();
        snap.active = Some(view("one line".to_string()));
        let (handle, wb, _rt) = open(cx, snap, 1200.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let one_line = window.find("composer").bounds();

            // A message pasted with line breaks: forty of them.
            let pasted = (0..40).map(|i| format!("第 {i} 行\n")).collect::<String>();
            let mut snap = connected_snapshot();
            snap.active = Some(view(pasted));
            wb.update(cx, |wb, cx| {
                wb.tab = snap.active.clone();
                wb.snap = snap;
                wb.apply_snapshot_inner(cx);
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let multi = window.find("composer").bounds();
            assert_eq!(
                multi.size.height,
                one_line.size.height,
                "a multi-line message must not grow the composer: {multi:?} vs {one_line:?}"
            );
            let viewport = f32::from(window.viewport_size().height);
            macro_rules! on_screen {
                ($id:expr) => {{
                    let found = window.find($id);
                    let laid = found.bounds();
                    let bottom = f32::from(laid.origin.y) + f32::from(laid.size.height);
                    assert!(
                        found.visible() && bottom <= viewport,
                        "{} fell off-screen: {:?} (viewport {viewport})",
                        stringify!($id),
                        laid
                    );
                }};
            }
            on_screen!(("pending-send", 0usize));
            on_screen!(("pending-edit", 0usize));
            on_screen!(("pending-discard", 0usize));
            on_screen!(("server-queue-send", 0usize));
            on_screen!(("server-queue-edit", 0usize));
            on_screen!(("server-queue-up", 0usize));
            on_screen!(("server-queue-down", 0usize));
            on_screen!(("server-queue-discard", 0usize));
            on_screen!("sending-row-0");
        })
        .unwrap();
    }

    /// A prompt of ours on the wire behind a running turn waits as a row of
    /// its own — labelled as sending, with no controls: nothing can be done
    /// to it until the bridge's answer places it.
    #[gpui_kit::test]
    fn the_queue_tray_lists_sending_rows_without_controls(cx: &mut TestAppContext) {
        use crate::runtime::PendingDraftView;

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut view = active_view(TabPhase::Connected);
        view.running = true;
        view.sending = vec![PendingDraftView {
            text: "on the wire".to_string(),
            images: 0,
        }];
        let mut snap = connected_snapshot();
        snap.active = Some(view);
        let (handle, _wb, _rt) = open(cx, snap, 900.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find("sending-row-0").visible(), "the row is up");
            for control in [
                ("pending-send", 0usize),
                ("pending-edit", 0usize),
                ("pending-discard", 0usize),
                ("server-queue-send", 0usize),
                ("server-queue-discard", 0usize),
            ] {
                assert!(
                    window.try_find(control).is_none(),
                    "a prompt on the wire has no {control:?} control"
                );
            }
            assert!(
                window.try_find("sending-row-1").is_none(),
                "one row per prompt on the wire"
            );
        })
        .unwrap();
    }

    /// A toast can carry the server's own error text — a failed rename puts
    /// a long reason at the end — so the toast strip wraps it: a single
    /// truncated line cut off exactly that tail. The wrap is capped, so a
    /// pathological message cannot eat the chat column.
    #[gpui_kit::test]
    fn toast_strip_wraps_a_long_reason_and_caps_it(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let with_toast = |text: String| {
            let mut snap = connected_snapshot();
            snap.toast = Some(protocol::toast::Toast {
                id: 1,
                text,
                level: protocol::toast::ToastLevel::Info,
            });
            snap
        };
        let (handle, wb, _rt) = open(cx, with_toast("short".to_string()), 600.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let one_line = window.find("toast-text").bounds();

            // Far more text than the 600px column holds on four lines.
            let long = "系统检测到输入或生成内容可能包含不安全或敏感内容。".repeat(40);
            wb.update(cx, |wb, cx| {
                wb.on_runtime_event(RuntimeEvent::Snapshot(with_toast(long)), cx)
            });
            window.draw(cx).clear(cx);
            let wrapped = window.find("toast-text").bounds();

            let height = |b: Bounds<gpui_kit::Pixels>| f32::from(b.size.height);
            assert!(
                height(wrapped) > height(one_line) * 2.5,
                "a long reason wraps instead of truncating to one line (got {wrapped:?} vs {one_line:?})"
            );
            assert!(
                height(wrapped) < height(one_line) * 4.5,
                "and stays capped at four lines (got {wrapped:?} vs {one_line:?})"
            );
        })
        .unwrap();
    }

    /// A rejected prompt's reason is a STANDING banner, not a toast: it is on
    /// screen until the dismiss click, nothing expires it. The text wraps
    /// past the toast's four-line cap — a provider refusal runs past 150
    /// characters and puts its way out at the end — up to the banner's own
    /// height cap, and the click is the active tab's `DismissNotice`.
    #[gpui_kit::test]
    fn a_rejected_prompt_shows_a_standing_banner_that_the_dismiss_click_clears(
        cx: &mut TestAppContext,
    ) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let with_notice = |reason: Option<&str>| {
            let mut snap = connected_snapshot();
            snap.active = Some(crate::runtime::TabView {
                instance_id: None,
                session_id: Some("sess_1".to_string()),
                phase: TabPhase::Connected,
                running: false,
                loading_session: false,
                messages: Vec::new(),
                pending: Vec::new(),
                sending: Vec::new(),
                server_queue: Vec::new(),
                server_queue_meta: crate::runtime::ServerQueueMetaView::default(),
                queue_editing: None,
                held_queue_choice: None,
                background: Vec::new(),
                child_transcripts: std::collections::HashMap::new(),
                has_more: false,
                total_messages: None,
                loading_earlier: false,
                approval: None,
                config_options: Vec::new(),
                usage: None,
                cache_hit: None,
                turn_stats: None,
                live_tps: None,
                plan_entries: None,
                fs_capable: false,
                rewind_cursor: None,
                rewind_mark: None,
                approval_queue: 0,
                available_commands: Vec::new(),
                notice: reason.map(|reason| crate::runtime::TabNotice {
                    session_id: "sess_1".to_string(),
                    reason: reason.to_string(),
                    text: None,
                }),
                change_detail: None,
            });
            snap
        };
        let (handle, wb, rt) = open(cx, with_notice(None), 600.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("chat-notice-text").is_none(),
                "no rejection, no banner"
            );

            wb.update(cx, |wb, cx| {
                wb.on_runtime_event(
                    RuntimeEvent::Snapshot(with_notice(Some("busy"))),
                    cx,
                )
            });
            window.draw(cx).clear(cx);
            // The short reason already fills the toast's four lines here.
            let short = window.find("chat-notice-text").bounds();

            // Far more text than the column holds: the banner grows with the
            // reason, then stops at its own height cap — the rest scrolls
            // inside the block, so the composer and the dismiss control stay
            // on screen whatever the reason's length.
            let long = "系统检测到输入或生成内容可能包含不安全或敏感内容。".repeat(40);
            wb.update(cx, |wb, cx| {
                wb.on_runtime_event(RuntimeEvent::Snapshot(with_notice(Some(&long))), cx)
            });
            window.draw(cx).clear(cx);
            let wrapped = window.find("chat-notice-text").bounds();

            let height = |b: Bounds<gpui_kit::Pixels>| f32::from(b.size.height);
            let bottom =
                |b: Bounds<gpui_kit::Pixels>| f32::from(b.origin.y) + f32::from(b.size.height);
            assert!(
                height(wrapped) > height(short),
                "a long reason wraps past the toast's four-line cap (got {wrapped:?} vs {short:?})"
            );
            assert!(
                height(wrapped) <= 160.5,
                "and stops at the banner's own height cap (got {wrapped:?})"
            );
            let viewport = f32::from(window.viewport_size().height);
            let composer = window.find("composer").bounds();
            assert!(
                bottom(composer) <= viewport,
                "the composer stays on screen (got {composer:?}, viewport {viewport})"
            );
            let dismiss = window.find("chat-notice-dismiss").bounds();
            assert!(
                bottom(dismiss) <= viewport,
                "so does the dismiss control (got {dismiss:?}, viewport {viewport})"
            );

            // The dismiss click is the active tab's DismissNotice.
            window.click("chat-notice-dismiss", cx);
        })
        .unwrap();
        assert!(
            rt.recorded_commands()
                .iter()
                .any(|c| matches!(c, UiCommand::DismissNotice)),
            "the banner's dismiss sends DismissNotice"
        );
    }

    /// The settings overlay (ADR-0014 §1) replaces the chat surfaces with
    /// its rail + content pane; the all-providers quota drawer still floats
    /// above an intact chat. The gear opens the overlay (seeding its reads
    /// + the fail-closed gate probe), Esc closes it (retiring the hosted
    /// section page), and the last-visited section persists across
    /// reopens.
    #[gpui_kit::test]
    fn drawers_overlay_the_chat_without_replacing_it(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let (handle, wb, runtime) = open(cx, connected_snapshot(), 1000.);

        // The gear opens the overlay; the General pane is the landing.
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert!(window.try_find("settings-overlay").is_none());
            assert!(window.find("composer").visible());
            window.click("dock-rail-settings", cx);
            window.draw(cx).clear(cx);
            assert!(window.find("settings-overlay").visible());
            assert!(window.find("settings-nav-general").visible());
            // The General pane is up (the server book's Add button rides its
            // top section — the scroll container itself paints nothing).
            assert!(window.find("server-add").visible());
            // The overlay REPLACES the chat surfaces (the old drawer floated).
            assert!(window.try_find("composer").is_none());
            // Full-width: the overlay starts flush at the content region's
            // left and reaches the window's right edge on the FIRST layout.
            let overlay = window.find("settings-overlay").bounds();
            assert_eq!(overlay.origin.x, px(0.));
            assert_eq!(overlay.origin.y, px(36.));
            assert!(overlay.size.width > px(800.));
            assert!(
                overlay.size.height > px(600.),
                "the overlay spans the content region's height"
            );
            assert!(
                runtime
                    .recorded_commands()
                    .iter()
                    .any(|c| matches!(c, UiCommand::RefreshQuota | UiCommand::ProbeWorkflowGate)),
                "opening the overlay seeds its reads (quota + the gate probe)"
            );
            wb.update(cx, |wb, cx| wb.on_stop_turn(&super::StopTurn, window, cx));
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("settings-overlay").is_none(),
                "Esc closes the overlay"
            );
            assert!(window.find("composer").visible());
            assert!(
                !runtime
                    .recorded_commands()
                    .iter()
                    .any(|c| matches!(c, UiCommand::CloseQuota)),
                "no driver page was open to retire"
            );
        })
        .unwrap();

        // The rail's quota drawer: the all-providers display, purely
        // view-local — no driver page opens under it.
        cx.update_window(handle.into(), |_, window, cx| {
            window.click("dock-rail-quota", cx);
            window.draw(cx).clear(cx);
            assert!(window.find("drawer-quota").visible());
            assert!(window.find("quota-drawer-body").visible());
            assert!(
                window.find("composer").visible(),
                "still no surface replaced"
            );
            wb.update(cx, |wb, cx| wb.on_stop_turn(&super::StopTurn, window, cx));
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("drawer-quota").is_none(),
                "Esc closes the quota drawer"
            );
            assert!(
                !runtime
                    .recorded_commands()
                    .iter()
                    .any(|c| matches!(c, UiCommand::CloseQuota | UiCommand::OpenQuota)),
                "the drawer quota is view-local — no driver page state touched"
            );
        })
        .unwrap();

        // The plan-quota SECTION (overlay rail → Quota): the hosted page
        // replaces the overlay's content pane, and closing the overlay
        // retires it.
        cx.update_window(handle.into(), |_, window, cx| {
            window.click("dock-rail-settings", cx);
            window.click("settings-nav-quota", cx);
            let mut snap = connected_snapshot();
            snap.quota_page = Some(crate::runtime::QuotaPageView::default());
            wb.update(cx, |wb, cx| {
                wb.on_runtime_event(RuntimeEvent::Snapshot(snap), cx)
            });
            window.draw(cx).clear(cx);
            assert!(window.find("quota-body").visible(), "the plan page hosted");
            assert!(window.find("settings-overlay").visible());
            assert!(
                window.try_find("composer").is_none(),
                "the overlay still replaces the chat"
            );
            assert!(
                window.try_find("drawer-quota").is_none(),
                "the section dismisses the drawer"
            );
            // The page fills the content region on the FIRST layout (the
            // wrapper must not clip it until a resize): the body's bottom
            // edge is the window's (700px in this harness).
            let page_body = window.find("quota-body").bounds();
            assert!(
                page_body.bottom() >= px(695.),
                "the page body reaches the region's bottom, not a truncated slice"
            );
            assert!(
                runtime
                    .recorded_commands()
                    .iter()
                    .any(|c| matches!(c, UiCommand::OpenQuota)),
                "selecting the section seeded the page"
            );
            wb.update(cx, |wb, cx| wb.on_stop_turn(&super::StopTurn, window, cx));
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("settings-overlay").is_none(),
                "Esc closes the overlay"
            );
            assert!(
                runtime
                    .recorded_commands()
                    .iter()
                    .any(|c| matches!(c, UiCommand::CloseQuota)),
                "closing the overlay retired the hosted page"
            );
        })
        .unwrap();

        // Reopen lands on the LAST-VISITED section (acceptance scenario 1).
        cx.update_window(handle.into(), |_, window, cx| {
            window.click("dock-rail-settings", cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find("quota-body").visible(),
                "the overlay reopens on the quota section"
            );
        })
        .unwrap();
    }

    // ---- quota standard-surface rendering (ACP 2.16.0 `quota/status`) ----

    fn standard_pools() -> Vec<protocol::quota::QuotaPool> {
        use protocol::quota::{QuotaMeter, QuotaPool};
        let meter = |id: &str| QuotaMeter {
            meter_id: id.into(),
            label: Some("5h".into()),
            used_percent: Some(12.5),
            used: Some(125.0),
            limit: Some(1000.0),
            resets_at: Some("2026-12-24T10:00:00.000Z".into()),
            ..Default::default()
        };
        let group = |name: &str| QuotaPool {
            pool_id: format!("antigravity:{name}"),
            label: Some(name.into()),
            state: Some("available".into()),
            meters: vec![meter("m1")],
            ..Default::default()
        };
        vec![
            QuotaPool {
                pool_id: "glm".into(),
                label: Some("GLM Coding Plan".into()),
                description: Some("pro".into()),
                state: Some("available".into()),
                meters: vec![meter("token_5h")],
            },
            QuotaPool {
                pool_id: "opencode".into(),
                label: Some("Opencode Go".into()),
                state: Some("available".into()),
                meters: vec![meter("rolling")],
                ..Default::default()
            },
            QuotaPool {
                pool_id: "ollama".into(),
                label: Some("Ollama Cloud".into()),
                state: Some("unavailable".into()),
                description: Some("sign in required".into()),
                meters: vec![],
            },
            group("Gemini Models"),
            group("Claude and GPT models"),
        ]
    }

    /// The quota drawer and GLM page render the standard `quota/status`
    /// pools: the drawer one section per pool with one row per meter (an
    /// unavailable pool keeps its section and no rows, Antigravity's
    /// third-party group is dropped like the legacy section's), the page the
    /// GLM pool's meters alone. Plain `div` text is not readable here, so the
    /// rows assert by id; the wording is the quota modules' unit tests'.
    #[gpui_kit::test]
    fn quota_surfaces_render_the_standard_pools(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let (handle, wb, _runtime) = open(cx, connected_snapshot(), 1000.);

        // The drawer (rail gauge) paints the all-providers card from pools.
        cx.update_window(handle.into(), |_, window, cx| {
            window.click("dock-rail-quota", cx);
            window.draw(cx).clear(cx);
            assert!(window.find("quota-drawer-body").visible());
            // Hidden until the first read answers.
            assert!(window.try_find("quota-card-pool-0").is_none());
        })
        .unwrap();
        let mut snap = connected_snapshot();
        snap.quota_card.pools = Some(standard_pools());
        wb.update(cx, |wb, cx| {
            wb.on_runtime_event(RuntimeEvent::Snapshot(snap), cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            // glm, opencode, the unavailable ollama pool, Antigravity's
            // Gemini family — in the bridge's order.
            for id in [
                "quota-card-pool-0",
                "quota-card-pool-1",
                "quota-card-pool-2",
                "quota-card-pool-3",
            ] {
                assert!(window.find(id).visible(), "{id} missing");
            }
            assert!(window.find("quota-card-meter-token_5h").visible());
            assert!(window.find("quota-card-meter-rolling").visible());
            assert!(window.find("quota-card-meter-m1").visible());
            // The third-party Antigravity group shares the Gemini windows.
            assert!(
                window.try_find("quota-card-pool-4").is_none(),
                "the third-party Antigravity group is back on the card"
            );
            // Never the legacy sections beside the standard pools.
            assert!(window.try_find("quota-card-glm").is_none());
        })
        .unwrap();

        // The plan-quota page renders the GLM pool's meters alone — never
        // another provider's pool.
        let (handle2, wb2, _runtime2) = open(cx, connected_snapshot(), 1000.);
        cx.update_window(handle2.into(), |_, window, cx| {
            window.click("dock-rail-settings", cx);
            window.click("settings-nav-quota", cx);
            window.draw(cx).clear(cx);
            assert!(window.find("quota-body").visible(), "the plan page hosted");
        })
        .unwrap();
        let mut snap2 = connected_snapshot();
        snap2.quota_page = Some(crate::runtime::QuotaPageView {
            pools: Some(standard_pools()),
            ..Default::default()
        });
        wb2.update(cx, |wb, cx| {
            wb.on_runtime_event(RuntimeEvent::Snapshot(snap2), cx)
        });
        cx.update_window(handle2.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert!(
                window.find("quota-page-meter-token_5h").visible(),
                "GLM page meter missing"
            );
            assert!(
                window.try_find("quota-page-meter-rolling").is_none(),
                "another provider's window on the coding-plan page"
            );
        })
        .unwrap();
    }

    /// The composer is bound to the ACTIVE session: a tab switch parks the
    /// outgoing tab's draft and adopts the incoming one's — text typed for
    /// one conversation can never ride into another (send targets the
    /// active tab), and switching back restores what was parked.
    #[gpui_kit::test]
    fn switching_tabs_parks_and_adopts_the_composer_draft(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let second = TabSummary {
            id: 8,
            session_id: Some("sess_2".to_string()),
            workspace: None,
            session_title: None,
            phase: TabPhase::Connected,
            running: false,
            pending: 0,
            awaiting: false,
            background: 0,
        };
        let with_active = |id: u64| {
            let mut snap = connected_snapshot();
            snap.tabs.push(second.clone());
            snap.active_tab = Some(id);
            snap
        };
        let (handle, wb, _rt) = open(cx, with_active(7), 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            wb.update(cx, |wb, cx| {
                wb.composer
                    .update(cx, |state, cx| state.set_value("for sess_1", window, cx));
            });
        })
        .unwrap();

        // Switch to tab 8: the draft parks under tab 7 and the composer
        // adopts tab 8's (empty — a fresh session's draft).
        cx.update_window(handle.into(), |_, _, cx| {
            wb.update(cx, |wb, cx| {
                wb.on_runtime_event(RuntimeEvent::Snapshot(with_active(8)), cx)
            });
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(
                wb.read(cx).composer.read(cx).value().to_string(),
                "",
                "the incoming tab's draft starts empty"
            );
        })
        .unwrap();

        // Type for sess_2 and switch back: sess_1's parked draft returns,
        // and sess_2's parks under tab 8.
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, cx| {
                wb.composer
                    .update(cx, |state, cx| state.set_value("for sess_2", window, cx));
            });
        })
        .unwrap();
        cx.update_window(handle.into(), |_, _, cx| {
            wb.update(cx, |wb, cx| {
                wb.on_runtime_event(RuntimeEvent::Snapshot(with_active(7)), cx)
            });
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(
                wb.read(cx).composer.read(cx).value().to_string(),
                "for sess_1",
                "the parked draft returns on the switch back"
            );
            assert_eq!(
                wb.read(cx)
                    .tab_drafts
                    .get(&8)
                    .map(|(text, _)| text.as_str()),
                Some("for sess_2"),
                "the other tab's draft is parked, not lost"
            );
        })
        .unwrap();
    }

    /// The quota line takes the width the left cluster leaves free instead
    /// of clipping at a fixed cap — and still stops at 60% of the bar, so
    /// an absurd line cannot squeeze the hub label out.
    #[gpui_kit::test]
    fn status_bar_quota_line_uses_the_free_width(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        snap.quota_dock = Some(
            "GLM coding plan · 5h 42% ↻ 2h13m · week 12% ↻ 3d 4h · month 61% · $3.50".to_string(),
        );
        let (handle, _wb, _runtime) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            let dock = window.find("status-quota-dock").bounds();
            assert!(
                dock.size.width > px(400.),
                "a long line must run past the old 340px cap, got {:?}",
                dock.size.width
            );
            assert!(window.find("status-hub").visible());
        })
        .unwrap();

        let mut snap = connected_snapshot();
        snap.quota_dock = Some("x".repeat(400));
        let (handle, _wb, _runtime) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            let dock = window.find("status-quota-dock").bounds();
            assert!(
                dock.size.width <= px(610.),
                "the line must stop at 60% of the bar, got {:?}",
                dock.size.width
            );
            let hub = window.find("status-hub").bounds();
            assert!(hub.right() <= dock.left(), "the hub label keeps its place");
        })
        .unwrap();
    }

    /// Add and Edit open the servers dialog: Edit prefills the record and
    /// Save dispatches `UpdateServer` for it (then closes); the Add form
    /// refuses to submit while empty.
    #[gpui_kit::test]
    fn servers_dialog_edits_and_adds(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        snap.servers = vec![protocol::hub::SavedServer {
            id: "srv-1".to_string(),
            name: "Remote dev box".to_string(),
            hub_url: "https://hub.example:8377".to_string(),
            token: "tok".to_string(),
        }];
        snap.active_server_id = Some("srv-1".to_string());
        let (handle, _wb, runtime) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.click("dock-rail-settings", cx);
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("server-form").is_none(),
                "no form until asked"
            );

            window.click("server-edit-srv-1", cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find("server-form").visible(),
                "Edit opens the dialog"
            );
            assert_eq!(
                window.find("server-form-save").label().as_deref(),
                Some("Save")
            );
            window.click("server-form-save", cx);
            window.draw(cx).clear(cx);
            assert!(
                runtime.recorded_commands().iter().any(|c| matches!(
                    c,
                    UiCommand::UpdateServer { id, name, hub_url, token }
                        if id == "srv-1"
                            && name == "Remote dev box"
                            && hub_url == "https://hub.example:8377"
                            && token == "tok"
                )),
                "Save writes the prefilled record back"
            );
            assert!(
                window.try_find("server-form").is_none(),
                "Save closes the dialog"
            );

            window.click("server-add", cx);
            window.draw(cx).clear(cx);
            assert!(window.find("server-form").visible(), "Add opens the dialog");
            assert_eq!(
                window.find("server-form-save").label().as_deref(),
                Some("Add and connect")
            );
            window.click("server-form-save", cx);
            window.draw(cx).clear(cx);
            assert!(
                !runtime
                    .recorded_commands()
                    .iter()
                    .any(|c| matches!(c, UiCommand::AddServer { .. })),
                "an empty form never submits"
            );
            window.click("server-form-cancel", cx);
            window.draw(cx).clear(cx);
            assert!(window.try_find("server-form").is_none(), "Cancel closes");
        })
        .unwrap();
    }

    /// The local row's Edit opens the local-hub form prefilled from the
    /// snapshot's bootstrap; Save dispatches `UpdateLocalHub` with those
    /// values and closes.
    #[gpui_kit::test]
    fn local_hub_row_edits_via_dialog(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        snap.active_server_id = None;
        snap.local_hub = Some(protocol::bootstrap::LocalHubConfig {
            token: Some("tok".to_string()),
            hub_port: 18377,
            hub_host: "127.0.0.1".to_string(),
        });
        let (handle, _wb, runtime) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.click("dock-rail-settings", cx);
            window.draw(cx).clear(cx);

            window.click("server-edit-local", cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find("local-hub-form").visible(),
                "Edit opens the dialog"
            );
            window.click("local-hub-form-save", cx);
            window.draw(cx).clear(cx);
            assert!(
                runtime.recorded_commands().iter().any(|c| matches!(
                    c,
                    UiCommand::UpdateLocalHub { host, port, token }
                        if host == "127.0.0.1" && *port == 18377 && token == "tok"
                )),
                "Save dispatches the prefilled local config"
            );
            assert!(
                window.try_find("local-hub-form").is_none(),
                "Save closes the dialog"
            );
        })
        .unwrap();
    }

    /// Wheel containment for modal overlays (observed 2026-10-21): gpui's
    /// scroll containers never stop propagation, so a wheel that reaches the
    /// end of the dialog's own list used to CHAIN into the sessions panel
    /// behind it — the user scrolled the popup, hit its end, and the sessions
    /// list under it started moving. The fix is the overlay's BlockMouse
    /// hitbox (`occlude`), which ends the hit test at the overlay: every
    /// surface behind reports `should_handle_scroll() == false`, while the
    /// dialog's own (deeper) scrollers keep scrolling.
    ///
    /// The assertion is positional: the sessions panel's first row must not
    /// move. Without `occlude` the wheel past the list's end scrolls it and
    /// the row's bounds shift.
    #[gpui_kit::test]
    fn a_wheel_at_the_history_dialogs_end_never_scrolls_the_sessions_panel(
        cx: &mut TestAppContext,
    ) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        // Enough sessions for the panel itself to be scrollable — the bug is
        // invisible when the list behind cannot move.
        snap.sessions = (0..30)
            .map(|i| crate::runtime::SessionRow {
                instance_id: "i-1".to_string(),
                workspace: "/w".to_string(),
                session_id: format!("sess_{i}"),
                title: Some(format!("Session {i}")),
                updated_at: Some(1_000 + i as u64),
                running: false,
                awaiting: false,
                finished_at: None,
                rest_running: false,
                activity_known: false,
                open_tab: None,
                unread: 0,
                pinned: false,
                engine: None,
                ops: protocol::engines::SessionOps::ALL,
            })
            .collect();
        // The dialog, open on a project with a list long enough to scroll.
        snap.history.open = true;
        snap.history.projects = Some(vec![crate::runtime::HistoryProjectRow {
            workspace_path: "/w".to_string(),
            sessions: 40,
            last_active: 1_000,
        }]);
        snap.history.selected = Some(crate::runtime::HistorySelected {
            workspace_path: "/w".to_string(),
            rows: (0..40)
                .map(|i| crate::runtime::HistoryRow {
                    session_id: format!("hist_{i}"),
                    title: Some(format!("Past session {i}")),
                    updated_at: Some("2026-10-21T00:00:00Z".to_string()),
                    live: false,
                    archived: false,
                })
                .collect(),
            next_cursor: None,
            loading_page: false,
            loading_more: false,
            error: None,
            resuming: None,
            deleting: None,
            archiving: None,
            engine: None,
            ops: protocol::engines::SessionOps::ALL,
        });

        // Control: with the dialog CLOSED the panel must be scrollable at all,
        // otherwise the containment assertion below proves nothing.
        let mut closed = snap.clone();
        closed.history.open = false;
        let (ctl_handle, _ctl_wb, _ctl_rt) = open(cx, closed, 1200.);
        cx.update_window(ctl_handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            // The dock opens by default — the sessions panel is mounted.
            let b0 = window.find("session-row-sess_0").bounds();
            for _ in 0..8 {
                window.scroll(
                    "sessions-panel",
                    gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-200.))),
                    cx,
                );
            }
            let moved = window
                .try_find("session-row-sess_0")
                .map(|row| row.bounds().origin.y != b0.origin.y)
                .unwrap_or(true);
            assert!(
                moved,
                "control: the sessions panel scrolls when nothing covers it"
            );
        })
        .unwrap();

        let (handle, _wb, _rt) = open(cx, snap, 1200.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            let before = window.find("session-row-sess_0").bounds();
            assert!(
                window.find("history-dialog-body").visible(),
                "the dialog's own list is on screen"
            );

            // The wheel goes over the strip where the dialog and the sessions
            // panel OVERLAP (the card starts at x≈220, the panel ends at
            // x≈320). The card's centre sits clear of the panel, where a wheel
            // has nothing to chain to and the bug could never show.
            let overlap = gpui::point(gpui::px(270.), gpui::px(300.));
            for _ in 0..8 {
                window.render_frame(cx);
                window.dispatch_event(
                    gpui::ScrollEvent {
                        position: overlap,
                        delta: gpui::ScrollDelta::Pixels(gpui::point(
                            gpui::px(0.),
                            gpui::px(-200.),
                        )),
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
            }
            window.render_frame(cx);
            let after = window.find("session-row-sess_0").bounds();
            assert_eq!(
                before.origin.y, after.origin.y,
                "the sessions panel under the dialog must not move ({before:?} -> {after:?})"
            );

            // The dialog's own list DID move (the containment is not a dead
            // zone), and its first row is gone while a later one shows.
            assert!(
                !window.find("history-row-hist_0").visible(),
                "the dialog's list scrolled off its first row"
            );
        })
        .unwrap();
    }

    /// The role split is positional, not a label (2026-10-21): the user's
    /// message hangs right in a capped bubble, the agent's reply runs
    /// full-width and borderless. This replaced a "You"/"Agent" gutter —
    /// one agent per conversation made the text meaningless, and the usual
    /// chat convention (ChatView.tsx `items-end max-w-[85%]` vs a plain
    /// full-width assistant block) carries the same information for free.
    #[gpui_kit::test]
    fn the_user_bubble_hangs_right_while_the_agent_reply_runs_full_width(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut active = crate::runtime::TabView {
            instance_id: None,
            session_id: Some("sess_1".to_string()),
            phase: TabPhase::Connected,
            running: false,
            loading_session: false,
            messages: vec![
                protocol::chat::ChatMessage {
                    id: "m_user".to_string(),
                    role: ChatRole::User,
                    parts: vec![protocol::chat::ChatPart::Text {
                        text: "a question".to_string(),
                    }],
                    created_at: 1,
                    collapsed: None,
                    mid: None,
                    file_changes: None,
                    turn_ref: None,
                },
                protocol::chat::ChatMessage {
                    id: "m_agent".to_string(),
                    role: ChatRole::Assistant,
                    parts: vec![protocol::chat::ChatPart::Text {
                        text: "an answer".to_string(),
                    }],
                    created_at: 2,
                    collapsed: None,
                    mid: None,
                    file_changes: None,
                    turn_ref: None,
                },
            ],
            pending: Vec::new(),
            sending: Vec::new(),
            server_queue: Vec::new(),
            server_queue_meta: crate::runtime::ServerQueueMetaView::default(),
            queue_editing: None,
            held_queue_choice: None,
            background: Vec::new(),
            child_transcripts: std::collections::HashMap::new(),
            has_more: false,
            total_messages: None,
            loading_earlier: false,
            approval: None,
            config_options: Vec::new(),
            usage: None,
            cache_hit: None,
            turn_stats: None,
            live_tps: None,
            plan_entries: None,
            fs_capable: false,
            rewind_cursor: None,
            rewind_mark: None,
            approval_queue: 0,
            available_commands: Vec::new(),
            notice: None,
            change_detail: None,
        };
        active.session_id = Some("sess_1".to_string());
        snap.active = Some(active);

        let (handle, _wb, _rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            let bubble = window.find("user-bubble-m_user").bounds();
            let agent = window.find("agent-row-m_agent").bounds();
            // The bubble hangs RIGHT on the agent row's right edge. The
            // 85% cap is asserted as a bound, not as a left-edge gap: a
            // message long enough to fill the cap starts close to the
            // agent's x, which is exactly why the tint and border (checked
            // in the source below) carry the role, not the offset.
            assert!(
                bubble.size.width <= agent.size.width * 0.85 + px(1.),
                "the bubble respects the 85% cap ({bubble:?} vs agent {agent:?})"
            );
            let bubble_right = bubble.origin.x + bubble.size.width;
            let agent_right = agent.origin.x + agent.size.width;
            assert!(
                (bubble_right - agent_right).abs() < px(2.),
                "the bubble is flush with the right edge ({bubble_right:?} vs {agent_right:?})"
            );
            assert!(
                bubble.origin.x > agent.origin.x,
                "the bubble does not start left of the agent row ({bubble:?} vs {agent:?})"
            );
        })
        .unwrap();
    }

    /// Regression (the 14:51 SIGABRT, 2026-10-21): the config pages' delete
    /// controls read their armed flag with
    /// `cx.entity().read_with(cx, ..)` from INSIDE `render`. gpui leases the
    /// entity for the render, so that second lease panics with "cannot read
    /// … while it is already being updated" the moment a deletable row paints
    /// — the app died as soon as the Models page showed a model. The flag is
    /// now resolved by the caller, which already holds `&Workbench`.
    #[gpui_kit::test]
    fn a_deletable_row_renders_without_re_leasing_the_workbench(cx: &mut TestAppContext) {
        use protocol::config_decode::{ModelRef, ModelsBlock, ModelsPayload};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let mut snap = connected_snapshot();
        snap.models_page = Some(crate::runtime::ModelsPageView {
            supported: Some(true),
            loading: false,
            error: None,
            models: Some(ModelsPayload {
                ok: Some(true),
                models: Some(ModelsBlock {
                    available: Some(vec![ModelRef {
                        provider_id: Some("prov_1".to_string()),
                        provider_name: Some("Provider One".to_string()),
                        model_id: Some("model_1".to_string()),
                    }]),
                    providers: None,
                    model_rules: None,
                    provider_order: None,
                }),
            }),
            busy: false,
        });

        let (handle, wb, _rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            // The page renders inside the settings overlay now (ADR-0014 §1).
            wb.update(cx, |wb, cx| {
                wb.open_settings(
                    crate::settings_overlay::SettingsSection::Models,
                    cx,
                )
            });
            // The delete control lives in the EDIT form's footer (the form
            // contract), so the deletable surface is the open form.
            let target = ModelRef {
                provider_id: Some("prov_1".to_string()),
                provider_name: Some("Provider One".to_string()),
                model_id: Some("model_1".to_string()),
            };
            wb.update(cx, |this, cx| this.open_models_form(Some(target), window, cx));
            // Painting the form is the regression: before the fix this frame
            // aborted the process on the double lease.
            window.draw(cx).clear(cx);
            assert!(
                window.find("model-delete").visible(),
                "the edit form's delete control rendered (its presence is what \
                 used to trigger the panic)"
            );
        })
        .unwrap();
    }

    /// Regression (the edit-form crash, 2026-10-21): opening the model edit
    /// form and painting it. The form reads its own field entities
    /// (`form.model_id.read(cx)`, `form.context_window.read(cx)`) while the
    /// WORKBENCH is leased for this render — legal, because those are
    /// different entities — but any helper that reached back for the
    /// workbench itself (`cx.entity().read_with(cx, ..)`, as the delete
    /// control used to) aborts the process here. Painting is the assertion.
    #[gpui_kit::test]
    fn the_model_edit_form_paints_without_re_leasing_the_workbench(cx: &mut TestAppContext) {
        use protocol::config_decode::{ModelRef, ModelsBlock, ModelsPayload};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let mut snap = connected_snapshot();
        snap.models_page = Some(crate::runtime::ModelsPageView {
            supported: Some(true),
            loading: false,
            error: None,
            models: Some(ModelsPayload {
                ok: Some(true),
                models: Some(ModelsBlock {
                    available: Some(vec![ModelRef {
                        provider_id: Some("prov_1".to_string()),
                        provider_name: Some("Provider One".to_string()),
                        model_id: Some("model_1".to_string()),
                    }]),
                    providers: None,
                    model_rules: None,
                    provider_order: None,
                }),
            }),
            busy: false,
        });

        let (handle, wb, _rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            // The page renders inside the settings overlay now (ADR-0014 §1).
            wb.update(cx, |wb, cx| {
                wb.open_settings(
                    crate::settings_overlay::SettingsSection::Models,
                    cx,
                )
            });
            window.draw(cx).clear(cx);
            // The row's edit control — the gesture that crashed.
            let target = ModelRef {
                provider_id: Some("prov_1".to_string()),
                provider_name: Some("Provider One".to_string()),
                model_id: Some("model_1".to_string()),
            };
            wb.update(cx, |this, cx| {
                this.open_models_form(Some(target), window, cx)
            });
            // Painting the OPEN form is the regression: the context window
            // and model id inputs are read during render, and the save
            // button's canSubmit check reads them again.
            window.draw(cx).clear(cx);
            assert!(
                window.find("model-form-body").visible(),
                "the edit form rendered with its fields"
            );
            assert!(
                window.find("model-save").visible(),
                "the save control rendered (its disabled state reads the form)"
            );
            assert!(
                window.find("model-delete").visible(),
                "the edit form's footer carries the delete control (the form \
                 contract: delete lives in the edit form's footer, not rows)"
            );
        })
        .unwrap();
    }

    /// The provider form's contract (ADR-0014): an UNKNOWN api_type rides
    /// verbatim through the save (never downgraded to a default), the form
    /// starts clean (Save disabled until dirty), and a typed valid URL makes
    /// it dirty — the write carries exactly what the form holds.
    #[gpui_kit::test]
    fn the_provider_form_keeps_unknown_api_types_and_gates_on_dirty(
        cx: &mut TestAppContext,
    ) {
        use protocol::config_decode::ProviderRef;

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let snap = connected_snapshot();
        let (handle, wb, rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |this, cx| {
                this.open_provider_form(
                    Some(ProviderRef {
                        provider_id: Some("prov_1".to_string()),
                        provider_name: Some("Provider One".to_string()),
                        base_url: Some(String::new()),
                        api_type: Some("weird-vendor".to_string()),
                        has_api_key: false,
                        ..Default::default()
                    }),
                    window,
                    cx,
                );
            });
            wb.update(cx, |this, cx| {
                let form = this.provider_form.as_ref().expect("form open");
                // The unknown spelling rides verbatim; the untouched form is
                // clean (Save stays disabled) and the empty URL is invalid.
                assert_eq!(form.api_type.as_deref(), Some("weird-vendor"));
                assert!(!this.provider_form_dirty(cx));
                assert!(!Workbench::provider_url_ok(""));
                // Typing a valid URL flips both gates.
                form.base_url.update(cx, |state, cx| {
                    state.set_value("https://api.example.com".to_string(), window, cx)
                });
                assert!(this.provider_form_dirty(cx));
                this.submit_provider_form(cx);
            });
            let cmds = rt.recorded_commands();
            match cmds.as_slice() {
                [UiCommand::UpdateProvider {
                    api_type, base_url, ..
                }] => {
                    assert_eq!(
                        api_type.as_deref(),
                        Some("weird-vendor"),
                        "the unknown api_type rides verbatim"
                    );
                    assert_eq!(
                        base_url.as_deref(),
                        Some("https://api.example.com")
                    );
                }
                other => panic!("expected one UpdateProvider, got {other:?}"),
            }
        })
        .unwrap();
    }

    /// The form contract's dirty leave: the first Esc on a dirty form ARMS
    /// the discard confirm (the form stays open), the second closes it. A
    /// clean form closes on the first Esc.
    #[gpui_kit::test]
    fn esc_on_a_dirty_form_asks_before_discarding(cx: &mut TestAppContext) {
        use protocol::config_decode::{ModelRef, ModelsBlock, ModelsPayload};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let mut snap = connected_snapshot();
        snap.models_page = Some(crate::runtime::ModelsPageView {
            supported: Some(true),
            loading: false,
            error: None,
            models: Some(ModelsPayload {
                ok: Some(true),
                models: Some(ModelsBlock {
                    available: Some(vec![ModelRef {
                        provider_id: Some("prov_1".to_string()),
                        provider_name: Some("Provider One".to_string()),
                        model_id: Some("model_1".to_string()),
                    }]),
                    providers: None,
                    model_rules: None,
                    provider_order: None,
                }),
            }),
            busy: false,
        });

        let (handle, wb, _rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            // The form renders inside the settings overlay, so the strip is
            // findable only with the overlay hosting the models page.
            wb.update(cx, |wb, cx| {
                wb.open_settings(
                    crate::settings_overlay::SettingsSection::Models,
                    cx,
                )
            });
            let target = ModelRef {
                provider_id: Some("prov_1".to_string()),
                provider_name: Some("Provider One".to_string()),
                model_id: Some("model_1".to_string()),
            };
            wb.update(cx, |this, cx| this.open_models_form(Some(target), window, cx));
            // A clean edit form closes on the first Esc... but flipping the
            // enabled switch makes it dirty first.
            wb.update(cx, |this, cx| {
                assert!(!this.models_form_dirty(cx), "untouched edit form is clean");
                if let Some(form) = &mut this.models_form {
                    form.enabled = !form.enabled;
                }
                assert!(this.models_form_dirty(cx));
                // First Esc: the discard confirm arms, the form stays open.
                assert!(this.close_open_settings_form(cx));
                assert!(this.models_form.is_some(), "the armed discard keeps the form");
                assert!(this.settings_form_confirm_discard);
            });
            // The arm is VISIBLE, or the press reads as a dead key (the form
            // contract's "ask"). Draws sit between the workbench updates —
            // painting inside an update would double-lease the workbench.
            window.draw(cx).clear(cx);
            assert!(
                window.find("discard-armed").visible(),
                "the armed discard renders its strip"
            );
            // Second Esc: the form closes and the arm stands down — and the
            // strip goes with it.
            wb.update(cx, |this, cx| {
                assert!(this.close_open_settings_form(cx));
                assert!(this.models_form.is_none());
                assert!(!this.settings_form_confirm_discard);
            });
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("discard-armed").is_none(),
                "the strip left with the form"
            );
        })
        .unwrap();
    }

    /// Overlay-level closes ride the same rung (the form contract: leaving a
    /// dirty form asks, wherever the leave comes from). "Back to workspace"
    /// first arms, then closes the form, and only the third press leaves the
    /// overlay — one action never skips a level.
    #[gpui_kit::test]
    fn overlay_closes_wait_for_a_dirty_form(cx: &mut TestAppContext) {
        use protocol::config_decode::{ModelRef, ModelsBlock, ModelsPayload};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let mut snap = connected_snapshot();
        snap.models_page = Some(crate::runtime::ModelsPageView {
            supported: Some(true),
            loading: false,
            error: None,
            models: Some(ModelsPayload {
                ok: Some(true),
                models: Some(ModelsBlock {
                    available: Some(vec![ModelRef {
                        provider_id: Some("prov_1".to_string()),
                        provider_name: Some("Provider One".to_string()),
                        model_id: Some("model_1".to_string()),
                    }]),
                    providers: None,
                    model_rules: None,
                    provider_order: None,
                }),
            }),
            busy: false,
        });

        let (handle, wb, _rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, cx| {
                wb.open_settings(
                    crate::settings_overlay::SettingsSection::Models,
                    cx,
                )
            });
            let target = ModelRef {
                provider_id: Some("prov_1".to_string()),
                provider_name: Some("Provider One".to_string()),
                model_id: Some("model_1".to_string()),
            };
            wb.update(cx, |this, cx| this.open_models_form(Some(target), window, cx));
            wb.update(cx, |this, cx| {
                if let Some(form) = &mut this.models_form {
                    form.enabled = !form.enabled;
                }
                // First leave request: armed, everything stays open.
                this.close_settings(cx);
                assert!(this.settings.is_some(), "the armed discard keeps the overlay");
                assert!(this.models_form.is_some());
                assert!(this.settings_form_confirm_discard);
                // Second: the form goes, the overlay stays.
                this.close_settings(cx);
                assert!(this.settings.is_some());
                assert!(this.models_form.is_none());
                assert!(!this.settings_form_confirm_discard);
                // Third: the overlay itself finally closes.
                this.close_settings(cx);
                assert!(this.settings.is_none());
            });
        })
        .unwrap();
    }

    /// The workflow sheets ride the same form contract (ADR-0014 §3): a
    /// dirty start sheet (free-JSON branch — no declaration on the detail)
    /// answers the first leave request by arming the discard confirm, the
    /// strip renders, and the second closes it.
    #[gpui_kit::test]
    fn a_dirty_workflow_form_asks_before_discarding(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let mut snap = connected_snapshot();
        snap.workflows_page = Some(crate::runtime::WorkflowsPageView {
            loading: false,
            error: None,
            overview: None,
            detail: Some(crate::runtime::WorkflowDetailView {
                scope: protocol::workflow::WorkflowScope::Global,
                name: "wf".to_string(),
                instance_id: "i1".to_string(),
                loading: false,
                detail: None,
                runs: None,
                summaries: std::collections::HashMap::new(),
            }),
            run: None,
            busy: false,
            action_instance: None,
            launches: std::collections::HashMap::new(),
            session_runs: std::collections::HashMap::new(),
        });

        let (handle, wb, _rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, cx| {
                wb.open_settings(
                    crate::settings_overlay::SettingsSection::Workflows,
                    cx,
                )
            });
            wb.update(cx, |this, cx| {
                this.open_workflow_start_form(
                    protocol::workflow::WorkflowScope::Global,
                    "wf",
                    "i1",
                    window,
                    cx,
                );
                assert!(!this.workflow_form_dirty(cx), "an untouched sheet is clean");
            });
            // Type into the free-form JSON area — the sheet goes dirty.
            wb.update(cx, |this, cx| {
                if let Some(form) = &this.workflow_start_form {
                    if let Some(area) = &form.free_json {
                        area.update(cx, |s, cx| {
                            s.set_value("{\"target\": \"src/\"}".to_string(), window, cx)
                        });
                    }
                }
                assert!(this.workflow_form_dirty(cx));
                // First leave: the discard confirm arms, the sheet stays.
                assert!(this.close_open_settings_form(cx));
                assert!(
                    this.workflow_start_form.is_some(),
                    "the armed discard keeps the sheet"
                );
                assert!(this.settings_form_confirm_discard);
            });
            window.draw(cx).clear(cx);
            assert!(
                window.find("discard-armed").visible(),
                "the workflow sheet renders the same strip"
            );
            // Second leave: the sheet closes, the arm and strip go with it.
            wb.update(cx, |this, cx| {
                assert!(this.close_open_settings_form(cx));
                assert!(this.workflow_start_form.is_none());
                assert!(!this.settings_form_confirm_discard);
            });
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("discard-armed").is_none(),
                "the strip left with the sheet"
            );
        })
        .unwrap();
    }

    /// An overlay-level close waits for a dirty workflow sheet too — one
    /// action never skips a level, whatever surface the form lives on.
    #[gpui_kit::test]
    fn overlay_close_waits_for_a_dirty_workflow_form(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let mut snap = connected_snapshot();
        snap.workflows_page = Some(crate::runtime::WorkflowsPageView {
            loading: false,
            error: None,
            overview: None,
            detail: Some(crate::runtime::WorkflowDetailView {
                scope: protocol::workflow::WorkflowScope::Global,
                name: "wf".to_string(),
                instance_id: "i1".to_string(),
                loading: false,
                detail: None,
                runs: None,
                summaries: std::collections::HashMap::new(),
            }),
            run: None,
            busy: false,
            action_instance: None,
            launches: std::collections::HashMap::new(),
            session_runs: std::collections::HashMap::new(),
        });

        let (handle, wb, _rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, cx| {
                wb.open_settings(
                    crate::settings_overlay::SettingsSection::Workflows,
                    cx,
                )
            });
            wb.update(cx, |this, cx| {
                this.open_workflow_start_form(
                    protocol::workflow::WorkflowScope::Global,
                    "wf",
                    "i1",
                    window,
                    cx,
                );
            });
            // Dirty the sheet, then leave at the overlay level.
            wb.update(cx, |this, cx| {
                if let Some(form) = &this.workflow_start_form {
                    if let Some(area) = &form.free_json {
                        area.update(cx, |s, cx| {
                            s.set_value("{\"target\": \"src/\"}".to_string(), window, cx)
                        });
                    }
                }
                this.close_settings(cx);
                assert!(
                    this.settings.is_some(),
                    "the armed discard keeps the overlay"
                );
                assert!(this.workflow_start_form.is_some());
                // Second: the sheet goes, the overlay stays; third closes it.
                this.close_settings(cx);
                assert!(this.settings.is_some());
                assert!(this.workflow_start_form.is_none());
                this.close_settings(cx);
                assert!(this.settings.is_none());
            });
        })
        .unwrap();
    }

    /// Any edit stands the discard confirm down, not just typing: after the
    /// first close arms, a level-chip toggle un-arms it and the next close
    /// must ask again.
    #[gpui_kit::test]
    fn a_chip_toggle_stands_down_the_discard_confirm(cx: &mut TestAppContext) {
        use protocol::config_decode::{ModelRef, ModelsBlock, ModelsPayload};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let mut snap = connected_snapshot();
        snap.models_page = Some(crate::runtime::ModelsPageView {
            supported: Some(true),
            loading: false,
            error: None,
            models: Some(ModelsPayload {
                ok: Some(true),
                models: Some(ModelsBlock {
                    available: Some(vec![ModelRef {
                        provider_id: Some("prov_1".to_string()),
                        provider_name: Some("Provider One".to_string()),
                        model_id: Some("model_1".to_string()),
                    }]),
                    providers: None,
                    model_rules: None,
                    provider_order: None,
                }),
            }),
            busy: false,
        });

        let (handle, wb, _rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            let target = ModelRef {
                provider_id: Some("prov_1".to_string()),
                provider_name: Some("Provider One".to_string()),
                model_id: Some("model_1".to_string()),
            };
            wb.update(cx, |this, cx| this.open_models_form(Some(target), window, cx));
            wb.update(cx, |this, cx| {
                if let Some(form) = &mut this.models_form {
                    form.enabled = !form.enabled;
                }
                assert!(this.close_open_settings_form(cx));
                assert!(this.settings_form_confirm_discard);
                // The chip edit (a non-typing control) un-arms the confirm.
                this.toggle_models_level("high", cx);
                assert!(!this.settings_form_confirm_discard);
                // So the next close asks again instead of discarding.
                assert!(this.close_open_settings_form(cx));
                assert!(this.models_form.is_some());
                assert!(this.settings_form_confirm_discard);
            });
        })
        .unwrap();
    }

    /// A minimal active TabView for the V2 chrome checks (an attached,
    /// connected, empty session).
    fn active_view(phase: TabPhase) -> crate::runtime::TabView {
        crate::runtime::TabView {
            instance_id: Some("i1".to_string()),
            session_id: Some("sess_1".to_string()),
            phase,
            running: false,
            loading_session: false,
            messages: Vec::new(),
            pending: Vec::new(),
            sending: Vec::new(),
            server_queue: Vec::new(),
            server_queue_meta: crate::runtime::ServerQueueMetaView::default(),
            queue_editing: None,
            held_queue_choice: None,
            background: Vec::new(),
            child_transcripts: std::collections::HashMap::new(),
            has_more: false,
            total_messages: None,
            loading_earlier: false,
            approval: None,
            config_options: Vec::new(),
            usage: None,
            cache_hit: None,
            turn_stats: None,
            live_tps: None,
            plan_entries: None,
            fs_capable: false,
            rewind_cursor: None,
            rewind_mark: None,
            approval_queue: 0,
            available_commands: Vec::new(),
            notice: None,
            change_detail: None,
        }
    }

    /// A tab parked on a pre-V2 bridge (TabPhase::Unsupported) paints the
    /// "backend needs an update" card in place of the transcript, and its
    /// Retry re-handshakes exactly that tab.
    #[gpui_kit::test]
    fn a_bridge_too_old_tab_shows_the_update_card_and_retry_rehandshakes(
        cx: &mut TestAppContext,
    ) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        snap.tabs[0].phase = TabPhase::Unsupported;
        snap.active = Some(active_view(TabPhase::Unsupported));
        let (handle, _wb, rt) = open(cx, snap, 800.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find("bridge-too-old").visible(), "the card is up");
            window.click("bridge-too-old-retry", cx);
        })
        .unwrap();
        let recorded = rt.recorded_commands();
        assert_eq!(recorded.len(), 1, "got {recorded:?}");
        assert!(
            matches!(recorded[0], UiCommand::RetryTab { id: 7 }),
            "Retry re-handshakes the parked tab"
        );
    }

    /// The queue tray lists upstream's queue AFTER the outbox: one row per
    /// item with Send now / Edit / Discard, each wired to its own command. An
    /// item another editor is rewriting, one already on its way into a turn,
    /// and a queued /compact (a label, no text) show their state with only
    /// the controls upstream would accept.
    #[gpui_kit::test]
    fn the_queue_tray_lists_server_queue_items_with_their_commands(cx: &mut TestAppContext) {
        use protocol::session::ServerQueueItem;

        let item = |id: &str,
                    kind: Option<&str>,
                    text: Option<&str>,
                    dispatch: Option<&str>,
                    locked: bool| {
            ServerQueueItem {
                queue_item_id: id.to_string(),
                kind: kind.map(str::to_string),
                text: text.map(str::to_string),
                dispatch_state: dispatch.map(str::to_string),
                edit_locked: locked,
                edit_lock_editor_id: locked.then(|| "other-device".to_string()),
                attachments_count: 0,
            }
        };
        let row = |index: usize| {
            gpui_kit::SharedString::from(format!("server-queue-row-{index}"))
        };

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.server_queue_meta.auto_drain = false;
        view.server_queue_meta.pause_reason = Some("stopped".to_string());
        view.server_queue = vec![
            item("q_a", Some("sendText"), Some("first"), None, false),
            item("q_locked", Some("sendText"), Some("theirs"), None, true),
            item("q_leaving", Some("sendText"), Some("on its way"), Some("reserved"), false),
            item("q_compact", Some("compact"), None, None, false),
        ];
        snap.active = Some(view);
        let (handle, _wb, rt) = open(cx, snap, 900.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find("server-queue-paused-row").visible(),
                "paused reason row is shown when auto_drain is false"
            );
            for index in 0..4 {
                assert!(window.find(row(index)).visible(), "row {index} is up");
            }
            // Paused row resume button + follow-up mode chip.
            window.click("server-queue-resume-btn", cx);
            window.click("composer-chip-followup", cx);
            // An item at rest: send, edit, reorder down (up is disabled on #0), discard.
            window.click(("server-queue-send", 0usize), cx);
            window.click(("server-queue-edit", 0usize), cx);
            window.click(("server-queue-down", 0usize), cx);
            window.click(("server-queue-discard", 0usize), cx);
            // Locked elsewhere: offers Release, no send/edit/discard.
            assert!(window.try_find(("server-queue-send", 1usize)).is_none());
            assert!(window.try_find(("server-queue-edit", 1usize)).is_none());
            assert!(window.try_find(("server-queue-discard", 1usize)).is_none());
            window.click(("server-queue-unlock", 1usize), cx);
            // Reserved into a turn: no controls at all.
            assert!(window.try_find(("server-queue-send", 2usize)).is_none());
            assert!(window.try_find(("server-queue-edit", 2usize)).is_none());
            assert!(window.try_find(("server-queue-unlock", 2usize)).is_none());
            assert!(window.try_find(("server-queue-discard", 2usize)).is_none());
            // A queued /compact can be sent, reordered up, or dropped, not edited.
            assert!(window.try_find(("server-queue-send", 3usize)).is_some());
            assert!(window.try_find(("server-queue-edit", 3usize)).is_none());
            window.click(("server-queue-up", 3usize), cx);
            window.click(("server-queue-discard", 3usize), cx);
        })
        .unwrap();
        let shape = |c: &UiCommand| match c {
            UiCommand::QueueSendNow { queue_item_id } => format!("send {queue_item_id}"),
            UiCommand::QueueEdit { queue_item_id } => format!("edit {queue_item_id}"),
            UiCommand::QueueDiscard { queue_item_id } => format!("discard {queue_item_id}"),
            UiCommand::QueueReleaseEdit { queue_item_id } => format!("unlock {queue_item_id}"),
            UiCommand::QueueReorder {
                queue_item_id,
                direction,
            } => format!("reorder {queue_item_id} {direction}"),
            UiCommand::QueueSetAutoDrain { auto_drain } => format!("autoDrain {auto_drain}"),
            UiCommand::QueueSetFollowupMode { guide } => format!("guide {guide}"),
            other => format!("{other:?}"),
        };
        assert_eq!(
            rt.recorded_commands().iter().map(shape).collect::<Vec<_>>(),
            vec![
                "autoDrain true",
                "guide true",
                "send q_a",
                "edit q_a",
                "reorder q_a 1",
                "discard q_a",
                "unlock q_locked",
                "reorder q_compact -1",
                "discard q_compact",
            ],
            "each control sends its own command for its own item"
        );
    }

    /// The held-queue choice dialog lists waiting items and wires Keep, Clear,
    /// and Cancel to `AnswerHeldQueueChoice`, while the in-place queue edit
    /// banner wires Cancel to `QueueCancelEdit`.
    #[gpui_kit::test]
    fn held_queue_dialog_and_edit_banner_dispatch_commands(cx: &mut TestAppContext) {
        use protocol::session::{HeldQueueDisposition, ServerQueueItem};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.server_queue = vec![ServerQueueItem {
            queue_item_id: "q_1".to_string(),
            kind: Some("sendText".to_string()),
            text: Some("waiting message".to_string()),
            dispatch_state: None,
            edit_locked: true,
            edit_lock_editor_id: Some("gpui-self".to_string()),
            attachments_count: 0,
        }];
        view.queue_editing = Some(crate::runtime::QueueEditingView {
            session_id: "sess_1".to_string(),
            queue_item_id: "q_1".to_string(),
            phase: crate::runtime::QueueEditPhase::Editing,
            target_gone: false,
        });
        view.held_queue_choice = Some(crate::runtime::HeldQueueChoiceView {
            session_id: "sess_1".to_string(),
            draft_text: "new prompt".to_string(),
            draft_images: 0,
            queue_item_ids: vec!["q_1".to_string()],
        });
        snap.active = Some(view);

        let (handle, wb, rt) = open(cx, snap, 900.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find("queue-edit-banner").visible());
            assert!(window.find("held-queue-dialog").visible());
            assert!(window.find("held-queue-item-0").visible());
            window.click("held-queue-keep-btn", cx);
            window.click("held-queue-clear-btn", cx);
            window.click("held-queue-cancel-btn", cx);
            // Dismiss the modal so the edit banner's cancel button is unobstructed.
            wb.update(cx, |this, cx| {
                if let Some(active) = this.snap.active.as_mut() {
                    active.held_queue_choice = None;
                }
                if let Some(tab) = this.tab.as_mut() {
                    tab.held_queue_choice = None;
                }
                cx.notify();
            });
            window.draw(cx).clear(cx);
            window.click("queue-edit-cancel-btn", cx);
        })
        .unwrap();

        let cmds: Vec<String> = rt
            .recorded_commands()
            .into_iter()
            .map(|c| match c {
                UiCommand::AnswerHeldQueueChoice {
                    disposition: Some(HeldQueueDisposition::KeepQueueAndSend),
                } => "keep".to_string(),
                UiCommand::AnswerHeldQueueChoice {
                    disposition: Some(HeldQueueDisposition::ClearQueueAndSend),
                } => "clear".to_string(),
                UiCommand::AnswerHeldQueueChoice { disposition: None } => "cancel".to_string(),
                UiCommand::QueueCancelEdit => "cancel-edit".to_string(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(cmds, vec!["keep", "clear", "cancel", "cancel-edit"]);
    }

    #[gpui_kit::test]
    fn history_archive_filter_and_delete_confirm_sheet_work(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        snap.history.open = true;
        snap.history.projects = Some(vec![crate::runtime::HistoryProjectRow {
            workspace_path: "/w/demo".to_string(),
            sessions: 2,
            last_active: 1_000,
        }]);
        snap.history.selected = Some(crate::runtime::HistorySelected {
            workspace_path: "/w/demo".to_string(),
            rows: vec![
                crate::runtime::HistoryRow {
                    session_id: "hist_active".to_string(),
                    title: Some("Active chat".to_string()),
                    updated_at: Some("2026-12-03T00:00:00Z".to_string()),
                    live: false,
                    archived: false,
                },
                crate::runtime::HistoryRow {
                    session_id: "hist_arch".to_string(),
                    title: Some("Archived chat".to_string()),
                    updated_at: Some("2026-12-02T00:00:00Z".to_string()),
                    live: false,
                    archived: true,
                },
            ],
            next_cursor: None,
            loading_page: false,
            loading_more: false,
            error: None,
            resuming: None,
            deleting: None,
            archiving: None,
            engine: None,
            ops: protocol::engines::SessionOps::ALL,
        });

        let (handle, wb, rt) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            // Default filter shows active rows only and hides archived rows.
            assert!(window.find("history-filter-bar").visible());
            assert!(window.find("history-row-hist_active").visible());
            assert!(window.try_find("history-row-hist_arch").is_none());

            // Switching to Archived shows archived rows and hides active rows.
            window.click("history-filter-archived", cx);
            window.draw(cx).clear(cx);
            assert!(window.find("history-row-hist_arch").visible());
            assert!(window.try_find("history-row-hist_active").is_none());

            // Confirmation sheet cancels cleanly without emitting a command,
            // and submits DeleteProject / DeleteSession / DeleteHistorySession.
            wb.update(cx, |this, cx| {
                this.open_confirm(
                    super::ConfirmAction::DeleteProject {
                        workspace_path: "/w/demo".to_string(),
                    },
                    cx,
                );
            });
            window.draw(cx).clear(cx);
            assert!(window.find("confirm-sheet").visible());
            window.click("confirm-cancel", cx);
            window.draw(cx).clear(cx);
            assert!(window.try_find("confirm-sheet").is_none());

            wb.update(cx, |this, cx| {
                this.open_confirm(
                    super::ConfirmAction::DeleteProject {
                        workspace_path: "/w/demo".to_string(),
                    },
                    cx,
                );
            });
            window.draw(cx).clear(cx);
            window.click("confirm-submit", cx);
            window.draw(cx).clear(cx);
            assert!(window.try_find("confirm-sheet").is_none());

            wb.update(cx, |this, cx| {
                this.open_confirm(
                    super::ConfirmAction::DeleteSession {
                        instance_id: Some("i1".to_string()),
                        session_id: "s1".to_string(),
                        workspace_path: "/w/demo".to_string(),
                        title: "Live chat".to_string(),
                    },
                    cx,
                );
            });
            window.draw(cx).clear(cx);
            window.click("confirm-submit", cx);

            wb.update(cx, |this, cx| {
                this.open_confirm(
                    super::ConfirmAction::DeleteSession {
                        instance_id: None,
                        session_id: "hist_arch".to_string(),
                        workspace_path: "/w/demo".to_string(),
                        title: "Archived chat".to_string(),
                    },
                    cx,
                );
            });
            window.draw(cx).clear(cx);
            window.click("confirm-submit", cx);
        })
        .unwrap();

        let cmds: Vec<String> = rt
            .recorded_commands()
            .into_iter()
            .map(|c| match c {
                UiCommand::DeleteProject { workspace_path } => format!("del-proj:{workspace_path}"),
                UiCommand::DeleteSession {
                    instance_id,
                    session_id,
                    workspace_path,
                } => format!("del-sess:{instance_id}:{session_id}:{workspace_path}"),
                UiCommand::DeleteHistorySession { session_id } => format!("del-hist:{session_id}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            cmds,
            vec![
                "del-proj:/w/demo",
                "del-sess:i1:s1:/w/demo",
                "del-hist:hist_arch"
            ]
        );
    }

    /// A compaction is a divider row in the transcript (V2
    /// `compaction_update`): the running row carries no summary, and a
    /// replayed one folds its summary out behind the label. The row is
    /// patched in place wherever it sits — V2 updates the entity, not the
    /// tail — so a compaction that ends after the user already sent the next
    /// prompt still settles.
    #[gpui_kit::test]
    fn a_compaction_row_settles_in_place_and_folds_its_summary(cx: &mut TestAppContext) {
        use protocol::chat::{ChatMessage, ChatPart, CompactionPart};

        let compaction = |status: &str, summary: Option<&str>| {
            ChatPart::Compaction(CompactionPart {
                id: "compact_a".to_string(),
                status: status.to_string(),
                summary: summary.map(str::to_string),
                error: None,
            })
        };
        let row = |id: &str, part: ChatPart| ChatMessage {
            id: id.to_string(),
            role: ChatRole::Assistant,
            parts: vec![part],
            created_at: 0,
            collapsed: None,
            mid: None,
            file_changes: None,
            turn_ref: None,
        };

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.messages = vec![
            row("c1", compaction("in_progress", None)),
            row("m2", ChatPart::Text {
                text: "sent meanwhile".to_string(),
            }),
        ];
        snap.active = Some(view);
        let (handle, wb, _rt) = open(cx, snap, 900.);
        let label = || gpui_kit::SharedString::from("compaction-c1-0");
        let summary = || gpui_kit::SharedString::from("compaction-summary-c1-0");
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find(label()).visible(), "the running row is up");
            assert!(window.try_find(summary()).is_none(), "nothing to unfold yet");

            // The compaction ends after the next prompt was already sent:
            // the FIRST row changes, the tail does not.
            wb.update(cx, |wb, cx| {
                wb.tab.as_mut().expect("an active tab").messages[0].parts[0] =
                    compaction("completed", Some("Earlier work, summarized."));
                wb.apply_snapshot_inner(cx);
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find(label()).visible());
            assert!(
                window.try_find(summary()).is_none(),
                "the summary stays folded by default"
            );
            window.click(label(), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find(summary()).visible(),
                "the label unfolds the summary"
            );
            window.click(label(), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.try_find(summary()).is_none(), "and folds it back");
        })
        .unwrap();
    }
    /// Background work shows as activity: the tab carries a hollow badge with
    /// its count while the session's foreground is idle, the status bar's
    /// segment says "N in background" and leads to the background page, and
    /// the page lists each item with the control its state allows — Stop
    /// while cancellable, dismiss once finished. A shell's row unfolds the
    /// output tail the bridge kept.
    #[gpui_kit::test]
    fn background_work_shows_as_activity_and_its_page_offers_each_items_control(
        cx: &mut TestAppContext,
    ) {
        use protocol::background::{
            BackgroundTask, SubagentTask, TaskPhase, TaskStatus, TerminalTask, WorkflowTask,
        };
        use protocol::chat::{ChatMessage, ChatPart, ChatRole, ToolCallPart};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.background = vec![
            BackgroundTask::Terminal(TerminalTask {
                terminal_id: "call_b".to_string(),
                title: "npm test".to_string(),
                output: "ok 1\nok 2\n".to_string(),
                status: TaskStatus::Running,
                exit_code: None,
                cancellable: true,
                task_id: Some("exec_1".to_string()),
            }),
            BackgroundTask::Subagent(SubagentTask {
                session_id: "child_1".to_string(),
                title: "audit parser".to_string(),
                state: TaskPhase::Running,
                stop_reason: None,
                error: None,
                cancellable: true,
                task_id: Some("agent_1".to_string()),
            }),
            BackgroundTask::Workflow(WorkflowTask {
                tool_call_id: "call_wf".to_string(),
                status: TaskStatus::Completed,
                cancellable: false,
                task_id: Some("run_42".to_string()),
            }),
        ];
        view.child_transcripts.insert(
            "child_1".to_string(),
            vec![
                ChatMessage {
                    id: "cm_1".to_string(),
                    role: ChatRole::User,
                    parts: vec![ChatPart::Text {
                        text: "check parser edge cases".to_string(),
                    }],
                    created_at: 1,
                    collapsed: None,
                    mid: None,
                    file_changes: None,
                    turn_ref: None,
                },
                ChatMessage {
                    id: "cm_2".to_string(),
                    role: ChatRole::Assistant,
                    parts: vec![
                        ChatPart::Thought {
                            text: "scanning token rules".to_string(),
                        },
                        ChatPart::ToolCall(ToolCallPart {
                            tool_call_id: "tc_1".to_string(),
                            tool_name: "Read".to_string(),
                            detail: "src/parser.rs".to_string(),
                            status: "completed".to_string(),
                            kind: None,
                            raw_name: None,
                            raw_input: None,
                            partial_input: None,
                            fold_kind: None,
                            diffs: None,
                        }),
                        ChatPart::Text {
                            text: "All cases verified.".to_string(),
                        },
                    ],
                    created_at: 2,
                    collapsed: None,
                    mid: None,
                    file_changes: None,
                    turn_ref: None,
                },
            ],
        );
        snap.active = Some(view);
        snap.tabs[0].background = 2;
        snap.background_count = 2;
        let (handle, _wb, rt) = open(cx, snap, 900.);
        let label = |name: &str| gpui_kit::SharedString::from(name.to_string());
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find(("tab-background", 7u64)).visible(),
                "the tab badge shows the background count"
            );
            assert!(window.find(label("status-activity")).visible());
            assert!(
                window.find(label("composer-background")).visible(),
                "the composer offers the count, not a stop button"
            );
            assert!(window.try_find("stop").is_none());

            // The status segment opens the page.
            window.click(label("status-activity"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find(label("background-list")).visible());
            for index in 0..3 {
                assert!(window.find(label(&format!("background-row-{index}"))).visible());
                // Stop / Dismiss are no longer exposed directly on cards.
                assert!(window.try_find(label(&format!("background-stop-{index}"))).is_none());
                assert!(window
                    .try_find(label(&format!("background-dismiss-{index}")))
                    .is_none());
            }

            // 1) Shell row opens detail modal with full output, Copy output, and Stop.
            window.click(label("background-row-0"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find(label("background-detail-dialog")).visible());
            assert!(window.find(label("background-detail-output")).visible());
            assert!(window.find(label("background-detail-copy-output")).visible());
            assert!(window.find(label("background-detail-stop")).visible());
            assert!(window.try_find(label("background-detail-dismiss")).is_none());
            window.click(label("background-detail-stop"), cx);
            window.click(label("background-detail-close"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.try_find(label("background-detail-dialog")).is_none());

            // 2) Subagent row opens detail modal with child transcript and collapsible parts.
            window.click(label("background-row-1"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find(label("background-detail-transcript")).visible());
            assert!(window.try_find(label("bg-thought-body-cm_2-0")).is_none());
            window.click(label("bg-thought-cm_2-0"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find(label("bg-thought-body-cm_2-0")).visible());
            assert!(window.try_find(label("bg-tool-body-cm_2-1")).is_none());
            window.click(label("bg-tool-cm_2-1"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find(label("bg-tool-body-cm_2-1")).visible());
            window.click(label("background-detail-close-x"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.try_find(label("background-detail-dialog")).is_none());

            // 3) Finished workflow row opens detail modal with workflow info,
            // open-workflow action, and Dismiss (no Stop).
            window.click(label("background-row-2"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find(label("background-detail-workflow")).visible());
            assert!(window.find(label("background-detail-open-workflow")).visible());
            assert!(window.find(label("background-detail-dismiss")).visible());
            assert!(window.try_find(label("background-detail-stop")).is_none());
            window.click(label("background-detail-dismiss"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(
                window.try_find(label("background-detail-dialog")).is_none(),
                "dismissing from detail closes the modal"
            );
        })
        .unwrap();
        let shape = |c: &UiCommand| match c {
            UiCommand::CancelBackground { task } => format!("stop {}", task.key()),
            UiCommand::DismissBackground { task } => format!("dismiss {}", task.key()),
            other => format!("{other:?}"),
        };
        assert_eq!(
            rt.recorded_commands().iter().map(shape).collect::<Vec<_>>(),
            vec!["stop terminal:call_b", "dismiss tool_call:call_wf"],
            "each control names its own item from inside the detail modal"
        );
    }

    /// A finished task's long output opens the detail dialog at the top, with
    /// a scrollable body and the library scrollbar's overlay present.
    #[gpui_kit::test]
    fn background_detail_finished_output_scrolls_with_a_scrollbar(cx: &mut TestAppContext) {
        use protocol::background::{BackgroundTask, TaskStatus, TerminalTask};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.background = vec![BackgroundTask::Terminal(TerminalTask {
            terminal_id: "call_done".to_string(),
            title: "finished".to_string(),
            output: (1..=80).map(|i| format!("line {i}\n")).collect(),
            status: TaskStatus::Completed,
            exit_code: Some(0),
            cancellable: false,
            task_id: None,
        })];
        snap.active = Some(view);
        let (handle, wb, _rt) = open(cx, snap, 900.);
        let label = |name: &str| gpui_kit::SharedString::from(name.to_string());
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            wb.update(cx, |wb, cx| wb.open_background_detail("terminal:call_done".into(), cx));
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find(label("background-detail-body")).visible());
            let scroll = wb.read(cx).background_detail_scroll.clone();
            assert!(
                scroll.max_offset().y > px(0.),
                "the long output must overflow the body"
            );
            assert_eq!(
                scroll.offset().y,
                px(0.),
                "a finished task opens at the top, not the bottom"
            );
        })
        .unwrap();
        // The library's ScrollbarLayer wraps the bar in an overlay marked
        // with this selector; it only renders inside a scroll container.
        let mut visual = gpui_kit::VisualTestContext::from_window(handle.into(), cx);
        assert!(
            visual.debug_bounds("scrollbar-overlay").is_some(),
            "the body must carry the library scrollbar overlay"
        );
    }

    /// A live task opens pinned to the bottom; new output keeps it there. The
    /// follow is derived from the scroll handle on each render, so a scrollbar
    /// drag (which writes the offset without a wheel event) takes the view
    /// out of follow, and returning to the bottom resumes it.
    #[gpui_kit::test]
    fn background_detail_live_output_follows_tail_and_yields_to_scrollbar_drag(
        cx: &mut TestAppContext,
    ) {
        use protocol::background::{BackgroundTask, TaskStatus, TerminalTask};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.background = vec![BackgroundTask::Terminal(TerminalTask {
            terminal_id: "call_live".to_string(),
            title: "running".to_string(),
            output: (1..=80).map(|i| format!("line {i}\n")).collect(),
            status: TaskStatus::Running,
            exit_code: None,
            cancellable: true,
            task_id: None,
        })];
        snap.active = Some(view);
        let (handle, wb, _rt) = open(cx, snap, 900.);
        let append = |wb: &Entity<Workbench>, cx: &mut App, n: usize| {
            wb.update(cx, |wb, cx| {
                if let Some(protocol::background::BackgroundTask::Terminal(t)) = wb
                    .snap
                    .active
                    .as_mut()
                    .and_then(|tab| tab.background.first_mut())
                {
                    for i in 0..n {
                        t.output.push_str(&format!("more {}\n", i));
                    }
                }
                wb.tab = wb.snap.active.clone();
                wb.apply_snapshot_inner(cx);
            });
        };
        let scroll = {
            cx.update_window(handle.into(), |_, window, cx| {
                window.draw(cx).clear(cx);
                wb.update(cx, |wb, cx| wb.open_background_detail("terminal:call_live".into(), cx));
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                wb.read(cx).background_detail_scroll.clone()
            })
            .unwrap()
        };

        let at_bottom = |scroll: &gpui::ScrollHandle| {
            let max = scroll.max_offset().y;
            max > px(0.) && (-scroll.offset().y) >= max - px(2.)
        };

        // 1) A live task opens at the tail.
        assert!(scroll.max_offset().y > px(0.));
        assert!(at_bottom(&scroll), "a live task opens pinned to its tail");

        // 2) New output keeps the body pinned to the tail.
        cx.update_window(handle.into(), |_, window, cx| {
            append(&wb, cx, 20);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert!(at_bottom(&scroll), "growth keeps a following body at the tail");

        // 3) A scrollbar drag writes the offset directly (no wheel event):
        // scrolling away from the bottom ends the follow and new output must
        // not drag the view back.
        cx.update_window(handle.into(), |_, window, cx| {
            scroll.set_offset(gpui::point(gpui::px(0.), gpui::px(0.)));
            wb.update(cx, |_, cx| cx.notify());
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(scroll.offset().y, px(0.), "the drag position holds");
        assert!(!at_bottom(&scroll), "a drag away from the tail is off-follow");
        cx.update_window(handle.into(), |_, window, cx| {
            append(&wb, cx, 20);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(
            scroll.offset().y,
            px(0.),
            "new output must not pull an off-follow body back down"
        );

        // 4) Returning to the bottom resumes the follow; later output stays
        // in view.
        let max = scroll.max_offset().y;
        cx.update_window(handle.into(), |_, window, cx| {
            scroll.set_offset(gpui::point(gpui::px(0.), -max));
            wb.update(cx, |_, cx| cx.notify());
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            append(&wb, cx, 20);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert!(
            at_bottom(&scroll),
            "back at the bottom, the body follows new output again"
        );
    }

    /// Expanded tool cards scroll one by one. The library scrollable keys its
    /// scroll state on its id and defaults that id to the call site, so card
    /// bodies without an id of their own all shared one scroll position.
    #[gpui_kit::test]
    fn background_detail_tool_cards_scroll_independently(cx: &mut TestAppContext) {
        use protocol::background::{BackgroundTask, SubagentTask, TaskPhase};
        use protocol::chat::{ChatMessage, ChatPart, ChatRole, ToolCallPart};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        // Enough lines to overflow a card body's 220px; the wheel lands near
        // the top of the body, inside its viewport.
        let detail = |tag: &str| (1..=20).map(|i| format!("{tag} line {i}\n")).collect::<String>();
        let tool = |id: &str, tag: &str| {
            ChatPart::ToolCall(ToolCallPart {
                tool_call_id: id.to_string(),
                tool_name: "Read".to_string(),
                detail: detail(tag),
                status: "completed".to_string(),
                kind: None,
                raw_name: None,
                raw_input: None,
                partial_input: None,
                fold_kind: None,
                diffs: None,
            })
        };
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        // A finished task opens the dialog at the top of its transcript.
        view.background = vec![BackgroundTask::Subagent(SubagentTask {
            session_id: "child_1".to_string(),
            title: "audit parser".to_string(),
            state: TaskPhase::Idle,
            stop_reason: Some("end_turn".to_string()),
            error: None,
            cancellable: false,
            task_id: Some("agent_1".to_string()),
        })];
        view.child_transcripts.insert(
            "child_1".to_string(),
            vec![ChatMessage {
                id: "cm_2".to_string(),
                role: ChatRole::Assistant,
                parts: vec![tool("tc_1", "first"), tool("tc_2", "second")],
                created_at: 2,
                collapsed: None,
                mid: None,
                file_changes: None,
                turn_ref: None,
            }],
        );
        snap.active = Some(view);
        let (handle, wb, _rt) = open(cx, snap, 900.);
        let label = |name: String| gpui_kit::SharedString::from(name);
        wb.update(cx, |wb, cx| {
            wb.open_background_detail("subagent:child_1".into(), cx);
            wb.background_detail_expanded.insert(("cm_2".to_string(), 0));
            wb.background_detail_expanded.insert(("cm_2".to_string(), 1));
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            // Where a body's text sits under its own card's header: that
            // distance is the card's scroll offset, whatever the dialog body
            // around the transcript does.
            let scrolled = |window: &mut gpui_kit::Window, part: usize| {
                let header = window
                    .find(label(format!("bg-tool-cm_2-{part}")))
                    .bounds();
                window
                    .find(label(format!("bg-tool-body-cm_2-{part}")))
                    .bounds()
                    .top()
                    - header.top()
            };
            let before = [scrolled(window, 0), scrolled(window, 1)];
            let over_first = window
                .find(label("bg-tool-body-cm_2-0".to_string()))
                .bounds()
                .origin
                + gpui::point(gpui::px(20.), gpui::px(60.));
            window.render_frame(cx);
            window.dispatch_event(
                gpui::ScrollEvent {
                    position: over_first,
                    delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-80.))),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let after = [scrolled(window, 0), scrolled(window, 1)];
            assert!(
                after[0] < before[0],
                "the wheel over the first card scrolls its body: {:?} -> {:?}",
                before[0],
                after[0]
            );
            assert_eq!(
                after[1], before[1],
                "the second card keeps its own scroll position"
            );
        })
        .unwrap();
    }

    /// The page lists the NEWEST item first: finished items linger until
    /// dismissed, so in arrival order a long session buried the running one at
    /// the far end of the scroller. A row's id keeps its stored index — it
    /// names the task, not its slot on screen.
    #[gpui_kit::test]
    fn background_page_lists_the_newest_item_first(cx: &mut TestAppContext) {
        use protocol::background::{BackgroundTask, TaskStatus, TerminalTask};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.background = (0..3)
            .map(|i| {
                BackgroundTask::Terminal(TerminalTask {
                    terminal_id: format!("call_{i}"),
                    title: format!("shell {i}"),
                    output: String::new(),
                    status: TaskStatus::Completed,
                    exit_code: Some(0),
                    cancellable: false,
                    task_id: None,
                })
            })
            .collect();
        snap.active = Some(view);
        let (handle, wb, _rt) = open(cx, snap, 900.);
        let label = |name: &str| gpui_kit::SharedString::from(name.to_string());
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, cx| wb.open_background_panel(cx));
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let top = |index: usize| {
                window
                    .find(label(&format!("background-row-{index}")))
                    .bounds()
                    .origin
                    .y
            };
            assert!(
                top(2) < top(1) && top(1) < top(0),
                "newest first, got y0={:?} y1={:?} y2={:?}",
                top(0),
                top(1),
                top(2)
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn turn_changes_chip_opens_and_renders_change_detail_dialog(cx: &mut TestAppContext) {
        use crate::runtime::{ChangeDetailStatus, ChangeDetailView, RewindPreviewState};
        use gpui_kit::component::ActiveTheme as _;
        use protocol::chat::{ChatMessage, ChatPart, TurnFileChanges, TurnRef};
        use protocol::rewind::{
            ChangeFile, ChangePatchHunk, ChangeSummary, RewindPreview, RewindSafeAction,
            RewindSafeFile, RewindUnsafeFile,
        };

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let turn_ref = TurnRef {
            row_id: 5,
            entity_id: "m_user".to_string(),
        };
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.messages = vec![ChatMessage {
            id: "m_user".to_string(),
            role: ChatRole::User,
            parts: vec![ChatPart::Text {
                text: "refactor it".to_string(),
            }],
            created_at: 1,
            collapsed: None,
            mid: Some("m_user".to_string()),
            file_changes: Some(TurnFileChanges {
                files: Some(2),
                additions: Some(11),
                deletions: Some(3),
                state: None,
            }),
            turn_ref: Some(turn_ref.clone()),
        }];
        snap.active = Some(view);

        let (handle, wb, rt) = open(cx, snap.clone(), 960.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find("turn-changes-m_user").visible(),
                "file-changes chip renders under the user bubble"
            );
            window.click("turn-changes-m_user", cx);
            window.draw(cx).clear(cx);
            assert!(rt.recorded_commands().iter().any(|cmd| matches!(
                cmd,
                UiCommand::OpenChangeDetail { session_id, turn_ref: tr }
                    if session_id == "sess_1" && tr == &turn_ref
            )));

            // Push a Ready + Previewed change detail dialog and verify controls.
            let mut next = snap.clone();
            next.active.as_mut().unwrap().change_detail = Some(ChangeDetailView {
                session_id: "sess_1".to_string(),
                turn_ref: turn_ref.clone(),
                status: ChangeDetailStatus::Ready,
                summary: Some(ChangeSummary {
                    files: 2,
                    additions: 11,
                    deletions: 3,
                    state: None,
                }),
                files: vec![ChangeFile {
                    path: "src/lib.rs".to_string(),
                    additions: 11,
                    deletions: 3,
                    write_count: 2,
                    tool_names: vec!["Edit".to_string()],
                    patches: vec![ChangePatchHunk {
                        lines: vec!["-old".to_string(), "+new".to_string()],
                        old_start: 0,
                        new_start: 0,
                    }],
                }],
                preview: RewindPreviewState::Ready(RewindPreview {
                    can_apply: true,
                    safe_files: vec![RewindSafeFile {
                        path: "src/lib.rs".to_string(),
                        action: RewindSafeAction::Restore,
                        operation_count: 2,
                    }],
                    unsafe_files: vec![RewindUnsafeFile {
                        path: "src/other.rs".to_string(),
                        reason: "external_modified".to_string(),
                        operation_count: 1,
                        message: None,
                    }],
                    ignored_files: Vec::new(),
                }),
                applying: false,
            });
            wb.update(cx, |wb, cx| {
                wb.tab = next.active.clone();
                wb.snap = next;
                wb.apply_snapshot_inner(cx);
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(window.find("change-detail-dialog").visible());
            assert!(window.find("change-file-toggle-0").visible());
            assert!(window.find("change-detail-preview").visible());
            // The single file auto-expanded: its recorded hunk renders as a
            // diff block (line numbers, syntax highlight, selection).
            assert!(
                window.find("change-hunk-0-0").visible(),
                "the recorded hunk renders as a diff block"
            );
            // The block is sized to its two rows (-old / +new) plus the
            // card's own 1px borders: the virtualized list gets a real height.
            let theme = cx.theme();
            let row_height = f32::from(theme.mono_font_size) * 1.6;
            let hunk_sep = f32::from(theme.font_size) * 0.25;
            let expected = row_height * 2. + hunk_sep + 2.;
            let card = window.find("change-hunk-0-0").bounds();
            assert!(
                (f32::from(card.size.height) - expected).abs() < 1.,
                "hunk card height {:?}, expected {expected}",
                card.size.height
            );
            assert!(
                card.size.width > px(300.),
                "hunk card width {:?}",
                card.size.width
            );
            window.click("change-detail-apply-btn", cx);
            window.draw(cx).clear(cx);
            assert!(rt
                .recorded_commands()
                .iter()
                .any(|cmd| matches!(cmd, UiCommand::ApplyFileRewind)));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn change_detail_hunk_states_last_until_the_dialogs_files_change(cx: &mut TestAppContext) {
        use crate::runtime::{ChangeDetailStatus, ChangeDetailView, RewindPreviewState};
        use protocol::chat::TurnRef;
        use protocol::rewind::{ChangeFile, ChangePatchHunk, ChangeSummary};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let hunk = |lines: &[&str]| ChangePatchHunk {
            lines: lines.iter().map(|l| l.to_string()).collect(),
            old_start: 0,
            new_start: 0,
        };
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.change_detail = Some(ChangeDetailView {
            session_id: "sess_1".to_string(),
            turn_ref: TurnRef {
                row_id: 5,
                entity_id: "m_user".to_string(),
            },
            status: ChangeDetailStatus::Ready,
            summary: Some(ChangeSummary {
                files: 1,
                additions: 2,
                deletions: 2,
                state: None,
            }),
            files: vec![ChangeFile {
                path: "src/lib.rs".to_string(),
                additions: 2,
                deletions: 2,
                write_count: 2,
                tool_names: vec!["Edit".to_string()],
                patches: vec![hunk(&["-old", "+new"]), hunk(&["-a", "+b"])],
            }],
            preview: RewindPreviewState::Idle,
            applying: false,
        });
        snap.active = Some(view);
        let (handle, wb, _rt) = open(cx, snap.clone(), 960.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let ids = |wb: &Entity<Workbench>, cx: &App| {
                wb.read(cx).change_diffs[0]
                    .iter()
                    .map(|(_, state)| state.entity_id())
                    .collect::<Vec<_>>()
            };
            // One retained diff component state per recorded hunk.
            assert_eq!(ids(&wb, cx).len(), 2);

            // A sync over unchanged files keeps them: mode, folds and
            // selection survive repaints and unrelated snapshot updates.
            let before = ids(&wb, cx);
            wb.update(cx, |wb, cx| wb.apply_snapshot_inner(cx));
            assert_eq!(ids(&wb, cx), before);

            // A changed hunk list rebuilds the file's states.
            wb.update(cx, |wb, cx| {
                wb.tab
                    .as_mut()
                    .unwrap()
                    .change_detail
                    .as_mut()
                    .unwrap()
                    .files[0]
                    .patches
                    .push(hunk(&["-c", "+d"]));
                wb.apply_snapshot_inner(cx);
            });
            let after = ids(&wb, cx);
            assert_eq!(after.len(), 3);
            assert_ne!(after[0], before[0]);

            // Closing the dialog releases them.
            wb.update(cx, |wb, cx| {
                wb.tab.as_mut().unwrap().change_detail = None;
                wb.apply_snapshot_inner(cx);
            });
            assert!(wb.read(cx).change_diffs.is_empty());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn composer_auto_grows_across_wrapped_lines_and_caps_at_four_rows(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        snap.active = Some(active_view(TabPhase::Connected));
        let (handle, wb, _rt) = open(cx, snap, 900.);
        cx.update_window(handle.into(), |_, window, cx| {
            let composer = wb.read(cx).composer.clone();
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let h1 = composer.read(cx).input_bounds().size.height;

            // A single long line with NO hard newlines wraps across multiple rows
            // and must grow the textarea beyond its 1-row resting height.
            let wrapped = "word ".repeat(80);
            composer.update(cx, |state, cx| {
                state.set_value(&wrapped, window, cx);
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let h_wrap = composer.read(cx).input_bounds().size.height;
            assert!(
                h_wrap > h1,
                "wrapped text without newlines should grow composer height: h1={h1:?}, h_wrap={h_wrap:?}"
            );

            // More than 4 lines caps at 4 rows and scrolls internally rather than
            // expanding unboundedly.
            let many = (1..=10)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n");
            composer.update(cx, |state, cx| {
                state.set_value(&many, window, cx);
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let h_cap = composer.read(cx).input_bounds().size.height;
            let four_rows = (1..=4)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n");
            composer.update(cx, |state, cx| {
                state.set_value(&four_rows, window, cx);
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let h_four = composer.read(cx).input_bounds().size.height;
            assert!(
                h_four > h1,
                "4-line draft should be taller than 1-line: h1={h1:?}, h_four={h_four:?}"
            );
            assert_eq!(
                h_cap, h_four,
                "10-line draft must cap at the 4-row max height"
            );

            // Clearing the draft shrinks the composer back to its 1-row height.
            composer.update(cx, |state, cx| {
                state.set_value("", window, cx);
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let h_cleared = composer.read(cx).input_bounds().size.height;
            assert_eq!(
                h_cleared, h1,
                "clearing composer should shrink back to 1-row height"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn composer_background_hides_at_zero_and_spells_out_its_count_when_live(
        cx: &mut TestAppContext,
    ) {
        use protocol::background::{BackgroundTask, TaskStatus, TerminalTask};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        // Idle foreground with 0 background tasks -> no composer-background button.
        snap.active = Some(view.clone());
        let (handle, wb, _rt) = open(cx, snap.clone(), 900.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("composer-background").is_none(),
                "composer-background must stay hidden when background list is empty"
            );

            // Only completed tasks (0 live) -> still hidden.
            view.background = vec![BackgroundTask::Terminal(TerminalTask {
                terminal_id: "t_done".to_string(),
                title: "echo hi".to_string(),
                output: "hi\n".to_string(),
                status: TaskStatus::Completed,
                exit_code: Some(0),
                cancellable: false,
                task_id: None,
            })];
            let mut next = snap.clone();
            next.active = Some(view.clone());
            wb.update(cx, |wb, cx| {
                wb.tab = next.active.clone();
                wb.snap = next;
                wb.apply_snapshot_inner(cx);
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("composer-background").is_none(),
                "composer-background must stay hidden when no tasks are live"
            );

            // Live tasks present -> the badge appears right next to the composer
            // and spells its count out ("1 in background"), not a bare number:
            // the status bar's segment sums every tab, so this is the one count
            // that names its own session.
            view.background.push(BackgroundTask::Terminal(TerminalTask {
                terminal_id: "t_live".to_string(),
                title: "cargo test".to_string(),
                output: String::new(),
                status: TaskStatus::Running,
                exit_code: None,
                cancellable: true,
                task_id: None,
            }));
            let mut live_snap = snap.clone();
            live_snap.active = Some(view);
            wb.update(cx, |wb, cx| {
                wb.tab = live_snap.active.clone();
                wb.snap = live_snap;
                wb.apply_snapshot_inner(cx);
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let btn = window.find("composer-background");
            assert!(btn.visible());
            // A bare count badge stays under 72px.
            assert!(
                btn.bounds().size.width >= px(72.),
                "the badge must spell out its count, not show a bare number, got width {:?}",
                btn.bounds().size.width
            );
        })
        .unwrap();
    }

    /// A live subagent counts as background work next to the composer even
    /// while the foreground turn is still running: the count sits beside the
    /// Stop control and opens the background page.
    #[gpui_kit::test]
    fn composer_background_counts_subagents_while_the_foreground_turn_runs(
        cx: &mut TestAppContext,
    ) {
        use protocol::background::{BackgroundTask, SubagentTask, TaskPhase};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.running = true;
        view.background = vec![BackgroundTask::Subagent(SubagentTask {
            session_id: "child_1".to_string(),
            title: "audit parser".to_string(),
            state: TaskPhase::Running,
            stop_reason: None,
            error: None,
            cancellable: true,
            task_id: Some("agent_1".to_string()),
        })];
        snap.active = Some(view);
        let (handle, _wb, _rt) = open(cx, snap, 900.);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert!(
                window.find("composer-background").visible(),
                "a live subagent is background work whether or not the foreground turn runs"
            );
            assert!(
                window.find("stop").visible(),
                "the foreground turn's Stop control stays beside it"
            );
            assert_eq!(
                window.find("composer-background").bounds().size.height,
                window.find("stop").bounds().size.height,
                "the count and Stop share one control row"
            );
        })
        .unwrap();
    }

    /// The background page lists mixed task kinds newest first (the vector is
    /// in activation order, so a resumed subagent moved to its end paints on
    /// top of older shells).
    #[gpui_kit::test]
    fn background_page_lists_a_resumed_subagent_above_older_work(cx: &mut TestAppContext) {
        use protocol::background::{
            BackgroundTask, SubagentTask, TaskPhase, TaskStatus, TerminalTask,
        };

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.background = vec![
            BackgroundTask::Terminal(TerminalTask {
                terminal_id: "t_old".to_string(),
                title: "old shell".to_string(),
                output: String::new(),
                status: TaskStatus::Completed,
                exit_code: Some(0),
                cancellable: false,
                task_id: None,
            }),
            BackgroundTask::Subagent(SubagentTask {
                session_id: "child_1".to_string(),
                title: "resumed subagent".to_string(),
                state: TaskPhase::Running,
                stop_reason: None,
                error: None,
                cancellable: true,
                task_id: Some("agent_1".to_string()),
            }),
        ];
        snap.active = Some(view);
        let (handle, wb, _rt) = open(cx, snap, 900.);
        let label = |name: &str| gpui_kit::SharedString::from(name.to_string());
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, cx| wb.open_background_panel(cx));
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let top = |index: usize| {
                window
                    .find(label(&format!("background-row-{index}")))
                    .bounds()
                    .origin
                    .y
            };
            assert!(
                top(1) < top(0),
                "the resumed subagent is newest and paints first, got subagent={:?} shell={:?}",
                top(1),
                top(0)
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn font_scale_updates_theme_rem_and_scales_right_sidebar(cx: &mut TestAppContext) {
        use crate::runtime::FilesPanelView;
        use crate::ui_prefs::FontScale;
        use protocol::background::{BackgroundTask, TaskStatus, TerminalTask};
        use protocol::hub::{FsEntry, FsEntryKind, FsListing};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            crate::apply_quiet_dark(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.fs_capable = true;
        view.background = vec![BackgroundTask::Terminal(TerminalTask {
            terminal_id: "t_1".to_string(),
            title: "cargo check".to_string(),
            output: "Compiling app v0.48.0\n".to_string(),
            status: TaskStatus::Running,
            exit_code: None,
            cancellable: true,
            task_id: None,
        })];
        snap.active = Some(view);
        snap.files = FilesPanelView {
            path: String::new(),
            listing: Some(FsListing {
                root: "/tmp/demo".to_string(),
                entries: vec![FsEntry {
                    name: "README.md".to_string(),
                    kind: FsEntryKind::File,
                    size: 1024,
                    mtime: None,
                }],
                truncated: false,
            }),
            loading: false,
            error: None,
            viewing: None,
        };
        let (handle, wb, _rt) = open(cx, snap, 1000.);
        let label = |name: &str| gpui_kit::SharedString::from(name.to_string());
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, cx| {
                wb.session_panel_open = true;
                wb.session_panel_page = super::SessionPanelPage::Files;
                wb.set_font_scale(FontScale::Small, cx);
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert_eq!(
                gpui_kit::component::Theme::global(cx).font_size,
                FontScale::Small.rem_px()
            );
            let files_tab_small = window
                .find(label("session-panel-page-files"))
                .bounds()
                .size
                .height;
            let file_row_small = window
                .find(label("files-entry-README.md"))
                .bounds()
                .size
                .height;

            wb.update(cx, |wb, cx| {
                wb.session_panel_page = super::SessionPanelPage::Background;
                cx.notify();
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let bg_row_small = window.find(label("background-row-0")).bounds().size.height;

            // Switch to Large: Theme rem_size, sidebar tabs, file rows, and
            // background rows must all grow.
            wb.update(cx, |wb, cx| {
                wb.set_font_scale(FontScale::Large, cx);
                wb.session_panel_page = super::SessionPanelPage::Files;
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            assert_eq!(
                gpui_kit::component::Theme::global(cx).font_size,
                FontScale::Large.rem_px()
            );
            let files_tab_large = window
                .find(label("session-panel-page-files"))
                .bounds()
                .size
                .height;
            let file_row_large = window
                .find(label("files-entry-README.md"))
                .bounds()
                .size
                .height;
            assert!(
                files_tab_large > files_tab_small,
                "right sidebar page tab should scale: small={files_tab_small:?}, large={files_tab_large:?}"
            );
            assert!(
                file_row_large > file_row_small,
                "file browser row should scale: small={file_row_small:?}, large={file_row_large:?}"
            );

            wb.update(cx, |wb, cx| {
                wb.session_panel_page = super::SessionPanelPage::Background;
                cx.notify();
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let bg_row_large = window.find(label("background-row-0")).bounds().size.height;
            assert!(
                bg_row_large > bg_row_small,
                "background task row should scale: small={bg_row_small:?}, large={bg_row_large:?}"
            );

            // Restore default Medium scale for subsequent tests.
            wb.update(cx, |wb, cx| wb.set_font_scale(FontScale::Medium, cx));
        })
        .unwrap();
    }

    /// The Files page's strip must never cover the panel's close button. The
    /// kit buttons scale with the font ladder's `rem` while the panel keeps
    /// its default width, and the English page tabs alone take 124px of its
    /// 280px: the affordances have to fit between the tabs and the close
    /// button at every scale, and once the panel is dragged narrower than
    /// that the strip clips its "open with" menu (leftmost) rather than
    /// spilling over the close button or losing Refresh.
    #[gpui_kit::test]
    fn files_strip_keeps_the_close_button_visible_at_every_scale(cx: &mut TestAppContext) {
        use crate::file_browser::{cached_terminal_apps, zed_installed};
        use crate::runtime::FilesPanelView;
        use crate::ui_prefs::FontScale;
        use gpui_kit::Pixels;
        use gpui_kit::test::ElementSnapshot;
        use protocol::hub::{FsEntry, FsEntryKind, FsListing};

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            crate::apply_quiet_dark(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.fs_capable = true;
        // A loopback hub over a listing unlocks the "open with" menu — the
        // widest the strip gets.
        snap.hub_addr = Some("http://127.0.0.1:8787".to_string());
        snap.active = Some(view);
        snap.files = FilesPanelView {
            path: String::new(),
            listing: Some(FsListing {
                root: "/tmp/demo".to_string(),
                entries: vec![FsEntry {
                    name: "README.md".to_string(),
                    kind: FsEntryKind::File,
                    size: 1024,
                    mtime: None,
                }],
                truncated: false,
            }),
            loading: false,
            error: None,
            viewing: None,
        };
        let (handle, wb, _rt) = open(cx, snap, 1000.);
        let id = |name: &str| gpui_kit::SharedString::from(name.to_string());
        // Paint order, left to right: what a too-narrow strip gives up first
        // comes first, and Refresh always survives.
        const AFFORDANCES: [&str; 3] = [
            "files-open-with",
            "files-hidden-toggle",
            "files-refresh",
        ];
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, _| {
                wb.session_panel_open = true;
                wb.session_panel_page = super::SessionPanelPage::Files;
            });

            // Two frames: the resizable state settles on the second. Returns
            // the bounds of (panel, files strip, close button).
            let measure = |window: &mut gpui_kit::Window, cx: &mut App| {
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                (
                    window.find("session-panel").bounds(),
                    window.find(id("session-panel-files-header")).bounds(),
                    window.find("session-panel-close").bounds(),
                )
            };
            // Whole (unclipped) inside the strip.
            let whole = |found: &ElementSnapshot, strip: Bounds<Pixels>| {
                found.visible() && found.bounds().left() >= strip.left()
            };
            // Nothing may be laid out past the strip's right edge (the close
            // button's slot), the strip ends before the close button, and the
            // close button sits inside the panel.
            let assert_strip_fits = |case: &str,
                                     panel: Bounds<Pixels>,
                                     strip: Bounds<Pixels>,
                                     close: Bounds<Pixels>,
                                     window: &gpui_kit::Window| {
                for affordance in AFFORDANCES {
                    let Some(found) = window.try_find(id(affordance)) else {
                        continue;
                    };
                    let laid = found.bounds();
                    assert!(
                        laid.right() <= strip.right(),
                        "{case}: {affordance} is laid out under the close button: \
                         affordance={laid:?} strip={strip:?} close={close:?}"
                    );
                }
                assert!(
                    strip.right() <= close.left(),
                    "{case}: files strip runs into the close button: strip={strip:?} close={close:?}"
                );
                assert!(
                    close.right() <= panel.right(),
                    "{case}: close button fell outside the panel: close={close:?} panel={panel:?}"
                );
            };
            for scale in [FontScale::Small, FontScale::Medium, FontScale::Large] {
                wb.update(cx, |wb, cx| wb.set_font_scale(scale, cx));
                let (panel, strip, close) = measure(window, cx);
                assert_strip_fits("default width", panel, strip, close, window);
                // The default width shows every affordance whole.
                for affordance in AFFORDANCES {
                    if let Some(found) = window.try_find(id(affordance)) {
                        assert!(
                            whole(&found, strip),
                            "default width: {affordance} clipped at {scale:?}: {:?} vs strip {strip:?}",
                            found.bounds()
                        );
                    }
                }
            }

            // The "open with" menu lists the local actions this machine can
            // offer: Finder first, then a terminal, then Zed.
            wb.update(cx, |wb, cx| wb.set_font_scale(FontScale::Medium, cx));
            window.click(id("files-open-with"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let mut expected = vec![rust_i18n::t!("files.openLocalDir").into_owned()];
            if !cached_terminal_apps().is_empty() {
                expected.push(rust_i18n::t!("files.openTerminal").into_owned());
            }
            if zed_installed() {
                expected.push(rust_i18n::t!("files.openZed").into_owned());
            }
            let menu = window.within("popup-menu");
            for (ix, label) in expected.iter().enumerate() {
                assert_eq!(menu.find(ix).label(), Some(label.as_str()));
            }
            assert!(
                menu.try_find(expected.len()).is_none(),
                "open-with menu has more items than the local actions"
            );
            window.press("escape", cx);

            // The narrowest the user can drag the panel, at the largest
            // scale: no room for everything, so the overflow must come off
            // the menu end — Refresh stays whole and the close button stays
            // put.
            wb.update(cx, |wb, cx| wb.set_font_scale(FontScale::Large, cx));
            let sizes = wb.read(cx).session_dock_sizes.clone();
            sizes.update(cx, |state, cx| state.resize_panel(1, px(280.), window, cx));
            let (panel, strip, close) = measure(window, cx);
            assert!(
                panel.size.width <= px(284.),
                "panel did not narrow to its minimum: {panel:?}"
            );
            assert_strip_fits("minimum width", panel, strip, close, window);
            let refresh = window.find(id("files-refresh"));
            assert!(
                whole(&refresh, strip),
                "minimum width: Refresh clipped: {:?} vs strip {strip:?}",
                refresh.bounds()
            );

            // Restore default Medium scale for subsequent tests.
            wb.update(cx, |wb, cx| wb.set_font_scale(FontScale::Medium, cx));
        })
        .unwrap();
    }

    /// Clicking a hidden entry in the `@`-mention popup inserts that exact row
    /// (not row 0), and picking a directory drills straight in without
    /// dismissing the popup.
    #[gpui_kit::test]
    fn mention_menu_selects_hidden_files_and_drills_into_directories(cx: &mut TestAppContext) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        snap.mention_listings.insert(
            String::new(),
            protocol::hub::FsListing {
                root: "/repo".to_string(),
                entries: vec![
                    protocol::hub::FsEntry {
                        name: ".zcode".to_string(),
                        kind: protocol::hub::FsEntryKind::Dir,
                        size: 0,
                        mtime: Some(1),
                    },
                    protocol::hub::FsEntry {
                        name: ".env".to_string(),
                        kind: protocol::hub::FsEntryKind::File,
                        size: 32,
                        mtime: Some(1),
                    },
                    protocol::hub::FsEntry {
                        name: ".gitignore".to_string(),
                        kind: protocol::hub::FsEntryKind::File,
                        size: 64,
                        mtime: Some(1),
                    },
                ],
                truncated: false,
            },
        );
        snap.mention_listings.insert(
            ".zcode".to_string(),
            protocol::hub::FsListing {
                root: "/repo".to_string(),
                entries: vec![protocol::hub::FsEntry {
                    name: "rules.md".to_string(),
                    kind: protocol::hub::FsEntryKind::File,
                    size: 100,
                    mtime: Some(1),
                }],
                truncated: false,
            },
        );

        let (handle, wb, _runtime) = open(cx, snap, 1000.);
        cx.update_window(handle.into(), |_, window, cx| {
            // First paint populates composer.input_bounds() before typing.
            window.draw(cx).clear(cx);
            let composer = wb.read(cx).composer.clone();
            composer.update(cx, |state, cx| {
                state.set_value("@.", window, cx);
                state.set_cursor_position(gpui_kit::base::input::Position::new(0, 2), window, cx);
            });
            window.draw(cx).clear(cx);
            assert!(window.find("slash-menu").visible());
            assert!(window.find("slash-row-0").visible());
            assert!(window.find("slash-row-1").visible());

            // Clicking row 1 (.env) inserts `@.env `, not row 0 (.zcode).
            window.click("slash-row-1", cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(wb.read(cx).composer.read(cx).value(), "@.env ");

            // Selecting directory row 0 (.zcode) inserts `@.zcode/` and keeps
            // the menu open showing `.zcode/rules.md`.
            let composer = wb.read(cx).composer.clone();
            composer.update(cx, |state, cx| {
                state.set_value("@.", window, cx);
                state.set_cursor_position(gpui_kit::base::input::Position::new(0, 2), window, cx);
            });
            window.draw(cx).clear(cx);
            window.click("slash-row-0", cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(wb.read(cx).composer.read(cx).value(), "@.zcode/");
            assert!(
                window.find("slash-menu").visible(),
                "directory drill-down keeps the mention menu open"
            );
            window.click("slash-row-0", cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(wb.read(cx).composer.read(cx).value(), "@.zcode/rules.md ");
        })
        .unwrap();
    }

    /// Dragging a file row from the Session Files panel and dropping it onto the
    /// chat area appends its `@path ` reference to the composer.
    #[gpui_kit::test]
    fn dragging_a_file_from_the_files_panel_into_chat_inserts_its_reference(
        cx: &mut TestAppContext,
    ) {
        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.fs_capable = true;
        snap.active = Some(view);
        snap.files.listing = Some(protocol::hub::FsListing {
            root: "/repo".to_string(),
            entries: vec![
                protocol::hub::FsEntry {
                    name: "src".to_string(),
                    kind: protocol::hub::FsEntryKind::Dir,
                    size: 0,
                    mtime: Some(1),
                },
                protocol::hub::FsEntry {
                    name: ".env".to_string(),
                    kind: protocol::hub::FsEntryKind::File,
                    size: 16,
                    mtime: Some(1),
                },
            ],
            truncated: false,
        });

        let (handle, wb, _runtime) = open(cx, snap, 1100.);
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, cx| {
                wb.files_show_hidden = true;
                if !wb.session_panel_open {
                    wb.toggle_session_panel(cx);
                }
            });
            window.draw(cx).clear(cx);
            let row = window.find("files-entry-.env").bounds().center();
            let drop = window.find("chat-drop-zone").bounds().center();

            // Simulate dragging the `.env` row from the files panel to the chat drop zone.
            window.dispatch_event(
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: row,
                    click_count: 1,
                    ..Default::default()
                }),
                cx,
            );
            window.dispatch_event(
                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                    position: drop,
                    pressed_button: Some(gpui_kit::MouseButton::Left),
                    ..Default::default()
                }),
                cx,
            );
            window.draw(cx).clear(cx);
            window.dispatch_event(
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: drop,
                    click_count: 1,
                    ..Default::default()
                }),
                cx,
            );
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(wb.read(cx).composer.read(cx).value(), "@.env ");
        })
        .unwrap();
    }

    /// The Git page shows the active workspace's uncommitted changes through
    /// the kit `Diff` component: reading the work tree, rendering the files,
    /// and flipping the component's unified / split mode.
    #[gpui_kit::test]
    fn git_page_shows_worktree_diff_and_toggles_split_mode(cx: &mut TestAppContext) {
        use crate::ui_prefs::FontScale;
        use gpui_kit::component::diff::DiffMode;
        use std::process::Command;

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            crate::apply_quiet_dark(cx);
            cx.set_reduce_motion(true);
        });

        let dir = std::env::temp_dir().join(format!(
            "zcode-acp-git-page-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} failed"
            );
        };
        run(&["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("new.txt"), "fresh\n").unwrap();

        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.fs_capable = true;
        snap.active = Some(view);
        snap.tabs[0].workspace = Some(dir.to_string_lossy().into_owned());
        let (handle, wb, _rt) = open(cx, snap, 1100.);
        let id = |name: &str| gpui_kit::SharedString::from(name.to_string());

        let pump = |cx: &mut TestAppContext| {
            for _ in 0..20 {
                cx.run_until_parked();
                cx.update_window(handle.into(), |_, window, cx| {
                    window.draw(cx).clear(cx);
                })
                .unwrap();
                let loaded = cx.update(|cx| {
                    !wb.read(cx).git_diff_loading
                        && !wb.read(cx).git_diff.read(cx).files().is_empty()
                });
                if loaded {
                    break;
                }
            }
        };

        wb.update(cx, |wb, cx| {
            wb.session_panel_open = true;
            wb.set_font_scale(FontScale::Medium, cx);
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.click(id("session-panel-page-git"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);
        cx.update(|cx| {
            let wb_ref = wb.read(cx);
            assert_eq!(wb_ref.git_diff.read(cx).files().len(), 2);
            assert_eq!(wb_ref.git_diff.read(cx).mode(), DiffMode::Unified);
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert!(window.try_find("git-diff").is_some());
            window.click(id("git-split-toggle"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update(|cx| {
            assert_eq!(wb.read(cx).git_diff.read(cx).mode(), DiffMode::Split);
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            let texts: Vec<String> = gpui_kit::base::test_support::texts(window)
                .iter()
                .map(|t| t.text().to_owned())
                .collect();
            assert!(
                texts.iter().any(|t| t.contains("+1")),
                "diff statistics missing: {texts:?}"
            );
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Git page's expanded overlay takes the whole content region, keeps
    /// the retained `DiffState` (its mode and folds carry over), closes on Esc
    /// and on the overlay's close button, and stops rendering the panel's
    /// duplicate diff/controls while expanded.
    #[gpui_kit::test]
    fn git_page_expands_to_the_full_window_and_collapses_on_escape(cx: &mut TestAppContext) {
        use crate::ui_prefs::FontScale;
        use gpui_kit::Pixels;
        use std::process::Command;

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            crate::apply_quiet_dark(cx);
            cx.set_reduce_motion(true);
        });

        let dir = std::env::temp_dir().join(format!(
            "zcode-acp-git-overlay-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} failed"
            );
        };
        run(&["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();

        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.fs_capable = true;
        snap.active = Some(view);
        snap.tabs[0].workspace = Some(dir.to_string_lossy().into_owned());
        let (handle, wb, _rt) = open(cx, snap, 1200.);
        let id = |name: &str| gpui_kit::SharedString::from(name.to_string());

        let pump = |cx: &mut TestAppContext| {
            for _ in 0..20 {
                cx.run_until_parked();
                cx.update_window(handle.into(), |_, window, cx| {
                    window.draw(cx).clear(cx);
                })
                .unwrap();
                let loaded = cx.update(|cx| {
                    !wb.read(cx).git_diff_loading
                        && !wb.read(cx).git_diff.read(cx).files().is_empty()
                });
                if loaded {
                    break;
                }
            }
        };

        wb.update(cx, |wb, cx| {
            wb.session_panel_open = true;
            wb.set_font_scale(FontScale::Medium, cx);
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.click(id("session-panel-page-git"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.click(id("git-split-toggle"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update(|cx| {
            assert_eq!(
                wb.read(cx).git_diff.read(cx).mode(),
                gpui_kit::component::diff::DiffMode::Split
            );
        });

        // Expand: the overlay fills the content region, the panel's duplicate
        // diff is gone, and the retained state keeps its split mode.
        cx.update_window(handle.into(), |_, window, cx| {
            window.click(id("git-expand-toggle"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            let overlay = window.find("git-overlay").bounds();
            assert!(
                overlay.size.width > px(1100.) && overlay.size.height > px(500.),
                "overlay should fill the content region: {overlay:?}"
            );
            assert!(
                window.find("git-diff").visible(),
                "the expanded page renders its diff"
            );
            assert_eq!(
                window.find_all("git-diff").len(),
                1,
                "only the overlay's diff is rendered"
            );
            assert!(
                window.try_find("git-expand-toggle").is_none(),
                "the overlay header has no expand toggle"
            );
            assert!(
                window.try_find("git-overlay-close").is_some(),
                "the overlay has its own close button"
            );
        })
        .unwrap();
        cx.update(|cx| {
            let wb_ref = wb.read(cx);
            assert!(wb_ref.git_expanded);
            assert_eq!(
                wb_ref.git_diff.read(cx).mode(),
                gpui_kit::component::diff::DiffMode::Split
            );
        });

        // Esc collapses back into the panel (same retained state).
        cx.update_window(handle.into(), |_, window, cx| {
            wb.update(cx, |wb, cx| wb.on_stop_turn(&super::StopTurn, window, cx));
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update(|cx| assert!(!wb.read(cx).git_expanded));
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert!(
                window.try_find("git-overlay").is_none(),
                "Esc collapses the overlay"
            );
            assert!(
                window.find("git-diff").visible(),
                "the right panel shows the diff again"
            );
        })
        .unwrap();

        // Re-expand and close via the overlay's own button.
        cx.update_window(handle.into(), |_, window, cx| {
            window.click(id("git-expand-toggle"), cx);
            window.draw(cx).clear(cx);
            window.click(id("git-overlay-close"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update(|cx| assert!(!wb.read(cx).git_expanded));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Git diff scrolls with the wheel both inside the narrow right panel
    /// and in the full-window overlay (the overlay must not swallow the
    /// list's own scroll gesture).
    #[gpui_kit::test]
    fn git_page_diff_scrolls_in_panel_and_overlay(cx: &mut TestAppContext) {
        use crate::ui_prefs::FontScale;
        use gpui_kit::component::diff::DiffSide;
        use gpui_kit::{point, px, ScrollDelta};
        use std::process::Command;

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            crate::apply_quiet_dark(cx);
            cx.set_reduce_motion(true);
        });

        let dir = std::env::temp_dir().join(format!(
            "zcode-acp-git-scroll-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} failed"
            );
        };
        run(&["init", "-q"]);
        let old: String = (1..=200).map(|i| format!("line {i}\n")).collect();
        std::fs::write(dir.join("a.txt"), &old).unwrap();
        run(&["add", "a.txt"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
        let new: String = (1..=200).map(|i| format!("changed {i}\n")).collect();
        std::fs::write(dir.join("a.txt"), &new).unwrap();

        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.fs_capable = true;
        snap.active = Some(view);
        snap.tabs[0].workspace = Some(dir.to_string_lossy().into_owned());
        let (handle, wb, _rt) = open(cx, snap, 1200.);
        let id = |name: &str| gpui_kit::SharedString::from(name.to_string());
        let pump = |cx: &mut TestAppContext| {
            for _ in 0..20 {
                cx.run_until_parked();
                cx.update_window(handle.into(), |_, window, cx| {
                    window.draw(cx).clear(cx);
                })
                .unwrap();
                if cx.update(|cx| !wb.read(cx).git_diff_loading) {
                    break;
                }
            }
        };
        let top = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                wb.read(cx)
                    .git_diff
                    .read(cx)
                    .top_visible_line(DiffSide::Original)
                    .map(|position| position.line())
            })
        };
        let wheel = |cx: &mut TestAppContext, id: gpui_kit::SharedString| {
            for _ in 0..10 {
                cx.update_window(handle.into(), |_, window, cx| {
                    window.scroll(
                        id.clone(),
                        ScrollDelta::Pixels(point(px(0.), px(-60.))),
                        cx,
                    );
                    window.draw(cx).clear(cx);
                })
                .unwrap();
            }
        };

        wb.update(cx, |wb, cx| {
            wb.session_panel_open = true;
            wb.set_font_scale(FontScale::Medium, cx);
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.click(id("session-panel-page-git"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);
        let before = top(cx);
        wheel(cx, id("git-diff"));
        let after_panel = top(cx);
        assert!(
            after_panel > before,
            "wheel must scroll the diff in the right panel: {before:?} -> {after_panel:?}"
        );

        cx.update_window(handle.into(), |_, window, cx| {
            window.click(id("git-expand-toggle"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);
        let before_overlay = top(cx);
        wheel(cx, id("git-diff"));
        let after_overlay = top(cx);
        assert!(
            after_overlay > before_overlay,
            "wheel must scroll the diff in the overlay: {before_overlay:?} -> {after_overlay:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Git page source picker switches between uncommitted, staged,
    /// unstaged and one commit, and re-reads each slice.
    #[gpui_kit::test]
    fn git_page_source_picker_switches_between_worktree_and_commits(cx: &mut TestAppContext) {
        use crate::ui_prefs::FontScale;
        use std::process::Command;

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            crate::apply_quiet_dark(cx);
            cx.set_reduce_motion(true);
        });

        let dir = std::env::temp_dir().join(format!(
            "zcode-acp-git-source-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} failed"
            );
        };
        run(&["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "first"]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "second"]);
        // A staged change on top of two commits.
        std::fs::write(dir.join("a.txt"), "one\ntwo\nstaged\n").unwrap();
        run(&["add", "a.txt"]);

        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.fs_capable = true;
        snap.active = Some(view);
        snap.tabs[0].workspace = Some(dir.to_string_lossy().into_owned());
        let (handle, wb, _rt) = open(cx, snap, 1200.);
        let id = |name: &str| gpui_kit::SharedString::from(name.to_string());

        let pump = |cx: &mut TestAppContext| {
            for _ in 0..20 {
                cx.run_until_parked();
                cx.update_window(handle.into(), |_, window, cx| {
                    window.draw(cx).clear(cx);
                })
                .unwrap();
                let loaded = cx.update(|cx| !wb.read(cx).git_diff_loading);
                if loaded {
                    break;
                }
            }
        };

        wb.update(cx, |wb, cx| {
            wb.session_panel_open = true;
            wb.set_font_scale(FontScale::Medium, cx);
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.click(id("session-panel-page-git"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);
        cx.update(|cx| {
            let wb_ref = wb.read(cx);
            assert_eq!(wb_ref.git_source, crate::git_diff::GitDiffSource::Worktree);
            assert_eq!(wb_ref.git_commits.len(), 2);
            assert_eq!(wb_ref.git_commits[0].subject, "second");
        });

        // Pick the staged slice from the source dropdown (item 1 after the
        // worktree row).
        cx.update_window(handle.into(), |_, window, cx| {
            window.click(id("git-source-picker"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let menu = window.within("popup-menu");
            let labels: Vec<String> = menu
                .elements()
                .iter()
                .filter_map(|e| e.label().map(str::to_owned))
                .collect();
            let staged = rust_i18n::t!("git.sourceStaged").into_owned();
            assert!(
                labels.iter().any(|l| l == &staged),
                "source menu rows missing: {labels:?}"
            );
            window.within("popup-menu").click(1usize, cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);
        cx.update(|cx| {
            assert_eq!(
                wb.read(cx).git_source,
                crate::git_diff::GitDiffSource::Staged
            );
        });

        // Pick the newest commit from the same dropdown: item 5 (three source
        // rows, a separator, the "Commits" caption, then the commit rows).
        cx.update_window(handle.into(), |_, window, cx| {
            window.click(id("git-source-picker"), cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            window.within("popup-menu").click(5usize, cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);
        cx.update(|cx| {
            let wb_ref = wb.read(cx);
            assert_eq!(
                wb_ref.git_source,
                crate::git_diff::GitDiffSource::Commit(wb_ref.git_commits[0].hash.clone())
            );
            assert_eq!(wb_ref.git_diff.read(cx).files().len(), 1);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The toolbar controls: soft wrap toggles, and the wrap state reaches the
    /// `Diff` element; the next/previous change buttons move the retained
    /// state; a diff of a commit reuses the same retained `DiffState` entity.
    #[gpui_kit::test]
    fn git_page_toolbar_toggles_wrap_and_keeps_the_diff_state_entity(cx: &mut TestAppContext) {
        use crate::ui_prefs::FontScale;
        use std::process::Command;

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            crate::apply_quiet_dark(cx);
            cx.set_reduce_motion(true);
        });

        let dir = std::env::temp_dir().join(format!(
            "zcode-acp-git-toolbar-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} failed"
            );
        };
        run(&["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "first"]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "second"]);

        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.fs_capable = true;
        snap.active = Some(view);
        snap.tabs[0].workspace = Some(dir.to_string_lossy().into_owned());
        let (handle, wb, _rt) = open(cx, snap, 1200.);
        let id = |name: &str| gpui_kit::SharedString::from(name.to_string());

        let pump = |cx: &mut TestAppContext| {
            for _ in 0..20 {
                cx.run_until_parked();
                cx.update_window(handle.into(), |_, window, cx| {
                    window.draw(cx).clear(cx);
                })
                .unwrap();
                if cx.update(|cx| !wb.read(cx).git_diff_loading) {
                    break;
                }
            }
        };

        wb.update(cx, |wb, cx| {
            wb.session_panel_open = true;
            wb.set_font_scale(FontScale::Medium, cx);
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.click(id("session-panel-page-git"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);

        // Wrap starts on, and toggling it flips the flag.
        cx.update(|cx| assert!(wb.read(cx).git_wrap));
        cx.update_window(handle.into(), |_, window, cx| {
            window.click(id("git-wrap-toggle"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update(|cx| assert!(!wb.read(cx).git_wrap));

        // The diff state entity survives a refresh (the app never replaces
        // it; it installs new files into the same retained state).
        let before = cx.update(|cx| wb.read(cx).git_diff.entity_id());
        cx.update_window(handle.into(), |_, window, cx| {
            window.click(id("git-refresh"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);
        let after = cx.update(|cx| wb.read(cx).git_diff.entity_id());
        assert_eq!(before, after, "refresh must keep the retained DiffState");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Git page's ignore-whitespace toggle re-reads the diff with `git
    /// diff -w`: a whitespace-only edit disappears while the real change
    /// remains, and toggling back restores it.
    #[gpui_kit::test]
    fn git_page_ignore_whitespace_toggle_reloads_the_slice(cx: &mut TestAppContext) {
        use crate::ui_prefs::FontScale;
        use std::process::Command;

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            crate::apply_quiet_dark(cx);
            cx.set_reduce_motion(true);
        });

        let dir = std::env::temp_dir().join(format!(
            "zcode-acp-git-ignore-ws-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} failed"
            );
        };
        run(&["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
        // Whitespace-only edit on `one` plus a real new line.
        std::fs::write(dir.join("a.txt"), "one  \ntwo\nthree\n").unwrap();

        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.fs_capable = true;
        snap.active = Some(view);
        snap.tabs[0].workspace = Some(dir.to_string_lossy().into_owned());
        let (handle, wb, _rt) = open(cx, snap, 1200.);
        let id = |name: &str| gpui_kit::SharedString::from(name.to_string());

        let pump = |cx: &mut TestAppContext| {
            for _ in 0..20 {
                cx.run_until_parked();
                cx.update_window(handle.into(), |_, window, cx| {
                    window.draw(cx).clear(cx);
                })
                .unwrap();
                if cx.update(|cx| !wb.read(cx).git_diff_loading) {
                    break;
                }
            }
        };

        wb.update(cx, |wb, cx| {
            wb.session_panel_open = true;
            wb.set_font_scale(FontScale::Medium, cx);
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.click(id("session-panel-page-git"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);

        // Default: whitespace-only edits are ignored. The file still shows
        // (it has a real addition) but the whitespace edit is gone: one
        // addition, no deletion.
        cx.update(|cx| {
            let wb_ref = wb.read(cx);
            assert!(wb_ref.git_ignore_whitespace);
            let files = wb_ref.git_diff.read(cx).files();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].additions(), 1);
            assert_eq!(files[0].deletions(), 0);
        });

        // Turning it off restores the whitespace edit.
        cx.update_window(handle.into(), |_, window, cx| {
            window.click(id("git-ignore-whitespace"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);
        cx.update(|cx| {
            let wb_ref = wb.read(cx);
            assert!(!wb_ref.git_ignore_whitespace);
            let files = wb_ref.git_diff.read(cx).files();
            assert_eq!(files[0].additions(), 2);
            assert_eq!(files[0].deletions(), 1);
        });

        // Toggling it back hides the whitespace edit again.
        cx.update_window(handle.into(), |_, window, cx| {
            window.click(id("git-ignore-whitespace"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);
        cx.update(|cx| {
            let wb_ref = wb.read(cx);
            assert!(wb_ref.git_ignore_whitespace);
            let files = wb_ref.git_diff.read(cx).files();
            assert_eq!(files[0].additions(), 1);
            assert_eq!(files[0].deletions(), 0);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Closing and reopening the Git page, leaving and re-entering it, or
    /// switching to another project starts on the default worktree slice —
    /// a previously selected commit belongs to the old repo and would fail
    /// with "bad revision" in the new one.
    #[gpui_kit::test]
    fn git_page_resets_the_source_to_worktree_on_reopen_and_project_switch(
        cx: &mut TestAppContext,
    ) {
        use crate::git_diff::GitDiffSource;
        use crate::runtime::RuntimeEvent;
        use crate::ui_prefs::FontScale;
        use std::process::Command;

        let _windows = super::window_test_lock();
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            crate::apply_quiet_dark(cx);
            cx.set_reduce_motion(true);
        });

        let mk_repo = |tag: &str| {
            let dir = std::env::temp_dir().join(format!(
                "zcode-acp-git-reset-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let run = |args: &[&str]| {
                assert!(
                    Command::new("git")
                        .arg("-C")
                        .arg(&dir)
                        .args(args)
                        .status()
                        .unwrap()
                        .success(),
                    "git {args:?} failed"
                );
            };
            run(&["init", "-q"]);
            std::fs::write(dir.join("a.txt"), "one\n").unwrap();
            run(&["add", "a.txt"]);
            run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "first"]);
            std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
            run(&["add", "a.txt"]);
            run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "second"]);
            // An uncommitted edit so the worktree slice is non-empty.
            std::fs::write(dir.join("a.txt"), "one\ntwo\nworktree\n").unwrap();
            dir
        };
        let dir_a = mk_repo("a");
        let dir_b = mk_repo("b");

        let mut snap = connected_snapshot();
        let mut view = active_view(TabPhase::Connected);
        view.fs_capable = true;
        snap.active = Some(view);
        snap.tabs[0].workspace = Some(dir_a.to_string_lossy().into_owned());
        let (handle, wb, _rt) = open(cx, snap.clone(), 1200.);
        let id = |name: &str| gpui_kit::SharedString::from(name.to_string());

        let pump = |cx: &mut TestAppContext| {
            for _ in 0..20 {
                cx.run_until_parked();
                cx.update_window(handle.into(), |_, window, cx| {
                    window.draw(cx).clear(cx);
                })
                .unwrap();
                if cx.update(|cx| !wb.read(cx).git_diff_loading) {
                    break;
                }
            }
        };

        wb.update(cx, |wb, cx| {
            wb.session_panel_open = true;
            wb.set_font_scale(FontScale::Medium, cx);
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.click(id("session-panel-page-git"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);

        let pick_commit = |cx: &mut TestAppContext| {
            wb.update(cx, |wb, cx| {
                let hash = wb.git_commits[0].hash.clone();
                wb.select_git_source(GitDiffSource::Commit(hash), cx);
            });
            pump(cx);
            cx.update(|cx| {
                assert!(matches!(
                    wb.read(cx).git_source,
                    GitDiffSource::Commit(_)
                ));
            });
        };

        // Close and reopen the panel: the source is back on worktree.
        pick_commit(cx);
        wb.update(cx, |wb, cx| wb.toggle_session_panel(cx));
        wb.update(cx, |wb, cx| wb.toggle_session_panel(cx));
        pump(cx);
        cx.update(|cx| {
            assert_eq!(wb.read(cx).git_source, GitDiffSource::Worktree);
            assert!(wb.read(cx).git_diff_error.is_none());
        });

        // Leave the Git page and come back: worktree again.
        pick_commit(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.click(id("session-panel-page-files"), cx);
            window.draw(cx).clear(cx);
            window.click(id("session-panel-page-git"), cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        pump(cx);
        cx.update(|cx| {
            assert_eq!(wb.read(cx).git_source, GitDiffSource::Worktree);
        });

        // Switch the project under the open Git page: worktree again and no
        // "bad revision" error from the old repo's selected commit.
        pick_commit(cx);
        let mut switched = snap.clone();
        switched.tabs[0].workspace = Some(dir_b.to_string_lossy().into_owned());
        wb.update(cx, |wb, cx| {
            wb.on_runtime_event(RuntimeEvent::Snapshot(switched), cx);
        });
        pump(cx);
        cx.update(|cx| {
            let wb_ref = wb.read(cx);
            assert_eq!(wb_ref.git_source, GitDiffSource::Worktree);
            assert!(
                wb_ref.git_diff_error.is_none(),
                "project switch must not carry the old commit: {:?}",
                wb_ref.git_diff_error
            );
            assert_eq!(wb_ref.git_diff.read(cx).files().len(), 1);
        });
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }
}
