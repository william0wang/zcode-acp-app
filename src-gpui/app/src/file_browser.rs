//! Session Files (batch F, CONTEXT.md "Session Files" / "File Viewer"):
//! the read-only, hub-proxied view of the ACTIVE session's files — the whole
//! right side panel (the panel has no other content).
//!
//! Port of `src/components/FileBrowser.tsx` + the TextViewer half of
//! `src/components/FileViewer.tsx`, at workbench density:
//! - breadcrumb navigation over single-level listings (`fs/list`), dotfiles
//!   hidden by default with a client-side toggle;
//! - "Show in Finder" for the current directory — meaningful only next to a
//!   loopback hub, where the bridge's paths name real local files;
//! - a simplified read-only TEXT viewer: one whole-file load (`fs/file`,
//!   single line window at the mobile MAX_LINES budget), max-h scroll.
//!   Line-window paging and image preview are later milestones
//!   (milestone 2). The mobile viewer's DOWNLOAD fallback is deliberately
//!   not ported: a desktop already has "open with the default
//!   application" and Finder — a copy-to-downloads affordance would be a
//!   worse detour, so binary and oversized kinds explain themselves.
//!
//! All wire I/O lives in `runtime` (the driver's FilesPanel); this module
//! only holds the pure classification/formatting helpers and the painters.

use gpui::prelude::FluentBuilder as _;
use gpui::{AnyElement, App, Entity, div, px, SharedString};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Theme};
// The kit glob also brings gpui's self-alias `gpui` into scope — the
// established import shape (workbench.rs, system_status.rs).
use gpui_kit::{assets::IconName as KitIconName, *};
// Plain divs register for headless tests through `.test_support()` (kit
// Buttons self-register); see gpui-kit-notes.md's test section.
use gpui_kit::TestSupportExt as _;

use crate::runtime::{FileViewerView, FilesPanelView, ProtocolRuntime, UiCommand};
use crate::ui_prefs::ui_text;
use crate::workbench::Workbench;
use protocol::hub::{FsEntry, FsEntryKind};
use rust_i18n::t;

/// The whole-viewer line budget (the TS viewer's MAX_LINES cap). The load
/// stitches server windows until this many lines or the file ends.
pub(crate) const VIEWER_LINE_BUDGET: u64 = 10_000;
/// The bridge silently clamps a `/fs/file` line window to its own
/// MAX_LINE_LIMIT (zcode-acp-server src/remote/file-endpoint.ts) — asking
/// for more returns exactly this many lines, never an error, so the budget
/// above is filled by consecutive windows of at most this size.
pub(crate) const SERVER_LINE_WINDOW: u64 = 5_000;
/// A display row longer than this is chopped (the TS TextViewer's
/// MAX_LINE_CHARS): a single mega-line must not lay out unbounded.
const MAX_LINE_CHARS: usize = 2_000;

/// The TS viewer's MARKDOWN_EXT (FileViewer.tsx:206-214): markdown-shaped
/// text files get the rendered preview by default, the plain source one
/// toggle away.
pub(crate) fn is_markdown(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower
        .rsplit_once('.')
        .map(|(_, ext)| matches!(ext, "md" | "markdown" | "mdx"))
        .unwrap_or(false)
}

/// The window to request for a load starting at `start` (1-based): the
/// server cap, or whatever is left of the whole-viewer budget.
pub(crate) fn viewer_window(start: u64) -> u64 {
    let budget_left = VIEWER_LINE_BUDGET.saturating_sub(start - 1);
    budget_left.min(SERVER_LINE_WINDOW)
}

/// After a window starting at `first_line` returned `received` lines, the
/// start of the next window — `None` when the file ended or the budget is
/// full. A full window cannot tell "file ends here" from "window cut it",
/// so an exactly-window-sized file costs one extra probe that comes back
/// empty (the TS viewer's windows probe the same way).
pub(crate) fn viewer_next_window(first_line: u64, received: u64) -> Option<u64> {
    if received == 0 || received < viewer_window(first_line) {
        return None;
    }
    let next = first_line.checked_add(received)?;
    (next <= VIEWER_LINE_BUDGET).then_some(next)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Image,
    Text,
    Binary,
}

/// The TS `fileKindOf` ladder (FileViewer.tsx): extension decides; the
/// extension-less fallback list covers the known-text names.
pub fn file_kind_of(name: &str) -> FileKind {
    const IMAGE_EXT: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico", "avif",
    ];
    const TEXT_EXT: &[&str] = &[
        "txt", "md", "mdx", "markdown", "json", "js", "mjs", "cjs", "ts", "tsx", "jsx", "css",
        "scss", "sass", "less", "html", "htm", "xml", "yml", "yaml", "toml", "ini", "cfg", "conf",
        "properties", "env", "log", "sh", "bash", "zsh", "fish", "py", "rb", "go", "rs", "java",
        "kt", "kts", "swift", "c", "h", "cpp", "hpp", "cc", "cs", "php", "sql", "r", "pl", "lua",
        "dart", "scala", "proto", "graphql", "gql", "lock", "diff", "patch", "gitignore",
        "gitattributes", "npmrc", "editorconfig",
    ];
    const TEXT_NAMES: &[&str] = &[
        "dockerfile", "makefile", "rakefile", "license", "readme", "changelog", "notice",
    ];
    let lower = name.to_lowercase();
    let ext = lower.rsplit('.').next().filter(|_| lower.contains('.'));
    if let Some(ext) = ext {
        if IMAGE_EXT.contains(&ext) {
            return FileKind::Image;
        }
        if TEXT_EXT.contains(&ext) {
            return FileKind::Text;
        }
    } else if TEXT_NAMES.contains(&lower.as_str()) {
        return FileKind::Text;
    }
    FileKind::Binary
}

