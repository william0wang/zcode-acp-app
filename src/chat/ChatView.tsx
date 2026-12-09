import {
  memo,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from "react";
import {
  ActionBarPrimitive,
  AuiIf,
  AssistantRuntimeProvider,
  ComposerPrimitive,
  MessagePrimitive,
  ThreadPrimitive,
  unstable_useComposerInput,
  useExternalStoreRuntime,
  useThreadViewportAutoScroll,
  useAuiState,
  groupPartByType,
  type ThreadMessageLike,
} from "@assistant-ui/react";
import ReactDiffViewer from "react-diff-viewer-continued";
import Lightbox from "yet-another-react-lightbox";
import Zoom from "yet-another-react-lightbox/plugins/zoom";
import "yet-another-react-lightbox/styles.css";
import { AUTO_EXPAND_TOP_PX, shouldAutoExpand } from "./autoExpand";
import {
  ArrowDown,
  ArrowUp,
  Bell,
  Brain,
  Check,
  ChevronDown,
  Columns2,
  Copy,
  FileDiff,
  FilePen,
  FileText,
  Folder,
  GitBranch,
  Globe,
  History,
  ImagePlus,
  Layers,
  ListChecks,
  Paperclip,
  Pause,
  Pencil,
  Play,
  Quote,
  RotateCcw,
  Search,
  Square,
  Terminal,
  Wrench,
  X,
  Zap,
  type LucideIcon,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import "highlight.js/styles/github-dark.css";
import { useAppStore } from "../store/appStore";
import {
  isQueueItemAtRest,
  isQueueItemEditable,
  queueAllows,
  queueBusyKey,
  queueItemText,
} from "../store/serverQueue";
import {
  useActiveEngineLabel,
  useActiveSessionOp,
} from "../store/engineSelectors";
import { MarkdownText } from "../components/Markdown";
import { ChangeDetailSheet } from "../components/ChangeDetailSheet";
import { CollapseFooter } from "../components/CollapseFooter";
import { Spinner } from "../components/Spinner";
import { useLongPress } from "../components/SessionList";
import { Sheet } from "../ui";
import { haptic } from "../lib/haptic";
import { MAX_IMAGES, attachmentDataUrl, prepareImage } from "../lib/image";
import { isRunningStatus, summarizeToolRun, toolNameOf, oneLine } from "./toolRun";
import type {
  AcpDiffContent,
  AttachmentDraft,
  ChatMessage,
  FsEntry,
  PromptDraft,
  ServerQueueItem,
  ServerQueueView,
  ToolCallPart,
} from "../lib/types";

// ACP chat model -> assistant-ui message model (the ACP runtime adapter).

// A tool part as ToolCard reads it (`args` must be JSON-clean: diffs ride as
// a serialized array). Shared with the subagent transcript sheet.
export function toolCardArgs(p: ToolCallPart): ToolCardArgs {
  return {
    detail: p.detail,
    title: p.toolName,
    // ACP status, for the aggregated tool-run summary (the assistant-ui
    // part status says nothing about a call the app marked failed).
    status: p.status,
    ...(p.kind ? { kind: p.kind } : {}),
    ...(p.rawName ? { rawName: p.rawName } : {}),
    ...(p.rawInput ? { rawInput: p.rawInput } : {}),
    ...(p.partialInput ? { partialInput: p.partialInput } : {}),
    ...(p.foldKind ? { foldKind: p.foldKind } : {}),
    ...(p.diffs ? { diffs: JSON.stringify(p.diffs) } : {}),
  };
}

// The runtime re-converts EVERY message on every store write (replay batches,
// streaming deltas). Without a cache each conversion mints fresh objects, so
// every message re-renders — and MarkdownText re-parses markdown + re-runs
// highlight.js for the whole list each 120ms batch, freezing taps on a mobile
// WebView for seconds. ChatMessage objects are replaced (never mutated) on
// change, so object identity is the perfect cache key.
const convertCache = new WeakMap<ChatMessage, ThreadMessageLike>();

const convertMessage = (m: ChatMessage): ThreadMessageLike => {
  const hit = convertCache.get(m);
  if (hit) return hit;
  const converted: ThreadMessageLike = {
    id: m.id,
    role: m.role,
    createdAt: new Date(m.createdAt),
    content: m.parts.map((p) => {
      if (p.type === "text") return { type: "text" as const, text: p.text };
      // Thought streams map onto the reasoning part type so they render through
      // the collapsible ThoughtCard (auto-status marks the last part of the
      // streaming message "running", which drives expand/collapse).
      if (p.type === "thought") {
        return { type: "reasoning" as const, text: p.text };
      }
      if (p.type === "image") {
        return { type: "image" as const, image: p.image };
      }
      if (p.type === "notice") {
        // A divider line (V2 notice): plain text, marked so the row can
        // render it in the muted system style.
        return { type: "text" as const, text: p.text, _meta: { notice: p.severity } };
      }
      if (p.type === "compaction") {
        // The row carries its own state in _meta; the summary is not the
        // part's text, or the message's copy action would offer it.
        return {
          type: "text" as const,
          text: "",
          _meta: { compaction: { status: p.status, summary: p.summary, error: p.error } },
        };
      }
      return {
        type: "tool-call" as const,
        toolCallId: p.toolCallId,
        toolName: p.toolName,
        args: toolCardArgs(p),
        result: p.status === "completed" ? p.detail : p.status,
      };
    }),
  };
  convertCache.set(m, converted);
  return converted;
};

function messageText(message: ThreadMessageLike | string): string {
  if (typeof message === "string") return message;
  if (typeof message.content === "string") return message.content;
  return message.content
    .filter((p) => p.type === "text")
    .map((p) => (p as { text: string }).text)
    .join("\n");
}

// Per-kind icon + accent colour (ADR 0004: rendering leans on libraries;
// the mapping itself is ours).
const TOOL_KIND_META: Record<string, { icon: LucideIcon; className: string }> =
  {
    execute: { icon: Terminal, className: "text-warning" },
    edit: { icon: FilePen, className: "text-info" },
    read: { icon: FileText, className: "text-dim" },
    search: { icon: Search, className: "text-chart-6" },
    fetch: { icon: Globe, className: "text-success" },
    switch_mode: { icon: ListChecks, className: "text-info" },
    other: { icon: Wrench, className: "text-faint" },
  };

// Replay harness folds (`_meta.zcode.kind`, server 0.6.0): collapsed-by-default
// plumbing cards; the summary row shows the label only, full text behind expand.
const TOOL_FOLD_META: Record<string, { icon: LucideIcon; className: string }> =
  {
    "context-handoff": { icon: Layers, className: "text-warning" },
    "tool-transcript": { icon: History, className: "text-dim" },
  };

// A type alias, not an interface: assistant-ui's `args` wants a JSON object
// (an index signature), which only an object-literal type carries implicitly.
type ToolCardArgs = {
  detail?: string;
  kind?: string;
  rawName?: string;
  rawInput?: string;
  title?: string;
  status?: string;
  foldKind?: string;
  diffs?: string;
  partialInput?: string;
};

function parseDiffs(raw: string | undefined): AcpDiffContent[] {
  if (!raw) return [];
  try {
    const v = JSON.parse(raw) as unknown;
    return Array.isArray(v) ? (v as AcpDiffContent[]) : [];
  } catch {
    return [];
  }
}

// jsdiff (inside ReactDiffViewer) on whole-file old/new texts can freeze the
// WebView for seconds or kill it on memory — cap what we hand it and say so.
const MAX_DIFF_CHARS = 20000;

function DiffBlock({ diff }: { diff: AcpDiffContent }) {
  const { t } = useTranslation();
  const [split, setSplit] = useState(false);
  const truncOld = (diff.oldText ?? "").length > MAX_DIFF_CHARS;
  const truncNew = diff.newText.length > MAX_DIFF_CHARS;
  const truncated = truncOld || truncNew;
  return (
    <div className="mt-2 overflow-hidden rounded-lg ring-1 ring-hairline">
      <div className="flex items-center gap-1 border-b border-hairline bg-hover pl-2 pr-1">
        <span className="min-w-0 flex-1 truncate py-1 font-mono text-2xs text-dim">
          {diff.path}
        </span>
        {/* Split/unified toggle (requirements 1.4). */}
        <button
          onClick={() => setSplit((s) => !s)}
          aria-label={t("chat.splitView")}
          aria-pressed={split}
          className="flex size-6 shrink-0 items-center justify-center rounded-md text-faint hover:bg-hover active:bg-active"
        >
          <Columns2 className="size-3.5" />
        </button>
      </div>
      {truncated && (
        <div className="flex items-center justify-between gap-2 border-b border-hairline bg-warning-wash px-2 py-1 text-2xs text-warning">
          <span className="min-w-0 truncate">{t("chat.diffTruncated")}</span>
          {/* Truncation seam (requirements 1.5): the full file is one tap
              away in the session file browser (fs-capable bridges). */}
          {diff.path && (
            <button
              onClick={() =>
                useAppStore.getState().openFileAt(diff.path as string)
              }
              className="shrink-0 rounded-full px-2 py-0.5 font-medium text-warning hover:bg-hover active:bg-active"
            >
              {t("chat.viewFullFile")}
            </button>
          )}
        </div>
      )}
      <ReactDiffViewer
        oldValue={
          truncOld
            ? diff.oldText!.slice(0, MAX_DIFF_CHARS)
            : (diff.oldText ?? "")
        }
        newValue={
          truncNew ? diff.newText.slice(0, MAX_DIFF_CHARS) : diff.newText
        }
        splitView={split}
        useDarkTheme
        showDiffOnly={false}
        styles={{
          contentText: {
            fontSize: "11px",
            lineHeight: "1.5",
            fontFamily: "var(--font-mono, ui-monospace, monospace)",
          },
        }}
      />
    </div>
  );
}

// Copy action for an expanded ToolCard. The wire title IS the raw command
// ("Bash: npm test"), so "command" copies it whole — same text the desktop
// card's right-click "Copy command" writes.
function CardCopyButton({ label, text }: { label: string; text: string }) {
  const { t } = useTranslation();
  const notify = useAppStore((s) => s.notify);
  return (
    <button
      onClick={() => {
        void navigator.clipboard
          .writeText(text)
          .then(() => notify(t("chat.copied")))
          .catch(() => notify(t("chat.copyFailed")));
      }}
      className="rounded-full px-2 py-0.5 text-2xs text-faint hover:bg-hover active:bg-active"
    >
      {label}
    </button>
  );
}

// Tool card body (requirements 1.1-1.3): the output pre with a
// collapse/expand seam for long text, and a running state with a real
// spinner (not "…") when nothing has streamed yet.
function ToolCardBody({
  text,
  running,
  bordered = true,
}: {
  text: string | null;
  running: boolean;
  bordered?: boolean;
}) {
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(false);
  if (!text) {
    if (!running) return null;
    return (
      <div
        className={`flex items-center gap-2 px-3 py-2 text-xs text-faint ${bordered ? "border-t border-hairline" : ""}`}
      >
        <Spinner className="size-3.5" />
        {t("chat.activityRunning")}…
      </div>
    );
  }
  return (
    <>
      <pre
        className={`overflow-auto whitespace-pre-wrap ${bordered ? "border-t border-hairline" : ""} px-3 py-2 text-faint ${
          expanded ? "max-h-none" : "max-h-64"
        }`}
      >
        {text}
      </pre>
      {/* ~25 lines fills max-h-64; past that the seam earns its place. */}
      {text.length > 600 && (
        <button
          onClick={() => setExpanded((e) => !e)}
          className="flex w-full items-center justify-center gap-1 border-t border-hairline py-1 text-xs text-faint hover:bg-hover active:bg-active"
        >
          <ChevronDown
            className={`size-3 shrink-0 transition-transform ${expanded ? "rotate-180" : ""}`}
          />
          {expanded ? t("chat.collapseOutput") : t("chat.expandOutput")}
        </button>
      )}
    </>
  );
}

// Exported for the subagent transcript sheet (`SubagentSheet`), which
// renders a child session's tool cards read-only.
export function ToolCard({ part }: { part: { toolName: string; args?: unknown } }) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [inputOpen, setInputOpen] = useState(false);
  const a = (part.args ?? {}) as ToolCardArgs;
  const detail = a.detail ?? "";
  const diffs = useMemo(() => parseDiffs(a.diffs), [a.diffs]);
  const foldKind = typeof a.foldKind === "string" ? a.foldKind : null;
  const foldMeta = foldKind ? (TOOL_FOLD_META[foldKind] ?? null) : null;
  const meta = foldMeta ?? TOOL_KIND_META[a.kind ?? ""] ?? TOOL_KIND_META.other;
  const Icon = meta.icon;
  // `toolName` holds the wire title "Bash: npm test"; prefer the raw backend
  // name, else the segment before the first colon. Handoff folds use the
  // localized label — the wire title is English-only plumbing. The title is
  // the RAW command, so a heredoc carries newlines: flatten it to one line or
  // the summary row turns into a wall of script.
  const name =
    foldKind === "context-handoff"
      ? t("chat.contextHandoff")
      : oneLine(
          a.rawName ||
            (a.title ?? part.toolName).split(":")[0]?.trim() ||
            part.toolName,
        );
  // A live call with no output yet: the input is all there is to show — a
  // sub-agent dispatch streams nothing until it finishes, so without this
  // its expanded card is an empty fold. While the arguments themselves are
  // still streaming (V2 `_meta.zcode.partialInput`) the JSON received so far
  // stands in for them.
  const liveInput =
    !foldKind && !detail && isRunningStatus(a.status ?? "")
      ? (a.rawInput ??
        (typeof a.partialInput === "string" && a.partialInput ? a.partialInput : null))
      : null;
  return (
    <div className="my-2 max-w-full overflow-hidden rounded-xl bg-hover text-xs">
      <button
        type="button"
        onClick={() => setOpen((o) => !o)}
        className="flex w-full min-w-0 cursor-pointer items-center gap-1.5 px-3 py-2 text-left text-dim"
      >
        <Icon className={`size-3.5 shrink-0 ${meta.className}`} />
        {/* shrink-0 keeps the tool name readable — an unprotected flex child
            gets squeezed to one letter by the long detail preview next to it. */}
        <span className="min-w-0 shrink-0 truncate font-medium">{name}</span>
        {/* Fold summaries stay clean: the body is harness plumbing text. */}
        {!foldKind && detail && (
          <span className="min-w-0 flex-1 truncate text-faint">
            {detail.slice(0, 120)}
          </span>
        )}
        <ChevronDown
          className={`ml-auto size-3.5 shrink-0 text-faint transition-transform duration-200 ${
            open ? "rotate-180" : ""
          }`}
        />
      </button>
      {open && (
        <>
          {diffs.length > 0 ? (
            <div className="border-t border-hairline px-2 py-2">
              {diffs.map((d, i) => (
                <DiffBlock key={`${d.path}-${i}`} diff={d} />
              ))}
              {(detail || liveInput) && (
                <div className="mt-2">
                  <ToolCardBody
                    text={detail || liveInput}
                    running={isRunningStatus(a.status ?? "")}
                    bordered={false}
                  />
                </div>
              )}
            </div>
          ) : (
            <ToolCardBody
              text={
                detail ||
                liveInput ||
                (isRunningStatus(a.status ?? "") ? null : "…")
              }
              running={isRunningStatus(a.status ?? "")}
            />
          )}
          {/* Completed args stay reachable (requirements 1.1): collapsed input
              fold under the body. Hidden while the live-input preview is showing
              the same rawInput above (running card, no output yet). */}
          {!foldKind && a.rawInput && !liveInput && (
            <div className="border-t border-hairline">
              <button
                type="button"
                onClick={() => setInputOpen((o) => !o)}
                className="flex w-full cursor-pointer select-none items-center gap-1 px-3 py-1.5 text-left text-2xs text-faint hover:bg-hover active:bg-active"
              >
                <ChevronDown
                  className={`size-3 shrink-0 transition-transform duration-200 ${
                    inputOpen ? "rotate-180" : ""
                  }`}
                />
                {t("chat.toolInput")}
              </button>
              {inputOpen && (
                <>
                  <pre className="max-h-40 overflow-auto whitespace-pre-wrap px-3 pb-1.5 text-faint">
                    {a.rawInput}
                  </pre>
                  <CollapseFooter onCollapse={() => setInputOpen(false)} />
                </>
              )}
            </div>
          )}
          {/* Copy actions ride the open state, so a collapsed card — which
              exposes nothing copyable — shows no copy affordance at all. Mobile
              has no right-click, so the desktop card menu's Copy command/output
              pair lands here as buttons. */}
          <div className="flex justify-end gap-1 border-t border-hairline px-2 py-1">
            <CardCopyButton label={t("chat.copyCommand")} text={part.toolName} />
            {detail && (
              <CardCopyButton label={t("chat.copyOutput")} text={detail} />
            )}
          </div>
          <CollapseFooter onCollapse={() => setOpen(false)} />
        </>
      )}
    </div>
  );
}

// One run of ADJACENT tool calls folds into a single collapsed card. Without
// surrounding text each row is context-free noise (name + output head), and a
// long agent turn produces dozens — the wall the aggregated card replaces.
// Individual ToolCards stay inside, each still expandable; the caller renders
// a lone call as a plain card (no wrapper for a single row).
function ToolRunCard({
  indices,
  children,
}: {
  indices: readonly number[];
  children: ReactNode;
}) {
  const { t } = useTranslation();
  // Collapsed by default, live runs included — a long turn's calls are the
  // wall the fold exists to avoid, and the header's running state (pulsing
  // icon + label) carries the progress. A manual open stays open (the
  // ThoughtCard rule, minus the auto phase).
  const [open, setOpen] = useState(false);
  // The message's parts give the summary its names/status; the group node
  // itself carries only indices. `indices` is a fresh array per render, so
  // the memo keys on its joined identity instead of the reference.
  const parts = useAuiState((s) => s.message.parts);
  const indexKey = indices.join(",");
  const summary = useMemo(
    () =>
      summarizeToolRun(
        indexKey.split(",").flatMap((raw) => {
          const p = parts[Number(raw)];
          if (p?.type !== "tool-call") return [];
          const a = (p.args ?? {}) as ToolCardArgs;
          return [{ name: toolNameOf(a, p.toolName), status: a.status ?? "" }];
        }),
      ),
    [indexKey, parts],
  );
  return (
    <div className="my-2 max-w-full overflow-hidden rounded-xl bg-hover">
      <button
        onClick={() => setOpen(!open)}
        className="flex w-full min-w-0 items-center gap-1.5 px-3 py-2 text-left"
      >
        <Wrench
          className={`size-3.5 shrink-0 ${
            summary.running
              ? "animate-pulse text-success"
              : summary.failed
                ? "text-danger"
                : "text-faint"
          }`}
        />
        <span className="shrink-0 text-xs font-medium text-dim">
          {t("chat.toolRun", { count: summary.count })}
        </span>
        {summary.running && (
          <span className="shrink-0 text-xs text-success">
            {t("chat.activityRunning")}…
          </span>
        )}
        <span className="min-w-0 flex-1 truncate text-xs text-faint">
          {summary.names.join(" · ")}
        </span>
        <ChevronDown
          className={`ml-auto size-3.5 shrink-0 text-faint transition-transform duration-200 ${
            open ? "rotate-180" : ""
          }`}
        />
      </button>
      {open && (
        <div className="flex flex-col gap-1 border-t border-hairline px-2 py-1.5">
          {children}
        </div>
      )}
      {/* A long run's body pushes the header's toggle far offscreen — the
          bottom seam folds it shut without the scroll back up. */}
      {open && <CollapseFooter onCollapse={() => setOpen(false)} />}
    </div>
  );
}

// Collapsible reasoning block. `streaming` comes from the group part's
// auto-status: it holds the block open (bottom-pinned on the newest tokens)
// while the model thinks, collapses once the answer starts, and defers to the
// first manual toggle permanently afterwards.
function ThoughtCard({
  streaming,
  children,
}: {
  streaming: boolean;
  children: ReactNode;
}) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [touched, setTouched] = useState(false);
  const boxRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (touched) return;
    setOpen(streaming);
  }, [streaming, touched]);

  // Bottom-pinned live preview while streaming.
  useEffect(() => {
    if (streaming && open) {
      const el = boxRef.current;
      if (el) el.scrollTop = el.scrollHeight;
    }
  });

  return (
    <div className="my-2 overflow-hidden rounded-xl bg-hover">
      <button
        type="button"
        onClick={() => {
          setTouched(true);
          setOpen((o) => !o);
        }}
        className="flex w-full items-center gap-1.5 px-3 py-2 text-left"
      >
        <Brain
          className={`size-3.5 shrink-0 ${streaming ? "animate-pulse text-dim" : "text-faint"}`}
        />
        <span className="text-xs font-medium text-dim">
          {streaming ? t("chat.thinking") : t("chat.thought")}
        </span>
        <ChevronDown
          className={`ml-auto size-3.5 shrink-0 text-faint transition-transform duration-200 ${
            open ? "" : "-rotate-90"
          }`}
        />
      </button>
      {open && (
        <>
          <div
            ref={boxRef}
            className="max-h-52 overflow-y-auto px-3 pb-2.5 text-sm leading-relaxed text-faint"
          >
            {children}
          </div>
          <CollapseFooter
            onCollapse={() => {
              setTouched(true);
              setOpen(false);
            }}
          />
        </>
      )}
    </div>
  );
}