/// The TS `fmtSize` (FileViewer.tsx): `128 B`, `1.5 KB`, `2.0 MB`.
pub fn fmt_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    if bytes < 1024 * 1024 {
        return format!("{:.1} KB", bytes as f64 / 1024.0);
    }
    format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
}

/// The TS `joinPath` (FileBrowser.tsx): a relative path segment joins with
/// `/`; the root's empty path stays bare (`"" + "/" + name` trimmed).
pub fn join_dir(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// The TS `isLoopbackHub` (lib/localOpen.ts): a loopback hub runs on THIS
/// machine, so bridge-reported paths name real local files. Manual host
/// parse — the URL crate is not a dependency here, and the hub URLs are
/// always `http://host:port`.
pub fn is_loopback_hub(hub_url: &str) -> bool {
    let after_scheme = hub_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(hub_url);
    let host = after_scheme
        .split(['/', '?'])
        .next()
        .unwrap_or_default()
        .rsplit_once(':') // strip the port; IPv6 hosts keep their brackets
        .map(|(host, _)| host)
        .unwrap_or(after_scheme.split(['/', '?']).next().unwrap_or_default())
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_lowercase();
    host == "localhost" || host == "::1" || host.starts_with("127.")
}

/// F2: reveal one of the hub machine's directories in the platform file
/// manager (`open` on macOS, `explorer` on Windows, `xdg-open` elsewhere) —
/// the desktop equivalent of the TS `openLocalPath(abs, false)` invoke.
/// Spawned detached; a non-zero exit is not waited for.
pub fn open_in_file_manager(abs: &str) -> Result<(), String> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    std::process::Command::new(program)
        .arg(abs)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("{program}: {e}"))
}

/// Open one local FILE with the OS default application (the mobile
/// viewer-header affordance, `open_local_path` reveal=false), or reveal it
/// in the file manager (`open -R` on macOS, `explorer /select,` on Windows).
/// argv only, never a shell.
pub fn open_local_path(abs: &str, reveal: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = if reveal {
            let mut cmd = std::process::Command::new("explorer");
            cmd.arg(format!("/select,{abs}"));
            cmd
        } else {
            let mut cmd = std::process::Command::new("cmd");
            cmd.args(["/C", "start", "", abs]);
            cmd
        };
        cmd.spawn()
            .map(|_| ())
            .map_err(|e| format!("open path: {e}"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let program = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        let mut cmd = std::process::Command::new(program);
        if reveal && cfg!(target_os = "macos") {
            cmd.arg("-R");
        }
        cmd.arg(abs)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("{program}: {e}"))
    }
}

/// The absolute machine path of one browsed directory — the listing's root
/// plus the relative path (TS FileBrowser `openCurrentDir`).
pub fn absolute_dir(root: &str, path: &str) -> String {
    let root = root.trim_end_matches('/');
    if path.is_empty() {
        root.to_string()
    } else {
        format!("{root}/{path}")
    }
}

/// Whether Zed is installed on THIS machine — the "Open in Zed" affordances
/// exist only when it is (the user asked for the entry to disappear, never
/// to error). Probed once and cached: the answer cannot change while the app
/// runs, and a LaunchServices query is a subprocess.
pub fn zed_installed() -> bool {
    static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INSTALLED.get_or_init(|| {
        if !cfg!(target_os = "macos") {
            return false;
        }
        let mut dirs = vec![
            std::path::PathBuf::from("/Applications"),
            std::path::PathBuf::from("/System/Applications"),
        ];
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(std::path::PathBuf::from(home).join("Applications"));
        }
        if zed_bundle_present(dirs) {
            return true;
        }
        // LaunchServices may know a bundle outside those folders (a moved
        // install, a Homebrew cask target); `open -Ra` resolves a name.
        std::process::Command::new("open")
            .args(["-Ra", "Zed"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    })
}

/// `true` when any of `dirs` holds a `Zed.app` bundle (the cheap half of
/// [`zed_installed`], split out so it is testable).
fn zed_bundle_present(dirs: impl IntoIterator<Item = std::path::PathBuf>) -> bool {
    dirs.into_iter().any(|dir| dir.join("Zed.app").exists())
}

/// Open one local path — a FILE or a DIRECTORY — in Zed. `open -a Zed`
/// asks LaunchServices to hand the path to Zed, which opens a directory as a
/// workspace and a file as the buffer, so the two affordances share one
/// call. On other platforms the `zed` CLI is invoked directly. argv only,
/// never a shell.
pub fn open_in_zed(abs: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut cmd = std::process::Command::new("open");
        cmd.args(["-a", "Zed"]);
        cmd
    };
    #[cfg(not(target_os = "macos"))]
    let mut cmd = std::process::Command::new("zed");
    cmd.arg(abs)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Zed: {e}"))
}

// ---------------------------------------------------------------------------
// "Open a terminal here"
// ---------------------------------------------------------------------------

/// The user's terminal preference list, read once. `remote.terminal` is the
/// hub's own block (server ADR-0016): the ORDER it lists is the order the
/// hub walks when it incubates a session terminal, so this action picks the
/// same app the user already chose there — no second setting to keep in
/// sync. Cached because it gates a paint; the click re-reads live.
pub fn cached_terminal_apps() -> Vec<String> {
    static APPS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    APPS.get_or_init(live_terminal_apps).clone()
}

/// A live read of the same list, so an edited config applies to the next
/// click without an app restart (the server's live-config doctrine). An
/// unreadable config is NOT "no terminals": it falls back to the same
/// Terminal.app default the hub uses, and only an explicit
/// `remote.terminal.enabled = false` empties the list.
fn live_terminal_apps() -> Vec<String> {
    read_terminal_apps().unwrap_or_else(|| vec!["Terminal".to_string()])
}

fn read_terminal_apps() -> Option<Vec<String>> {
    let env = protocol::bootstrap::BootstrapEnv::from_env();
    let path = protocol::bootstrap::user_config_path(&env);
    let text = std::fs::read_to_string(path).ok()?;
    let remote = protocol::bootstrap::remote_object(&text)?;
    Some(protocol::terminal::parse_terminal_prefs(&remote).app_candidates())
}

/// Hand `dir` to the first configured terminal that accepts it, returning the
/// app that took it. BLOCKING (one LaunchServices round-trip per candidate) —
/// call it from the background executor, never from a click on the UI thread.
pub fn open_terminal_here(dir: &str) -> Result<String, String> {
    let apps = live_terminal_apps();
    first_accepting(&apps, |app| {
        let (program, args) = terminal_open_argv(app, dir);
        std::process::Command::new(&program)
            .args(&args)
            .status()
            .map(|status| status.success())
            .map_err(|e| e.to_string())
    })
    .ok_or_else(|| {
        if apps.is_empty() {
            "no terminal is configured in remote.terminal".to_string()
        } else {
            format!("no configured terminal opened {dir}")
        }
    })
}

/// The list walk, with the launcher injected: the first candidate whose
/// launch reports success wins. `Ok(false)` (the app declined the path) and
/// `Err` (not installed, bad bundle) both fall through to the next entry —
/// the hub's own rule for its ordered terminal preferences.
pub fn first_accepting(
    apps: &[String],
    mut launch: impl FnMut(&str) -> Result<bool, String>,
) -> Option<String> {
    apps.iter()
        .find(|app| launch(app).unwrap_or(false))
        .cloned()
}

/// How one app is told "open a terminal at this directory". argv only, never
/// a shell, so a path with spaces or quotes needs no escaping.
///
/// The general form is `open -a <app> <dir>`: Terminal, iTerm, Warp and
/// Ghostty all declare a Folders document type (`public.directory` /
/// `public.folder`) with the Editor role in their Info.plist, so
/// LaunchServices hands the directory over and the app opens a new surface
/// already cd'd there — in the RUNNING instance, which is what a "new tab
/// here" gesture should do. (Ghostty's `-na --working-directory` form also
/// works, but forces a second app process; the folder document does not.)
/// WezTerm, kitty and Alacritty declare no folder documents, so they take
/// their own CLI flags — the same recipes the hub's
/// `TERMINAL_APP_LAUNCHERS` table uses.
pub fn terminal_open_argv(app: &str, dir: &str) -> (String, Vec<String>) {
    let argv = |extra: &[&str], tail: &[&str]| {
        let mut args: Vec<String> = extra.iter().map(|s| s.to_string()).collect();
        args.push(app.to_string());
        args.extend(tail.iter().map(|s| s.to_string()));
        args.push(dir.to_string());
        args
    };
    let args = match app {
        "WezTerm" => argv(&["-na"], &["--args", "start", "--cwd"]),
        "kitty" => argv(&["-na"], &["--args", "--directory"]),
        "Alacritty" => argv(&["-na"], &["--args", "--working-directory"]),
        _ => argv(&["-a"], &[]),
    };
    ("open".to_string(), args)
}

/// The session root's display name for the breadcrumb's first crumb (TS
/// `rootName`): the root's last path segment, `"/"` for the filesystem root.
pub fn root_name(root: &str) -> String {
    root.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|seg| !seg.is_empty())
        .unwrap_or("/")
        .to_string()
}

/// One display row of the viewer body: `first_line + index` numbered,
/// chopped at MAX_LINE_CHARS for layout only (the TS truncatedLines rule —
/// line numbers still count the original lines).
fn display_line(line: &str) -> String {
    if line.chars().count() > MAX_LINE_CHARS {
        let mut head: String = line.chars().take(MAX_LINE_CHARS).collect();
        head.push_str(" …");
        head
    } else if line.is_empty() {
        // Keep empty rows one line tall.
        " ".to_string()
    } else {
        line.to_string()
    }
}

// ---------------------------------------------------------------------------
// Panel + viewer painters (called from workbench.rs)
// ---------------------------------------------------------------------------

/// Context the panel painter needs beyond the driver's view data.
pub(crate) struct FilesPanelCtx<'a> {
    pub runtime: ProtocolRuntime,
    /// The workbench entity — the hidden-files toggle is view-local state
    /// (the TS FileBrowser's `showHidden` useState).
    pub wb: Entity<Workbench>,
    pub show_hidden: bool,
    /// The dial address; the Finder affordance exists only on a loopback hub.
    pub hub_addr: Option<&'a str>,
    /// The active tab's bridge advertises the fs capability.
    pub fs_capable: bool,
}