// Harness task lifecycle notices arrive as user-role XML blocks; they are
// system plumbing, not user speech — rendered as a centered system chip.
const TASK_NOTIFICATION = /^<task-notification>[\s\S]*<\/task-notification>$/;

function parseTaskNotification(
  text: string,
): { status: string; summary: string } | null {
  const t = text.trim();
  if (!TASK_NOTIFICATION.test(t)) return null;
  const status = /<status>\s*([^<]*?)\s*<\/status>/.exec(t)?.[1] ?? "";
  const summary = /<summary>\s*([^<]*?)\s*<\/summary>/.exec(t)?.[1] ?? "";
  return { status, summary };
}

// memo: during replay every store write re-renders the list; unchanged
// messages skip re-parsing their markdown. Store-driven updates (streaming
// into the last message) still propagate via MessagePrimitive's own
// subscriptions.
const UserMessage = memo(function UserMessage({
  collapsed,
  notice,
  images,
  editMid,
  turnSummary,
  cursorId,
}: {
  collapsed?: boolean;
  notice?: { status: string; summary: string };
  /** Attachment echo data URLs (resolved per store write in ChatView). */
  images?: string[];
  /** Rewind handle when this is the latest user message on a rewind-capable
   *  bridge — presence arms the edit-resend action (requirements 0.1). */
  editMid?: string;
  /** The turn this message started changed files (V2 turn summary), with
   *  the handle its change-detail sheet needs. */
  turnSummary?: {
    additions?: number;
    deletions?: number;
    files?: number;
    turnRef: { rowId: number; entityId: string };
  };
  /** The fork cursor announced after this message: arms "fork from here". */
  cursorId?: string;
}) {
  const { t } = useTranslation();
  const notify = useAppStore((s) => s.notify);
  const setComposerPrefill = useAppStore((s) => s.setComposerPrefill);
  const onEditMessage = useAppStore((s) => s.editUserMessage);
  const activeSessionId = useAppStore((s) => s.activeSessionId);
  const openChangeDetail = useAppStore((s) => s.openChangeDetail);
  const forkFrom = useAppStore((s) => s.forkFrom);
  // The fork cursor is announced per message, but whether forking is offered
  // is the bridge's to say (server ADR-0040): an engine without it shows no
  // entry even where a cursor landed.
  const canFork = useActiveSessionOp("fork");
  const [zoom, setZoom] = useState<number | null>(null);
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState("");
  const [actions, setActions] = useState(false);
  const [handoffOpen, setHandoffOpen] = useState(false);
  // An image-only prompt has no text for the copy action to write — hide the
  // dead button (desktop parity: workbench.rs gates the same way).
  const hasText = useAuiState((s) =>
    s.message.parts.some((p) => p.type === "text" && p.text.trim() !== ""),
  );
  // Full text for the quote/edit actions (source of truth: the parts).
  const text = useAuiState((s) =>
    s.message.parts
      .filter((p) => p.type === "text")
      .map((p) => (p as { text: string }).text)
      .join("\n"),
  );

  // Copy: from the trailing button, or from the long-press sheet. The bubble
  // is plain text, so the parts are the source (assistant-side copying uses
  // ActionBarPrimitive on markdown source).
  const copyText = (value: string) => {
    if (!value.trim()) return;
    void navigator.clipboard
      .writeText(value)
      .then(() => notify(t("chat.copied")))
      .catch(() => notify(t("chat.copyFailed")));
  };
  // Long-press opens the bubble's actions — mobile's context menu, the same
  // gesture as the session rows. Forking needs the cursor the bridge
  // announced after this message; without one the sheet is copy-only.
  const press = useLongPress(
    hasText
      ? () => {
          haptic();
          setActions(true);
        }
      : undefined,
  );
  if (notice) {
    return (
      <MessagePrimitive.Root className="flex min-w-0 justify-center">
        <div className="flex max-w-full min-w-0 items-center gap-1.5 rounded-full border border-hairline bg-surface px-3 py-1 text-2xs text-faint">
          <Bell className="size-3 shrink-0" />
          <span className="truncate">
            {notice.summary || t("chat.taskNotice")}
          </span>
          {notice.status && (
            <span className="shrink-0 uppercase tracking-wide">
              · {notice.status}
            </span>
          )}
        </div>
      </MessagePrimitive.Root>
    );
  }
  if (collapsed) {
    // Replay-only flag: harness-injected context handoffs render as a
    // one-line summary behind an expand control, not a wall of user text.
    return (
      <MessagePrimitive.Root className="flex min-w-0 justify-end">
        <div className="max-w-[85%] min-w-0 overflow-hidden rounded-[22px] rounded-br-md bg-raised text-sm text-dim">
          <button
            type="button"
            onClick={() => setHandoffOpen((o) => !o)}
            className="flex w-full cursor-pointer select-none items-center gap-1 px-4 py-2.5 text-left text-xs text-faint"
          >
            <ChevronDown
              className={`size-3.5 shrink-0 transition-transform duration-200 ${
                handoffOpen ? "rotate-180" : ""
              }`}
            />
            {t("chat.contextHandoff")}
          </button>
          {handoffOpen && (
            <>
              <div className="max-h-64 overflow-y-auto whitespace-pre-wrap border-t border-hairline px-4 py-2 leading-relaxed">
                <MessagePrimitive.Parts>
                  {({ part }) => (part.type === "text" ? <>{part.text}</> : null)}
                </MessagePrimitive.Parts>
              </div>
              <CollapseFooter onCollapse={() => setHandoffOpen(false)} />
            </>
          )}
        </div>
      </MessagePrimitive.Root>
    );
  }
  return (
    <MessagePrimitive.Root className="flex min-w-0 animate-msg-in flex-col items-end">
      <div
        {...press}
        className="max-w-[85%] min-w-0 break-words whitespace-pre-wrap rounded-[22px] rounded-br-md bg-raised px-4 py-2.5 text-sm text-ink select-none"
      >
        <MessagePrimitive.Parts>
          {({ part }) => (part.type === "text" ? <>{part.text}</> : null)}
        </MessagePrimitive.Parts>
        {images && images.length > 0 && (
          <div
            className={`mt-1.5 grid gap-1 ${images.length > 1 ? "grid-cols-2" : ""}`}
          >
            {images.map((src, i) => (
              <button
                key={i}
                onClick={() => setZoom(i)}
                className="overflow-hidden rounded-xl active:opacity-80"
              >
                <img
                  src={src}
                  alt=""
                  loading="lazy"
                  className={
                    images.length > 1
                      ? "h-28 w-full object-cover"
                      : "max-h-64 max-w-full object-contain"
                  }
                />
              </button>
            ))}
          </div>
        )}
      </div>
      {/* Same trailing copy action as the assistant side — the bubble is
          select-none, so the button (plus long-press) is the only copy path.
          Quote re-enters the text as an editable draft (requirements 0.1);
          Edit (rewind-capable bridges only, latest user message only)
          rewrites it in place through session/edit_user_message. */}
      {hasText && (
        <ActionBarPrimitive.Root className="mt-0.5 flex justify-end gap-0.5">
          <ActionBarPrimitive.Copy
            aria-label={t("chat.copy")}
            className="flex size-7 items-center justify-center rounded-full text-faint hover:bg-hover active:bg-active group"
          >
            <Copy className="size-3 group-data-[copied]:hidden" />
            <Check className="hidden size-3 text-success group-data-[copied]:block" />
          </ActionBarPrimitive.Copy>
          <button
            onClick={() => {
              haptic();
              setComposerPrefill(text);
            }}
            aria-label={t("chat.quote")}
            className="flex size-7 items-center justify-center rounded-full text-faint hover:bg-hover active:bg-active"
          >
            <Quote className="size-3" />
          </button>
          {editMid && (
            <button
              onClick={() => {
                haptic();
                setDraft(text);
                setEditing(true);
              }}
              aria-label={t("chat.editMessage")}
              className="flex size-7 items-center justify-center rounded-full text-faint hover:bg-hover active:bg-active"
            >
              <Pencil className="size-3" />
            </button>
          )}
        </ActionBarPrimitive.Root>
      )}
      {/* The turn this message started changed files (V2 turn summary): the
          chip opens the change-detail sheet, with the file rewind from there. */}
      {turnSummary && activeSessionId && (
        <button
          type="button"
          onClick={() => {
            haptic();
            openChangeDetail(activeSessionId, turnSummary.turnRef);
          }}
          className="mt-1 flex items-center gap-1.5 self-end rounded-full border border-hairline bg-surface px-2.5 py-1 text-2xs text-dim active:bg-active"
        >
          <FileDiff className="size-3 text-info" />
          {t("chat.changedFiles", { n: turnSummary.files ?? 0 })}
          {Boolean(turnSummary.additions) && (
            <span className="font-medium text-success">+{turnSummary.additions}</span>
          )}
          {Boolean(turnSummary.deletions) && (
            <span className="font-medium text-danger">−{turnSummary.deletions}</span>
          )}
        </button>
      )}
      {actions && (
        <Sheet open blocking onClose={() => setActions(false)}>
          <div className="flex flex-col gap-2 pb-1 pt-3">
            <button
              onClick={() => {
                copyText(text);
                setActions(false);
              }}
              className="rounded-xl bg-ink px-4 py-3 text-sm font-semibold text-canvas active:brightness-90"
            >
              {t("chat.copy")}
            </button>
            {cursorId && activeSessionId && canFork && (
              <button
                onClick={() => {
                  haptic();
                  setActions(false);
                  void forkFrom(activeSessionId, cursorId);
                }}
                className="flex items-center justify-center gap-2 rounded-xl bg-raised px-4 py-3 text-sm font-medium text-ink ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active"
              >
                <GitBranch className="size-4 text-faint" />
                {t("chat.forkHere")}
              </button>
            )}
            <button
              onClick={() => setActions(false)}
              className="rounded-xl bg-raised px-4 py-3 text-sm font-medium text-ink ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active"
            >
              {t("common.cancel")}
            </button>
          </div>
        </Sheet>
      )}
      {zoom != null && images && (
        <Lightbox
          open
          index={zoom}
          close={() => setZoom(null)}
          slides={images.map((src) => ({ src }))}
          plugins={[Zoom]}
          zoom={{ maxZoomPixelRatio: 5 }}
        />
      )}
      {editing && editMid && (
        <Sheet
          open
          blocking
          onClose={() => setEditing(false)}
          className="flex max-h-[75vh] w-full flex-col overflow-hidden"
        >
          <div className="-mx-4 min-h-0 flex-1 overflow-y-auto px-4">
            <h2 className="text-sm font-semibold text-ink">
              {t("chat.editMessageTitle")}
            </h2>
            <textarea
              value={draft}
              onChange={(e) => setDraft(e.target.value)}
              rows={6}
              autoFocus
              className="mt-2 w-full resize-none rounded-xl bg-raised px-3 py-2.5 text-sm text-ink ring-1 ring-inset ring-hairline focus:outline-none"
            />
          </div>
          <div className="pb-1 pt-3">
            <button
              onClick={() => {
                const text = draft.trim();
                if (!text) return;
                haptic();
                setEditing(false);
                void onEditMessage(editMid, text);
              }}
              disabled={!draft.trim()}
              className="w-full rounded-xl bg-ink px-4 py-3 text-sm font-semibold text-canvas active:brightness-90 disabled:opacity-50"
            >
              {t("chat.resend")}
            </button>
            <button
              onClick={() => setEditing(false)}
              className="mt-2 w-full rounded-xl bg-raised px-4 py-3 text-sm font-medium text-ink ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active"
            >
              {t("common.cancel")}
            </button>
          </div>
        </Sheet>
      )}
    </MessagePrimitive.Root>
  );
});