/// The Files page's affordances, right-aligned in the panel's strip between
/// the page tabs and the close button: the "open with" menu, the dotfile
/// toggle and Refresh. No title — the page tab already names the page — and
/// the three "open this directory elsewhere" actions share one menu, because
/// the strip has no width to spare: at the default scale the English page
/// tabs already take 124px of the panel's 280px.
///
/// The row is right-justified so that, when the workbench clips its box in a
/// panel dragged too narrow, the overflow comes off the menu end and never
/// off Refresh or the close button beside it.
pub(crate) fn render_files_header(view: &FilesPanelView, ctx: &FilesPanelCtx) -> AnyElement {
    let runtime = ctx.runtime.clone();
    let wb_toggle = ctx.wb.clone();
    let show_hidden = ctx.show_hidden;
    let current_path = view.path.clone();
    let refresh_runtime = runtime.clone();

    let mut row = div()
        .flex()
        .items_center()
        .justify_end()
        .gap_1()
        .min_w_0();

    // The "open with" menu (F2): only where the hub is loopback AND a
    // listing names a real local directory (the TS `canLocal` pair).
    let can_local = ctx
        .hub_addr
        .is_some_and(|addr| is_loopback_hub(addr))
        && view.listing.is_some();
    if can_local {
        let wb_open = ctx.wb.clone();
        let root = view
            .listing
            .as_ref()
            .map(|l| l.root.clone())
            .unwrap_or_default();
        let path = view.path.clone();
        row = row.child(
            Button::new("files-open-with")
                .ghost()
                .xsmall()
                .icon(KitIconName::ExternalLink)
                .tooltip(t!("files.openWith"))
                .dropdown_menu(move |menu, _, _| {
                    // Finder first, Zed last: "show me these files" is the
                    // plain ask, the terminal and the editor the specials.
                    let finder_abs = absolute_dir(&root, &path);
                    let wb_finder = wb_open.clone();
                    let mut menu = menu.item(
                        PopupMenuItem::new(t!("files.openLocalDir").into_owned()).on_click(
                            move |_, _, cx| {
                                if let Err(e) = open_in_file_manager(&finder_abs) {
                                    wb_finder.update(cx, |wb, cx| wb.files_notice(&e, cx));
                                }
                            },
                        ),
                    );
                    // A terminal at the browsed directory, chosen from the SAME
                    // ordered list the hub incubates with
                    // (`remote.terminal.terminals`) — the user's first working
                    // choice, so one broken entry does not hide the action.
                    // Hidden entirely when they disabled visible terminals.
                    if !cached_terminal_apps().is_empty() {
                        let abs = absolute_dir(&root, &path);
                        let wb = wb_open.clone();
                        menu = menu.item(
                            PopupMenuItem::new(t!("files.openTerminal").into_owned()).on_click(
                                move |_, _, cx| {
                                    let abs = abs.clone();
                                    let wb = wb.clone();
                                    // LaunchServices is a round trip per
                                    // candidate: keep it off the UI thread and
                                    // land only the failure, like the other
                                    // file actions.
                                    let launch = cx.background_executor().spawn(async move {
                                        open_terminal_here(&abs)
                                    });
                                    cx.spawn(async move |cx| {
                                        if let Err(e) = launch.await {
                                            let _ = wb.update(cx, |wb, cx| wb.files_notice(&e, cx));
                                        }
                                    })
                                    .detach();
                                },
                            ),
                        );
                    }
                    // Open the current directory as a Zed workspace. Only where
                    // the bridge's paths name real local files AND Zed is
                    // installed — the user asked for the entry to vanish, not
                    // to fail, otherwise.
                    if zed_installed() {
                        let abs = absolute_dir(&root, &path);
                        let wb_zed = wb_open.clone();
                        menu = menu.item(
                            PopupMenuItem::new(t!("files.openZed").into_owned()).on_click(
                                move |_, _, cx| {
                                    if let Err(e) = open_in_zed(&abs) {
                                        wb_zed.update(cx, |wb, cx| wb.files_notice(&e, cx));
                                    }
                                },
                            ),
                        );
                    }
                    menu
                }),
        );
    }

    row.child(
        Button::new("files-hidden-toggle")
            .ghost()
            .xsmall()
            .icon(if show_hidden {
                KitIconName::Eye
            } else {
                KitIconName::EyeOff
            })
            .tooltip(if show_hidden {
                t!("files.hideDot").into_owned()
            } else {
                t!("files.showDot").into_owned()
            })
            .on_click(move |_, _, cx| {
                wb_toggle.update(cx, |wb, cx| wb.toggle_files_hidden(cx));
            }),
    )
    .child(
        Button::new("files-refresh")
            .ghost()
            .xsmall()
            .icon(KitIconName::RefreshCw)
            .tooltip(t!("files.reread"))
            .on_click(move |_, _, _| {
                refresh_runtime.send(UiCommand::FilesNavigate {
                    path: current_path.clone(),
                })
            }),
    )
    .into_any_element()
}

/// The session-files body: breadcrumb plus one directory level of rows.
pub(crate) fn render_files_panel(view: &FilesPanelView, ctx: &FilesPanelCtx, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let runtime = ctx.runtime.clone();

    let mut column = div().flex().flex_col().gap_2().p_2();

    // Breadcrumb over the relative path (the TS nav): the root crumb resets;
    // each segment crumb navigates to its prefix.
    let root_label = view
        .listing
        .as_ref()
        .map(|l| root_name(&l.root))
        .unwrap_or_else(|| "root".to_string());
    let segments: Vec<&str> = view.path.split('/').filter(|s| !s.is_empty()).collect();
    let mut crumbs = div().flex().items_center().gap(px(2.)).min_w_0();
    {
        let runtime = runtime.clone();
        crumbs = crumbs.child(
            div()
                .id("files-crumb-root")
                .test_support()
                .flex_none()
                .text_size(ui_text(12.))
                .text_color(theme.foreground)
                .cursor_pointer()
                .child(root_label)
                .on_click(move |_, _, _| {
                    runtime.send(UiCommand::FilesNavigate {
                        path: String::new(),
                    })
                }),
        );
    }
    for (i, seg) in segments.iter().enumerate() {
        let runtime = runtime.clone();
        let target = segments[..=i].join("/");
        crumbs = crumbs
            .child(
                div()
                    .flex_none()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child("/"),
            )
            .child(
                div()
                    .id(SharedString::from(format!("files-crumb-{i}")))
                    .test_support()
                    .flex_none()
                    .text_size(ui_text(12.))
                    .text_color(if i + 1 == segments.len() {
                        theme.foreground
                    } else {
                        theme.muted_foreground
                    })
                    .cursor_pointer()
                    .child(seg.to_string())
                    .on_click(move |_, _, _| {
                        runtime.send(UiCommand::FilesNavigate { path: target.clone() })
                    }),
            );
    }
    column = column.child(
        div()
            .min_w_0()
            .overflow_x_hidden()
            .flex()
            .items_center()
            .child(crumbs),
    );

    // Body ladder (the TS render ladder): capability note / loading /
    // error+retry / rows / empty.
    let mut body = div().flex().flex_col().gap_1();
    if !ctx.fs_capable {
        body = body.child(
            div()
                .id("files-unsupported")
                .test_support()
                .text_size(ui_text(12.))
                .text_color(theme.muted_foreground)
                .child(
                    "this bridge does not advertise session files — bridge 0.7.0+ required",
                ),
        );
    } else if view.loading {
        body = body.child(
            div()
                .text_size(ui_text(12.))
                .text_color(theme.muted_foreground)
                .child(t!("files.reading").into_owned()),
        );
    } else if let Some(err) = &view.error {
        let runtime = runtime.clone();
        let path = view.path.clone();
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(ui_text(12.))
                        .text_color(theme.danger)
                        .child(err.clone()),
                )
                .child(
                    Button::new("files-retry")
                        .secondary()
                        .xsmall()
                        .label(t!("files.retry").into_owned())
                        .on_click(move |_, _, _| {
                            runtime.send(UiCommand::FilesNavigate { path: path.clone() })
                        }),
                ),
        );
    } else if let Some(listing) = &view.listing {
        let entries: Vec<&FsEntry> = listing
            .entries
            .iter()
            .filter(|e| ctx.show_hidden || !e.name.starts_with('.'))
            .collect();
        for entry in &entries {
            body = body.child(render_entry_row(&view.path, entry, &runtime, &theme));
        }
        if listing.truncated {
            body = body.child(
                div()
                    .id("files-truncated")
                    .test_support()
                    .text_size(ui_text(10.))
                    .text_color(theme.warning_foreground)
                    .child(t!("files.truncated").into_owned()),
            );
        }
        if entries.is_empty() {
            body = body.child(
                div()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child(t!("files.empty").into_owned()),
            );
        }
    }

    div()
        .id("files-panel")
        .test_support()
        .h_full()
        .w_full()
        .min_w_0()
        .flex_none()
        .flex()
        .flex_col()
        .bg(theme.title_bar)
        .child(column)
        .child(
            div()
                .id("files-body")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                // Rows truncate INSIDE: x must clip here or wide names push
                // the panel past the resizable split into the chat area.
                .overflow_y_scroll()
                .overflow_x_hidden()
                .child(body),
        )
        .into_any_element()
}

/// Drag payload for an entry dragged from the Session Files panel into the
/// chat column (inserts a `@path` reference into the active session's composer).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SessionFileDrag {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) kind: FsEntryKind,
}

struct SessionFileDragPreview {
    label: SharedString,
    kind: FsEntryKind,
}

impl Render for SessionFileDragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let icon = match self.kind {
            FsEntryKind::Dir => Icon::new(KitIconName::Folder).text_color(theme.accent),
            FsEntryKind::Symlink => Icon::new(KitIconName::Link2).text_color(theme.muted_foreground),
            FsEntryKind::File => Icon::new(KitIconName::FileText).text_color(theme.muted_foreground),
        }
        .size_4()
        .flex_none();
        div()
            .flex()
            .items_center()
            .gap_1p5()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .font_family(theme.mono_font_family.clone())
            .text_size(ui_text(13.))
            .text_color(theme.foreground)
            .max_w(px(280.))
            .child(icon)
            .child(div().min_w_0().truncate().child(self.label.clone()))
    }
}

fn render_entry_row(
    dir: &str,
    entry: &FsEntry,
    runtime: &ProtocolRuntime,
    theme: &Theme,
) -> AnyElement {
    let is_dir = entry.kind == FsEntryKind::Dir;
    let icon = match entry.kind {
        FsEntryKind::Dir => Icon::new(KitIconName::Folder).text_color(theme.accent),
        FsEntryKind::Symlink => Icon::new(KitIconName::Link2).text_color(theme.muted_foreground),
        FsEntryKind::File => Icon::new(KitIconName::FileText).text_color(theme.muted_foreground),
    }
    .size_4()
    .flex_none();
    let target = join_dir(dir, &entry.name);
    let drag_payload = SessionFileDrag {
        path: target.clone(),
        name: entry.name.clone(),
        kind: entry.kind,
    };
    let runtime = runtime.clone();
    div()
        .id(SharedString::from(format!("files-entry-{}", entry.name)))
        .test_support()
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .rounded_md()
        .hover(|h| h.bg(crate::ui_tokens::hover_bg()))
        .cursor_pointer()
        .on_drag(drag_payload, |drag, _, _, cx| {
            cx.stop_propagation();
            let label = SharedString::from(drag.path.clone());
            let kind = drag.kind;
            cx.new(|_| SessionFileDragPreview { label, kind })
        })
        .child(icon)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(ui_text(13.))
                .text_color(theme.foreground)
                .child(entry.name.clone()),
        )
        .when(!is_dir, |this| {
            this.child(
                div()
                    .flex_none()
                    .text_size(ui_text(10.))
                    .text_color(theme.muted_foreground)
                    .child(fmt_size(entry.size)),
            )
        })
        .when(is_dir, |this| {
            this.child(
                div()
                    .flex_none()
                    .text_size(ui_text(12.))
                    .text_color(theme.muted_foreground)
                    .child("▸"),
            )
        })
        .on_click(move |_, _, _| {
            // The TS row split: directories navigate, everything else opens
            // the viewer (symlinks included).
            if is_dir {
                runtime.send(UiCommand::FilesNavigate { path: target.clone() });
            } else {
                runtime.send(UiCommand::FilesView { path: target.clone() });
            }
        })
        .into_any_element()
}