// A context compaction in the transcript (V2 `compaction_update`): a spinner
// row while it runs, a divider once it ended. Only a replayed compaction
// carries its summary — the live completion reports the outcome alone.
function CompactionRow({
  status,
  summary,
  error,
}: {
  status: string;
  summary?: string;
  error?: string;
}) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  if (status === "in_progress") {
    return (
      <div className="flex items-center justify-center gap-2 py-1.5 text-xs text-faint">
        <Spinner className="size-3.5" />
        {t("chat.compacting")}
      </div>
    );
  }
  const label =
    status === "failed"
      ? t("chat.compactionFailed")
      : status === "cancelled"
        ? t("chat.compactionCancelled")
        : t("chat.compacted");
  const hasSummary = status === "completed" && Boolean(summary);
  return (
    <div className="flex flex-col items-center gap-1 py-1 text-xs text-faint">
      <div className="flex w-full items-center gap-3">
        <span className="h-px flex-1 bg-hairline" />
        {hasSummary ? (
          <button
            type="button"
            onClick={() => setOpen((o) => !o)}
            className="flex cursor-pointer select-none items-center gap-1"
          >
            <ChevronDown
              className={`size-3 shrink-0 transition-transform duration-200 ${
                open ? "rotate-180" : ""
              }`}
            />
            {label}
          </button>
        ) : (
          <span className={status === "failed" ? "text-warning" : undefined}>{label}</span>
        )}
        <span className="h-px flex-1 bg-hairline" />
      </div>
      {hasSummary && open && (
        <div className="mt-1 w-full max-w-[85%] overflow-hidden rounded-xl bg-raised text-left text-dim">
          <div className="max-h-64 overflow-y-auto whitespace-pre-wrap px-3 py-2">
            {summary}
          </div>
          <CollapseFooter onCollapse={() => setOpen(false)} />
        </div>
      )}
      {status === "failed" && error && <span className="text-warning">{error}</span>}
    </div>
  );
}