/// The simplified file viewer (F3): a full-workbench overlay — read-only,
/// whole-file load, scrolling body. Text loads whole (F3); the image kind
/// loads its raster via the hub's token-query URL (batch K) and enlarges
/// into the lightbox on click; binary explains its deferral instead of
/// fetching.
pub(crate) fn render_file_viewer(
    view: &FileViewerView,
    runtime: &ProtocolRuntime,
    wb: &gpui::WeakEntity<crate::workbench::Workbench>,
    local_abs: Option<String>,
    md_source: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let mut column = div().flex().flex_col().h_full();
    // Markdown-shaped text files preview rendered by default (TS
    // FileViewer:206); `md_source` is the workbench-side one-toggle flip.
    let md = view.kind == FileKind::Text && is_markdown(&view.name);

    // Header: close, name, the size meta (TS viewer header), then the two
    // local affordances the mobile viewer carries (FileViewer.tsx:679-696):
    // open with the OS default application + reveal in the file manager —
    // loopback hubs only (the file must live on this machine).
    let mut header = div()
        .flex()
        .items_center()
        .gap_2()
        .p_2()
        .border_b_1()
        .border_color(theme.border)
        .child(
            Button::new("file-viewer-close")
                .ghost()
                .xsmall()
                .icon(KitIconName::X)
                .tooltip(t!("files.backToList"))
                .on_click({
                    let runtime = runtime.clone();
                    move |_, _, _| runtime.send(UiCommand::FilesCloseView)
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(ui_text(13.))
                .text_color(theme.foreground)
                .child(view.name.clone()),
        )
        .child(
            div()
                .id("file-viewer-meta")
                .test_support()
                .flex_none()
                .text_size(ui_text(12.))
                .text_color(theme.muted_foreground)
                .child(format!("{} · {}", fmt_size(view.size), kind_label(view.kind))),
        )
        .child({
            let wb_insert = wb.clone();
            let runtime = runtime.clone();
            let path = view.path.clone();
            Button::new("file-viewer-insert-chat")
                .ghost()
                .xsmall()
                .icon(KitIconName::MessageSquare)
                .tooltip(t!("files.insertToChat"))
                .on_click(move |_, _, cx| {
                    let _ = wb_insert.update(cx, |wb, cx| {
                        wb.insert_session_file_reference(&path, false, cx);
                    });
                    runtime.send(UiCommand::FilesCloseView);
                })
        });
    if md {
        let wb_toggle = wb.clone();
        let path = view.path.clone();
        let next = !md_source;
        header = header.child(
            Button::new("file-viewer-md-toggle")
                .ghost()
                .xsmall()
                .label(if md_source { t!("viewer.preview").into_owned() } else { t!("viewer.source").into_owned() })
                .tooltip(t!("files.togglePreview"))
                .on_click(move |_, _, cx| {
                    let _ = wb_toggle.update(cx, |wb, cx| {
                        wb.file_md_source = Some((path.clone(), next));
                        cx.notify();
                    });
                }),
        );
    }
    if let Some(abs) = local_abs {
        // Zed first: it is the one editor-aware action, and it disappears
        // entirely when Zed is not installed.
        if zed_installed() {
            let wb_open = wb.clone();
            let abs = abs.clone();
            header = header.child(
                Button::new("file-viewer-open-zed")
                    .ghost()
                    .xsmall()
                    .icon(KitIconName::CodeXml)
                    .tooltip(t!("files.openFileZed"))
                    .on_click(move |_, _, cx| {
                        if let Err(e) = open_in_zed(&abs) {
                            let _ = wb_open.update(cx, |wb, cx| wb.files_notice(&e, cx));
                        }
                    }),
            );
        }
        for (id, icon, tooltip, reveal) in [
            (
                "file-viewer-open",
                KitIconName::ExternalLink,
                "Open with the default application",
                false,
            ),
            (
                "file-viewer-reveal",
                KitIconName::FolderOpen,
                "Show in Finder",
                true,
            ),
        ] {
            let wb_open = wb.clone();
            let abs = abs.clone();
            header = header.child(
                Button::new(id)
                    .ghost()
                    .xsmall()
                    .icon(icon)
                    .tooltip(tooltip)
                    .on_click(move |_, _, cx| {
                        if let Err(e) = open_local_path(&abs, reveal) {
                            let _ = wb_open.update(cx, |wb, cx| wb.files_notice(&e, cx));
                        }
                    }),
            );
        }
    }
    column = column.child(header);

    // Body ladder: loading / error+retry / deferred kinds / text rows.
    let mut body = div().flex().flex_col().gap(px(2.)).p_2();
    if view.loading {
        body = body.child(
            div()
                .text_size(ui_text(12.))
                .text_color(theme.muted_foreground)
                .child(t!("files.reading").into_owned()),
        );
    } else if let Some(err) = &view.error {
        let runtime = runtime.clone();
        let path = view.path.clone();
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(ui_text(12.))
                        .text_color(theme.danger)
                        .child(err.clone()),
                )
                .child(
                    Button::new("file-viewer-retry")
                        .secondary()
                        .xsmall()
                        .label(t!("files.retry").into_owned())
                        .on_click(move |_, _, _| {
                            runtime.send(UiCommand::FilesView { path: path.clone() })
                        }),
                ),
        );
    } else {
        match view.kind {
            FileKind::Image => {
                // Batch K: the whole-file fetch through the token-query URL.
                // A transport failure (or an unrasterizable payload) already
                // landed in `view.error` — the shared error ladder above
                // paints it; this arm only owns the success and the brief
                // loading window.
                if view.loading {
                    body = body.child(
                        div()
                            .text_size(ui_text(12.))
                            .text_color(theme.muted_foreground)
                            .child(t!("files.loadingPreview").into_owned()),
                    );
                } else if let Some(src) = &view.image {
                    let open_src = src.clone();
                    let caption = view.path.clone();
                    let wb = wb.clone();
                    body = body.child(
                        div()
                            .id("file-viewer-image")
                            .test_support()
                            .flex()
                            .justify_center()
                            .p_2()
                            .on_click(move |_, _, cx| {
                                let _ = wb.update(cx, |this, cx| {
                                    this.open_lightbox(open_src.clone(), Some(caption.clone()), cx)
                                });
                            })
                            .child(
                                gpui_kit::img(src.clone())
                                    .max_w(px(640.))
                                    .max_h(px(420.))
                                    .object_fit(gpui::ObjectFit::Contain),
                            ),
                    );
                } else {
                    body = body.child(
                        div()
                            .text_size(ui_text(12.))
                            .text_color(theme.muted_foreground)
                            .child(t!("files.noPreview").into_owned()),
                    );
                }
            }
            FileKind::Binary => {
                body = body.child(
                    div()
                        .text_size(ui_text(12.))
                        .text_color(theme.muted_foreground)
                        .child(t!("files.binary").into_owned()),
                );
            }
            FileKind::Text => {
                if let Some(text) = &view.text {
                    if md && !md_source {
                        // The rendered preview (the workflow-artifact viewer's
                        // own markdown path — same kit TextView).
                        body = body.child(
                            div()
                                .id("file-viewer-markdown")
                                .test_support()
                                .px_1()
                                .text_size(px(crate::ui_prefs::current_chat_px().1))
                                .line_height(relative(1.55))
                                .child(TextView::markdown(
                                    "file-viewer-markdown",
                                    text.clone(),
                                )),
                        );
                    } else {
                        let first = view.first_line.unwrap_or(1);
                        for (i, line) in text.split('\n').enumerate() {
                            body = body.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "file-viewer-line-{}",
                                        first.saturating_add(i as u64)
                                    )))
                                    .test_support()
                                    .flex()
                                    .items_start()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_none()
                                            .w(px(44.))
                                            .text_right()
                                            .text_size(ui_text(10.))
                                            .text_color(theme.muted_foreground)
                                            .child(format!("{}", first.saturating_add(i as u64))),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_size(ui_text(12.))
                                            .font_family(theme.mono_font_family.clone())
                                            .text_color(theme.foreground)
                                            .child(display_line(line)),
                                    ),
                            );
                        }
                    }
                }
            }
        }
    }

    // Footer (the TS viewer's footer line): line count, or the capped note
    // when the whole-file budget cut the tail off.
    let mut footer_text: Option<String> = None;
    if view.kind == FileKind::Text && !view.loading && view.error.is_none() {
        if let Some(text) = &view.text {
            let lines = text.split('\n').count() as u64;
            footer_text = Some(if lines >= VIEWER_LINE_BUDGET {
                format!("first {VIEWER_LINE_BUDGET} lines — file truncated")
            } else {
                format!("{lines} lines")
            });
        }
    }
    column = column.child(
        div()
            .id("file-viewer-body")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            // Long display rows wrap (no horizontal pan): the number gutter
            // stays put and wide content can never push the overlay wide.
            .overflow_y_scroll()
            .overflow_x_hidden()
            .child(body),
    );
    if let Some(footer) = footer_text {
        column = column.child(
            div()
                .id("file-viewer-foot")
                .test_support()
                .flex_none()
                .px_2()
                .py_1()
                .border_t_1()
                .border_color(theme.border)
                .text_size(ui_text(10.))
                .text_color(theme.muted_foreground)
                .child(footer),
        );
    }

    div()
        .id("file-viewer")
        .test_support()
        .absolute()
        .inset_0()
        .flex()
        .flex_col()
        .bg(theme.background)
        // The viewer fills the content region above the chat and panels, so
        // nothing behind it should answer a scroll once its own body reaches
        // the end (gpui scroll containers never stop propagation). A
        // BlockMouse hitbox ends the hit test here; `#file-viewer-body` is
        // deeper, so it is collected first and keeps scrolling.
        .occlude()
        .child(column)
        .into_any_element()
}

fn kind_label(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Image => "image",
        FileKind::Text => "text",
        FileKind::Binary => "binary",
    }
}

#[cfg(test)]
mod tests {
    // Explicit imports only — the file-root kit glob would shadow the
    // built-in #[test] with gpui's macro (see gpui-kit-notes.md).
    use super::{
        absolute_dir, display_line, file_kind_of, first_accepting, fmt_size, is_loopback_hub,
        is_markdown, join_dir, root_name, terminal_open_argv, viewer_next_window, viewer_window,
        zed_bundle_present, FileKind, SERVER_LINE_WINDOW, VIEWER_LINE_BUDGET,
    };

    /// The list walk: the first app that accepts wins, and a refusal or an
    /// error falls through to the next — an uninstalled first preference must
    /// not swallow the action (the hub's ordered-preference rule).
    #[test]
    fn the_first_accepting_terminal_wins_and_failures_fall_through() {
        let apps = vec![
            "Ghostty".to_string(),
            "Warp".to_string(),
            "Terminal".to_string(),
        ];
        let took = first_accepting(&apps, |app| Ok(app == "Warp"));
        assert_eq!(took.as_deref(), Some("Warp"));

        // Not installed (Err) and declined (Ok(false)) both move on.
        let took = first_accepting(&apps, |app| match app {
            "Ghostty" => Err("not installed".to_string()),
            "Warp" => Ok(false),
            _ => Ok(true),
        });
        assert_eq!(took.as_deref(), Some("Terminal"));

        assert_eq!(first_accepting(&apps, |_| Ok(false)), None);
        assert_eq!(first_accepting(&[], |_| Ok(true)), None);
    }