// Assistant replies render full-width without a bubble — markdown (code,
// lists) reads far better unconfined; only the user side gets a bubble.
// A trailing copy action (library primitive, ADR 0004) copies the message's
// markdown source.
const AssistantMessage = memo(function AssistantMessage({
  onRegenerate,
}: {
  /** Set only on the latest assistant message of a rewind-capable session:
   *  re-runs the turn through session/retry_turn (requirements 0.1). */
  onRegenerate?: () => void;
}) {
  const { t } = useTranslation();
  // The trailing copy writes the message's TEXT blocks only (thoughts and
  // tool cards stay out). A tool-calls-only message — the fresh card message
  // mid-turn — has nothing to copy, and the button would sit under collapsed
  // cards copying ""; hide it (desktop parity: workbench.rs gates the same
  // way). The cards carry their own copy actions once expanded.
  const hasText = useAuiState((s) =>
    s.message.parts.some((p) => p.type === "text" && p.text.trim() !== ""),
  );
  return (
    <MessagePrimitive.Root className="min-w-0 animate-msg-in">
      <div className="w-full text-base leading-relaxed text-ink">
        <MessagePrimitive.GroupedParts
          groupBy={groupPartByType({
            reasoning: ["group-reasoning"],
            // Adjacent tool calls with no text between them read as one unit
            // of agent work: collapse the run into a single summary card.
            // Text parts are ungrouped, so they end the run naturally.
            "tool-call": ["group-tools"],
          })}
        >
          {({ part, children }) => {
            switch (part.type) {
              case "group-reasoning":
                return (
                  <ThoughtCard streaming={part.status.type === "running"}>
                    {children}
                  </ThoughtCard>
                );
              case "group-tools":
                // A single call renders bare — its own ToolCard already is
                // the summary, and a one-item wrapper would be pure chrome.
                return part.indices.length > 1 ? (
                  <ToolRunCard indices={part.indices}>{children}</ToolRunCard>
                ) : (
                  <>{children}</>
                );
              case "reasoning":
                return part.text ? (
                  <p className="whitespace-pre-wrap">{part.text}</p>
                ) : null;
              case "text": {
                // A compaction row rides a text part (see convertMessage).
                const compaction = (
                  part as { _meta?: { compaction?: { status: string; summary?: string; error?: string } } }
                )._meta?.compaction;
                if (compaction) {
                  return (
                    <CompactionRow
                      status={compaction.status}
                      summary={compaction.summary}
                      error={compaction.error}
                    />
                  );
                }
                return part.text ? <MarkdownText text={part.text} /> : null;
              }
              case "tool-call":
                return <ToolCard part={part} />;
              case "indicator":
                return <Spinner className="my-1 size-4" />;
              default:
                return null;
            }
          }}
        </MessagePrimitive.GroupedParts>
      </div>
      {hasText && (
        <ActionBarPrimitive.Root className="mt-0.5 flex justify-end gap-0.5">
          <ActionBarPrimitive.Copy
            aria-label={t("chat.copy")}
            className="flex size-7 items-center justify-center rounded-full text-faint hover:bg-hover active:bg-active group"
          >
            <Copy className="size-3 group-data-[copied]:hidden" />
            <Check className="hidden size-3 text-success group-data-[copied]:block" />
          </ActionBarPrimitive.Copy>
          {onRegenerate && (
            <button
              onClick={() => {
                haptic();
                onRegenerate();
              }}
              aria-label={t("chat.regenerate")}
              className="flex size-7 items-center justify-center rounded-full text-faint hover:bg-hover active:bg-active"
            >
              <RotateCcw className="size-3" />
            </button>
          )}
        </ActionBarPrimitive.Root>
      )}
    </MessagePrimitive.Root>
  );
});

// Whitespace class for composer word scanning (slash-completion tokens).
const WS = /\s/;

// @-mention directory listings (requirements 0.7): cached per instance+dir
// for the composer's lifetime — workspace files change slowly enough that a
// per-keystroke fs/list round-trip would be pure noise. Bounded LRU like
// FileBrowser's listing cache, but instance-keyed here because the composer
// outlives single browser mounts.
const MENTION_CACHE_LIMIT = 16;
const mentionListingCache = new Map<string, FsEntry[]>();

function cacheMentionListing(key: string, entries: FsEntry[]): void {
  mentionListingCache.delete(key);
  mentionListingCache.set(key, entries);
  while (mentionListingCache.size > MENTION_CACHE_LIMIT) {
    const oldest = mentionListingCache.keys().next().value;
    if (oldest === undefined) break;
    mentionListingCache.delete(oldest);
  }
}

// (In-session mode/model pills + one-tap compact were removed 2026-11-19,
// user feedback: the extra always-visible row above the composer broke the
// input area's layout. Mode/model live in the side panel's config rows;
// compact is the /compact slash command.)


// Touch devices have a software keyboard with no Shift key, so Enter is the
// only way to add a line: there it inserts a newline and the Send button is
// the sole submit path; pointer-fine devices keep Enter-to-send.
const COARSE_POINTER =
  typeof window !== "undefined" &&
  typeof window.matchMedia === "function" &&
  window.matchMedia("(pointer: coarse)").matches;