    /// Each recipe must name the directory as its OWN argv argument — never
    /// spliced into a shell string, so a path with spaces stays one path.
    #[test]
    fn terminal_argv_keeps_the_directory_a_single_argument() {
        let dir = "/work/A Project";
        let (program, args) = terminal_open_argv("Terminal", dir);
        assert_eq!(program, "open");
        assert_eq!(args, vec!["-a", "Terminal", dir]);
        // Apps with a Folders document type ride the generic form: the
        // directory is handed to the RUNNING instance (a new Ghostty process
        // would come from `-na`, which a "new tab here" gesture must not do).
        let (_, args) = terminal_open_argv("Ghostty", dir);
        assert_eq!(args, vec!["-a", "Ghostty", dir]);
        let (_, args) = terminal_open_argv("Warp", dir);
        assert_eq!(args, vec!["-a", "Warp", dir]);
        // Flag-taking terminals keep the path positional.
        let (_, args) = terminal_open_argv("WezTerm", dir);
        assert_eq!(
            args,
            vec!["-na", "WezTerm", "--args", "start", "--cwd", dir]
        );
        let (_, args) = terminal_open_argv("kitty", dir);
        assert_eq!(args, vec!["-na", "kitty", "--args", "--directory", dir]);
        let (_, args) = terminal_open_argv("Alacritty", dir);
        assert_eq!(
            args,
            vec!["-na", "Alacritty", "--args", "--working-directory", dir]
        );
        // An unknown app is passed straight to LaunchServices.
        let (_, args) = terminal_open_argv("SomeTerm", dir);
        assert_eq!(args, vec!["-a", "SomeTerm", dir]);
    }

    /// Zed's presence gate: the affordance is a filesystem probe over the
    /// standard install folders, so an empty set reads as "not installed".
    #[test]
    fn zed_bundle_probe_scans_every_candidate_dir() {
        let tmp = std::env::temp_dir().join(format!(
            "zed-probe-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let empty = tmp.join("empty");
        let with_zed = tmp.join("with-zed");
        std::fs::create_dir_all(empty.join("Zed.app")).unwrap();
        std::fs::create_dir_all(&with_zed).unwrap();

        assert!(!zed_bundle_present(vec![with_zed.clone()]));
        assert!(zed_bundle_present(vec![
            with_zed.clone(),
            empty.clone(),
        ]));
        // The bundle must sit directly in the dir — a deeper copy is not an
        // install the LaunchServices name would resolve.
        assert!(!zed_bundle_present(vec![empty.join("Zed.app")]));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn kind_ladder_matches_the_ts_viewer() {
        assert_eq!(file_kind_of("logo.PNG"), FileKind::Image);
        assert_eq!(file_kind_of("photo.jpeg"), FileKind::Image);
        assert_eq!(file_kind_of("main.rs"), FileKind::Text);
        assert_eq!(file_kind_of(".gitignore"), FileKind::Text);
        assert_eq!(file_kind_of("Dockerfile"), FileKind::Text);
        assert_eq!(file_kind_of("Makefile"), FileKind::Text);
        assert_eq!(file_kind_of("archive.tar.gz"), FileKind::Binary);
        assert_eq!(file_kind_of("app.dmg"), FileKind::Binary);
        assert_eq!(file_kind_of("unknown"), FileKind::Binary);
    }

    /// TS MARKDOWN_EXT (FileViewer.tsx:208): md/markdown/mdx by LAST dot
    /// segment, case-insensitive; dotfiles and no-extension names don't.
    #[test]
    fn markdown_ladder_matches_the_ts_viewer() {
        assert!(is_markdown("README.md"));
        assert!(is_markdown("notes.MARKDOWN"));
        assert!(is_markdown("doc.mdx"));
        assert!(is_markdown("a.b.md"));
        assert!(!is_markdown("main.rs"));
        assert!(!is_markdown(".gitignore"));
        assert!(!is_markdown("Dockerfile"));
        assert!(!is_markdown("md"));
    }

    #[test]
    fn size_formatting_matches_the_ts_viewer() {
        assert_eq!(fmt_size(128), "128 B");
        assert_eq!(fmt_size(2_048), "2.0 KB");
        assert_eq!(fmt_size(1_500_000), "1.4 MB");
    }

    #[test]
    fn path_helpers_join_strip_and_name() {
        assert_eq!(join_dir("", "src"), "src");
        assert_eq!(join_dir("src", "main.rs"), "src/main.rs");
        assert_eq!(absolute_dir("/work/proj/", "src"), "/work/proj/src");
        assert_eq!(absolute_dir("/work/proj", ""), "/work/proj");
        assert_eq!(root_name("/work/proj"), "proj");
        assert_eq!(root_name("/"), "/");
    }

    #[test]
    fn loopback_ladder_takes_host_only() {
        assert!(is_loopback_hub("http://127.0.0.1:8377"));
        assert!(is_loopback_hub("http://localhost:8377"));
        assert!(is_loopback_hub("http://[::1]:8377"));
        assert!(!is_loopback_hub("http://192.168.1.4:8377"));
        assert!(!is_loopback_hub("https://hub.example.com:8377"));
        assert!(!is_loopback_hub("not a url"));
    }

    #[test]
    fn display_lines_pad_empty_and_chop_mega_lines() {
        assert_eq!(display_line(""), " ");
        let mega = "x".repeat(3_000);
        let shown = display_line(&mega);
        assert_eq!(shown.chars().count(), 2_002); // 2000 chars + " …"
    }

    #[test]
    fn viewer_windows_never_exceed_the_server_cap() {
        assert_eq!(viewer_window(1), SERVER_LINE_WINDOW);
        // The tail window shrinks to the budget remainder, never past it.
        assert_eq!(viewer_window(9_001), 1_000);
        assert_eq!(viewer_window(VIEWER_LINE_BUDGET), 1);
    }

    #[test]
    fn stitch_probes_only_while_a_full_window_left_budget() {
        // Full first window: the 10k budget needs the second half.
        assert_eq!(viewer_next_window(1, SERVER_LINE_WINDOW), Some(5_001));
        // Full second window: the budget is exhausted.
        assert_eq!(
            viewer_next_window(5_001, SERVER_LINE_WINDOW),
            None
        );
        // A partial window means the file ended mid-window.
        assert_eq!(viewer_next_window(1, SERVER_LINE_WINDOW - 1), None);
        // An exactly-cap-sized file costs one empty probe, which ends the
        // stitch (received == 0), not another request.
        assert_eq!(viewer_next_window(5_001, 0), None);
    }
}