// Composer input row + the "/" completion menu. The command list comes from
// the bridge's available_commands_update; the query is the word under the
// caret, and every command matches at any caret position (a mid-draft
// completion inserts text — only a slash at the very start of the draft is
// executed as a command by the harness). Enter/Tab complete (caret lands
// after the inserted command), arrows navigate, Escape dismisses until the
// query changes. Keydown is intercepted in the CAPTURE phase on the form so
// it beats ComposerPrimitive.Input's Enter-send.
function Composer() {
  const { t } = useTranslation();
  const commands = useAppStore((s) => s.availableCommands);
  const isRunning = useAppStore((s) => s.isRunning);
  const activeSessionId = useAppStore((s) => s.activeSessionId);
  const sendPrompt = useAppStore((s) => s.sendPrompt);
  const forceSendPending = useAppStore((s) => s.forceSendPending);
  const notify = useAppStore((s) => s.notify);
  const fsCapable = useAppStore((s) => s.fsCapable);
  const fsList = useAppStore((s) => s.fsList);
  const instanceId = useAppStore((s) => s.instanceId);
  // What is waiting to be sent — the outbox plus upstream's queue: an
  // empty-composer Enter with anything queued send-nows the first of it.
  const pendingCount = useAppStore((s) => {
    if (!s.activeSessionId) return 0;
    return (
      (s.pendingPrompts[s.activeSessionId]?.length ?? 0) +
      (s.serverQueues[s.activeSessionId]?.queue.items.length ?? 0)
    );
  });
  // Queue edit mode (ADR-0011 R6): the composer rewrites a queued item in
  // place — upstream's composer edit mode. The item is frozen in the queue
  // meanwhile; a send goes to the edit, not to a new prompt.
  const queueEditing = useAppStore((s) => s.queueEditing);
  const cancelQueueEdit = useAppStore((s) => s.cancelQueueEdit);
  const queueView = useAppStore((s) =>
    s.activeSessionId != null ? s.serverQueues[s.activeSessionId] : undefined,
  );
  const editOn =
    queueEditing != null &&
    queueEditing.sessionId === activeSessionId &&
    queueEditing.phase !== "locking";
  const editTarget =
    editOn && queueView
      ? queueView.queue.items.find((i) => i.queueItemId === queueEditing.queueItemId)
      : undefined;
  const { value, setText } = unstable_useComposerInput();
  const [highlight, setHighlight] = useState(0);
  const [dismissedToken, setDismissedToken] = useState<string | null>(null);
  // Caret offset in the textarea; decides which word the "/" menu completes.
  const [caret, setCaret] = useState(0);
  const listRef = useRef<HTMLDivElement | null>(null);
  const inputRef = useRef<HTMLTextAreaElement | null>(null);
  // Self-tracked IME state. WebKit fires the IME-confirm key as
  // compositionend THEN keydown (isComposing=false — bugs.webkit.org
  // #165004), so neither our flag nor the native one is true when the
  // Enter keydown arrives; a short TIME window after compositionend is
  // the order-independent guard. Matching is not enough, though: the key
  // must be SWALLOWED (preventDefault + stopPropagation), because
  // ComposerPrimitive.Input's own Enter handler also believes the
  // isComposing=false lie and requestSubmit()s the message.
  const composingRef = useRef(false);
  const composeEndedAtRef = useRef(0);
  // Staged attachments (ADR 0007): compressed base64 + mime, rendered from
  // data URLs. Reset on send; ride the prompt (or the queue while running).
  const [images, setImages] = useState<AttachmentDraft[]>([]);
  const galleryRef = useRef<HTMLInputElement | null>(null);

  // Draft completion (V2 `_zcode/input_prediction`, ADR-0011 R7): every
  // change to the draft asks the store, which waits out the typing pause.
  const connState = useAppStore((s) => s.connState);
  const suggestions = useAppStore((s) => s.suggestions);
  const prediction = useAppStore((s) => s.prediction);
  const requestPrediction = useAppStore((s) => s.requestPrediction);
  useEffect(() => {
    if (!activeSessionId || editOn || connState !== "open") return;
    requestPrediction(value);
  }, [value, activeSessionId, editOn, connState, requestPrediction]);
  // The offer counts only for exactly the draft it continued.
  const ghost =
    prediction &&
    prediction.sessionId === activeSessionId &&
    prediction.draft === value &&
    value.length > 0 &&
    !editOn
      ? prediction
      : null;
  const ghostRef = useRef<HTMLDivElement | null>(null);
  const acceptGhost = () => {
    if (!ghost) return;
    haptic();
    setText(ghost.draft + ghost.text);
  };

  // The workflow "create via conversation" entry stages its prompt here
  // (server ADR-0029: prefill the draft, never auto-send). Consumed exactly
  // once — the clear must happen in the same commit, or a re-render would
  // re-apply the text over whatever the user typed in between.
  const composerPrefill = useAppStore((s) => s.composerPrefill);
  const clearComposerPrefill = useAppStore((s) => s.clearComposerPrefill);
  // The draft being typed is stashed on the way into a queue edit and
  // restored on the way out (the rewrite itself was cleared for sending, or
  // handed back as a new message). Declared above the prefill effect: both
  // fire in the same commit, and the stash must read the composer before
  // the item's text replaces it.
  const editWasOn = useRef(false);
  const editStash = useRef<{
    sessionId: string;
    text: string;
    images: AttachmentDraft[];
  } | null>(null);
  useEffect(() => {
    if (editOn === editWasOn.current) return;
    editWasOn.current = editOn;
    if (editOn) {
      editStash.current = { sessionId: activeSessionId ?? "", text: value, images };
      setImages([]);
    } else if (editStash.current) {
      // Never into another session's composer.
      if (editStash.current.sessionId === activeSessionId) {
        setText(editStash.current.text);
        setImages(editStash.current.images);
      }
      editStash.current = null;
    }
    // value/images are read at the transition only.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [editOn]);
  useEffect(() => {
    if (!composerPrefill) return;
    setText(composerPrefill.text);
    if (composerPrefill.images?.length) setImages(composerPrefill.images);
    clearComposerPrefill();
  }, [composerPrefill, setText, clearComposerPrefill]);

  // The whitespace-delimited word around the caret and its offset — the
  // completion query source. A caret resting exactly on a following word's
  // start edge counts as no word (nothing has been typed into it yet).
  let tokenStart = caret;
  while (tokenStart > 0 && !WS.test(value[tokenStart - 1]!)) tokenStart--;
  let tokenEnd = caret;
  while (tokenEnd < value.length && !WS.test(value[tokenEnd]!)) tokenEnd++;
  const token =
    tokenStart === caret && tokenEnd > caret
      ? ""
      : value.slice(tokenStart, tokenEnd);

  // ---- completion: "/" commands and "@" workspace files (0.7) ----

  const mentionKind = token.startsWith("@") && fsCapable;
  const mentionDir = mentionKind
    ? token.slice(1).split("/").slice(0, -1).join("/")
    : "";
  const mentionSeg = mentionKind
    ? (token.slice(1).split("/").pop() ?? "")
    : "";
  // Directory listing for the mention's current directory; fetched when the
  // DIR changes (segment filtering is client-side), served from cache.
  const [mentionEntries, setMentionEntries] = useState<FsEntry[] | null>(null);
  useEffect(() => {
    if (!mentionKind) {
      setMentionEntries(null);
      return;
    }
    let alive = true;
    const key = `${instanceId ?? "-"}:${mentionDir}`;
    const hit = mentionListingCache.get(key);
    if (hit) {
      setMentionEntries(hit);
      return;
    }
    setMentionEntries(null);
    void fsList(mentionDir).then((res) => {
      if (!alive) return;
      const entries = res
        ? res.entries.filter((e) => e.kind !== "symlink")
        : [];
      cacheMentionListing(key, entries);
      setMentionEntries(entries);
    });
    return () => {
      alive = false;
    };
  }, [mentionKind, mentionDir, fsList, instanceId]);

  const options = useMemo(() => {
    if (token.startsWith("/")) {
      // Skill commands ride a "$" visual-grouping prefix (e.g. "$tdd"); the
      // wire form is "/$name", but users naturally type "/td" — strip the
      // marker on BOTH sides so either spelling matches. Insertion keeps the
      // real name (the bridge passes "/$name" through verbatim).
      const strip = (s: string) => s.replace(/^\$/, "");
      const q = strip(token.slice(1).toLowerCase());
      return commands
        .filter((c) => strip(c.name.toLowerCase()).startsWith(q))
        .map((c) => ({
          key: c.name,
          insert: `/${c.name} `,
          name: `/${c.name}`,
          desc: `${c.description ?? ""}${c.input?.hint ? ` — ${c.input.hint}` : ""}`,
          dir: false,
        }));
    }
    if (mentionKind && mentionEntries) {
      const seg = mentionSeg.toLowerCase();
      return mentionEntries
        .filter(
          (e) => !e.name.startsWith(".") || seg.startsWith("."),
        )
        .filter((e) => e.name.toLowerCase().startsWith(seg))
        .sort((a, b) =>
          a.kind === b.kind ? 0 : a.kind === "dir" ? -1 : 1,
        )
        .slice(0, 20)
        .map((e) => ({
          key: `${e.kind}:${e.name}`,
          insert: `@${mentionDir ? `${mentionDir}/` : ""}${e.name}${e.kind === "dir" ? "/" : " "}`,
          name: e.name,
          desc: "",
          dir: e.kind === "dir",
        }));
    }
    return [];
  }, [token, commands, mentionKind, mentionEntries, mentionDir, mentionSeg]);

  // Not dismissed for this query — the caret-in-token part of the old gate is
  // inherent now that the token itself is derived from the caret position.
  const open = options.length > 0 && dismissedToken !== token;
  const idx = Math.min(highlight, options.length - 1);

  useEffect(() => {
    setHighlight(0);
  }, [token]);
  useEffect(() => {
    listRef.current
      ?.querySelector(`[data-idx="${idx}"]`)
      ?.scrollIntoView({ block: "nearest" });
  }, [idx, open]);

  const select = useCallback(
    (opt: { insert: string }) => {
      setText(
        value.slice(0, tokenStart) +
          opt.insert +
          value.slice(tokenStart + token.length).trimStart(),
      );
      setDismissedToken(opt.insert.trimEnd());
      // setText's value swap resets the caret to the draft's end; park it
      // right after the inserted completion instead. rAF runs after React
      // commits the new value but before paint.
      const pos = tokenStart + opt.insert.length;
      requestAnimationFrame(() => {
        const el = inputRef.current;
        if (el && pos <= el.value.length) {
          el.focus();
          el.setSelectionRange(pos, pos);
          setCaret(pos);
        }
      });
    },
    [setText, value, tokenStart, token],
  );

  const onKeyDownCapture = (e: React.KeyboardEvent) => {
    if (
      e.nativeEvent.isComposing ||
      composingRef.current ||
      Date.now() - composeEndedAtRef.current < 120
    ) {
      // Plain Enter is swallowed outright so the library's Enter-send never
      // sees it (see composingRef above). Shift+Enter and the composition's
      // own keys must keep flowing.
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        e.stopPropagation();
      }
      return;
    }
    // Tab accepts the draft completion on offer (a tap on it does the same).
    if (ghost && e.key === "Tab" && !e.shiftKey) {
      e.preventDefault();
      e.stopPropagation();
      acceptGhost();
      return;
    }
    if (!open) {
      if (e.key === "Enter" && !e.shiftKey) {
        if (COARSE_POINTER) {
          // Newline, not send (see COARSE_POINTER): splice "\n" in at the
          // caret, replacing any selection; the rAF caret park runs after
          // React commits the new value but before paint.
          e.preventDefault();
          e.stopPropagation();
          const el = inputRef.current;
          const start = el?.selectionStart ?? value.length;
          const end = el?.selectionEnd ?? start;
          setText(value.slice(0, start) + "\n" + value.slice(end));
          requestAnimationFrame(() => {
            const node = inputRef.current;
            if (node) {
              node.focus();
              node.setSelectionRange(start + 1, start + 1);
              setCaret(start + 1);
            }
          });
          return;
        }
        // Enter-to-send is intercepted in the capture phase (beats the
        // library's composer submit) so staged attachments ride along — the
        // library's submit path only sees text and would drop them. An
        // EMPTY composer with queued follow-ups force-sends the queue head
        // (interrupting the running turn) — the agent-client convention.
        if (!value.trim() && images.length === 0 && pendingCount > 0) {
          e.preventDefault();
          e.stopPropagation();
          forceSendPending();
        } else if (value.trim() || images.length > 0) {
          e.preventDefault();
          e.stopPropagation();
          const text = value.trim();
          setText("");
          setImages([]);
          void sendPrompt(text, images.length > 0 ? images : undefined);
        }
      }
      return;
    }
    if (e.key === "ArrowDown") {
      e.preventDefault();
      e.stopPropagation();
      setHighlight((h) => Math.min(h + 1, options.length - 1));
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      e.stopPropagation();
      setHighlight((h) => Math.max(h - 1, 0));
    } else if (e.key === "Tab" || (e.key === "Enter" && !e.shiftKey)) {
      e.preventDefault();
      e.stopPropagation();
      select(options[idx]);
    } else if (e.key === "Escape") {
      setDismissedToken(token);
    }
  };

  const addFiles = async (files: FileList | File[]) => {
    // A queued item is rewritten with text alone: its attachments stay as
    // they are (the queued path carries references this client cannot mint).
    if (editOn) {
      notify(t("chat.queueEditNoImages"));
      return;
    }
    const picked: AttachmentDraft[] = [];
    for (const f of Array.from(files)) {
      if (images.length + picked.length >= MAX_IMAGES) {
        notify(t("chat.attachLimit"));
        break;
      }
      if (!f.type.startsWith("image/")) continue;
      const res = await prepareImage(f);
      if (!res.ok) {
        notify(
          t(
            res.reason === "tooLarge"
              ? "chat.imageTooLarge"
              : "chat.attachFailed",
          ),
        );
        continue;
      }
      picked.push(res.image);
    }
    if (picked.length > 0) {
      setImages((prev) => [...prev, ...picked].slice(0, MAX_IMAGES));
    }
  };

  // Desktop-web convenience: pasted screenshots ride the same pipeline.
  const onPaste = (e: React.ClipboardEvent) => {
    const files = Array.from(e.clipboardData.files).filter((f) =>
      f.type.startsWith("image/"),
    );
    if (files.length > 0) {
      e.preventDefault();
      void addFiles(files);
    }
  };

  // Dropped files routed from the thread viewport (see Thread's onDrop):
  // images stage as attachments, text inserts at the caret.
  useEffect(() => {
    const onFiles = (e: Event) => {
      const files = (e as CustomEvent<{ files: File[] }>).detail?.files;
      if (files?.length) void addFiles(files);
    };
    const onText = (e: Event) => {
      const text = (e as CustomEvent<{ text: string }>).detail?.text;
      if (!text) return;
      const el = inputRef.current;
      const pos = el?.selectionStart ?? value.length;
      setText(value.slice(0, pos) + text + value.slice(pos));
      const p = pos + text.length;
      requestAnimationFrame(() => {
        const node = inputRef.current;
        if (node) {
          node.focus();
          node.setSelectionRange(p, p);
          setCaret(p);
        }
      });
    };
    window.addEventListener("chat:files-dropped", onFiles);
    window.addEventListener("chat:text-dropped", onText);
    return () => {
      window.removeEventListener("chat:files-dropped", onFiles);
      window.removeEventListener("chat:text-dropped", onText);
    };
  }, [addFiles, setText, value]);

  return (
    <ThreadPrimitive.ViewportFooter className="sticky bottom-0 bg-canvas pb-[max(var(--safe-bottom),0.5rem)] pt-2">
      {open && (
        <div
          ref={listRef}
          role="listbox"
          className="mb-2 max-h-56 overflow-y-auto rounded-2xl bg-surface py-1 shadow-2xl ring-1 ring-hairline"
        >
          {options.map((o, i) => (
            <button
              key={o.key}
              data-idx={i}
              role="option"
              aria-selected={i === idx}
              // Keep the software keyboard open: focus stays in the textarea.
              onPointerDown={(e) => e.preventDefault()}
              onClick={() => select(o)}
              className={`flex w-full items-center gap-2 px-3 py-2 text-left ${
                i === idx ? "bg-hover" : "hover:bg-hover active:bg-active"
              }`}
            >
              {o.dir ? (
                <Folder className="size-3.5 shrink-0 text-info" />
              ) : token.startsWith("@") ? (
                <FileText className="size-3.5 shrink-0 text-faint" />
              ) : null}
              <span className="min-w-0 shrink-0 truncate font-mono text-sm text-dim">
                {o.name}
              </span>
              {o.desc && (
                <span className="min-w-0 truncate text-xs text-faint">
                  {o.desc}
                </span>
              )}
            </button>
          ))}
        </div>
      )}
      {images.length > 0 && (
        <div className="mb-2 flex gap-2 overflow-x-auto">
          {images.map((img, i) => (
            <div key={i} className="relative shrink-0">
              <img
                src={attachmentDataUrl(img)}
                alt=""
                className="size-16 rounded-xl object-cover ring-1 ring-hairline"
              />
              <button
                onClick={() =>
                  setImages((prev) => prev.filter((_, j) => j !== i))
                }
                aria-label={t("chat.remove")}
                className="absolute -right-1.5 -top-1.5 flex size-5 items-center justify-center rounded-full bg-white text-black shadow"
              >
                <X className="size-3" />
              </button>
            </div>
          ))}
        </div>
      )}
      {/* The edit strip (upstream's composer edit mode): the send below
          rewrites the frozen queue item; Cancel hands it back unfrozen and
          restores the draft that was being typed. */}
      {editOn && (
        <div className="mb-2 flex items-center gap-2 rounded-2xl bg-raised px-3 py-2 ring-1 ring-inset ring-hairline">
          <Pencil className="size-3.5 shrink-0 text-faint" />
          <span className="min-w-0 flex-1 text-xs text-dim">
            {editTarget ? t("chat.queueEditingQueued") : t("chat.queueEditTargetGone")}
          </span>
          <button
            type="button"
            onClick={() => {
              haptic();
              cancelQueueEdit();
            }}
            className="shrink-0 text-xs font-medium text-dim active:text-ink"
          >
            {t("common.cancel")}
          </button>
        </div>
      )}
      {/* Next-input suggestions (V2 `prompt_suggestions_update`): offered
          for an idle session with an empty composer; a tap sends one. */}
      {suggestions &&
        suggestions.sessionId === activeSessionId &&
        !isRunning &&
        !editOn &&
        value.trim() === "" &&
        images.length === 0 && (
          <div className="mb-2 flex gap-1.5 overflow-x-auto pb-0.5 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden">
            {suggestions.texts.map((text) => (
              <button
                key={text}
                type="button"
                onClick={() => {
                  haptic();
                  void sendPrompt(text);
                }}
                className="max-w-[75vw] shrink-0 truncate rounded-full border border-hairline bg-surface px-3 py-1.5 text-xs text-dim active:bg-active"
              >
                {text}
              </button>
            ))}
          </div>
        )}
      <ComposerPrimitive.Root
        onKeyDownCapture={onKeyDownCapture}
        className="flex items-end gap-1.5 rounded-[26px] bg-raised p-1.5 pl-4 ring-1 ring-inset ring-hairline"
      >
        <input
          ref={galleryRef}
          type="file"
          accept="image/*"
          multiple
          className="hidden"
          onChange={(e) => {
            void addFiles(e.target.files ?? []);
            e.target.value = "";
          }}
        />
        {/* type="button" — inside the composer <form>, an untyped button
            defaults to submit and would fire the draft off on tap. */}
        {!editOn && (
          <button
            type="button"
            onClick={() => galleryRef.current?.click()}
            aria-label={t("chat.attach")}
            className="flex size-9 shrink-0 items-center justify-center rounded-full text-dim hover:bg-hover active:bg-active"
          >
            <ImagePlus className="size-5" />
          </button>
        )}
        {/* leading-5 + py-2 = 36px: the single-line input matches the size-9
            buttons exactly, so items-end aligns them instead of dropping
            them below the inherited-1.5 text line. */}
        <div className="relative min-w-0 flex-1">
          <ComposerPrimitive.Input
            ref={inputRef}
            rows={1}
            placeholder={t("chat.inputPlaceholder")}
            onPaste={onPaste}
            onCompositionStart={() => (composingRef.current = true)}
            onCompositionEnd={() => {
              composingRef.current = false;
              composeEndedAtRef.current = Date.now();
            }}
            // select covers caret moves (click, arrow keys); input covers
            // typing — Android WebView does not fire select per keystroke, and
            // a caret stuck at 0 strands the "/" menu at the draft's start
            // (the one position where 0 happens to be correct).
            onSelect={(e) => setCaret(e.currentTarget.selectionStart ?? 0)}
            onInput={(e) => setCaret(e.currentTarget.selectionStart ?? 0)}
            // The completion layer has no scrollbar of its own: it follows
            // the text once the draft outgrows the field.
            onScroll={(e) => {
              if (ghostRef.current) ghostRef.current.scrollTop = e.currentTarget.scrollTop;
            }}
            className="block w-full max-h-32 min-h-9 resize-none bg-transparent px-0.5 py-2 text-[15px] leading-5 text-ink placeholder:text-faint focus:outline-none"
          />
          {/* The draft completion (V2 input prediction) is laid out after an
              invisible copy of the draft, in the field's own box and
              typography, so it reads as grey text where the caret is. The
              field itself is untouched: its text, selection, caret and IME
              composition stay the platform's. Tap or Tab accepts. */}
          {ghost && (
            <div
              ref={ghostRef}
              aria-hidden
              className="pointer-events-none absolute inset-0 overflow-hidden px-0.5 py-2 text-[15px] leading-5"
            >
              <span className="invisible select-none whitespace-pre-wrap break-words">
                {ghost.draft}
              </span>
              <button
                type="button"
                tabIndex={-1}
                onMouseDown={(e) => e.preventDefault()}
                onClick={acceptGhost}
                className="pointer-events-auto cursor-pointer whitespace-pre-wrap break-words text-faint"
              >
                {ghost.text}
              </button>
            </div>
          )}
        </div>
        {/* While a turn runs the Send stays a Send: a draft queues as pending
            (sendPrompt routes it), never a dead button. Cancel stops the turn.
            Plain button on purpose — ComposerPrimitive.Send disables itself
            while the thread runs. */}
        {isRunning && (
          <ComposerPrimitive.Cancel
            aria-label={t("common.cancel")}
            className="flex size-9 shrink-0 items-center justify-center rounded-full bg-white text-black transition-transform active:scale-90"
          >
            <Square className="size-3 fill-current" />
          </ComposerPrimitive.Cancel>
        )}
        {(!isRunning || value.trim().length > 0 || images.length > 0) && (
          <button
            type="button"
            onClick={() => {
              const text = value.trim();
              if (!text && images.length === 0) return;
              haptic();
              setText("");
              setImages([]);
              void sendPrompt(text, images.length > 0 ? images : undefined);
            }}
            disabled={!value.trim() && images.length === 0}
            aria-label={t("chat.send")}
            className="flex size-9 shrink-0 items-center justify-center rounded-full bg-white text-black transition disabled:opacity-25 active:scale-90"
          >
            <ArrowUp className="size-4.5" strokeWidth={2.5} />
          </button>
        )}
      </ComposerPrimitive.Root>
    </ThreadPrimitive.ViewportFooter>
  );
}

// What is waiting to be sent. While connected the list is upstream's own
// queue (`_zcode/queue_changed`, ADR-0011 R6): each item a dimmed user bubble
// with its actions — send now, edit in place, move, delete — under a line for
// the queue's pause state. Below it the outbox: drafts this client could not
// hand over yet (offline, replaying, or images the queued path cannot carry)
// — they go out by themselves once it can, or right away via force-send
// (which interrupts the current turn). Last, the prompts on the wire behind
// a running turn: where the bridge places them is not known yet, so they
// offer nothing until their answer lands.

// A row's footer is ONE line, however narrow the screen: the status is what
// yields (it truncates), the buttons keep their size. "Send now" drops its
// label — the bolt alone says it, like the icon buttons beside it — while
// the row is too narrow for all of it: the label fits once the bubble's 85%
// cap less its padding holds the whole footer (24rem for a queue row's five
// buttons, 19rem for the outbox's two; English is the widest). The row is
// the query container, not the bubble: the bubble's width follows its own
// content, so a query on it would answer differently for a short message
// than for a long one.
const QUEUE_ROW = "@container flex min-w-0 justify-end opacity-60";
const QUEUE_FOOTER = "mt-1 flex items-center justify-end whitespace-nowrap text-2xs";

// A waiting draft as a dimmed bubble: its text, its attachments, and the
// footer the caller passes.
function DraftBubble({ draft, children }: { draft: PromptDraft; children: ReactNode }) {
  return (
    <div className="flex max-w-[85%] min-w-0 flex-col break-words whitespace-pre-wrap rounded-[22px] rounded-br-md bg-raised px-4 py-2.5 text-sm text-ink">
      {draft.text && <span>{draft.text}</span>}
      {draft.images.length > 0 && (
        <div className="mt-1 flex gap-1.5">
          {draft.images.map((img, j) => (
            <img
              key={j}
              src={attachmentDataUrl(img)}
              alt=""
              className="size-12 rounded-lg object-cover ring-1 ring-hairline"
            />
          ))}
        </div>
      )}
      {children}
    </div>
  );
}

function PendingPrompts() {
  const { t } = useTranslation();
  const activeSessionId = useAppStore((s) => s.activeSessionId);
  const pendingMap = useAppStore((s) => s.pendingPrompts);
  const sendingMap = useAppStore((s) => s.sendingPrompts);
  const forceSendPending = useAppStore((s) => s.forceSendPending);
  const discardPending = useAppStore((s) => s.discardPending);
  const editPending = useAppStore((s) => s.editPending);
  const loadingSession = useAppStore((s) => s.loadingSession);
  const connState = useAppStore((s) => s.connState);
  const view = useAppStore((s) =>
    s.activeSessionId != null ? s.serverQueues[s.activeSessionId] : undefined,
  );
  const lastRef = useRef<HTMLDivElement | null>(null);
  // Per-session (the server view and the outbox are both keyed by session,
  // and the outbox is persisted across switches/restarts) — show only the
  // active session's.
  const items = view?.queue.items ?? [];
  const pendingPrompts =
    (activeSessionId != null ? pendingMap[activeSessionId] : undefined) ?? [];
  const sendingPrompts =
    (activeSessionId != null ? sendingMap[activeSessionId] : undefined) ?? [];
  const count = items.length + pendingPrompts.length + sendingPrompts.length;

  useEffect(() => {
    lastRef.current?.scrollIntoView({ block: "end" });
  }, [count]);

  if (count === 0) return null;
  return (
    <>
      {view && !view.queue.autoDrain && items.length > 0 && <PausedQueueRow view={view} />}
      {items.map((item, i) => (
        <QueuedItem
          key={item.queueItemId}
          item={item}
          view={view!}
          index={i}
          count={items.length}
          lastRef={
            pendingPrompts.length === 0 &&
            sendingPrompts.length === 0 &&
            i === items.length - 1
              ? lastRef
              : undefined
          }
        />
      ))}
      {pendingPrompts.map((draft, i) => (
        <div
          key={i}
          ref={sendingPrompts.length === 0 && i === pendingPrompts.length - 1 ? lastRef : undefined}
          className={QUEUE_ROW}
        >
          <DraftBubble draft={draft}>
            <span className={`${QUEUE_FOOTER} gap-3`}>
              <span className="min-w-0 truncate text-faint">{t("chat.outboxWaiting")}</span>
              {/* No force-send while replaying (no turn to interrupt — the
                  outbox hands itself over once the attach lands) or while
                  disconnected (the post-reconnect flush owns it). */}
              {!loadingSession && connState === "open" && (
                <button
                  onClick={() => forceSendPending(i)}
                  aria-label={t("chat.sendNow")}
                  className="flex h-7 shrink-0 items-center gap-1 font-medium text-dim active:text-ink"
                >
                  <Zap className="size-3 shrink-0" />
                  <span className="hidden @[19rem]:inline">{t("chat.sendNow")}</span>
                </button>
              )}
              <button
                onClick={() => editPending(i)}
                aria-label={t("chat.editPending")}
                className="flex size-4 shrink-0 items-center justify-center text-faint"
              >
                <Pencil className="size-3" />
              </button>
              <button
                onClick={() => discardPending(i)}
                aria-label={t("chat.discard")}
                className="flex size-4 shrink-0 items-center justify-center text-faint"
              >
                <X className="size-3" />
              </button>
            </span>
          </DraftBubble>
        </div>
      ))}
      {sendingPrompts.map((sending, i) => (
        <div
          key={sending.id}
          ref={i === sendingPrompts.length - 1 ? lastRef : undefined}
          className={QUEUE_ROW}
        >
          <DraftBubble draft={sending.draft}>
            <span className={QUEUE_FOOTER}>
              <span className="min-w-0 truncate text-faint">{t("chat.queueSending")}</span>
            </span>
          </DraftBubble>
        </div>
      ))}
    </>
  );
}

// The queue is paused (a stop, a hand pause, or an error): nothing in it goes
// out by itself until the user resumes it.
function PausedQueueRow({ view }: { view: ServerQueueView }) {
  const { t } = useTranslation();
  const sessionId = useAppStore((s) => s.activeSessionId);
  const queueSetAutoDrain = useAppStore((s) => s.queueSetAutoDrain);
  const busy = useAppStore((s) =>
    sessionId ? s.queueBusy[queueBusyKey(sessionId, "_zcode/queue/setAutoDrain")] === true : false,
  );
  const reasonText = {
    stopped: t("chat.queuePausedStopped"),
    manual: t("chat.queuePausedManual"),
    error: t("chat.queuePausedError"),
  }[view.queue.pauseReason ?? "manual"];
  return (
    <div className="flex items-center gap-2 px-1 py-1 text-2xs text-faint">
      <Pause className="size-3 shrink-0" />
      <span className="min-w-0 flex-1">{reasonText}</span>
      <button
        onClick={() => {
          haptic();
          void queueSetAutoDrain(sessionId ?? "", true);
        }}
        disabled={busy || sessionId == null}
        className="flex h-6 shrink-0 items-center gap-1 font-medium text-dim active:text-ink disabled:opacity-30"
      >
        <Play className="size-3" />
        {t("chat.queueResume")}
      </button>
    </div>
  );
}

// One item of the server queue. The actions follow upstream's own rules: an
// item frozen for an editor offers only "release" (unless this composer is
// the editor), one on its way into a turn offers nothing, a queued /compact
// cannot be edited, and `availability` has the final say.
function QueuedItem({
  item,
  view,
  index,
  count,
  lastRef,
}: {
  item: ServerQueueItem;
  view: ServerQueueView;
  index: number;
  count: number;
  lastRef?: RefObject<HTMLDivElement | null>;
}) {
  const { t } = useTranslation();
  const sessionId = useAppStore((s) => s.activeSessionId);
  const busy = useAppStore((s) => s.queueBusy[item.queueItemId] === true);
  const editingHere = useAppStore((s) => s.queueEditing?.queueItemId === item.queueItemId);
  const queueSendNow = useAppStore((s) => s.queueSendNow);
  const queueReorder = useAppStore((s) => s.queueReorder);
  const queueDelete = useAppStore((s) => s.queueDelete);
  const startQueueEdit = useAppStore((s) => s.startQueueEdit);
  const queueReleaseEdit = useAppStore((s) => s.queueReleaseEdit);
  const atRest = isQueueItemAtRest(item);
  const lockedElsewhere = !!item.editLock && !editingHere;
  const attachments = Array.isArray(item.attachments) ? item.attachments.length : 0;
  const iconButton =
    "flex size-7 shrink-0 items-center justify-center rounded-full text-faint hover:bg-hover active:bg-active disabled:opacity-30";
  const run = (fn: () => void) => () => {
    haptic();
    fn();
  };
  const status = !view.queue.autoDrain
    ? t("chat.queuePausedShort")
    : atRest
      ? t("chat.queueWaiting")
      : t("chat.queueSending");
  const text = queueItemText(item, t("chat.queueCompactItem"));
  return (
    <div ref={lastRef} className={QUEUE_ROW}>
      <div className="flex max-w-[85%] min-w-0 flex-col break-words whitespace-pre-wrap rounded-[22px] rounded-br-md bg-raised px-4 py-2.5 text-sm text-ink">
        {text && <span>{text}</span>}
        {attachments > 0 && (
          <span className="mt-1 flex items-center gap-1 text-2xs text-faint">
            <Paperclip className="size-3" />
            {attachments}
          </span>
        )}
        <span className={`${QUEUE_FOOTER} gap-1`}>
          <span className="mr-auto min-w-0 truncate text-faint">
            {`#${index + 1} · ${status}`}
          </span>
          {busy ? (
            <Spinner className="mx-2 my-2 size-3 shrink-0 border" />
          ) : lockedElsewhere ? (
            <>
              <span className="min-w-0 truncate text-faint">
                {t("chat.queueLockedElsewhere")}
              </span>
              <button
                onClick={run(() => void queueReleaseEdit(sessionId ?? "", item.queueItemId))}
                className="flex h-7 shrink-0 items-center rounded-full px-1.5 font-medium text-dim active:text-ink"
              >
                {t("chat.queueUnlock")}
              </button>
            </>
          ) : editingHere ? (
            <span className="flex h-7 min-w-0 items-center gap-1 text-faint">
              <Pencil className="size-3 shrink-0" />
              <span className="truncate">{t("chat.queueEditingBelow")}</span>
            </span>
          ) : (
            <>
              {atRest && queueAllows(view, "sendQueuedNow") && (
                <button
                  onClick={run(() => void queueSendNow(sessionId ?? "", item.queueItemId))}
                  aria-label={t("chat.sendNow")}
                  className="flex h-7 shrink-0 items-center gap-1 rounded-full px-1.5 font-medium text-dim hover:bg-hover active:bg-active"
                >
                  <Zap className="size-3 shrink-0" />
                  <span className="hidden @[24rem]:inline">{t("chat.sendNow")}</span>
                </button>
              )}
              {isQueueItemEditable(item) && queueAllows(view, "queueEdit") && (
                <button
                  onClick={run(() => void startQueueEdit(sessionId ?? "", item.queueItemId))}
                  aria-label={t("chat.editQueued")}
                  title={t("chat.editQueued")}
                  className={iconButton}
                >
                  <Pencil className="size-3.5" />
                </button>
              )}
              <button
                onClick={run(() => void queueReorder(sessionId ?? "", item.queueItemId, -1))}
                disabled={!atRest || index === 0}
                aria-label={t("chat.queueMoveUp")}
                title={t("chat.queueMoveUp")}
                className={iconButton}
              >
                <ArrowUp className="size-3.5" />
              </button>
              <button
                onClick={run(() => void queueReorder(sessionId ?? "", item.queueItemId, 1))}
                disabled={!atRest || index === count - 1}
                aria-label={t("chat.queueMoveDown")}
                title={t("chat.queueMoveDown")}
                className={iconButton}
              >
                <ArrowDown className="size-3.5" />
              </button>
              <button
                onClick={run(() => void queueDelete(sessionId ?? "", item.queueItemId))}
                disabled={!atRest}
                aria-label={t("chat.discard")}
                title={t("chat.discard")}
                className={iconButton}
              >
                <X className="size-3.5" />
              </button>
            </>
          )}
        </span>
      </div>
    </div>
  );
}

// Distance from the scroll bottom within which the viewport counts as
// "at the bottom" for the jump button and unread reset.
const NEAR_BOTTOM_PX = 64;

// Text-ish files whose dropped CONTENT can be inlined (requirements 0.8):
// the browser hides full local paths, so the desktop's path-reference
// behavior is impossible — filename + body is the closest useful form.
const TEXT_FILE_RE =
  /\.(md|markdown|txt|json|jsonc|ya?ml|toml|ini|xml|html?|css|scss|less|jsx?|tsx?|mjs|cjs|py|rb|rs|go|java|kt|c|h|cpp|hpp|cs|swift|sh|bash|zsh|fish|sql|lua|pl|php|dart|gradle|properties|env|gitignore)$/i;
const DROP_TEXT_LIMIT = 65536;

// System chip marking a rewind boundary (ADR-0012): the edit-resend/retry cut
// the tail and the replacement streams in below it — without the marker the
// missing history reads like a glitch rather than an intentional rewind.
function RewindChip({ kind }: { kind: "edit" | "retry" }) {
  const { t } = useTranslation();
  return (
    <div className="mx-auto flex w-fit shrink-0 items-center gap-1.5 rounded-full bg-surface px-2.5 py-1 text-2xs text-faint ring-1 ring-hairline">
      <History className="size-3" />
      {kind === "edit" ? t("chat.rewoundResent") : t("chat.regenerated")}
    </div>
  );
}

function Thread({
  viewportRef,
  onScroll,
  hasMore,
  remaining,
  loadingEarlier,
  onExpand,
  collapsedIds,
  taskNotices,
  userImages,
}: {
  viewportRef: React.RefObject<HTMLDivElement | null>;
  onScroll: () => void;
  hasMore: boolean;
  remaining: number | null;
  loadingEarlier: boolean;
  onExpand: () => void;
  collapsedIds: ReadonlySet<string>;
  taskNotices: ReadonlyMap<string, { status: string; summary: string }>;
  userImages: ReadonlyMap<string, string[]>;
}) {
  const { t } = useTranslation();
  const activeSessionId = useAppStore((s) => s.activeSessionId);
  const loadingSession = useAppStore((s) => s.loadingSession);
  const messages = useAppStore((s) => s.messages);
  const rewindCapable = useAppStore((s) => s.rewindCapable);
  const rewindMark = useAppStore((s) => s.rewindMark);
  const retryTurn = useAppStore((s) => s.retryTurn);
  // The empty-session heading names the engine behind the active bridge.
  const engineLabel = useActiveEngineLabel();

  // Per user message: the turn's file changes with its query handle, and the
  // fork cursor announced after it (V2). Same stable-identity pattern as the
  // attachment map.
  const userTurns = useMemo(() => {
    const summaries = new Map<
      string,
      NonNullable<Parameters<typeof UserMessage>[0]["turnSummary"]>
    >();
    const cursors = new Map<string, string>();
    for (const m of messages) {
      if (m.role !== "user") continue;
      if (m.fileChanges && m.turnRef) summaries.set(m.id, { ...m.fileChanges, turnRef: m.turnRef });
      if (m.cursorId) cursors.set(m.id, m.cursorId);
    }
    return { summaries, cursors };
  }, [messages]);

  // Latest-role targets for the rewind actions (latest-only is the wire
  // contract — the buttons exist only there, so the UI never offers an
  // action the bridge would refuse). Regenerate falls back to the wire's
  // default-latest when the tail carries no mid (e.g. a local card message).
  let lastUserId: string | null = null;
  let lastUserMid: string | null = null;
  let lastAssistantId: string | null = null;
  let lastAssistantMid: string | null = null;
  for (const m of messages) {
    if (m.role === "user") {
      lastUserId = m.id;
      lastUserMid = m.mid ?? null;
    } else {
      lastAssistantId = m.id;
      lastAssistantMid = m.mid ?? null;
    }
  }
  const onRegenerate = useCallback(() => {
    void retryTurn(lastAssistantMid ?? undefined);
  }, [retryTurn, lastAssistantMid]);

  // ADR-0012 boundary chip: rides above the first message of the post-rewind
  // segment. Until the replacement turn flushes its first chunk the boundary
  // sits past the list end — then the chip renders after the messages.
  const boundaryId =
    rewindMark && rewindMark.at < messages.length
      ? messages[rewindMark.at]?.id ?? null
      : null;

  // Stick-to-bottom comes from the library hook (ADR 0004); only the
  // load-earlier anchoring stays hand-rolled below. The library's
  // isAtBottom signal only flips within 1px of the exact bottom — mobile
  // flings routinely rest a few px short, which would leave the jump
  // button stuck over the last message. Measure locally with a tolerant
  // threshold instead.
  const autoScrollRef = useThreadViewportAutoScroll({ autoScroll: true });
  const [atBottom, setAtBottom] = useState(true);
  const measure = useCallback(() => {
    const el = viewportRef.current;
    if (!el) return;
    const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
    setAtBottom(
      distance <= NEAR_BOTTOM_PX || el.scrollHeight <= el.clientHeight,
    );
  }, [viewportRef]);
  useEffect(() => {
    const el = viewportRef.current;
    if (!el) return;
    el.addEventListener("scroll", measure, { passive: true });
    return () => el.removeEventListener("scroll", measure);
  }, [viewportRef, measure]);
  // Session switches swap content without firing a scroll event —
  // re-measure a frame after the write so the library's own
  // bottom-restore (ResizeObserver, same frame) has landed first.
  useEffect(() => {
    const id = requestAnimationFrame(measure);
    return () => cancelAnimationFrame(id);
  }, [messages, measure]);

  // Unread count: messages appended while the viewport is away from the
  // bottom. Prepended history pages are not unread content.
  const [unread, setUnread] = useState(0);
  const lastLenRef = useRef(messages.length);
  useEffect(() => {
    const grew = messages.length - lastLenRef.current;
    lastLenRef.current = messages.length;
    if (atBottom) {
      setUnread(0);
      return;
    }
    if (grew > 0 && !loadingEarlier) setUnread((u) => u + grew);
  }, [messages, atBottom, loadingEarlier]);

  const composeRef = useCallback(
    (el: HTMLDivElement | null) => {
      viewportRef.current = el;
      autoScrollRef(el);
    },
    [viewportRef, autoScrollRef],
  );

  // Drag-and-drop (requirements 0.8): dropped files land anywhere on the
  // thread; images ride the attachment pipeline (same as paste), small text
  // files inline their content. The staged-images state lives in the
  // Composer, so the drop routes there as a DOM event (the zcode:download
  // pattern).
  const notify = useAppStore((s) => s.notify);
  const onDragOver = useCallback((e: React.DragEvent) => {
    if (e.dataTransfer.types.includes("Files")) e.preventDefault();
  }, []);
  const onDrop = useCallback(
    (e: React.DragEvent) => {
      e.preventDefault();
      const files = Array.from(e.dataTransfer.files);
      if (files.length === 0) return;
      const images = files.filter((f) => f.type.startsWith("image/"));
      if (images.length > 0) {
        window.dispatchEvent(
          new CustomEvent("chat:files-dropped", {
            detail: { files: images },
          }),
        );
      }
      for (const f of files) {
        if (f.type.startsWith("image/")) continue;
        const textLike =
          f.type.startsWith("text/") || TEXT_FILE_RE.test(f.name);
        if (textLike && f.size <= DROP_TEXT_LIMIT) {
          void f.text().then((text) => {
            window.dispatchEvent(
              new CustomEvent("chat:text-dropped", {
                detail: { text: `\`\`\`\n# ${f.name}\n${text}\n\`\`\`\n\n` },
              }),
            );
          });
        } else {
          notify(t("chat.dropUnsupported"));
        }
      }
    },
    [notify, t],
  );

  return (
    <ThreadPrimitive.Root className="relative flex h-full flex-col">
      <ThreadPrimitive.Viewport
        ref={composeRef}
        onScroll={onScroll}
        onDragOver={onDragOver}
        onDrop={onDrop}
        className="flex flex-1 flex-col gap-4 overflow-y-auto overflow-x-hidden px-3.5 py-4"
      >
        <AuiIf condition={(s) => s.thread.isEmpty}>
          <div className="mt-[22vh] flex flex-col items-center gap-3 text-center">
            <h1 className="text-2xl font-semibold tracking-tight text-ink">
              {engineLabel}
            </h1>
            <p className="max-w-64 text-sm text-faint">
              {loadingSession
                ? t("chat.loadingSession")
                : activeSessionId
                  ? t("chat.empty")
                  : t("chat.noSession")}
            </p>
            {loadingSession && <Spinner className="size-5" />}
          </div>
        </AuiIf>
        {hasMore && (
          <button
            onClick={onExpand}
            disabled={loadingEarlier}
            className="mx-auto shrink-0 rounded-full bg-surface px-3 py-1 text-xs text-dim ring-1 ring-hairline hover:bg-hover active:bg-active disabled:opacity-50"
          >
            {loadingEarlier
              ? t("chat.loadingEarlier")
              : remaining != null
                ? t("chat.loadEarlier", { n: remaining })
                : t("chat.loadEarlierGeneric")}
          </button>
        )}
        <ThreadPrimitive.Messages>
          {({ message }) => {
            const chip =
              rewindMark && boundaryId === message.id ? (
                <RewindChip kind={rewindMark.kind} />
              ) : null;
            return message.role === "user" ? (
              <>
                {chip}
                <UserMessage
                  key={message.id}
                  collapsed={collapsedIds.has(message.id)}
                  notice={taskNotices.get(message.id)}
                  images={userImages.get(message.id)}
                  turnSummary={userTurns.summaries.get(message.id)}
                  cursorId={userTurns.cursors.get(message.id)}
                  editMid={
                    rewindCapable &&
                    message.id === lastUserId &&
                    lastUserMid &&
                    !collapsedIds.has(message.id) &&
                    !taskNotices.has(message.id)
                      ? lastUserMid
                      : undefined
                  }
                />
              </>
            ) : (
              <>
                {chip}
                <AssistantMessage
                  key={message.id}
                  onRegenerate={
                    rewindCapable && message.id === lastAssistantId
                      ? onRegenerate
                      : undefined
                  }
                />
              </>
            );
          }}
        </ThreadPrimitive.Messages>
        {rewindMark && boundaryId === null && (
          <RewindChip kind={rewindMark.kind} />
        )}
        <PendingPrompts />
        <Composer />
      </ThreadPrimitive.Viewport>
      {!atBottom && messages.length > 0 && (
        <div className="pointer-events-none absolute inset-x-0 bottom-24 z-10 flex justify-end px-4">
          <div className="pointer-events-auto relative">
            <ThreadPrimitive.ScrollToBottom
              aria-label={t("chat.jumpToLatest")}
              className="flex size-9 items-center justify-center rounded-full bg-raised text-dim shadow-lg ring-1 ring-hairline transition-transform active:scale-90"
            >
              <ArrowDown className="size-4" />
            </ThreadPrimitive.ScrollToBottom>
            {unread > 0 && (
              <span className="absolute -right-1 -top-1 flex size-4 min-w-4 items-center justify-center rounded-full bg-info text-2xs font-semibold text-white">
                {unread > 99 ? "99+" : unread}
              </span>
            )}
          </div>
        </div>
      )}
    </ThreadPrimitive.Root>
  );
}

export function ChatView() {
  const messages = useAppStore((s) => s.messages);
  const isRunning = useAppStore((s) => s.isRunning);
  const sendPrompt = useAppStore((s) => s.sendPrompt);
  const cancelTurn = useAppStore((s) => s.cancelTurn);
  const hasMore = useAppStore((s) => s.hasMore);
  const totalMessages = useAppStore((s) => s.totalMessages);
  const loadingEarlier = useAppStore((s) => s.loadingEarlier);
  const loadEarlier = useAppStore((s) => s.loadEarlier);
  const activeSessionId = useAppStore((s) => s.activeSessionId);

  const remaining =
    totalMessages != null ? Math.max(0, totalMessages - messages.length) : null;
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const expandingRef = useRef(false);

  // Auto load-earlier must key off GENUINE user input only: programmatic
  // scrolls (the prepend anchor-restore, the entry content swap, the
  // stick-to-bottom hook) also fire scroll events, and level-triggering on
  // "scrollTop < threshold" re-armed on those — cascading 2+ page fetches
  // per touch and on every session re-entry (shouldAutoExpand, edge-fired).
  const lastInputRef = useRef(0);
  const wasAtTopRef = useRef(false);
  useEffect(() => {
    const el = viewportRef.current;
    if (!el) return;
    const mark = () => {
      lastInputRef.current = Date.now();
    };
    el.addEventListener("pointerdown", mark, { passive: true });
    el.addEventListener("wheel", mark, { passive: true });
    el.addEventListener("touchstart", mark, { passive: true });
    el.addEventListener("keydown", mark);
    return () => {
      el.removeEventListener("pointerdown", mark);
      el.removeEventListener("wheel", mark);
      el.removeEventListener("touchstart", mark);
      el.removeEventListener("keydown", mark);
    };
  }, []);
  // A new session repaints the viewport: forget the old session's input
  // stamps and top-zone state so the entry swap cannot arm the trigger.
  useEffect(() => {
    lastInputRef.current = 0;
    wasAtTopRef.current = false;
  }, [activeSessionId]);

  // Older history arrives as PREPENDED pages (session/load_earlier). Anchor
  // the viewport: sample until the content height actually grew (network +
  // assistant-ui's async mount both take frames), then restore the exact
  // visual position. (Live-stream stick-to-bottom is the library hook.)
  const expand = useCallback(() => {
    if (expandingRef.current) return;
    expandingRef.current = true;
    const el = viewportRef.current;
    const prevHeight = el ? el.scrollHeight : 0;
    const prevScrollTop = el ? el.scrollTop : 0;
    void loadEarlier().then((applied) => {
      expandingRef.current = false;
      if (!applied || !el) return;
      const deadline = performance.now() + 10000;
      const restore = () => {
        if (el.scrollHeight > prevHeight) {
          el.scrollTop = prevScrollTop + (el.scrollHeight - prevHeight);
          return;
        }
        if (performance.now() < deadline) requestAnimationFrame(restore);
      };
      requestAnimationFrame(restore);
    });
  }, [loadEarlier]);

  const onScroll = useCallback(() => {
    const el = viewportRef.current;
    if (!el) return;
    const atTop = el.scrollTop < AUTO_EXPAND_TOP_PX && el.scrollHeight > el.clientHeight;
    const fire = shouldAutoExpand({
      atTop,
      wasAtTop: wasAtTopRef.current,
      sinceInputMs: Date.now() - lastInputRef.current,
      expanding: expandingRef.current,
    });
    wasAtTopRef.current = atTop;
    if (fire) expand();
  }, [expand]);

  const onNew = useCallback(
    async (message: ThreadMessageLike | string) => {
      await sendPrompt(messageText(message));
    },
    [sendPrompt],
  );
  const onCancel = useCallback(async () => {
    cancelTurn();
  }, [cancelTurn]);

  // Collapsed (context-handoff) message ids, resolved once per store write so
  // the message components keep stable boolean props and stay memoized.
  const collapsedIds = useMemo(
    () => new Set(messages.filter((m) => m.collapsed).map((m) => m.id)),
    [messages],
  );

  // Task-notification ids parsed the same way — one pass per store write,
  // stable object identity keeps UserMessage memoization intact.
  const taskNotices = useMemo(() => {
    const map = new Map<string, { status: string; summary: string }>();
    for (const m of messages) {
      if (m.role !== "user") continue;
      const text = m.parts
        .map((p) => (p.type === "text" ? p.text : ""))
        .join("");
      const notice = parseTaskNotification(text);
      if (notice) map.set(m.id, notice);
    }
    return map;
  }, [messages]);

  // Attachment echo data URLs per user message — same stable-identity pattern.
  const userImages = useMemo(() => {
    const map = new Map<string, string[]>();
    for (const m of messages) {
      if (m.role !== "user") continue;
      const urls = m.parts
        .filter((p) => p.type === "image")
        .map((p) => (p as { image: string }).image);
      if (urls.length > 0) map.set(m.id, urls);
    }
    return map;
  }, [messages]);

  const runtime = useExternalStoreRuntime({
    messages,
    convertMessage,
    onNew,
    onCancel,
    isRunning,
  });

  return (
    <AssistantRuntimeProvider runtime={runtime}>
      <Thread
        viewportRef={viewportRef}
        onScroll={onScroll}
        hasMore={hasMore}
        remaining={remaining}
        loadingEarlier={loadingEarlier}
        onExpand={expand}
        collapsedIds={collapsedIds}
        taskNotices={taskNotices}
        userImages={userImages}
      />
      <ChangeDetailSheet />
    </AssistantRuntimeProvider>
  );
}
