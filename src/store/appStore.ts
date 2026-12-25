import { create } from "zustand";
import {
  AcpConnection,
  AcpRequestError,
  BridgeTooOldError,
} from "../lib/acp";
import { HubApiError, HubClient } from "../lib/hub";
import { instanceCapsOf } from "../lib/engines";
import { describeHubError, notConnectedMessage } from "../lib/errors";
import { closeTerminal as dropTerminalLink } from "../lib/terminalSession";
import { rememberLaunch } from "../lib/workflow-launches";
import {
  defaultServerName,
  loadFontSize,
  loadPending,
  loadPinnedSessions,
  loadServerBook,
  loadUpdateChannel,
  newServerId,
  saveFontSize,
  savePending,
  savePinnedSessions,
  saveServerBook,
  type FontSize,
} from "../lib/storage";
import {
  configSliceState,
  createConfigSlice,
  seedUpdateChannel,
  type ConfigSlice,
} from "./configSlice";
import {
  createEnginesSlice,
  enginesSliceState,
  type EnginesSlice,
} from "./enginesSlice";
import {
  applyBackgroundUpdate,
  BACKGROUND_KINDS,
  EMPTY_BACKGROUND,
  isTaskLive,
  taskItemId,
} from "./background";
import {
  isQueueItemAtRest,
  isQueueItemEditable,
  parseQueueView,
  queueAllows,
  queueBusyKey,
  reorderTarget,
  routingOf,
  sameQueueView,
} from "./serverQueue";
import {
  applyOne,
  appendTextPart,
  bridgeSupportsPageMarker,
  type CapturedUpdate,
  configOptionsFromWire,
  EARLIER_PAGE_LIMIT,
  findToolCallPart,
  foldCapturedUpdates,
  isEarlierPageMeta,
  isLocalMessageId,
  mergeTailReplay,
  newMessage,
  readReplayMeta,
  readResumeCommands,
  readResumeOptions,
  readSessionCache,
  removeSessionCache,
  REPLAY_TAIL_LIMIT,
  snapshotTailId,
  updateOnScreen,
  writeSessionCache,
  zcodeMid,
  type PlanEntry,
} from "./replay";
import {
  type AccountUsageStats,
  type AntigravityBucket,
  type AntigravityUsageStats,
  type AttachmentDraft,
  type BackgroundState,
  type BackgroundTask,
  type ChatMessage,
  type ChatPart,
  type ConfigOption,
  type ConnectionProfile,
  type ContextUsage,
  type CumulativeUsage,
  type FsListing,
  type GoUsageStats,
  type GoWindowEntry,
  type GlmUsageStats,
  type HubCreateInstanceResult,
  type HubInstance,
  type HubSessionInfo,
  type HubUpgradeResult,
  type InstanceCaps,
  type OcWindowEntry,
  type OllamaUsageStats,
  type PromptDraft,
  type QuotaMeter,
  type QuotaPool,
  type ServerQueueView,
  type QuotaItem,
  type SavedServer,
  type SendingPrompt,
  type SessionIntent,
  type SessionUpdate,
  type SlashCommand,
  type TokenUsage,
  type TurnStats,
  type ConversationRunSummary,
  type WorkflowHubGroup,
  type WorkflowRunRow,
  type WorkflowScope,
  type WorkflowTask,
  type AmendRunSettingsResponse,
  type WorkflowStartResponse,
} from "../lib/types";

/**
 * `unsupported`: this instance's bridge answered a pre-V2 handshake
 * (ADR-0011: the clients are V2-only). The backend ships first — old and new
 * clients alike — so a client newer than its bridge asks for the update
 * instead of retrying: no reconnect loop runs, the prompt owns recovery.
 */
export type ConnState =
  | "idle"
  | "connecting"
  | "open"
  | "reconnecting"
  | "unsupported";

export type { PlanEntry } from "./replay";
export type { ConfigSection } from "./configSlice";

// Last-turn prompt-cache hit rate (percent) from a turn's summed `token_usage`:
// cachedReadTokens / inputTokens. inputTokens is inclusive of cache reads and
// writes (ACP 2.16.0 convention). Null when either count is missing or the
// denominator is not positive (caller keeps the previous rate).
function cacheHitRate(u: unknown): number | null {
  const v = u as {
    inputTokens?: unknown;
    cachedReadTokens?: unknown;
  } | null;
  if (!v || typeof v !== "object") return null;
  if (typeof v.cachedReadTokens !== "number") return null;
  if (typeof v.inputTokens !== "number" || v.inputTokens <= 0) return null;
  return Math.round((v.cachedReadTokens / v.inputTokens) * 100);
}

function objValue(v: unknown): Record<string, unknown> | null {
  return typeof v === "object" && v !== null && !Array.isArray(v)
    ? (v as Record<string, unknown>)
    : null;
}

function addUsage(a: TokenUsage, b: TokenUsage): TokenUsage {
  const out: TokenUsage = {};
  const keys: Array<keyof TokenUsage> = [
    "totalTokens",
    "inputTokens",
    "outputTokens",
    "thoughtTokens",
    "cachedReadTokens",
    "cachedWriteTokens",
  ];
  for (const key of keys) {
    const x = a[key];
    const y = b[key];
    if (typeof x === "number" && typeof y === "number") out[key] = x + y;
  }
  return out;
}

function parseQuotaMeters(raw: unknown): QuotaMeter[] {
  if (!Array.isArray(raw)) return [];
  const out: QuotaMeter[] = [];
  for (const item of raw) {
    const o = objValue(item);
    if (!o || typeof o.meterId !== "string") continue;
    out.push({
      meterId: o.meterId,
      ...(typeof o.label === "string" ? { label: o.label } : {}),
      ...(typeof o.usedPercent === "number" ? { usedPercent: o.usedPercent } : {}),
      ...(typeof o.used === "number" ? { used: o.used } : {}),
      ...(typeof o.limit === "number" ? { limit: o.limit } : {}),
      ...(typeof o.remaining === "number" ? { remaining: o.remaining } : {}),
      ...(typeof o.unit === "string" ? { unit: o.unit } : {}),
      ...(typeof o.window === "string" ? { window: o.window } : {}),
      ...(typeof o.resetsAt === "string" ? { resetsAt: o.resetsAt } : {}),
      ...(typeof o.status === "string" ? { status: o.status } : {}),
    });
  }
  return out;
}

function parseQuotaPools(raw: unknown): QuotaPool[] | null {
  if (!Array.isArray(raw)) return null;
  const out: QuotaPool[] = [];
  for (const item of raw) {
    const o = objValue(item);
    if (!o || typeof o.poolId !== "string") continue;
    out.push({
      poolId: o.poolId,
      ...(typeof o.label === "string" ? { label: o.label } : {}),
      ...(typeof o.description === "string" ? { description: o.description } : {}),
      ...(typeof o.state === "string" ? { state: o.state } : {}),
      meters: parseQuotaMeters(o.meters),
    });
  }
  return out;
}

// The card reads the Gemini family only — the third-party group ("Claude and
// GPT models") shares the same windows and is noise on the quota card. An
// upstream rename that matches nothing keeps everything: better all groups
// than an empty section.
function keepGeminiGroups<T extends { name: string }>(groups: T[]): T[] {
  const gemini = groups.filter((g) => g.name.toLowerCase().includes("gemini"));
  return gemini.length > 0 ? gemini : groups;
}

// The same rule for the standard `quota/status` pools: Antigravity's groups
// arrive as `antigravity:<group>` pools whose label is the group's name. The
// other providers' pools pass through untouched.
function keepGeminiPools(pools: QuotaPool[]): QuotaPool[] {
  const isGroup = (p: QuotaPool) => p.poolId.startsWith("antigravity:");
  const groups = pools.filter(isGroup);
  if (groups.length === 0) return pools;
  const gemini = keepGeminiGroups(
    groups.map((p) => ({ name: p.label ?? p.poolId, pool: p })),
  ).map((g) => g.pool);
  return pools.filter((p) => !isGroup(p) || gemini.includes(p));
}

// The Antigravity section (bridge 0.105), read field by field like the rest:
// a group without a name or a bucket without a percent has no row to render.
function parseAntigravityStats(raw: unknown): AntigravityUsageStats {
  const ag = (raw ?? {}) as Partial<AntigravityUsageStats>;
  const groups = Array.isArray(ag.groups)
    ? keepGeminiGroups(
        ag.groups
          .filter((g) => g && typeof g.name === "string" && Array.isArray(g.buckets))
          .map((g) => ({
            name: g.name,
            ...(typeof g.description === "string"
              ? { description: g.description }
              : {}),
            buckets: g.buckets.filter(
              (b) => b && typeof b.id === "string" && typeof b.usagePercent === "number",
            ) as AntigravityBucket[],
          })),
      )
    : undefined;
  return {
    kind: (
      ["success", "not_configured", "unavailable"] as const
    ).includes(ag.kind as AntigravityUsageStats["kind"])
      ? (ag.kind as AntigravityUsageStats["kind"])
      : "unavailable",
    ...(groups ? { groups } : {}),
  };
}

// Validates an account/usage_stats result into the combined GLM + Opencode
// Go + Ollama Cloud shape; null when the payload doesn't fit (treated like a
// failed fetch). glm/opencode stay required, ollama is optional (older hubs).
function parseUsageStats(result: unknown): AccountUsageStats | null {
  if (typeof result !== "object" || result === null) return null;
  const r = result as {
    glm?: unknown;
    opencode?: unknown;
    ollama?: unknown;
    antigravity?: unknown;
  };
  if (typeof r.glm !== "object" || r.glm === null) return null;
  if (typeof r.opencode !== "object" || r.opencode === null) return null;

  const glm = r.glm as Partial<GlmUsageStats>;
  const go = r.opencode as Partial<GoUsageStats>;
  const oc =
    typeof r.ollama === "object" && r.ollama !== null
      ? (r.ollama as Partial<OllamaUsageStats>)
      : undefined;
  const items = Array.isArray(glm.items)
    ? glm.items.filter((it) => it && typeof it.usedPercent === "number")
    : undefined;
  const windows = Array.isArray(go.windows)
    ? go.windows.filter((w) => w && typeof w.usagePercent === "number")
    : undefined;

  return {
    glm: {
      kind: (
        ["success", "auth_error", "rate_limited", "unavailable"] as const
      ).includes(glm.kind as GlmUsageStats["kind"])
        ? (glm.kind as GlmUsageStats["kind"])
        : "unavailable",
      ...(typeof glm.level === "string" ? { level: glm.level } : {}),
      ...(items ? { items: items as QuotaItem[] } : {}),
    },
    opencode: {
      kind: (
        ["success", "not_configured", "auth_error", "unavailable"] as const
      ).includes(go.kind as GoUsageStats["kind"])
        ? (go.kind as GoUsageStats["kind"])
        : "unavailable",
      ...(windows ? { windows: windows as GoWindowEntry[] } : {}),
    },
    // Ollama section is optional — pre-0.41.0 bridges don't send it.
    ...(oc
      ? {
          ollama: {
            kind: (
              [
                "success",
                "not_configured",
                "auth_error",
                "unavailable",
              ] as const
            ).includes(oc.kind as OllamaUsageStats["kind"])
              ? (oc.kind as OllamaUsageStats["kind"])
              : "unavailable",
            ...(Array.isArray(oc.windows)
              ? {
                  windows: oc.windows.filter(
                    (w) => w && typeof w.usagePercent === "number",
                  ) as OcWindowEntry[],
                }
              : {}),
          },
        }
      : {}),
    // Antigravity section is optional — hubs before bridge 0.105 don't send it.
    ...(typeof r.antigravity === "object" && r.antigravity !== null
      ? { antigravity: parseAntigravityStats(r.antigravity) }
      : {}),
  };
}

export interface PermissionOption {
  optionId: string;
  kind?: string;
  name?: string;
}

// Context resolved for the approval card. The request params alone carry
// almost nothing readable; the interesting text (plan, question) rides on the
// tool_call the bridge emits right before the request (ADR 0003).
export interface ApprovalContext {
  toolCallId?: string;
  toolName?: string;
  kind?: string;
  title?: string;
  // Plan text (ExitPlanMode) or question text (AskUserQuestion), from the
  // matched tool_call's content.
  detail?: string;
  plan?: string;
  rawInputText?: string;
}

export interface PendingPermission {
  requestId: number;
  sessionId: string;
  options: PermissionOption[];
  context?: ApprovalContext;
}

// One file of a turn's change detail (upstream `v4/conversation/fileChanges`).
export interface ChangeFile {
  path: string;
  additions: number;
  deletions: number;
  writeCount: number;
  toolNames: string[];
  // Diff hunks (`lines` carry their own " " / "-" / "+" prefix).
  patches: { lines: string[] }[];
}

// What restoring a turn's files would do (upstream `fileRewindPreview`):
// what can be undone, what cannot (and why), and what was never tracked.
export interface RewindPreview {
  canApply: boolean;
  safeFiles: { path: string; action: "restore" | "delete"; operationCount: number }[];
  unsafeFiles: { path: string; reason: string; message?: string }[];
  ignoredFiles: { path: string; operationCount: number }[];
}

export interface ChangeDetail {
  sessionId: string;
  turnRef: { rowId: number; entityId: string };
  status: "loading" | "ready" | "error";
  summary?: { files: number; additions: number; deletions: number; state?: string };
  files: ChangeFile[];
  // Absent until asked for; null once a preview attempt failed.
  preview?: RewindPreview | null;
  previewLoading?: boolean;
  applying?: boolean;
  error?: string;
}

const wireNum = (v: unknown): number => (typeof v === "number" && Number.isFinite(v) ? v : 0);
const wireStr = (v: unknown): string | undefined => (typeof v === "string" ? v : undefined);
const wireStrings = (v: unknown): string[] =>
  Array.isArray(v) ? v.filter((x): x is string => typeof x === "string") : [];
const wireRows = (v: unknown): Array<Record<string, unknown>> =>
  Array.isArray(v) ? (v.filter((x) => x && typeof x === "object") as Array<Record<string, unknown>>) : [];

/** A `_zcode/rewind/file_changes` answer as the sheet reads it. Exported for tests. */
export function parseChangeDetail(raw: unknown): {
  summary: NonNullable<ChangeDetail["summary"]>;
  files: ChangeFile[];
} {
  const r = (raw ?? {}) as Record<string, unknown>;
  return {
    summary: {
      files: wireNum(r.files),
      additions: wireNum(r.additions),
      deletions: wireNum(r.deletions),
      ...(wireStr(r.state) ? { state: wireStr(r.state) } : {}),
    },
    files: wireRows(r.items)
      .map(
        (i): ChangeFile => ({
          path: wireStr(i.path) ?? "",
          additions: wireNum(i.additions),
          deletions: wireNum(i.deletions),
          writeCount: wireNum(i.writeCount),
          toolNames: wireStrings(i.toolNames),
          patches: wireRows(i.patches).map((h) => ({ lines: wireStrings(h.lines) })),
        }),
      )
      .filter((f) => f.path.length > 0),
  };
}

/** A `_zcode/rewind/preview` answer: what a restore can, cannot, and ignores. Exported for tests. */
export function parseRewindPreview(raw: unknown): RewindPreview | null {
  if (!raw || typeof raw !== "object") return null;
  const r = raw as Record<string, unknown>;
  const named = <T extends { path: string }>(rows: T[]): T[] =>
    rows.filter((f) => f.path.length > 0);
  return {
    canApply: r.canApply === true,
    safeFiles: named(
      wireRows(r.safeFiles).map((f) => ({
        path: wireStr(f.path) ?? "",
        action: f.action === "delete" ? ("delete" as const) : ("restore" as const),
        operationCount: wireNum(f.operationCount),
      })),
    ),
    unsafeFiles: named(
      wireRows(r.unsafeFiles).map((f) => ({
        path: wireStr(f.path) ?? "",
        reason: wireStr(f.reason) ?? "",
        operationCount: wireNum(f.operationCount),
        ...(wireStr(f.message) ? { message: wireStr(f.message) } : {}),
      })),
    ),
    ignoredFiles: named(
      wireRows(r.ignoredFiles).map((f) => ({
        path: wireStr(f.path) ?? "",
        operationCount: wireNum(f.operationCount),
      })),
    ),
  };
}

// The question text for an AskUserQuestion permission popup whose tool_call
// part never arrived: the bridge's request_permission fallback carries the
// zcode `questions` array in rawInput, and the popup's toolCallId suffix
// `_N` (single-select) / `_N_M` (multi-select option) names the question
// being asked. Undefined when the input is not question-shaped.
function askQuestionFromWire(
  toolCallId: unknown,
  rawInput: unknown,
): string | undefined {
  if (!rawInput || typeof rawInput !== "object") return undefined;
  const questions = (rawInput as { questions?: unknown }).questions;
  if (!Array.isArray(questions)) return undefined;
  const texts = questions
    .map((q) => (q as { question?: unknown } | null)?.question)
    .filter((q): q is string => typeof q === "string" && q.length > 0);
  if (texts.length === 0) return undefined;
  const m = typeof toolCallId === "string" ? toolCallId.match(/_(\d+)/) : null;
  const idx = m ? Math.min(Number(m[1]), texts.length - 1) : 0;
  return texts[idx];
}

// The tool call a V2 permission request is about. The request is
// self-contained: `subject.toolCall` is the call even when no `tool_call_update`
// reached this transcript yet. Null for any other subject.
export function permissionToolCall(
  params: Record<string, unknown>,
): Record<string, unknown> | null {
  const subject = params.subject;
  if (!subject || typeof subject !== "object") return null;
  const s = subject as { type?: unknown; toolCall?: unknown };
  if (s.type !== "tool_call" || !s.toolCall || typeof s.toolCall !== "object") return null;
  return s.toolCall as Record<string, unknown>;
}

// Pure approval-card context resolution (ADR 0003), exported for tests.
// The matched tool_call part is the richer source (raw tool name, kind); a
// transcript without that card still has the request's own `subject.toolCall`
// (`title`, `content`, `rawInput`) — and for the bridge's AskUserQuestion
// fallback `rawInput.questions` is the question set.
export function resolveApprovalContext(
  params: Record<string, unknown>,
  messages: ChatMessage[],
): ApprovalContext | undefined {
  const tc = permissionToolCall(params);
  if (!tc) return undefined;
  const toolCallId =
    typeof tc.toolCallId === "string" && tc.toolCallId
      ? tc.toolCallId
      : undefined;
  const part = toolCallId ? findToolCallPart(messages, toolCallId) : null;
  const rawInput = tc.rawInput;
  const plan =
    rawInput &&
    typeof rawInput === "object" &&
    typeof (rawInput as { plan?: unknown }).plan === "string"
      ? (rawInput as { plan: string }).plan
      : undefined;
  // Wire-provided popup fields (bridge 0.33+): title and content text
  // blocks carry the readable form of the input — prefer them over the
  // matched tool_call part and the INPUT_KEYS heuristic.
  const title = typeof tc.title === "string" && tc.title ? tc.title : undefined;
  let contentText: string | undefined;
  if (Array.isArray(tc.content)) {
    const texts = tc.content
      .map(
        (b) =>
          (b as { content?: { text?: unknown } } | null)?.content?.text ?? null,
      )
      .filter((t): t is string => typeof t === "string" && t.length > 0);
    if (texts.length > 0) contentText = texts.join("\n\n");
  }
  let rawInputText: string | undefined;
  if (rawInput != null) {
    try {
      rawInputText =
        typeof rawInput === "string"
          ? rawInput
          : JSON.stringify(rawInput, null, 2);
    } catch {
      rawInputText = String(rawInput);
    }
  }
  // ADR 0003 degradation made whole: when the tool_call part is missing
  // (the ask was re-delivered after a reconnect, or belongs to a session
  // whose messages are not loaded), an AskUserQuestion popup still carries
  // everything on the wire — rebuild the question card from it instead of
  // degrading to the raw-JSON pane with a nameless "input" expander.
  const wireAsk = part
    ? undefined
    : askQuestionFromWire(tc.toolCallId, rawInput);
  if (
    !toolCallId &&
    rawInputText == null &&
    title == null &&
    contentText == null
  )
    return undefined;
  return {
    toolCallId,
    // Part fields first (richer); title = the wire title stored in toolName.
    toolName:
      part?.rawName ??
      part?.toolName ??
      (wireAsk ? "AskUserQuestion" : undefined),
    kind: part?.kind,
    title: title ?? part?.toolName,
    detail:
      contentText ?? part?.detail ?? (wireAsk ? (title ?? wireAsk) : undefined),
    plan,
    rawInputText,
  };
}

// One AskUserQuestion field parsed out of an elicitation/create form
// (bridge builds the schema: `q_<i>` enum/array + `q_<i>_other` free text;
// the plan-approval form is a single `approval` enum field).
export interface ElicitField {
  // Field key in requestedSchema (q_0, q_1, …) and its free-text companion.
  key: string;
  otherKey: string | null;
  question: string;
  // Long-form markdown under the question — the plan-approval form (bridge
  // 0.33+) carries the COMPLETE plan here, rendered as a markdown pane.
  description?: string;
  multi: boolean;
  options: { value: string; label: string }[];
}

export interface PendingElicitation {
  requestId: number;
  sessionId: string;
  message: string;
  fields: ElicitField[];
}

// Per-session display state for the session list. Bridge broadcasts fan out
// across ALL sessions of the instance, so non-active sessions are tracked
// too. Not persisted: after a reconnect other sessions read as idle until the
// next broadcast event.
export interface SessionActivity {
  running: boolean;
  awaitingPermission: boolean;
  finishedAt?: number;
}

export interface AppState extends ConfigSlice, EnginesSlice {
  profile: ConnectionProfile | null;
  // Multi-server book: every saved Hub URL + token pair and the active one.
  // `profile` mirrors the active entry (null when nothing is active).
  savedServers: SavedServer[];
  activeServerId: string | null;
  fontSize: FontSize;
  instances: HubInstance[];
  // What each instance's bridge advertised at `initialize` (server ADR-0040):
  // the capabilities a list row gates its entries on, and the engine the
  // bridge announced. A row's instance is seldom the one this app is
  // attached to, so the answers are remembered per instance.
  instanceCaps: Record<string, InstanceCaps>;
  instancesError: string | null;
  // True once the first discovery poll ANSWERED (success or failure). Before
  // it the list shows skeletons, not the "no sessions" empty state — at
  // launch an empty list means "not yet", not "none".
  instancesLoaded: boolean;
  // Hub unreachable (editor exited — it re-spawns the hub on demand). Expected
  // state, rendered as a calm hint; polling continues until it returns.
  hubOffline: boolean;
  connState: ConnState;
  instanceId: string | null;
  activeSessionId: string | null;
  messages: ChatMessage[];
  planEntries: PlanEntry[] | null;
  isRunning: boolean;
  // Follow-ups typed while a turn is running or a replay is still loading;
  // flushed in order the moment the prompt settles / the session attaches.
  // Keyed by sessionId and persisted — drafts survive session switches and
  // app restarts.
  pendingPrompts: Record<string, PromptDraft[]>;
  // Prompts of ours on the wire behind a running turn (keyed by sessionId,
  // never persisted). Where the input lands is the bridge's to say — the
  // server queue, the running turn, or a turn of its own — so it waits here,
  // as a row under the composer, and enters `messages` only when the answer
  // says it started a turn.
  sendingPrompts: Record<string, SendingPrompt[]>;
  // The server queue view per session (`_zcode/queue_changed`, V2): items,
  // autoDrain, followupMode, inputRouting, availability — upstream's own
  // state, the single source for the queued-prompt list while connected.
  serverQueues: Record<string, ServerQueueView>;
  // Queue keys with a command in flight (an item id, or a session-level key).
  queueBusy: Record<string, true>;
  // The composer is rewriting this queued item in place (upstream's composer
  // edit mode): the item is frozen in the queue until the edit is submitted
  // or cancelled. `locking` = the freeze is still being asked for;
  // `lockSeen` = the pushed view has confirmed our lock on it.
  queueEditing: {
    sessionId: string;
    queueItemId: string;
    phase: "locking" | "editing" | "saving";
    lockSeen: boolean;
  } | null;
  // A prompt that met upstream's held state (paused, non-empty queue): the
  // user picks clear-and-send or keep-and-send before it is resubmitted. The
  // item ids are what the choice was asked against — upstream refuses a
  // choice made against a queue that has since changed.
  heldChoice: {
    sessionId: string;
    draft: PromptDraft;
    queueItemIds: string[];
  } | null;
  // Next-input suggestions for a session (V2 `prompt_suggestions_update`,
  // ADR-0011 R7): offered while it is idle and the composer is empty.
  suggestions: { sessionId: string; texts: string[] } | null;
  // The draft completion on offer (V2 `_zcode/input_prediction`): `text`
  // continues `draft`, and is shown only while the composer still holds
  // exactly that draft.
  prediction: { sessionId: string; draft: string; text: string } | null;
  // The change-detail sheet over one finished turn (V2 `_zcode/rewind/*`).
  changeDetail: ChangeDetail | null;
  // Pending permission/elicitation requests, keyed by the sessionId they
  // belong to (bridge 0.17.0 semantics: a request is only ever answered in
  // the session that raised it — dialogs render per-session, and a request
  // from session A must never appear in session B's view). One pending
  // request per session at a time: the bridge issues its interactions
  // sequentially within a turn.
  permissions: Record<string, PendingPermission>;
  // AskUserQuestion via elicitation/create (the bridge's preferred channel
  // once ANY client advertises elicitation.form — capabilities OR-merge).
  elicitations: Record<string, PendingElicitation>;
  notice: string | null;
  // Ephemeral one-shot feedback (downloads, copies, share results) with its
  // own auto-clear timer. Separate from `notice` because the banner only
  // renders on the picker/chat screens — toasts raised inside the z-50
  // full-screen overlays (FileBrowser/FileViewer) were invisible there,
  // which read as "download failed with no feedback at all".
  toast: { id: number; text: string } | null;
  // Pagination state from the attach response's replayMeta.
  replayCursor: string | null;
  hasMore: boolean;
  totalMessages: number | null;
  loadingEarlier: boolean;
  // Session config (model/mode/thought) + context usage, from the attach
  // response and config_option_update / current_mode_update / usage_update.
  configOptions: ConfigOption[];
  currentModeId: string | null;
  usage: ContextUsage | null;
  // Last turn's prompt-cache hit rate (percent), from the session/prompt
  // response usage. Null until a turn reports cache numbers.
  cacheHit: number | null;
  // Last turn's speed readout (desktop status bar): output tokens, wall
  // seconds, and the rate the bridge publishes (tps; divided here off the
  // clocks on an older bridge). Null until a turn reports output tokens.
  turnStats: TurnStats | null;
  // The rate of the turn UNDER WAY, the bridge's own estimate (bridge
  // ADR-0037, 2026-12-11), republished every few seconds on a running
  // snapshot — shown in the title bar in place of the last turn's. Null
  // until a running turn has a reading, and from the moment it ends. It is
  // set only while `isRunning` is, and every write that clears `isRunning`
  // clears it too: the figure belongs to the turn that was left, never to
  // the next one opened on this screen (a session switch closes the window
  // with no idle snapshot).
  liveTps: number | null;
  // Slash commands from available_commands_update (overwrite semantics),
  // driving the "/" completion menu in the composer.
  availableCommands: SlashCommand[];
  // Account-level quota: standard `quota/status` pools + meters when a V2
  // connection is open, or the hub's REST payload when there is none.
  quotaPools: QuotaPool[] | null;
  usageStats: AccountUsageStats | null;
  // The hub's preformatted one-line quota dock (ADR-0021) — the exact string
  // the Martty TUI renders in its bottom dock. Null = no data; a failed
  // refresh keeps the last line (sticky, same contract as the TUI's).
  quotaDock: string | null;
  // Epoch ms of the last successful quota fetch — shown so the user can tell
  // whether a refresh actually landed.
  usageStatsAt: number | null;
  // Per-session running/permission state from bridge-wide broadcasts.
  sessionStates: Record<string, SessionActivity>;
  // Background work per session (V2 `state_update.background` and the
  // terminal / subagent / tool-call updates behind it, ADR-0011 R5): shells,
  // subagents and workflow runs, with their stop controls. Belongs to the
  // connection that reported it — a new socket replays what is still live.
  background: Record<string, BackgroundState>;
  // Read-only transcripts of subagent child sessions, keyed by the child id
  // (their `session/update` frames are addressed to it).
  childTranscripts: Record<string, ChatMessage[]>;
  // The child session whose transcript the drill-down sheet shows.
  subagentSheet: string | null;
  // Last quota fetch failed — keep the section header + Refresh visible so a
  // long-lived connection can still retry (REMOTE-CLIENTS: hide data, retry later).
  quotaUnavailable: boolean;
  // Bridge advertised session file access (initialize agentCapabilities
  // `_meta.zcode.fs`, server 0.7.0+); gates the file browser entry (ADR-0005).
  fsCapable: boolean;
  // Bridge advertised the combined quota (`capabilities.quota`): gates the
  // standard `quota/status` request on a V2 connection.
  quotaCapable: boolean;
  // Held standard rewind cursor (ACP 2.16.0 `cursor_update` with
  // `capabilities.rewind`): newest cursor for the latest user message until
  // withdrawn or discarded. Gates edit/regenerate; opaque `cursorId`.
  rewindCursor: { cursorId: string; messageId: string } | null;
  // Session total tokens from `usage_update.cumulativeUsage`; each value
  // replaces the previous one and `token_usage` never adds to it.
  cumulativeUsage: CumulativeUsage | null;
  // Rewind boundary marker (ADR-0012 amendment): after an edit-resend or
  // regenerate the reload boundary is where the discarded tail was cut. A
  // one-shot chip renders there so the discontinuity reads as intentional.
  // `at` indexes into `messages`; cleared on session switch and load_earlier
  // (its prepend would shift the index).
  rewindMark: { kind: "edit" | "retry"; at: number } | null;
  // Bridge marks load_earlier page updates `_meta.zcode.earlierPage`
  // (zcode-acp-server 0.44.1+); gates the marker-based page routing. Against
  // an older bridge the unmarked pages fall back to the pre-marker
  // buffer-everything collection.
  pageMarkerCapable: boolean;
  loadingSession: boolean;
  // Pinned session ids (requirements 0.4): local display order only,
  // persisted in localStorage. Pinned rows float to the top of every
  // session list, recency-sorted within the group.
  pinnedSessions: string[];
  toggleSessionPin: (sessionId: string) => void;
  // Unread turns per session (requirements 0.4): a turn that settled while
  // its session was NOT the one on screen counts one unread event. Local
  // state, cleared on entering the session; the active session never
  // counts (the viewport's own marker covers it).
  unreadBySession: Record<string, number>;

  // Machine-level saved-workflow groups for the management page, served
  // pre-aggregated by the hub (/api/workflow-overview, bridge 0.60.0): one
  // global group + one per WORKSPACE (a project with two bridges renders
  // once — the hub dedupes), each with per-name last-run rows for badges.
  // A workspace whose every bridge failed carries `error` and shows as
  // unavailable instead of hiding the project.
  workflowHub: WorkflowHubGroup[] | null;
  // The same overview's machine-wide active-run list (journal rows with
  // status pending/running, owner-instance annotated by the hub). The
  // page's live zone renders exactly this — no per-instance queries.
  workflowActiveRuns: WorkflowRunRow[] | null;
  // The same overview's finished complement (terminal rows, newest first,
  // hub-capped) — the page's recently-finished list renders exactly this.
  workflowRecentRuns: WorkflowRunRow[] | null;
  // The overview load's own error (a hub too old to serve the route, or a
  // transport failure on the first load). Kept SEPARATE from configError:
  // the list-changed notification can refresh the hub while another section
  // is open, and that refresh must never stomp the other section's error.
  workflowHubError: string | null;
  workflowHubLoading: boolean;
  loadWorkflowHub: () => Promise<void>;
  // Bridge-side directory watch (bridge 0.57.0): the connected instance's
  // workflow lists changed by any means. Reloads only when the hub list is
  // already loaded — nobody is watching otherwise, and the workflows page's
  // own poll still covers active runs.
  refreshWorkflowHubIfLoaded: () => void;
  // Deep link: open the management page straight at one run's detail (a
  // session-panel run row tap). Consumed exactly once by the page's mount.
  workflowRunTarget: {
    sessionId: string;
    runId: string;
    name: string;
    instanceId: string;
  } | null;
  openWorkflowRun: (target: {
    sessionId: string;
    runId: string;
    name: string;
    instanceId: string;
  }) => void;
  clearWorkflowRunTarget: () => void;
  // Text (plus staged images) the next mounted composer adopts as its draft
  // (the workflow "create via conversation" entry, and queued drafts returned
  // for editing via editPending). Nonce-keyed so the same text twice still
  // reads as a new request; consumed exactly once.
  composerPrefill: {
    text: string;
    images?: AttachmentDraft[];
    nonce: number;
  } | null;
  setComposerPrefill: (text: string) => void;
  clearComposerPrefill: () => void;

  init: () => void;
  // Upserts by normalized hubUrl: an existing entry gets the new token and
  // becomes active; otherwise a new entry is appended (name defaults to the
  // URL host). Connecting NEVER drops the other saved servers.
  connectToHub: (input: {
    hubUrl: string;
    token: string;
    name?: string;
  }) => void;
  // Tears the connection down and clears the active selection; the saved
  // server list itself is kept (the manager screen lists them). No UI
  // affordance calls it today — it stays as the ONE full-teardown primitive
  // (the test suites' store reset).
  disconnectHub: () => void;
  // Switches the active server: full connection teardown, then fresh polling
  // against the target entry. No health gate — the hubOffline banner covers
  // a down hub and polling heals when it comes back.
  switchServer: (id: string) => void;
  // In-place edit of one saved entry; editing the ACTIVE one reconnects.
  saveServer: (entry: SavedServer) => void;
  // Removes one entry; deleting the ACTIVE one disconnects to the manager.
  deleteServer: (id: string) => void;
  // Full-screen server manager overlay (opened from settings). Browsing and
  // editing happens WITHOUT dropping the current connection; switching or
  // adding a server closes it (the chosen hub's session list takes over).
  manageOpen: boolean;
  openServerManager: () => void;
  closeServerManager: () => void;
  // Remote Terminal overlay (app ADR-0011 + mirror amendment): the mobile
  // command-line wiring into the desktop workbench. List-first — a null
  // sessionId opens the desktop pane mirror; a set one enters that session's
  // v1 transcript directly (deep link). Pure routing state — the screen owns
  // its own WebSocket (src/lib/remoteTerminal.ts); closing the screen leaves
  // the desktop panes alive by design.
  terminalTarget: { sessionId: string | null; title?: string } | null;
  openTerminal: (sessionId?: string | null, title?: string) => void;
  closeTerminal: () => void;
  // Session file browser deep link (requirements 1.5): the truncated-diff
  // "view full file" seam. Pure routing state, like terminalTarget.
  fileBrowserTarget: string | null;
  openFileAt: (path: string) => void;
  clearFileBrowserTarget: () => void;
  setFontSize: (size: FontSize) => void;
  refreshInstances: (opts?: { probe?: boolean }) => Promise<void>;
  upgradeHub: () => Promise<HubUpgradeResult>;
  connectInstance: (
    instanceId: string,
    attachSessionId?: string,
    // `intent` rides into the attach load (default: a caller-named session is
    // a human's pick, the "most recent" fallback is ours → auto).
    opts?: { noAttach?: boolean; intent?: SessionIntent },
  ) => Promise<void>;
  // Remote session-create (bridge 0.17.0, ADR-0014): create/reuse a headless
  // serve bridge for a known project and open a FRESH session in it.
  // Resolves true only when the session is actually the active one — callers
  // cannot infer it from a route swap (the sheet may open from inside a
  // session too, where nothing unmounts). `engine` names the engine the
  // bridge runs (server ADR-0040); absent is the ZCode engine.
  createProjectSession: (
    workspacePath: string,
    engine?: string,
  ) => Promise<boolean>;
  // Resume a CLOSED session from the project history listing (bridge 0.19.0,
  // ADR-0015): create/reuse the workspace's serve bridge (usually reused:true
  // with the listing's instance), then attach and session/load the store id —
  // the normal connect path replays the history. Resolves true only on a
  // successful attach (see createProjectSession). `engine` is the engine the
  // listing was read from.
  resumeProjectSession: (
    workspacePath: string,
    sessionId: string,
    engine?: string,
  ) => Promise<boolean>;
  openSession: (instanceId: string, sessionId: string) => Promise<void>;
  // Foreground wake hook: proves the WS pipe is actually alive (Android deep
  // sleep leaves zombie sockets that never fire onclose) and reconnects if
  // not. Registered at module level via visibilitychange.
  wakeProbe: () => void;
  // Battery gate for the discovery poll (2026-11): hidden pages stop polling
  // entirely (Android freezes the JS within minutes anyway, but the web SPA
  // tab keeps running); the visible half re-probes the pipe, refreshes the
  // list once at the ladder's bottom rung, and re-arms. visibilitychange only.
  applyVisibility: () => void;
  // Returns to the session list. The instance connection stays open so
  // bridge broadcasts keep the list's activity badges live (running state
  // is broadcast-only — the hub's REST discovery carries no such field);
  // re-entering a session on the same instance reuses the socket.
  closeSession: () => void;
  // `intent: "auto"` marks a client-automatic load (the reconnect replay):
  // the bridge then answers `_meta.zcode.sessionClosed` for a remotely closed
  // conversation instead of re-arming it, and the store retires it locally.
  loadSession: (
    sessionId: string,
    // `reload` skips the merge: the caller knows the history was rewritten
    // (the rewind actions, an expired cursor), so nothing painted is trusted
    // and the tail replays over a cleared view.
    opts?: { intent?: SessionIntent; reload?: boolean },
  ) => Promise<void>;
  // Retires a session from remote discovery via the hub's HTTP close
  // endpoint (ADR-0006). Close, not delete — editor-side-still-open
  // conversations self-heal back on their next use. Refused (409 notice)
  // while a turn runs.
  closeRemoteSession: (instanceId: string, sessionId: string) => Promise<void>;
  // Soft-deletes (tombstones) a session from every listing (bridge ≥0.53,
  // server ADR-0031) — the history surface's row removal. Live/running
  // sessions are refused server-side (409 notice). Resolves true when the
  // tombstone landed; callers own their local row state.
  deleteSession: (instanceId: string, sessionId: string) => Promise<boolean>;
  // Soft-deletes (tombstones) a whole workspace (hub ≥0.53, server ADR-0031):
  // the project and all its sessions vanish from every listing; a new session
  // in it records a fresh row and brings it back. Resolves true on success;
  // callers own their local list state.
  deleteProject: (workspacePath: string) => Promise<boolean>;
  // Renames a session via the hub's HTTP rename endpoint (bridge 0.11.9).
  // The one-shot auto-title never revises a title; this is the manual path.
  // Updates the local list optimistically; the bridge broadcasts the change
  // to attached clients and the next discovery poll reconciles.
  renameSession: (
    instanceId: string,
    sessionId: string,
    title: string,
  ) => Promise<void>;
  // Terminates a remote-incubated bridge via the hub's instance shutdown
  // endpoint — the "close the session window" counterpart for app-created
  // instances. Editor-origin bridges are refused server-side (403).
  shutdownInstance: (instanceId: string) => Promise<void>;
  loadEarlier: () => Promise<boolean>;
  setConfigOption: (configId: string, value: string) => Promise<void>;
  refreshUsageStats: () => Promise<void>;
  // Refresh the title-bar quota dock line (hub /api/quota/dock). Sticky on
  // failure: a fetch error keeps the last line instead of blanking it.
  refreshQuotaDock: () => Promise<void>;
  // Session Files (ADR-0005): read-only browse/view over hub REST, scoped to
  // the active instance + session. Null = not connected / request failed.
  fsList: (path: string) => Promise<FsListing | null>;
  fsFileText: (
    path: string,
    line: number,
    limit: number,
  ) => Promise<{ firstLine: number; text: string } | null>;
  fsFileUrl: (path: string) => string | null;
  sendPrompt: (text: string, images?: AttachmentDraft[]) => Promise<void>;
  // `requestedDelivery: "startNow"` preempts the running turn (upstream's
  // send-now); a held queue takes the disposition the user chose.
  runPrompt: (
    draft: PromptDraft,
    opts?: {
      requestedDelivery?: "startNow";
      heldQueueDisposition?: "clearQueueAndSend" | "keepQueueAndSend";
      heldQueueItemIds?: string[];
    },
  ) => Promise<void>;
  // Send-now for whatever is waiting: an outbox draft (with an index, that
  // one — text preempts on the server, images wait for the cancel to settle),
  // or, with an empty outbox, the server queue's first item.
  forceSendPending: (index?: number) => void;
  // The held-queue choice (V2 follow-up delivery): resend the draft with the
  // disposition, or drop the draft.
  answerHeldChoice: (
    disposition: "clearQueueAndSend" | "keepQueueAndSend" | "cancel",
  ) => Promise<void>;
  discardPending: (index: number) => void;
  // Returns a queued draft to the composer for editing: it leaves the queue
  // and re-enters the input as a prefill (text + staged images).
  editPending: (index: number) => void;
  // ---- the server prompt queue (ADR-0011 R6) ----
  //
  // Every command answers with the queue's current view, which replaces the
  // stored one; a rejection re-reads the view (another client may have moved
  // the queue) and names its reason.
  refreshServerQueue: (sessionId: string) => Promise<void>;
  // Promote one item: upstream aborts the running turn and starts it.
  queueSendNow: (sessionId: string, queueItemId: string) => Promise<void>;
  queueReorder: (sessionId: string, queueItemId: string, direction: -1 | 1) => Promise<void>;
  queueDelete: (sessionId: string, queueItemId: string) => Promise<void>;
  queueSetAutoDrain: (sessionId: string, autoDrain: boolean) => Promise<void>;
  queueSetFollowupMode: (sessionId: string, mode: "queue" | "guide") => Promise<void>;
  // Freeze a queued item and load it into the composer for an in-place
  // rewrite. A composer send while it is on goes to `_zcode/queue/edit`.
  startQueueEdit: (sessionId: string, queueItemId: string) => Promise<void>;
  cancelQueueEdit: () => void;
  // Release the freeze another editor left on an item.
  queueReleaseEdit: (sessionId: string, queueItemId: string) => Promise<void>;
  // Input prediction (ADR-0011 R7). `requestPrediction` asks — after a
  // typing pause — for a continuation of `draft`; only the newest request's
  // answer counts, only a "show" decision is shown, and any failure is
  // silence. `clearPrediction` drops what is on offer (and voids the request
  // in flight).
  requestPrediction: (draft: string) => void;
  clearPrediction: () => void;
  // The change-detail sheet over one finished turn, then its file rewind:
  // preview the restore, apply it (the replacement turn streams in).
  openChangeDetail: (sessionId: string, turnRef: { rowId: number; entityId: string }) => void;
  closeChangeDetail: () => void;
  previewFileRewind: () => Promise<void>;
  applyFileRewind: () => Promise<void>;
  // Branch the conversation right after one of its user messages (V2
  // `session/fork` at the cursor the bridge announced) and switch to the new
  // session.
  forkFrom: (sessionId: string, cursorId: string) => Promise<boolean>;
  // Sets or clears a conversation's archive flag through the hub (the flag
  // is the bridge's, keyed by session id — any bridge can flip it). An
  // archive also closes the conversation; callers own their rows.
  archiveSession: (instanceId: string, sessionId: string, archived: boolean) => Promise<boolean>;
  cancelTurn: () => void;
  // Stop one background item of the active session (ADR-0011 R5): a shell
  // through `terminal/cancel`, a workflow run through `tool_call/cancel`, a
  // subagent through its own `session/cancel`. The request only hands the
  // stop over — the item's final update confirms it.
  cancelBackground: (task: BackgroundTask) => Promise<void>;
  // Remove a finished item from the task bar.
  dismissBackground: (task: BackgroundTask) => void;
  // Drill-down into a subagent's transcript (null closes).
  openSubagent: (sessionId: string | null) => void;
  // Standard rewind (ACP 2.16.0): edit the latest user message in place /
  // regenerate the latest turn through the held `rewindCursor`. The cursor
  // id is opaque; a message id may also be passed and resolves to the held
  // cursor anchored to it.
  editUserMessage: (cursorIdOrMessageId: string, newText: string) => Promise<void>;
  retryTurn: (cursorIdOrMessageId?: string) => Promise<void>;
  // User cancel of a wedged connect attempt (requirements 1.9): teardown
  // WITHOUT the reconnect loop — the user chose to stop, so no silent
  // retry. Clears the route back to the picker.
  abortConnection: () => void;
  // The "update the backend" prompt's retry: handshakes again with the same
  // instance once its bridge was updated.
  retryConnection: () => void;
  answerPermission: (requestId: number, optionId: string) => void;
  // Resolves a pending elicitation form: content answers it (accept), null
  // declines. Same first-response-wins race as permissions.
  answerElicitation: (
    requestId: number,
    content: Record<string, string | string[]> | null,
  ) => void;
  dismissNotice: () => void;
  // Ephemeral UI feedback (download progress, copy confirmations); renders
  // above every overlay and auto-clears.
  notify: (text: string) => void;
  dismissToast: () => void;

  // Runs one hub call with the connected client and the connected instance
  // bound in; notifies on failure and resolves null (no client, no instance,
  // or the call refused). Every workflow read/write the screens make goes
  // through here so the error posture lives in one place. `silent` serves
  // the run-detail poller: a dead session must not toast every 3s tick.
  // `onError` hands silent callers the bare failure message ("not connected"
  // or the thrown error's text) so a screen can show WHY alongside its own
  // empty/failed state instead of a toast.
  workflowAction: <T>(
    label: string,
    fn: (client: HubClient, instanceId: string) => Promise<T>,
    silent?: boolean,
    onError?: (message: string) => void,
    /** Target instance for cross-group actions (defaults to the connected one). */
    iidOverride?: string,
  ) => Promise<T | null>;
  // Launches a saved workflow; records the run in the local launch memory so
  // its rows stay actionable (open session, run detail, resume) later.
  // `sessionId` pins the run to an existing session (in-chat start) instead
  // of letting the bridge mint a fresh one.
  startWorkflow: (input: {
    scope: WorkflowScope;
    name: string;
    args?: Record<string, unknown>;
    sessionId?: string;
    /** Owning instance for a launch started from another instance's group. */
    instanceId?: string;
  }) => Promise<WorkflowStartResponse | null>;
  resumeWorkflowRun: (input: {
    runId: string;
    sessionId: string;
    name?: string;
    instanceId?: string;
  }) => Promise<boolean>;
  // Amend a flying run's settings (bridge 0.49.0). Returns the run that
  // continues the work — SAME id for in-place changes, a NEW id (plus
  // supersededRunId) when the amendment stopped and replaced the run; the
  // caller re-points its view on a differing id.
  amendWorkflowRun: (input: {
    runId: string;
    sessionId: string;
    body: { subagentModel?: string | null; maxConcurrency?: number | null };
    /** Owning instance for a run opened from another instance's group. */
    instanceId?: string;
  }) => Promise<AmendRunSettingsResponse | null>;
  // Stop a flying run (taskId ≡ runId — the same identity equation as
  // resume/amend). With `instanceId` it rides the hub route and reaches ANY
  // instance's run; without one it stops the run this connection already
  // listed as background work (`tool_call/cancel`, matched by the task id the
  // bridge names on the registration).
  stopWorkflowRun: (
    runId: string,
    sessionId: string,
    instanceId?: string,
  ) => Promise<boolean>;
  // Best-effort per-session run summaries for the runs list (the `resumable`
  // verdict lives there). Silent on failure: a session the bridge no longer
  // knows simply contributes no summaries and its rows stay read-only.
  loadRunSummaries: (
    sessionIds: string[],
    /** Owning instance for a detail page opened from another group. */
    instanceId?: string,
  ) => Promise<Record<string, ConversationRunSummary[]>>;
}

// Module singletons: connection + timers live outside React state.
let acp: AcpConnection | null = null;
// Single-flight respawn of a bridge that died under a still-open session
// (serve bridge idle-exited during phone sleep — the socket never delivered
// a close, so nothing else noticed). The first session-bound call to hit
// the dead instance revives it; concurrent failures share the one attempt.
let reviveInFlight: Promise<string | null> | null = null;
// Toast auto-clear; the id guards against a stale timer clearing a newer toast.
const TOAST_MS = 4000;
let toastSeq = 0;
let toastTimer: ReturnType<typeof setTimeout> | null = null;
// Composer-prefill request counter; see setComposerPrefill.
let prefillSeq = 0;
// Events from superseded connections must be ignored (their async onclose
// can fire after a new connection to the SAME instance was started).
let connSeq = 0;
// One load owns the session view at a time. Bumped per loadSession call; a
// superseded load (a reconnect landing mid-load) stands down at its next await.
let loadSeq = 0;
// While a merge replay is in flight (loadSession) the session's notifications
// land here instead of the store: the seam against the painted messages is
// only known once the batch is complete. Released with the request, on
// success and failure alike.
let replaySink: { sessionId: string; items: CapturedUpdate[] } | null = null;
// Child session id → parent session id, for the subagents this connection
// announced (`subagent_update`): updates addressed to a child route to its
// transcript, never to the parent's. Cleared with the connection's state.
const childParent = new Map<string, string>();
// Cursors announced by `cursor_update`, keyed by opaque cursor id. An entry
// remembers the user message it anchors and whether it is rewindable; fork
// cursors (capabilities.fork) stamp their id on the message instead.
const cursors = new Map<string, { messageId: string; rewind: boolean }>();
// A pending standard rewind waiting for its text-only replacement prompt:
// the kind decides the boundary chip; the text is the prompt to send.
let pendingRewind: {
  kind: "edit" | "retry";
  sessionId: string;
  text: string;
} | null = null;
// A captured replay that never answers must not hold the session's live
// stream hostage: past this the capture is abandoned like a failed load.
const REPLAY_CAPTURE_TIMEOUT_MS = 30_000;
let pollTimer: ReturnType<typeof setTimeout> | null = null;
// Discovery cadence: a progressive backoff ladder while the list keeps
// arriving UNCHANGED (a steady 4s poll costs a radio wake-up every tick on
// a phone — battery spec 2026-11), reset to the bottom by any visible change,
// any manual probe, and every foreground return.
const POLL_LADDER_MS = [4000, 8000, 15000, 30000];
let pollStep = 0;
// Generation guard for the one-shot poll chain: stopPolling/visibility
// changes bump it, and a chain that wakes after a bump (or after the
// profile vanished) stands down instead of re-arming — otherwise an
// await-spanning refresh would resurrect a poll the disconnect already
// stopped.
let pollGen = 0;
let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
let reconnectAttempt = 0;
// When the in-flight openConnection() attempt started (0 = none). wakeProbe
// uses it to recognize a connect attempt wedged past its 15s deadline.
let connectingSince = 0;
// >0 while a tryReconnect() call is in flight (stamped on entry, cleared in
// its finally). A fired reconnect timer leaves a dead id behind, so
// "!reconnectTimer" alone can't see the wedge where the timer callback
// itself hangs — wakeProbe also treats an attempt that outlived every
// legitimate budget (10s discovery fetch + 15s WS deadline) as stuck.
let reconnectRunSince = 0;
const RECONNECT_RUN_WEDGE_MS = 45_000;
// Last time the ACP socket delivered a session/update (0 = never). Fresh
// traffic proves liveness better than any probe — wakeProbe skips its ping
// while a turn is streaming, so a loaded-but-slow tunnel never gets a
// healthy connection torn down for answering slowly.
let lastWireActivityAt = 0;
const WIRE_ACTIVITY_FRESH_MS = 30_000;
// Consecutive network-level discovery failures. A phone's network stack
// takes a moment after launch — the first failed poll means "not yet",
// not "hub down"; only DISCOVERY_FAIL_THRESHOLD in a row earn the banner.
let discoveryFailures = 0;
const DISCOVERY_FAIL_THRESHOLD = 3;

// Locally retired sessions (a close from this client or the
// $/zcode/session_closed broadcast): sessionId → closed-at. The 4s
// discovery poll wholesale-replaces the list, and the hub's cache can
// still carry the sid for one heartbeat (or an in-flight poll answered
// before the close landed) — without the tombstone the row paints back as
// a ghost. A tombstone lapsing (or a USER resume clearing it) lets the
// session back in.
const closedSessionTombstones = new Map<string, number>();
const CLOSE_TOMBSTONE_MS = 60_000;

// The bridge's answer to an "auto" session/load of a conversation it retired:
// history was replayed as asked, but discovery was NOT re-armed — retire the
// tab locally and do not retry (REMOTE-CLIENTS "Closing a session").
function sessionClosedAnswer(result: unknown): boolean {
  return (
    (result as { _meta?: { zcode?: { sessionClosed?: unknown } } } | null)
      ?._meta?.zcode?.sessionClosed === true
  );
}

function isSessionTombstoned(sessionId: string): boolean {
  const closedAt = closedSessionTombstones.get(sessionId);
  if (closedAt === undefined) return false;
  if (Date.now() - closedAt >= CLOSE_TOMBSTONE_MS) {
    closedSessionTombstones.delete(sessionId);
    return false;
  }
  return true;
}

// Hide tombstoned closes from an incoming discovery list (see the
// tombstone's comment). Instances whose sessions all filter out keep their
// row — the hub owns membership; this only hides retired conversations.
function filterClosedSessions(list: HubInstance[]): HubInstance[] {
  if (closedSessionTombstones.size === 0) return list;
  let any = false;
  for (const sid of closedSessionTombstones.keys()) {
    if (!isSessionTombstoned(sid)) continue;
    any = true;
  }
  if (!any) return list;
  return list.map((i) => ({
    ...i,
    sessions: (i.sessions ?? []).filter(
      (s) => !isSessionTombstoned(s.sessionId),
    ),
  }));
}

// Connection-level failures are transient by design: the reconnect loop
// (and its banner) own that story, and a successful reconnect replays the
// session back to freshness. Only settled failures deserve a notice.
function isTransientConnError(e: unknown): boolean {
  if (e instanceof HubApiError) return e.network;
  const msg = e instanceof Error ? e.message : String(e);
  return (
    msg.includes("connection closed") || msg.includes("connection not open")
  );
}

function stopReconnect(): void {
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
}

// Optimistically merge a just-created session into the discovery list: add
// it to its instance (creating the instance row if discovery hasn't seen it
// yet) so it renders before the first prompt promotes it.
function mergeCreatedSession(
  instances: HubInstance[],
  created: {
    instanceId: string;
    sessionId: string;
    workspace: string;
    // The instance's engine when discovery has not seen the row yet.
    backendKind?: string;
  },
): HubInstance[] {
  const session: HubSessionInfo = {
    sessionId: created.sessionId,
    updatedAt: Date.now(),
  };
  const idx = instances.findIndex((i) => i.id === created.instanceId);
  if (idx === -1)
    return [
      ...instances,
      {
        id: created.instanceId,
        workspace: created.workspace,
        origin: "serve",
        ...(created.backendKind ? { backendKind: created.backendKind } : {}),
        sessions: [session],
      },
    ];
  const inst = instances[idx];
  if (inst.sessions.some((x) => x.sessionId === session.sessionId))
    return instances;
  const next = [...instances];
  next[idx] = {
    ...inst,
    workspace: inst.workspace ?? created.workspace,
    sessions: [...inst.sessions, session],
  };
  return next;
}

// The ladder's change-detector for discovery answers: the hub's heartbeat
// view moves only when a bridge mutates, so most polls re-deliver the
// byte-identical list. Compares the fields the list renders (identity,
// workspace, origin, and per-session id/title/status/updatedAt) — unknown
// additive wire fields are deliberately NOT compared: the contract is
// additive-only, and a field this app does not read cannot change what the
// screen shows, so it must not reset the backoff.
function sameDiscoveryList(a: HubInstance[], b: HubInstance[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  return a.every((inst, i) => {
    const other = b[i];
    if (
      inst.id !== other.id ||
      inst.workspace !== other.workspace ||
      inst.origin !== other.origin ||
      inst.backendKind !== other.backendKind ||
      inst.startedAt !== other.startedAt
    )
      return false;
    const sa = inst.sessions ?? [];
    const sb = other.sessions ?? [];
    if (sa.length !== sb.length) return false;
    return sa.every((s, j) => {
      const t = sb[j];
      return (
        s.sessionId === t.sessionId &&
        s.title === t.title &&
        s.status === t.status &&
        s.updatedAt === t.updatedAt
      );
    });
  });
}

// The profile matching the book's active entry (first entry as fallback).
function activeProfile(
  servers: SavedServer[],
  activeId: string | null,
): ConnectionProfile | null {
  const s = servers.find((x) => x.id === activeId) ?? servers[0];
  return s ? { hubUrl: s.hubUrl, token: s.token } : null;
}

// Background work belongs to the connection that reported it: a new socket
// replays whatever is still live. Returns the patch and drops the child →
// parent index with it. For leaving the instance — a same-instance reconnect
// keeps the finished tasks (`backgroundReconnectPatch`).
function backgroundResetPatch(): Partial<AppState> {
  childParent.clear();
  cursors.clear();
  pendingRewind = null;
  return { background: {}, childTranscripts: {}, subagentSheet: null };
}

// The server queue view belongs to the connection that reported it too: a
// new socket is pushed the current one, and a prompt that was on the wire is
// dead — the reconnect replay rebuilds the truth. A queue edit in progress
// survives a reconnect (the composer still holds the rewrite and the lock is
// ours) but not a connection-level teardown — the lock it left is released
// once the next view shows it.
function queueViewResetPatch(): Partial<AppState> {
  // Suggestions and draft completions belong to the socket that reported them
  // as much as the queue view does.
  return {
    serverQueues: {},
    sendingPrompts: {},
    queueBusy: {},
    suggestions: null,
    prediction: null,
  };
}

function queueResetPatch(): Partial<AppState> {
  return { ...queueViewResetPatch(), queueEditing: null };
}

// Input prediction timing (ADR-0011 R7): a typing pause of roughly 600–800ms
// is upstream's own trigger; 25s is its recommended client cap.
const PREDICTION_PAUSE_MS = 650;
const PREDICTION_TIMEOUT_MS = 25_000;

// This editor's identity for the queue edit lock. Upstream keys the lock to
// one editor per window and keeps it across reloads, so a reload can
// recognise — and release — the lock it left behind.
function loadQueueEditorId(): string {
  const fresh = () => `ed-${Math.random().toString(36).slice(2)}${Date.now().toString(36)}`;
  try {
    const key = "zcode-queue-editor-id";
    const have = sessionStorage.getItem(key);
    if (have) return have;
    const id = fresh();
    sessionStorage.setItem(key, id);
    return id;
  } catch {
    return fresh();
  }
}
let queueEditorId: string | null = null;
const queueEditorIdOf = (): string => (queueEditorId ??= loadQueueEditorId());

// Session/connection-scoped reset shared by disconnect, server switch and
// active-server delete. Quota data clears too — it belongs to the hub being
// left, not to the instance connection.
function connectionResetPatch(): Partial<AppState> {
  return {
    connState: "idle",
    instanceId: null,
    activeSessionId: null,
    messages: [],
    pendingPrompts: {},
    ...queueResetPatch(),
    heldChoice: null,
    suggestions: null,
    prediction: null,
    changeDetail: null,
    planEntries: null,
    permissions: {},
    elicitations: {},
    notice: null,
    replayCursor: null,
    hasMore: false,
    totalMessages: null,
    loadingEarlier: false,
    configOptions: [],
    currentModeId: null,
    usage: null,
    cacheHit: null,
    turnStats: null,
    availableCommands: [],
    usageStats: null,
    quotaPools: null,
    quotaDock: null,
    usageStatsAt: null,
    sessionStates: {},
    ...backgroundResetPatch(),
    quotaUnavailable: false,
    fsCapable: false,
    quotaCapable: false,
    rewindCursor: null,
    cumulativeUsage: null,
    pageMarkerCapable: false,
    rewindMark: null,
    loadingSession: false,
    isRunning: false,
    liveTps: null,
    // Configuration state describes ONE machine, so it is re-probed on the
    // next hub rather than carried across. Two things make that mandatory:
    // the in-flight install polling and the reset-card session name a provider
    // whose card may have changed underneath us, and `configSupported` only
    // re-probes while it is still null — a stale false from an older hub would
    // permanently report "no settings API" against one that has it.
    //
    // `pendingRestart` is the one that can do damage rather than mislead: it is
    // "THIS bridge owes a restart". Left set across a hub switch, the next
    // machine's screens offer a restart whose backend never had the write —
    // and accepting it cancels that machine's in-flight turns for nothing.
    appUpdateInstall: null,
    resetCards: null,
    resetProviderId: null,
    resetNonce: null,
    resetIdempotencyKey: null,
    resetEligible: [],
    resetCredentials: true,
    resetBusy: false,
    resetNextTryAt: null,
    pendingRestart: false,
    // The capability verdict and every payload are re-read from the NEXT hub,
    // not carried over from this one. `configSupported` matters most: a false
    // left behind by an older hub would make the entry screen report "this hub
    // has no settings API" against a hub that does, and the probe only runs
    // when the value is still null — so a stale false is permanent.
    configSupported: null,
    configLoading: false,
    configError: null,
    configAll: null,
    configModels: null,
    configSkills: null,
    configMcp: null,
    configHooks: null,
    configAgents: null,
    configUsage: null,
    configUsageRange: "7d",
    configPlatformUsage: null,
    configPlatformUsageRange: "7d",
    configPlatformUsageSupported: true,
    configBackups: null,
    configAppUpdate: null,
    configWorkflows: null,
    configWorkflowScope: "project",
    configWorkflowGate: null,
    workflowHub: null,
    workflowActiveRuns: null,
    workflowRecentRuns: null,
    workflowHubError: null,
    workflowHubLoading: false,
    workflowRunTarget: null,
    composerPrefill: null,
    // Engine state describes the hub being left too: what its bridges
    // announced, and which of its engines may be picked.
    instanceCaps: {},
    ...enginesSliceState,
  };
}

export const useAppStore = create<AppState>((set, get) => {
  function hub(): HubClient | null {
    const p = get().profile;
    return p ? new HubClient(p.hubUrl, p.token) : null;
  }

  // True while a session/prompt WE sent is in flight. Turn-end notifications
  // ($/zcode/turnState) arrive before the prompt response; those turns flush
  // their queue in runPrompt's finally, so the notification path must not
  // double-flush (it only handles restored/foreign turns).
  let localPromptActive = false;

  // Sessions whose attach is in flight (the standard `running` snapshot
  // carrying `_meta.zcode.loading`): the idle snapshot that closes the attach
  // is not a turn end. Cleared by the first real running snapshot, so a
  // resume INTO a running turn still reads as finished when that turn ends.
  const attachLoading = new Set<string>();

  // Sum of `token_usage` updates received during the current turn, for the
  // active session. Cleared when a real new running turn opens; consumed and
  // applied by the idle snapshot that ends it.
  let turnTokenUsage: TokenUsage | null = null;

  // Latest non-loading V2 `state_update` phase observed per session. V2
  // `session/resume` emits the authoritative `state_update` snapshot AFTER
  // `loadSession` computes `replayMeta.turnActive` (covering compaction
  // windows and turns that started mid-resume), so a non-loading snapshot
  // received during a resume outranks `replayMeta.turnActive`.
  let stateUpdateSeq = 0;
  const lastNonLoadingState = new Map<
    string,
    { seq: number; running: boolean }
  >();

  // Fold a turn's usage block (the turn-end broadcast a NEW bridge attaches
  // for attach-only clients) into the title-bar readouts. Turns without cache
  // numbers keep the previous rate; tps needs output tokens plus a wall time
  // (absent on foreign turns from an old bridge).
  // `tps` is the rate the bridge publishes (bridge ADR-0037, 2026-12-11):
  // the client only displays it. On an older bridge it is absent and the
  // rate is divided here instead — by `llmMs`, the bridge-measured LLM-only
  // clock (wall time minus the union of tool-execution windows), when
  // present, so tool-heavy turns stop diluting the rate; else by the wall
  // time. `seconds` stays the displayed wall duration.
  function applyTurnUsage(
    sessionId: string,
    usage: unknown,
    seconds?: number,
    llmMs?: number,
    tps?: number,
  ): void {
    const hit = cacheHitRate(usage);
    const v = usage as {
      outputTokens?: unknown;
      inputTokens?: unknown;
      thoughtTokens?: unknown;
      cachedReadTokens?: unknown;
      cachedWriteTokens?: unknown;
    } | null;
    const outTok = typeof v?.outputTokens === "number" ? v.outputTokens : 0;
    const llmSecs = llmMs != null && llmMs > 0 ? llmMs / 1000 : null;
    const denom = llmSecs ?? (seconds != null && seconds > 0 ? seconds : null);
    const patch: Partial<AppState> = {};
    if (hit !== null) patch.cacheHit = hit;
    if (outTok > 0 && denom != null) {
      // The turn's summed `token_usage`: the completed work's token detail
      // (counters it does not report are left out).
      const count = (x: unknown) => (typeof x === "number" && x > 0 ? x : undefined);
      const tokens = {
        ...(count(v?.inputTokens) !== undefined ? { input: count(v!.inputTokens) } : {}),
        ...(count(v?.thoughtTokens) !== undefined ? { thought: count(v!.thoughtTokens) } : {}),
        ...(count(v?.cachedReadTokens) !== undefined
          ? { cacheRead: count(v!.cachedReadTokens) }
          : {}),
        ...(count(v?.cachedWriteTokens) !== undefined
          ? { cacheWrite: count(v!.cachedWriteTokens) }
          : {}),
      };
      patch.turnStats = {
        tps:
          typeof tps === "number" && tps > 0 ? Math.round(tps) : Math.round(outTok / denom),
        outputTokens: outTok,
        seconds: Math.round((seconds ?? 0) * 10) / 10,
        ...(Object.keys(tokens).length > 0 ? { tokens } : {}),
      };
    }
    if (Object.keys(patch).length === 0) return;
    set((s) => (s.activeSessionId === sessionId ? patch : {}));
  }

  // Single flush point for the pending queue: after a local turn settles,
  // after a restored (bridged) turn ends, and when an attach lands. The
  // check-then-run is synchronous, so concurrent callers stay safe.
  function flushPending(): void {
    // The optimistic bubble inserted below must see every ARRIVED update:
    // a turn's trailing chunks precede its settle notification on the wire
    // but may still sit in applyUpdate's 120ms batch — inserting first
    // would land the queued message in the middle of the finished turn.
    flushUpdateBatch();
    const s = get();
    if (s.connState !== "open" || !s.activeSessionId) return;
    if (s.loadingSession || s.isRunning) return;
    const next = s.pendingPrompts[s.activeSessionId]?.[0];
    if (next == null) return;
    // An image draft only goes out on a path that starts a turn at once (see
    // sendPrompt); the drafts behind it keep their turn.
    if (next.images.length > 0 && routingOf(s.serverQueues[s.activeSessionId]) !== "startNow")
      return;
    setQueue(s.activeSessionId, s.pendingPrompts[s.activeSessionId].slice(1));
    void get().runPrompt(next);
  }

  // Every queue mutation goes through here so state and localStorage stay in
  // sync (drafts must survive switches/restarts). Empty queues drop the key.
  function setQueue(sid: string, next: PromptDraft[]): void {
      set((state) => {
        const map = { ...state.pendingPrompts };
        if (next.length > 0) map[sid] = next;
        else delete map[sid];
        savePending(map);
        return { pendingPrompts: map };
      });
    }

  // A prompt on the wire is answered: its sending row goes, and the prompt
  // comes back for the caller to paint. Undefined when nothing of the kind
  // was on the wire — a prompt that went out optimistically, or a row the
  // session's teardown already dropped.
  function dropSending(sessionId: string, bubbleId: string): SendingPrompt | undefined {
    const list = get().sendingPrompts[sessionId];
    const sending = list?.find((p) => p.id === bubbleId);
    if (!sending) return undefined;
    const rest = list!.filter((p) => p.id !== bubbleId);
    set((s) => {
      const sendingPrompts = { ...s.sendingPrompts };
      if (rest.length > 0) sendingPrompts[sessionId] = rest;
      else delete sendingPrompts[sessionId];
      return { sendingPrompts };
    });
    return sending;
  }

  // An attach landed: re-read the server queue (it moved while the session
  // was away or the socket was down — a topic subscribed earlier pushes
  // nothing on its own) and hand the outbox over.
  function settleAttach(sessionId: string): void {
    set({ suggestions: null, prediction: null });
    void get().refreshServerQueue(sessionId);
    refreshTurnSummaries(sessionId);
    flushPending();
  }

  // A turn's file-change summary reaches the holders of the moment only (a
  // live `_zcode_turn_summary`); an attach reads back the ones that finished
  // while this client was away, onto the transcript that just landed.
  function refreshTurnSummaries(sessionId: string): void {
    const conn = acp;
    if (!conn || sessionId !== get().activeSessionId) return;
    void conn
      .request("_zcode/turn_summaries", { sessionId })
      .then((result) => {
        if (acp !== conn || get().activeSessionId !== sessionId) return;
        const summaries = (result as { summaries?: unknown } | null)?.summaries;
        if (!Array.isArray(summaries)) return;
        set((s) => {
          let messages = s.messages;
          for (const summary of summaries) {
            const r = applyOne(messages, {
              sessionUpdate: "_zcode_turn_summary",
              ...(summary as Record<string, unknown>),
            });
            if (r?.messages) messages = r.messages;
          }
          return messages === s.messages ? {} : { messages };
        });
        if (summaries.length > 0) cacheActiveSnapshot();
      })
      .catch(() => undefined);
  }

  // ---- input prediction (ADR-0011 R7) ----
  //
  // Upstream's phone remote control (docs/web-remote-control/
  // mobile-input-prediction.md): a typing pause asks for a continuation of
  // the draft; only the newest answer counts, only a confident one is shown,
  // and anything that goes wrong is simply no hint — a prediction is a
  // suggestion, never an error. Every request costs a model call, so the
  // pause is what keeps the cost down.

  let predictionSeq = 0;
  let predictionTimer: ReturnType<typeof setTimeout> | null = null;

  function clearPrediction(): void {
    // Voids the request in flight: its answer will no longer be the newest.
    predictionSeq += 1;
    if (predictionTimer) {
      clearTimeout(predictionTimer);
      predictionTimer = null;
    }
    if (get().prediction) set({ prediction: null });
  }

  function requestPrediction(draft: string): void {
    const conn = acp;
    const sessionId = get().activeSessionId;
    if (predictionTimer) {
      clearTimeout(predictionTimer);
      predictionTimer = null;
    }
    // The draft moved: what was on offer continued something else.
    if (get().prediction) set({ prediction: null });
    if (!conn || !sessionId || !draft.trim() || get().loadingSession) return;
    const seq = ++predictionSeq;
    predictionTimer = setTimeout(() => {
      predictionTimer = null;
      let expired = false;
      // A little longer than upstream's own 20s model cap, so its degradation
      // lands before we stop listening.
      const cap = setTimeout(() => (expired = true), PREDICTION_TIMEOUT_MS);
      conn
        .request("_zcode/input_prediction", { sessionId, draft, requestId: String(seq) })
        .then(
          (result) => {
            clearTimeout(cap);
            if (expired || seq !== predictionSeq || get().activeSessionId !== sessionId) return;
            const r = result as {
              decision?: unknown;
              requestId?: unknown;
              candidates?: Array<{ text?: unknown }>;
            } | null;
            if (r?.decision !== "show" || String(r.requestId ?? "") !== String(seq)) return;
            const text = r.candidates?.[0]?.text;
            if (typeof text !== "string" || !text) return;
            set({ prediction: { sessionId, draft, text } });
          },
          () => clearTimeout(cap),
        );
    }, PREDICTION_PAUSE_MS);
  }

  // ---- the server prompt queue (ADR-0011 R6) ----
  //
  // While connected upstream's queue is the only source of what is queued:
  // the bridge pushes its view (`_zcode/queue_changed`) and forwards edits
  // (`_zcode/queue/*`). The local pendingPrompts are the outbox for what
  // cannot reach it yet.

  // Store a pushed or answered view unless it says what the stored one
  // already says (every upstream control patch re-sends the whole view while
  // a turn runs). Returns true when the view changed.
  function applyQueueView(sessionId: string, raw: unknown): boolean {
    if (raw == null) return false;
    const next = parseQueueView(raw);
    if (sameQueueView(get().serverQueues[sessionId], next)) return false;
    set((s) => ({ serverQueues: { ...s.serverQueues, [sessionId]: next } }));
    const editing = get().queueEditing;
    if (
      editing &&
      editing.sessionId === sessionId &&
      !editing.lockSeen &&
      next.queue.items.some(
        (item) =>
          item.queueItemId === editing.queueItemId &&
          item.editLock?.editorId === queueEditorIdOf(),
      )
    ) {
      set({ queueEditing: { ...editing, lockSeen: true } });
    }
    return true;
  }

  // A lock this editor holds with no edit state for it is a leftover (the app
  // died mid-edit): upstream keeps it until some end releases it.
  function releaseOrphanEditLocks(sessionId: string): void {
    const editing = get().queueEditing;
    for (const item of get().serverQueues[sessionId]?.queue.items ?? []) {
      if (item.editLock?.editorId !== queueEditorIdOf()) continue;
      if (editing?.sessionId === sessionId && editing.queueItemId === item.queueItemId)
        continue;
      void runQueueCommand(sessionId, "_zcode/queue/releaseEdit", {
        queueItemId: item.queueItemId,
      });
    }
  }

  // A queue command's rejection, in the user's terms. An item already gone or
  // a lock already released is the state the command asked for: nothing to
  // say, the refreshed view shows it.
  function notifyQueueFailure(reason: string | undefined): void {
    const notice =
      reason === "queue.itemMissing" || reason === "queue.editLockMissing"
        ? null
        : reason === "guard.queueItemEditLocked"
          ? "notice.queueItemLocked"
          : reason === "guard.queueEditLockLost"
            ? "notice.queueEditLockLost"
            : reason === "guard.queuePromotionBusy" || reason === "guard.queueItemReserved"
              ? "notice.queuePromotionBusy"
              : reason === "proto.staleRevision"
                ? "notice.queueStale"
                : "notice.queueFailed";
    if (notice) set({ notice });
  }

  type QueueOutcome =
    | { ok: true; ack?: { status?: string; reasonCode?: string } }
    | { ok: false; reason?: string; silent: boolean };

  // One `_zcode/queue/*` command: the answer's view replaces the stored one.
  // A rejection re-reads the view (another client may have moved the queue
  // under the command) and carries upstream's reason for the caller to name;
  // one that died with its connection is silent.
  async function runQueueCommand(
    sessionId: string,
    method: string,
    params: Record<string, unknown>,
  ): Promise<QueueOutcome> {
    const conn = acp;
    if (!conn || get().connState !== "open") return { ok: false, silent: true };
    const key = queueBusyKey(
      sessionId,
      method,
      typeof params.queueItemId === "string" ? params.queueItemId : undefined,
    );
    set((s) => ({ queueBusy: { ...s.queueBusy, [key]: true } }));
    try {
      const result = (await conn.request(method, {
        sessionId,
        ...params,
      })) as { ack?: { status?: string; reasonCode?: string }; view?: unknown } | null;
      if (acp !== conn) return { ok: false, silent: true };
      applyQueueView(sessionId, result?.view);
      return { ok: true, ack: result?.ack };
    } catch (e) {
      const silent = acp !== conn;
      if (!silent) void get().refreshServerQueue(sessionId);
      const reason = e instanceof AcpRequestError ? e.data?.reasonCode : undefined;
      return {
        ok: false,
        silent,
        reason: typeof reason === "string" ? reason : undefined,
      };
    } finally {
      if (acp === conn) {
        set((s) => {
          if (!s.queueBusy[key]) return {};
          const queueBusy = { ...s.queueBusy };
          delete queueBusy[key];
          return { queueBusy };
        });
      }
    }
  }

  // Run a queue command the user asked for and report its rejection — unless
  // it died with its connection, which is the banner's to explain.
  async function userQueueCommand(
    sessionId: string,
    method: string,
    params: Record<string, unknown>,
  ): Promise<QueueOutcome> {
    const out = await runQueueCommand(sessionId, method, params);
    if (!out.ok && !out.silent) notifyQueueFailure(out.reason);
    return out;
  }

  // The ids of what is queued right now — what a held-queue choice is asked
  // against (upstream refuses one made against a queue that has since moved).
  const heldQueueIds = (sessionId: string): string[] =>
    (get().serverQueues[sessionId]?.queue.items ?? []).map((item) => item.queueItemId);

  // The composer's send while a queued item is being rewritten in place.
  // "edited": the rewrite landed. "retry": refused for a passing reason — the
  // edit stays open with its text back in the composer. "invalid": the target
  // left the queue (or its lock changed hands) — the text is owed as a new
  // message.
  async function submitQueueEdit(
    editing: NonNullable<AppState["queueEditing"]>,
    text: string,
  ): Promise<"edited" | "retry" | "invalid"> {
    const { sessionId, queueItemId } = editing;
    const item = get().serverQueues[sessionId]?.queue.items.find(
      (i) => i.queueItemId === queueItemId,
    );
    const ours = queueEditorIdOf();
    const lockTheirs = !!item?.editLock && item.editLock.editorId !== ours;
    // The lock ACK and its view are not ordered, so an absent lock counts as
    // lost only once a view has confirmed ours.
    const lockLost = editing.lockSeen && !item?.editLock;
    if (!item || lockTheirs || lockLost) {
      set({ queueEditing: null });
      return "invalid";
    }
    set({ queueEditing: { ...editing, phase: "saving" } });
    const out = await runQueueCommand(sessionId, "_zcode/queue/edit", {
      queueItemId,
      newText: text,
      editorId: ours,
    });
    if (get().queueEditing?.queueItemId !== queueItemId) {
      // Cancelled while the save was in flight: a rewrite that did not land
      // is still owed to the composer.
      if (!out.ok || out.ack?.status === "noop") {
        prefillSeq += 1;
        set({ composerPrefill: { text, nonce: prefillSeq } });
      }
      return "edited";
    }
    const reason = out.ok ? undefined : out.reason;
    const gone =
      (out.ok && out.ack?.status === "noop") ||
      reason === "queue.itemMissing" ||
      reason === "guard.queueEditLockLost" ||
      reason === "guard.queueItemNotEditable";
    if (!out.ok && !gone) {
      set({ queueEditing: { ...editing, phase: "editing" } });
      prefillSeq += 1;
      set({ composerPrefill: { text, nonce: prefillSeq } });
      if (!out.silent) notifyQueueFailure(out.reason);
      return "retry";
    }
    set({ queueEditing: null });
    return gone ? "invalid" : "edited";
  }

  /**
   * The instance's workspace label from the hub list, or undefined when the
   * list is stale/missing this instance. Callers that must send a cwd
   * (session/load's SDK schema requires one) fall back to "/" — safe because
   * the bridge ignores the load cwd entirely: session roots are
   * backend-authoritative, never taken from the client.
   */
  function instanceWorkspace(): string | undefined {
    const s = get();
    const inst = s.instances.find((i) => i.id === s.instanceId);
    const ws = inst?.workspace;
    return ws && ws !== "/" ? ws : undefined;
  }

  function startPolling(): void {
    pollStep = 0; // reset ladder on fresh attach
    pollGen++; // retire any chain left by a previous session
    void get().refreshInstances(); // the list must paint now, not on the first tick
    schedulePoll();
  }

  function stopPolling(): void {
    pollGen++; // stands down any chain awaiting its fetch right now
    if (pollTimer) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
  }

  // Discovery polls ride a one-shot timer re-armed after every answer: an
  // interval cannot express the ladder, and the next delay is only known
  // once the previous answer has been compared (refreshInstances sets the
  // step; awaiting it first keeps the arm honest). No-ops while the page is
  // hidden (applyVisibility owns that half; an idle-but-visible desktop
  // still learns of remote changes within the ladder's ceiling).
  function schedulePoll(): void {
    if (pollTimer) clearTimeout(pollTimer);
    pollTimer = null;
    if (
      typeof document !== "undefined" &&
      document.visibilityState !== "visible"
    )
      return;
    if (!get().profile) return; // torn down (disconnect / switch) mid-flight
    const delay = POLL_LADDER_MS[Math.min(pollStep, POLL_LADDER_MS.length - 1)];
    const gen = pollGen;
    pollTimer = setTimeout(() => {
      pollTimer = null;
      void (async () => {
        await get().refreshInstances();
        if (gen !== pollGen) return; // torn down/backgrounded mid-await
        schedulePoll();
      })();
    }, delay);
  }

  // Shared connection teardown for the hub-level transitions (disconnect /
  // switch server / delete active server): everything those paths do besides
  // their own state reset.
  function teardownConnection(): void {
    stopPolling();
    stopReconnect();
    connSeq++; // invalidate any in-flight connection events
    acp?.close();
    acp = null;
    pendingResponds.clear();
    pendingElicitResponds.clear();
    reconnectAttempt = 0;
    dropQueuedUpdates();
  }

  // Replay bursts hundreds of updates in one go; batching them into a single
  // store write keeps render cost O(bursts) instead of O(chunks).
  let updateQueue: { sessionId: string; u: SessionUpdate; meta?: unknown }[] =
    [];
  // Subagent children fold on the same tick as the parent's batch.
  let childQueue: { childId: string; u: SessionUpdate; meta?: unknown }[] = [];
  let flushTimer: ReturnType<typeof setTimeout> | null = null;
  // While a session/load_earlier request is in flight its updates must be
  // PREPENDED, not appended — buffer them until the request resolves.
  let collectingEarlier = false;
  let earlierBuffer: { sessionId: string; u: SessionUpdate; meta?: unknown }[] =
    [];
  // Page updates (marked earlierPage) arriving OUTSIDE the collection window
  // — the load_earlier response already landed. They are replay content by
  // construction, never live, so they must not fall into applyUpdate (that
  // lands them at the tail: older messages appended after the newest ones).
  // Hold them briefly so a burst coalesces into ONE prepended segment.
  let latePageBuffer: {
    sessionId: string;
    u: SessionUpdate;
    meta?: unknown;
  }[] = [];
  let latePageTimer: ReturnType<typeof setTimeout> | null = null;

  // Legacy bridges (< PAGE_MARKER_BRIDGE_VERSION) cannot mark page updates,
  // and any bridge's load_earlier response may overtake its own page
  // notifications on the wire (the bridge dispatches them fire-and-forget).
  // On a marker-capable bridge the marker alone routes the stragglers into
  // the late-page buffer (prepended). Without a marker the collection window
  // must survive the response and stay open until the page's burst goes
  // quiet — closing it on the response appends the rest of the page after the
  // newest message, which reads as a middle chunk of an old session landing
  // at the end.
  const EARLIER_WINDOW_QUIET_MS = 600;
  const EARLIER_WINDOW_CAP_MS = 20_000;
  let earlierStreamLastAt = 0;

  function dropQueuedUpdates(): void {
    updateQueue = [];
    childQueue = [];
    collectingEarlier = false;
    earlierBuffer = [];
    latePageBuffer = [];
    if (flushTimer) {
      clearTimeout(flushTimer);
      flushTimer = null;
    }
    if (latePageTimer) {
      clearTimeout(latePageTimer);
      latePageTimer = null;
    }
  }

  // Prepends whatever late page updates accumulated as its own oldest-first
  // segment, mirroring loadEarlier's assembly (messages only; same seam
  // dedupe against the current head). Stale sessions are dropped.
  function flushLatePage(): void {
    latePageTimer = null;
    const page = latePageBuffer;
    latePageBuffer = [];
    if (page.length === 0) return;
    set((state) => {
      const sid = state.activeSessionId;
      if (!sid) return {};
      let segment: ChatMessage[] = [];
      let mine = false;
      for (const { sessionId, u, meta } of page) {
        if (sessionId !== sid) continue;
        mine = true;
        const r = applyOne(segment, u, meta);
        if (r?.messages) segment = r.messages;
      }
      if (!mine || segment.length === 0) return {};
      let rest = state.messages;
      if (rest.length && segment[segment.length - 1].id === rest[0].id) {
        // Seam dedupe: the same message split across pages.
        const seam = segment[segment.length - 1];
        segment = segment.slice(0, -1);
        if (segment.length === 0) return {};
        rest = [
          { ...seam, parts: [...seam.parts, ...rest[0].parts] },
          ...rest.slice(1),
        ];
      }
      return { messages: [...segment, ...rest] };
    });
  }

  // Closes the legacy (unmarked-page) collection window once the update stream
  // has gone quiet, the hard cap fires, or our own prompt starts — the page is
  // over and anything still arriving is live content that must append. The
  // caller assembles the buffered page after this resolves.
  function settleEarlierWindow(): Promise<void> {
    return new Promise((resolve) => {
      const capAt = Date.now() + EARLIER_WINDOW_CAP_MS;
      const step = () => {
        const now = Date.now();
        if (
          now - earlierStreamLastAt >= EARLIER_WINDOW_QUIET_MS ||
          now >= capAt ||
          localPromptActive
        ) {
          collectingEarlier = false;
          resolve();
          return;
        }
        setTimeout(step, 200);
      };
      setTimeout(step, 200);
    });
  }

  // Snapshots the active session into the replay cache, turn or no turn: a
  // view left mid-turn must re-enter from what was on screen, not from the
  // last quiet moment before the turn. Such a snapshot is flagged unsettled
  // — mid-turn messages are partial, and the optimistic prompt bubble may
  // never reach the bridge — so it never skips the reconcile. A snapshot
  // taken while the link is down is unsettled for the same reason: a prompt
  // that died with the socket may still have run. Skipped while
  // loadingSession: a replay/reconcile is mid-flight and the store holds a
  // half-applied history.
  function cacheActiveSnapshot(): void {
    const s = get();
    if (!s.activeSessionId || s.loadingSession) return;
    writeSessionCache(s.activeSessionId, {
      messages: s.messages,
      planEntries: s.planEntries,
      replayCursor: s.replayCursor,
      hasMore: s.hasMore,
      totalMessages: s.totalMessages,
      lastMessageId: snapshotTailId(s.messages),
      configOptions: s.configOptions,
      currentModeId: s.currentModeId,
      usage: s.usage,
      cacheHit: s.cacheHit,
      turnStats: s.turnStats,
      settled:
        !s.isRunning && !localPromptActive && s.connState === "open",
    });
  }

  // Applies (or re-applies) whatever arrived since the last batch. Called by
  // the 120ms coalescing timer and synchronously by flushPending, which must
  // not let the optimistic bubble overtake already-received turn content.
  function flushUpdateBatch(): void {
    if (flushTimer) {
      clearTimeout(flushTimer);
      flushTimer = null;
    }
    const batch = updateQueue;
    const children = childQueue;
    updateQueue = [];
    childQueue = [];
    if (batch.length === 0 && children.length === 0) return;
    set((state) => {
      let childTranscripts = state.childTranscripts;
      if (children.length > 0) {
        // Each child folds its own batch in order; only the children that
        // changed get a new array (the sheet subscribes per child).
        const edited = new Map<string, ChatMessage[]>();
        for (const { childId, u: upd, meta } of children) {
          const base = edited.get(childId) ?? state.childTranscripts[childId] ?? [];
          const r = applyOne(base, upd, meta);
          if (r?.messages) edited.set(childId, r.messages);
        }
        if (edited.size > 0) {
          childTranscripts = { ...state.childTranscripts, ...Object.fromEntries(edited) };
        }
      }
      let messages = state.messages;
      let planEntries = state.planEntries;
      let configOptions = state.configOptions;
      let currentModeId = state.currentModeId;
      let usage = state.usage;
      let availableCommands = state.availableCommands;
      for (const { sessionId: sid, u: upd, meta } of batch) {
        if (state.activeSessionId !== sid) continue;
        const r = applyOne(messages, upd, meta);
        if (!r) continue;
        if (r.messages) messages = r.messages;
        if (r.planEntries !== undefined) planEntries = r.planEntries;
        if (r.configOptions) configOptions = r.configOptions;
        if (r.currentModeId !== undefined) currentModeId = r.currentModeId;
        if (r.usage) usage = r.usage;
        if (r.availableCommands) availableCommands = r.availableCommands;
      }
      return {
        messages,
        planEntries,
        configOptions,
        currentModeId,
        usage,
        availableCommands,
        ...(childTranscripts !== state.childTranscripts ? { childTranscripts } : {}),
      };
    });
    if (batch.length > 0) cacheActiveSnapshot();
  }

  function applyUpdate(
    sessionId: string,
    u: SessionUpdate,
    meta?: unknown,
  ): void {
    updateQueue.push({ sessionId, u, meta });
    scheduleUpdateFlush();
  }

  // A subagent child's update (addressed to the child session id) folds into
  // that child's read-only transcript on the same coalescing tick.
  function applyChildUpdate(
    childId: string,
    u: SessionUpdate,
    meta?: unknown,
  ): void {
    childQueue.push({ childId, u, meta });
    scheduleUpdateFlush();
  }

  function scheduleUpdateFlush(): void {
    if (flushTimer) return;
    flushTimer = setTimeout(() => {
      flushTimer = null;
      flushUpdateBatch();
    }, 120);
  }

  // Whether `update`'s terminal belongs to a background task this session
  // already lists (the background list owns its bytes and exit; the
  // transcript card is left alone).
  function isBackgroundTerminal(sessionId: string, update: SessionUpdate): boolean {
    const terminalId =
      typeof update.terminalId === "string" ? update.terminalId : "";
    if (!terminalId) return false;
    return (get().background[sessionId]?.tasks ?? []).some(
      (t) => t.type === "terminal" && t.terminalId === terminalId,
    );
  }

  // Background work is session-level state, not transcript: it applies at
  // once, outside the page/replay buffers above (a resume replays the live
  // items after the transcript, so nothing here is replay-shaped).
  function applyBackground(sessionId: string, update: SessionUpdate): void {
    // A subagent's announcement (it carries capabilities; a mirror update
    // does not) precedes a full replay of its transcript — on a resume, to
    // that connection alone. What the client held for the child is
    // superseded, live frames still queued included.
    if (update.sessionUpdate === "subagent_update" && update.capabilities !== undefined) {
      const childId = typeof update.sessionId === "string" ? update.sessionId : "";
      if (childId) {
        childQueue = childQueue.filter((c) => c.childId !== childId);
        if (get().childTranscripts[childId]) {
          const childTranscripts = { ...get().childTranscripts };
          delete childTranscripts[childId];
          set({ childTranscripts });
        }
      }
    }
    const prev = get().background[sessionId] ?? EMPTY_BACKGROUND;
    const next = applyBackgroundUpdate(prev, update);
    if (next !== prev) {
      for (const t of next.tasks) {
        if (t.type === "subagent") childParent.set(t.sessionId, sessionId);
      }
    }
    if (next === prev) return;
    set((s) => ({ background: { ...s.background, [sessionId]: next } }));
  }

  // Tracks one `cursor_update`: the anchor rides only the first update;
  // `capabilities.rewind` object = rewindable (held), `null` = withdrawn,
  // absent = keep the existing verdict. Fork cursors keep the id on the
  // anchored message (replay.ts stamps it) and never hold a rewind cursor.
  function applyCursorUpdate(sessionId: string, update: SessionUpdate): void {
    if (sessionId !== get().activeSessionId) return;
    const cursorId = typeof update.cursorId === "string" ? update.cursorId : "";
    if (!cursorId) return;
    const anchor = objValue(update.anchor);
    const anchorMessage =
      anchor?.type === "user_message" &&
      typeof anchor.messageId === "string" &&
      anchor.messageId
        ? anchor.messageId
        : null;
    const caps = objValue(update.capabilities);
    const hasRewind = caps !== null && "rewind" in caps;
    const rewindCap = caps?.rewind;
    const entry = cursors.get(cursorId);
    const messageId = anchorMessage ?? entry?.messageId ?? null;
    if (!messageId) return;
    const rewind =
      hasRewind && typeof rewindCap === "object" && rewindCap !== null
        ? true
        : hasRewind
          ? false
          : (entry?.rewind ?? false);
    if (hasRewind && !rewind) {
      const held = get().rewindCursor;
      if (held?.cursorId === cursorId) set({ rewindCursor: null });
      cursors.set(cursorId, { messageId, rewind: false });
      return;
    }
    cursors.set(cursorId, { messageId, rewind });
    if (rewind) {
      set({ rewindCursor: { cursorId, messageId } });
    }
  }

  // `session_rewound`: remove the anchored user message and every entity
  // after it; discard the rewound cursor and every cursor anchored to a
  // removed entity; clear a cached resume watermark naming a removed
  // message. The composer is untouched.
  function applySessionRewound(sessionId: string, update: SessionUpdate): void {
    if (sessionId !== get().activeSessionId) return;
    // Earlier frames still sitting in the coalescing batch belong before the
    // cut; apply them first so the truncation removes the tail they built.
    flushUpdateBatch();
    const cursorId = typeof update.cursorId === "string" ? update.cursorId : "";
    if (!cursorId) return;
    const held = get().rewindCursor;
    const anchored =
      cursors.get(cursorId)?.messageId ??
      (held?.cursorId === cursorId ? held.messageId : null);
    if (!anchored) {
      if (held?.cursorId === cursorId) set({ rewindCursor: null });
      return;
    }
    const messages = get().messages;
    const cut = messages.findIndex(
      (m) => m.id === anchored || m.mid === anchored,
    );
    if (cut < 0) return;
    const removedIds = new Set<string>();
    for (const m of messages.slice(cut)) {
      removedIds.add(m.id);
      if (m.mid) removedIds.add(m.mid);
    }
    const truncated = messages.slice(0, cut);
    for (const [cid, c] of [...cursors]) {
      if (cid === cursorId || removedIds.has(c.messageId)) cursors.delete(cid);
    }
    if (held && (held.cursorId === cursorId || removedIds.has(held.messageId))) {
      set({ rewindCursor: null });
    }
    const patch: Partial<AppState> = {
      messages: truncated,
      planEntries: null,
      rewindMark: {
        kind: pendingRewind?.kind ?? "edit",
        at: cut,
      },
    };
    // Background work, background terminals and child transcripts are
    // bridge-owned session state, not transcript: a rewind leaves them alone.
    // Clear a cached resume watermark that names a removed message.
    const cached = readSessionCache(sessionId);
    if (cached && cached.lastMessageId && removedIds.has(cached.lastMessageId)) {
      writeSessionCache(sessionId, { ...cached, lastMessageId: null });
    }
    set(patch);
    cacheActiveSnapshot();
  }

  // Patch or remove (change → null) one task of a session's list; no store
  // write when the task is gone or nothing changed.
  function updateBackgroundTask(
    sessionId: string,
    task: BackgroundTask,
    change: (t: BackgroundTask) => BackgroundTask | null,
  ): void {
    const id = taskItemId(task);
    set((s) => {
      const state = s.background[sessionId];
      if (!state) return {};
      let changed = false;
      const tasks = state.tasks.flatMap((t) => {
        if (taskItemId(t) !== id) return [t];
        const next = change(t);
        if (next === null || next !== t) changed = true;
        return next === null ? [] : [next];
      });
      if (!changed) return {};
      return { background: { ...s.background, [sessionId]: { ...state, tasks } } };
    });
  }

  // What a new socket to the SAME instance does with the background work: the
  // live items go with the connection that reported them (the resume replays
  // them), and nothing replays what FINISHED — this record is all a finished
  // task is, so it stays. That record is the task history; it used to go with
  // a full reset on every socket open, and a phone reconnects each time it
  // wakes, so the history could only ever be read on the desktop (which keeps
  // the view across a reload of the same session). Child transcripts, queued
  // child frames and the child → parent index follow their task.
  function backgroundReconnectPatch(): Partial<AppState> {
    const { background, childTranscripts, subagentSheet } = get();
    const kept: Record<string, BackgroundState> = {};
    for (const [sessionId, state] of Object.entries(background)) {
      const tasks = state.tasks.filter((t) => !isTaskLive(t));
      if (tasks.length === 0) continue;
      kept[sessionId] =
        tasks.length === state.tasks.length ? state : { tasks, listed: null };
    }
    const keptChildren = new Set<string>();
    childParent.clear();
    for (const [sessionId, state] of Object.entries(kept)) {
      for (const t of state.tasks) {
        if (t.type === "subagent") {
          childParent.set(t.sessionId, sessionId);
          keptChildren.add(t.sessionId);
        }
      }
    }
    childQueue = childQueue.filter((c) => keptChildren.has(c.childId));
    const transcripts: Record<string, ChatMessage[]> = {};
    for (const [childId, rows] of Object.entries(childTranscripts)) {
      if (keptChildren.has(childId)) transcripts[childId] = rows;
    }
    return {
      background: kept,
      childTranscripts: transcripts,
      subagentSheet:
        subagentSheet != null && keptChildren.has(subagentSheet) ? subagentSheet : null,
    };
  }

  // A turn ended while the local prompt was still being answered (V2).
  const turnEndedWhileLocal = new Set<string>();

  // One standard rewind request: `session/rewind` with the held cursor. On
  // success the text-only replacement prompt goes out at once; `-32602`
  // drops the stale cursor and refreshes the view; other failures unlock.
  async function beginRewind(
    sid: string,
    cursorId: string,
    kind: "edit" | "retry",
    text: string,
  ): Promise<void> {
    const conn = acp;
    if (!conn) return;
    set({ isRunning: true });
    pendingRewind = { kind, sessionId: sid, text };
    try {
      await conn.request("session/rewind", { sessionId: sid, cursorId });
      const send = pendingRewind;
      pendingRewind = null;
      if (get().activeSessionId !== sid) return;
      set({ isRunning: false, liveTps: null });
      if (send) {
        await get().runPrompt({ text: send.text, images: [] });
      }
    } catch (e) {
      pendingRewind = null;
      if (get().activeSessionId !== sid) return;
      set({ isRunning: false, liveTps: null });
      if (e instanceof AcpRequestError && e.code === -32602) {
        // The cursor was unknown or no longer rewindable: nothing was
        // cancelled or cut. Drop the stale cursor and refresh the view.
        if (get().rewindCursor?.cursorId === cursorId) {
          cursors.delete(cursorId);
          set({ rewindCursor: null });
        }
        await get().loadSession(sid);
      } else if (!isTransientConnError(e)) {
        set({ notice: `rewind failed: ${(e as Error).message}` });
      }
    }
  }

  // Turn end: the spinner goes, the view is cached, the quota dock refreshes
  // and the queued follow-up goes out (ADR-0011: V2 answers `session/prompt`
  // at insertion, so the idle snapshot — not the prompt response — ends the
  // turn for the sender too).
  function settleTurnEnd(sessionId: string): void {
    if (sessionId !== get().activeSessionId) return;
    set({ isRunning: false, liveTps: null });
    cacheActiveSnapshot();
    void get().refreshQuotaDock();
    flushPending();
  }

  // ---- connection lifecycle ----

  // Bridge-wide broadcasts keep per-session activity for the session list
  // (awaiting confirmation > running > just finished > idle).
  function setActivity(
    sessionId: string,
    patch:
      | Partial<SessionActivity>
      | ((prev: SessionActivity) => Partial<SessionActivity>),
  ): void {
    set((state) => {
      const prev: SessionActivity = state.sessionStates[sessionId] ?? {
        running: false,
        awaitingPermission: false,
      };
      const next = {
        ...prev,
        ...(typeof patch === "function" ? patch(prev) : patch),
      };
      if (
        next.running === prev.running &&
        next.awaitingPermission === prev.awaitingPermission &&
        next.finishedAt === prev.finishedAt
      ) {
        return {};
      }
      return { sessionStates: { ...state.sessionStates, [sessionId]: next } };
    });
  }

  function buildApprovalContext(
    params: Record<string, unknown>,
  ): ApprovalContext | undefined {
    return resolveApprovalContext(params, get().messages);
  }

  // A V2 permission request carries the tool call it is about. The live
  // tool_call_update may still sit in the coalescing batch, or never have
  // reached this transcript (the ask was re-delivered after a reconnect, or
  // the card's update is held behind a page load); fold the subject in so
  // the transcript shows the card the dialog asks about. A card that exists
  // is the live path's to update — the subject is the request's view of the
  // call, not the stream's. Skipped during a replay: that rebuilds the
  // transcript, and its held updates build the card after.
  function foldPermissionToolCall(
    sessionId: string,
    toolCall: Record<string, unknown> | null,
  ): void {
    const toolCallId = typeof toolCall?.toolCallId === "string" ? toolCall.toolCallId : "";
    if (!toolCallId || sessionId !== get().activeSessionId || get().loadingSession) return;
    if (findToolCallPart(get().messages, toolCallId)) return;
    set((s) => {
      const r = applyOne(s.messages, {
        sessionUpdate: "tool_call_update",
        status: "pending",
        ...toolCall,
      });
      return r?.messages ? { messages: r.messages } : {};
    });
    cacheActiveSnapshot();
  }

  // Parses an elicitation/create form into renderable fields: the bridge's
  // buildAskUserElicitationForm shape (`q_<i>` enum/array + `q_<i>_other`
  // free-text companion) and the plan-approval form (single `approval` enum
  // field whose `description` carries the full plan markdown). The skip
  // sentinel option is dropped — an unanswered field IS the skip (the
  // bridge's parser treats absent as skipped).
  function parseElicitationForm(params: Record<string, unknown>): {
    sessionId: string;
    message: string;
    fields: ElicitField[];
  } | null {
    const sessionId = String(params.sessionId ?? "");
    const message = typeof params.message === "string" ? params.message : "";
    const schema = params.requestedSchema as
      { properties?: Record<string, unknown> } | undefined;
    const props = schema?.properties;
    if (!sessionId || typeof props !== "object" || props === null) return null;
    const fields: ElicitField[] = [];
    for (const key of Object.keys(props)) {
      if (key.endsWith("_other")) continue;
      const prop = props[key] as
        | {
            type?: unknown;
            title?: unknown;
            description?: unknown;
            oneOf?: Array<{ const?: unknown; title?: unknown }>;
            items?: { anyOf?: Array<{ const?: unknown; title?: unknown }> };
          }
        | undefined;
      if (!prop || typeof prop !== "object") continue;
      const variants = Array.isArray(prop.oneOf)
        ? prop.oneOf
        : Array.isArray(prop.items?.anyOf)
          ? (prop.items!.anyOf as Array<{ const?: unknown; title?: unknown }>)
          : null;
      if (!variants) continue; // not a question field (additive schema)
      const options = variants
        .filter((v) => typeof v.const === "string" && v.const !== "__skip__")
        .map((v) => ({
          value: v.const as string,
          label: typeof v.title === "string" ? v.title : (v.const as string),
        }));
      fields.push({
        key,
        otherKey:
          typeof props[`${key}_other`] === "object" ? `${key}_other` : null,
        question: typeof prop.title === "string" ? prop.title : key,
        description:
          typeof prop.description === "string" && prop.description.trim()
            ? prop.description
            : undefined,
        multi: prop.type === "array",
        options,
      });
    }
    if (fields.length === 0) return null;
    return { sessionId, message, fields };
  }

  // The local half of a remote close — ours (closeRemoteSession) or another
  // client's ($/zcode/session_closed broadcast): tombstone the sid, drop its
  // discovery row, leave the conversation if we are looking at it, forget
  // its cache. Idempotent, so the broadcast racing our own close's response
  // is harmless.
  function retireSessionLocally(sessionId: string): void {
    closedSessionTombstones.set(sessionId, Date.now());
    set((state) => {
      const unreadBySession = { ...state.unreadBySession };
      delete unreadBySession[sessionId];
      return {
        instances: state.instances.map((i) => ({
          ...i,
          sessions: (i.sessions ?? []).filter(
            (s) => s.sessionId !== sessionId,
          ),
        })),
        unreadBySession,
      };
    });
    // Its background work and subagent transcripts go with it.
    set((s) => {
      const bg = s.background[sessionId];
      if (!bg) return {};
      const background = { ...s.background };
      delete background[sessionId];
      const childTranscripts = { ...s.childTranscripts };
      for (const t of bg.tasks) {
        if (t.type === "subagent") delete childTranscripts[t.sessionId];
      }
      return { background, childTranscripts };
    });
    // Its server queue view and its prompts on the wire go with it; an edit
    // under way on one of the items ends here (the queue itself is upstream's
    // to drop).
    if (get().queueEditing?.sessionId === sessionId) set({ queueEditing: null });
    set((s) => {
      if (!s.serverQueues[sessionId] && !s.sendingPrompts[sessionId]) return {};
      const serverQueues = { ...s.serverQueues };
      const sendingPrompts = { ...s.sendingPrompts };
      delete serverQueues[sessionId];
      delete sendingPrompts[sessionId];
      return { serverQueues, sendingPrompts };
    });
    if (get().activeSessionId === sessionId) get().closeSession();
    set({ notice: "notice.sessionClosed" });
    removeSessionCache(sessionId);
  }

  function scheduleReconnect(): void {
    const s = get();
    if (!s.profile || !s.instanceId) return;
    stopReconnect();
    const delay = Math.min(30000, 1000 * 2 ** reconnectAttempt++);
    set({ connState: "reconnecting" });
    reconnectTimer = setTimeout(() => void tryReconnect(), delay);
  }

  // Liveness probe for wake: the bridge's SDK answers unknown methods with an
  // immediate -32601, so ANY settle (even a rejection) within the timeout
  // proves the round-trip works. Only silence — or a locally-refused send —
  // means the socket is a zombie.
  function probeAlive(timeoutMs: number): Promise<boolean> {
    const conn = acp;
    if (!conn) return Promise.resolve(false);
    return new Promise((resolve) => {
      let settled = false;
      const done = (alive: boolean) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(alive);
      };
      const timer = setTimeout(() => done(false), timeoutMs);
      conn.request("_zcode/ping").then(
        () => done(true),
        (e: Error) => done(e.message !== "connection not open"),
      );
    });
  }

  // Deep sleep on Android routinely kills the socket without ever delivering
  // onclose in the WebView: connState stays "open", every request silently
  // vanishes, and nothing schedules a reconnect. On foreground, probe the
  // pipe; a zombie is torn down exactly like an unexpected close so the
  // reconnect loop (and its replay) recover the session automatically.
  // Belt-and-braces for the same freeze in mid-(re)connect: an attempt wedged
  // past its deadline, or a "reconnecting" with no timer left, gets the same
  // teardown — without this the connect() timeout is the only way out.
  function teardownZombieConnection(): void {
    connSeq++;
    acp?.close();
    acp = null;
    connectingSince = 0;
    reconnectRunSince = 0;
    pendingResponds.clear();
    pendingElicitResponds.clear();
    set({ permissions: {}, elicitations: {}, sessionStates: {} });
    // Whatever was torn down has already kept the user waiting; restart the
    // backoff from the bottom so recovery is a 1s retry, not another 30s.
    reconnectAttempt = 0;
    scheduleReconnect();
  }

  async function wakeProbe(): Promise<void> {
    const s = get();
    if (!s.profile || !s.instanceId) return;
    if (s.connState === "open") {
      if (Date.now() - lastWireActivityAt < WIRE_ACTIVITY_FRESH_MS) return;
      if (await probeAlive(5000)) return;
      if (get().connState !== "open") return; // closed meanwhile — loop has it
      teardownZombieConnection();
      return;
    }
    if (
      (s.connState === "connecting" &&
        connectingSince > 0 &&
        Date.now() - connectingSince > 30_000) ||
      (s.connState === "reconnecting" &&
        (!reconnectTimer ||
          (reconnectRunSince > 0 &&
            Date.now() - reconnectRunSince > RECONNECT_RUN_WEDGE_MS)))
    ) {
      teardownZombieConnection();
    }
  }

  // Stamps reconnectRunSince around the body so wakeProbe can recognize a
  // wedged attempt (see the comment on the variable).
  async function tryReconnect(): Promise<void> {
    reconnectRunSince = Date.now();
    try {
      await tryReconnectInner();
    } finally {
      reconnectRunSince = 0;
    }
  }

  async function tryReconnectInner(): Promise<void> {
    const s = get();
    if (!s.profile || !s.instanceId) return;
    // Probe: a hard-killed bridge lingers in the heartbeat view for up to 30s,
    // which would keep the reconnect loop retrying a dead instance.
    await s.refreshInstances({ probe: true });
    // Re-read after the await: the hub/instance may have changed meanwhile.
    const cur = get();
    if (
      !cur.profile ||
      cur.profile !== s.profile ||
      cur.instanceId !== s.instanceId
    )
      return;
    // Hub unreachable or discovery failed (phone just woke, network not yet
    // ready): instance liveness is UNKNOWN, not "gone" — retry in place
    // instead of bouncing the user out of the session. Only a successful
    // listing that lacks the instance proves it gone.
    if (cur.hubOffline || cur.instancesError) {
      scheduleReconnect();
      return;
    }
    const still = cur.instances.some((i) => i.id === s.instanceId);
    if (!still) {
      // Instance gone: its sessions are gone too (contract).
      connSeq++;
      acp?.close();
      acp = null;
      dropQueuedUpdates();
      set({
        connState: "idle",
        instanceId: null,
        activeSessionId: null,
        messages: [],
        planEntries: null,
        permissions: {},
        elicitations: {},
        notice: "notice.instanceGone",
        fsCapable: false,
        quotaCapable: false,
        pageMarkerCapable: false,
        rewindCursor: null,
        cumulativeUsage: null,
        rewindMark: null,
        replayCursor: null,
        hasMore: false,
        totalMessages: null,
        loadingEarlier: false,
        configOptions: [],
        currentModeId: null,
        usage: null,
        cacheHit: null,
        turnStats: null,
        availableCommands: [],
        // usageStats stays (hub-level quota, not instance-scoped) — nothing
        // re-fetches it here, so clearing would blank the card until the
        // next app start.
        sessionStates: {},
        ...backgroundResetPatch(),
        ...queueResetPatch(),
        loadingSession: false,
        isRunning: false,
        liveTps: null,
      });
      reconnectAttempt = 0;
      return;
    }
    await openConnection(cur.profile, cur.instanceId!);
  }

  /**
   * The resume flow behind resumeProjectSession (user) and reviveDeadInstance
   * (auto): POST the store id to the hub — it incubates (or, under Desktop
   * Presence, reuses) the workspace's serve bridge — then attach on whichever
   * instance came back. The intent decides the close-tombstone contract on
   * both legs. A USER re-launch clears the local tombstone and passes the
   * hub's gate (close retires, it never deletes). An AUTO respawn leaves the
   * tombstone alone, declares itself on the POST and on the attach load, and
   * takes the hub's 409 "session closed" as the answer — the conversation
   * was closed from another surface, so retire it locally instead of
   * failing or respawning it (the resurrection the stone exists to prevent).
   * `engine` names the engine the session belongs to (server ADR-0040) — the
   * hub then incubates, or reuses, that engine's bridge for the workspace.
   */
  async function resumeSession(
    workspacePath: string,
    sessionId: string,
    intent: SessionIntent,
    engine?: string,
  ): Promise<boolean> {
    const client = hub();
    if (!client) return false;
    if (intent === "user") {
      // Manual re-launch from history: drop the local tombstone so the
      // resumed row renders instead of being filtered as a stale ghost.
      closedSessionTombstones.delete(sessionId);
    }
    let created: HubCreateInstanceResult;
    try {
      created = await client.createInstance(
        workspacePath,
        sessionId,
        intent,
        engine,
      );
    } catch (e) {
      if (intent === "auto" && e instanceof HubApiError && e.status === 409) {
        retireSessionLocally(sessionId);
        return false;
      }
      set({
        notice:
          e instanceof HubApiError && e.status === 403
            ? "notice.projectUnknown"
            : `resume session failed: ${e instanceof Error ? e.message : String(e)}`,
      });
      return false;
    }
    // Discovery refresh (best-effort) so the instance shows in the lists.
    void get()
      .refreshInstances()
      .catch(() => undefined);
    await get().connectInstance(created.id, sessionId, { intent });
    // The attach (session/load) sets activeSessionId synchronously before it
    // issues the request, so a non-null id is the same signal the old caller
    // used — kept explicit here rather than inferred from the route swap.
    if (get().connState !== "open" || !get().activeSessionId) {
      // POST succeeded but the WS never opened (or the auto attach learned
      // the conversation was closed and retired it); scheduleReconnect owns
      // the connection retry. Surface it or pick() silently restores its
      // buttons — except for the retirement, which already said its piece.
      if (!isSessionTombstoned(sessionId)) {
        set({ notice: "resume session failed: instance connection failed" });
      }
      return false;
    }
    return true;
  }

  /**
   * Respawn the bridge behind the current session after the hub proved it
   * gone ("unknown instance" / "bridge unreachable" on a session-bound
   * call). Same path as manually re-opening the session: createInstance
   * incubates a serve bridge for the workspace, which reconnects AND
   * re-attaches (replay included), so the caller just retries on the NEW
   * instanceId. The stale local instance list still carries the dead
   * instance's workspace — the hub no longer lists it, so refreshing first
   * would erase the one fact the respawn needs. Single-flight: concurrent
   * failures (e.g. a listing + a file window) share one respawn. AUTO
   * intent: a serve bridge self-exits right after its last session is closed
   * remotely, which is exactly how this path gets triggered — the hub's
   * close tombstone must refuse the respawn (409) rather than resurrect the
   * conversation the user just closed elsewhere.
   */
  async function reviveDeadInstance(): Promise<string | null> {
    if (reviveInFlight) return reviveInFlight;
    const s = get();
    if (!s.profile || !s.activeSessionId || !s.instanceId) return null;
    const instanceId = s.instanceId;
    const current = s.instances.find((i) => i.id === instanceId);
    const workspace = current?.workspace;
    if (!workspace) return null;
    const sessionId = s.activeSessionId;
    // The respawn must run the SAME engine (server ADR-0040): the store id
    // belongs to the engine the dead bridge announced at attach — a default
    // bridge could not load it.
    const engine =
      s.instanceCaps[instanceId]?.engine?.kind ?? current?.backendKind;
    reviveInFlight = resumeSession(workspace, sessionId, "auto", engine)
      .then((ok) => (ok ? get().instanceId : null))
      .catch(() => null);
    try {
      return await reviveInFlight;
    } finally {
      reviveInFlight = null;
    }
  }

  async function openConnection(
    profile: ConnectionProfile,
    instanceId: string,
  ): Promise<void> {
    stopReconnect();
    const mySeq = ++connSeq;
    acp?.close();
    const stale = () => mySeq !== connSeq;
    const conn = new AcpConnection(profile.hubUrl, profile.token, instanceId, {
      onState: (state) => {
        if (stale()) return;
        if (state === "open") {
          reconnectAttempt = 0;
          connectingSince = 0;
          lastWireActivityAt = Date.now();
          // Activity is broadcast-only: a fresh connection knows nothing
          // until events arrive (active session's turnActive is restored by
          // loadSession's replay). Stale notices (e.g. from the dropped
          // connection's failed requests) die with it — the replay has
          // already superseded whatever they complained about. Background
          // work keeps its finished tasks and drops the live ones (the resume
          // replays those); the queue view resets. A queue edit in progress
          // stays (its lock is ours).
          set({
            connState: "open",
            sessionStates: {},
            ...backgroundReconnectPatch(),
            ...queueViewResetPatch(),
            notice: null,
          });
        } else if (state === "closed") {
          if (get().instanceId === instanceId) {
            // The pending permission/elicitation requests die with the
            // socket; don't leave dead dialogs that silently swallow taps.
            // Broadcast activity is equally untrustworthy now.
            pendingResponds.clear();
            pendingElicitResponds.clear();
            set({
              permissions: {},
              elicitations: {},
              sessionStates: {},
            });
            scheduleReconnect();
          }
        }
      },
      onUpdate: (sessionId, update, meta) => {
        if (stale()) return;
        lastWireActivityAt = Date.now();
        // Standard rewind cursors and the rewind cut apply at once: they are
        // session state, never transcript content to batch.
        if (update.sessionUpdate === "cursor_update") {
          applyCursorUpdate(sessionId, update);
          const caps = objValue(update.capabilities);
          const isFork =
            caps !== null && !("rewind" in caps) && caps.fork != null;
          if (!isFork) return;
          // Fork cursors still stamp the anchored user message's cursorId in
          // the replay projection below.
        } else if (update.sessionUpdate === "session_rewound") {
          applySessionRewound(sessionId, update);
          return;
        }
        // Token accounting is kept outside the update batch: `token_usage`
        // must reach the idle snapshot that follows it, and the cumulative
        // total replaces wholesale.
        if (update.sessionUpdate === "token_usage") {
          if (sessionId === get().activeSessionId && get().isRunning) {
            const usage = objValue(update.usage);
            if (usage) {
              turnTokenUsage = turnTokenUsage
                ? addUsage(turnTokenUsage, usage as TokenUsage)
                : (usage as TokenUsage);
            }
          }
          return;
        }
        if (update.sessionUpdate === "usage_update") {
          if (sessionId === get().activeSessionId && "cumulativeUsage" in update) {
            const raw = update.cumulativeUsage;
            set({
              cumulativeUsage:
                typeof raw === "object" && raw !== null
                  ? (raw as CumulativeUsage)
                  : null,
            });
          }
        }
        if (update.sessionUpdate === "session_info_update") {
          if (typeof update.title === "string" && update.title) {
            const title = update.title;
            set((state) => ({
              instances: state.instances.map((i) =>
                i.id === get().instanceId
                  ? {
                      ...i,
                      sessions: (i.sessions ?? []).map((s) =>
                        s.sessionId === sessionId ? { ...s, title } : s,
                      ),
                    }
                  : i,
              ),
            }));
          }
        }
        if (BACKGROUND_KINDS.has(update.sessionUpdate)) {
          if (
            update.sessionUpdate === "terminal_update" ||
            update.sessionUpdate === "terminal_output_chunk"
          ) {
            const owned = isBackgroundTerminal(sessionId, update);
            const registration =
              update.sessionUpdate === "terminal_update" &&
              !("exitStatus" in update) &&
              ("output" in update ||
                objValue(objValue(update._meta)?.zcode)?.taskId !== undefined);
            if (owned || registration) {
              applyBackground(sessionId, update);
              // A background list's terminal owns its frames; the
              // transcript path leaves the cards alone.
              return;
            }
            // A foreground terminal frame: nothing background to fold; it
            // flows to the tool card through the update batch.
          } else {
            applyBackground(sessionId, update);
          }
        }
        // Page updates ride the earlier buffer; live-turn updates streaming
        // during the page request append normally instead of being prepended
        // to the top with the page. On a marker-capable bridge (0.44.1+) the
        // bridge marks pages on the update's own _meta (same placement as the
        // tool-fold flags; notification-level meta as a fallback); an older
        // bridge sends unmarked pages, so everything buffers as before.
        // Marked updates arriving OUTSIDE the window are still replay, never
        // live — they take the late-page buffer (prepended), never the tail.
        const marked =
          isEarlierPageMeta((update as { _meta?: unknown })._meta) ||
          isEarlierPageMeta(meta);
        if (
          collectingEarlier &&
          sessionId === get().activeSessionId &&
          (!get().pageMarkerCapable || marked)
        ) {
          earlierBuffer.push({ sessionId, u: update, meta });
          earlierStreamLastAt = Date.now();
          return;
        }
        if (marked) {
          latePageBuffer.push({ sessionId, u: update, meta });
          if (!latePageTimer) {
            latePageTimer = setTimeout(() => {
              latePageTimer = null;
              flushLatePage();
            }, 120);
          }
          return;
        }
        // A merge replay in flight holds this session's notifications back
        // from the store; loadSession applies them once the batch is complete.
        if (replaySink && replaySink.sessionId === sessionId) {
          replaySink.items.push({ u: update, meta });
          return;
        }
        applyUpdate(sessionId, update, meta);
      },
      // An update addressed to a subagent child session (the connection
      // asks before routing): its transcript only — never the parent's
      // activity, unread badge or turn state.
      isChildSession: (sessionId) => childParent.has(sessionId),
      onChildUpdate: (childId, update, meta) => {
        if (stale()) return;
        lastWireActivityAt = Date.now();
        applyChildUpdate(childId, update, meta);
      },
      onTurnState: (sessionId, running, turn) => {
        if (stale()) return;
        // A turn started (from here or another client): a completion on
        // offer was continuing a draft the conversation has moved past.
        if (running && get().prediction?.sessionId === sessionId) clearPrediction();
        // Every attach opens with a loading snapshot and closes with an idle
        // one (V1 sent no turn state on a load), so "just finished" and the
        // unread count name a turn this client saw RUNNING — opening a
        // session is not a turn that just ended.
        const loading = running && turn?.loading != null;
        const inAttach = attachLoading.has(sessionId);
        if (loading) attachLoading.add(sessionId);
        else {
          attachLoading.delete(sessionId);
          lastNonLoadingState.set(sessionId, {
            seq: ++stateUpdateSeq,
            running,
          });
        }
        const turnEnded = !running && !inAttach && get().sessionStates[sessionId]?.running === true;
        setActivity(
          sessionId,
          running
            ? {
                running: true,
                awaitingPermission: false,
                finishedAt: undefined,
              }
            : turnEnded
              ? {
                  running: false,
                  awaitingPermission: false,
                  finishedAt: Date.now(),
                }
              : // Not a turn end: keep whatever window an earlier real end opened.
                { running: false, awaitingPermission: false },
        );
        // Unread badge (requirements 0.4): a turn that settled in a session
        // the user is not looking at counts one unread event there. The
        // active session never counts — its viewport owns its own marker.
        if (turnEnded && sessionId !== get().activeSessionId) {
          set((s) => ({
            unreadBySession: {
              ...s.unreadBySession,
              [sessionId]: Math.min(
                (s.unreadBySession[sessionId] ?? 0) + 1,
                99,
              ),
            },
          }));
        }
        if (sessionId !== get().activeSessionId) return;
        if (running) {
          const wasRunning = get().isRunning;
          if (!wasRunning && !loading) {
            // A real new turn opens: no earlier turn's tokens carry in.
            turnTokenUsage = null;
          }
          // The bridge's live rate of the turn under way (bridge ADR-0037,
          // 2026-12-11). A running window opens on no reading — the first
          // lands some seconds in — so the previous turn's never shows there;
          // a snapshot that carries none keeps the one already shown (an
          // older bridge never has one, and an open question pauses the
          // bridge's publication).
          const liveTps =
            typeof turn?.tps === "number" && turn.tps > 0
              ? Math.round(turn.tps)
              : get().isRunning
                ? get().liveTps
                : null;
          if (!loading && get().notice?.startsWith("turn failed")) {
            set({ isRunning: true, notice: null, liveTps });
          } else {
            set({ isRunning: true, liveTps });
          }
          return;
        }
        // A turn that ended takes its live rate with it; the last turn's
        // readouts below are the figure it ended with.
        set({ liveTps: null });
        if (turn?.stopReason === "error") {
          const errMsg = turn.error?.trim();
          const notice =
            errMsg && errMsg.toLowerCase() !== "turn failed"
              ? `turn failed: ${errMsg}`
              : "turn failed";
          set({ notice });
        }
        // The turn's usage is the sum of the `token_usage` updates received
        // since it started (ACP 2.16.0): an attach-only client learns it for
        // turns driven from another surface too.
        const usage = turnTokenUsage;
        turnTokenUsage = null;
        if (usage != null) {
          applyTurnUsage(
            sessionId,
            usage,
            turn?.turnMs != null ? Math.max(turn.turnMs / 1000, 0.1) : undefined,
            turn?.llmMs,
            turn?.tps,
          );
        }
        // A turn that ended while this client's own prompt was still being
        // answered (V2 answers at insertion, so this is a sub-millisecond
        // race at worst) is settled by runPrompt once its response lands.
        if (localPromptActive) {
          turnEndedWhileLocal.add(sessionId);
          return;
        }
        settleTurnEnd(sessionId);
      },
      onQueueChanged: (sessionId, view) => {
        if (stale()) return;
        const wasRouting = routingOf(get().serverQueues[sessionId]);
        if (!applyQueueView(sessionId, view)) return;
        releaseOrphanEditLocks(sessionId);
        // A routing change can free an outbox draft (an image one waits for
        // a session that would start a turn with it).
        if (routingOf(get().serverQueues[sessionId]) !== wasRouting) flushPending();
      },
      onSuggestions: (sessionId, texts) => {
        if (stale()) return;
        // An empty list withdraws (the bridge sends one whenever it has
        // nothing confident to offer); at most three chips are shown.
        if (texts.length === 0) {
          if (get().suggestions?.sessionId === sessionId) set({ suggestions: null });
          return;
        }
        set({ suggestions: { sessionId, texts: texts.slice(0, 3) } });
      },
      onWorkflowListChanged: () => {
        if (stale()) return;
        get().refreshWorkflowHubIfLoaded();
      },
      onSessionClosed: (sessionId) => {
        if (stale()) return;
        retireSessionLocally(sessionId);
      },
      onServerRequest: (req, respond) => {
        if (stale()) return;
        if (req.method === "session/request_permission") {
          const sessionId = String(req.params.sessionId ?? "");
          const options = Array.isArray(req.params.options)
            ? (req.params.options as PermissionOption[])
            : [];
          const toolCall = permissionToolCall(req.params);
          // The card first, then the dialog that asks about it.
          foldPermissionToolCall(sessionId, toolCall);
          setActivity(sessionId, { awaitingPermission: true });
          set((s) => ({
            permissions: {
              ...s.permissions,
              [sessionId]: {
                requestId: req.id,
                sessionId,
                options: options.filter((o) => typeof o.optionId === "string"),
                context: buildApprovalContext(req.params),
              },
            },
          }));
          // respond is captured by answerPermission through the stored request id.
          pendingResponds.set(req.id, respond);
          // Foreground visibility: the approval sheet renders only inside its
          // own session — when the user is elsewhere in the app, announce the
          // ask once so a blocked approval never waits in silence (the
          // backgrounded/locked-phone case is the bridge's push, not ours).
          if (get().activeSessionId !== sessionId) {
            const raw = req.params as { toolName?: unknown };
            const title =
              (typeof toolCall?.title === "string" && toolCall.title) ||
              (typeof raw.toolName === "string" && raw.toolName) ||
              "tool";
            get().notify(`approval requested: ${title.slice(0, 60)}`);
          }
        } else if (req.method === "elicitation/create") {
          // AskUserQuestion / plan-approval form — the bridge's preferred
          // channel once any client advertises elicitation.form, which we
          // now declare ourselves in initialize (see AcpConnection).
          const parsed = parseElicitationForm(req.params);
          if (parsed) {
            setActivity(parsed.sessionId, { awaitingPermission: true });
            set((s) => ({
              elicitations: {
                ...s.elicitations,
                [parsed.sessionId]: { requestId: req.id, ...parsed },
              },
            }));
            pendingElicitResponds.set(req.id, respond);
            if (get().activeSessionId !== parsed.sessionId) {
              get().notify(
                `agent question: ${parsed.message.slice(0, 60) || "waiting for your answer"}`,
              );
            }
          } else {
            // Unparseable schema: decline rather than leave the request
            // dangling (first-response-wins; Zed may still answer).
            respond({ action: "decline" });
          }
        } else {
          // Other unsupported interaction. Deliberately NOT answered:
          // first-response-wins, and the primary editor client is always
          // attached (bridge lifetime = editor lifetime).
          set({ notice: "notice.unsupported" });
        }
      },
      onCancelRequest: (id) => {
        // We lost the Permission Race; drop the dialog(s) for this request.
        const cleared: string[] = [];
        set((s) => {
          const permissions = { ...s.permissions };
          const elicitations = { ...s.elicitations };
          for (const [sid, p] of Object.entries(permissions)) {
            if (p.requestId === id) {
              delete permissions[sid];
              cleared.push(sid);
            }
          }
          for (const [sid, e] of Object.entries(elicitations)) {
            if (e.requestId === id) {
              delete elicitations[sid];
              cleared.push(sid);
            }
          }
          return { permissions, elicitations };
        });
        for (const sid of cleared)
          setActivity(sid, { awaitingPermission: false });
        pendingResponds.delete(id);
        pendingElicitResponds.delete(id);
      },
    });
    acp = conn;
    connectingSince = Date.now();
    try {
      const init = await conn.connect();
      if (stale()) return;
      connectingSince = 0;
      set((s) => ({
        fsCapable: init.capabilities?._meta?.zcode?.fs === true,
        quotaCapable:
          typeof init.capabilities?.quota === "object" &&
          init.capabilities.quota !== null,
        pageMarkerCapable: bridgeSupportsPageMarker(init.info?.version),
        // Remembered per instance: a list row gates its entries on what the
        // row's own bridge advertised, not on the active connection's.
        instanceCaps: {
          ...s.instanceCaps,
          [instanceId]: instanceCapsOf(
            init,
            s.instances.find((i) => i.id === instanceId)?.backendKind,
          ),
        },
      }));
      const active = get().activeSessionId;
      if (active) {
        // Replay is the catch-up mechanism after any disconnect. It is
        // CLIENT-automatic: the conversation may have been closed from
        // another surface while the socket was down (the broadcast never
        // reached us), so the load declares "auto" intent — the bridge then
        // answers sessionClosed instead of re-arming discovery (ADR-0006's
        // re-arm is for a human picking the session) and loadSession
        // retires it locally.
        await get().loadSession(active, { intent: "auto" });
      }
    } catch (e) {
      connectingSince = 0;
      if (get().instanceId !== instanceId) return;
      if (e instanceof BridgeTooOldError) {
        // A bridge that cannot speak V2 keeps answering the same way: the
        // update prompt owns recovery (retryConnection, or another
        // instance), never a backoff loop.
        connSeq++;
        acp = null;
        pendingResponds.clear();
        pendingElicitResponds.clear();
        set({
          connState: "unsupported",
          permissions: {},
          elicitations: {},
          sessionStates: {},
          ...backgroundResetPatch(),
        });
        return;
      }
      scheduleReconnect();
    }
  }

  const pendingResponds = new Map<number, (result: unknown) => void>();
  const pendingElicitResponds = new Map<number, (result: unknown) => void>();

  // Scales the whole UI: every Tailwind text/size class is rem-based, so
  // overriding the root font size is enough. "small" keeps the browser
  // default (16px) — i.e. the pre-setting look.
  const FONT_SIZE_PX = { small: "16px", medium: "17.5px", large: "19px" };
  function applyFontSize(size: FontSize) {
    document.documentElement.style.fontSize = FONT_SIZE_PX[size];
  }

  return {
    profile: null,
    savedServers: [],
    activeServerId: null,
    manageOpen: false,
    terminalTarget: null,
    fileBrowserTarget: null,
    fontSize: "small" as FontSize,
    instances: [],
    instanceCaps: {},
    instancesError: null,
    instancesLoaded: false,
    hubOffline: false,
    connState: "idle",
    instanceId: null,
    activeSessionId: null,
    messages: [],
    pendingPrompts: loadPending(),
    sendingPrompts: {},
    serverQueues: {},
    queueBusy: {},
    queueEditing: null,
    heldChoice: null,
    suggestions: null,
    prediction: null,
    changeDetail: null,
    planEntries: null,
    isRunning: false,
    liveTps: null,
    permissions: {},
    elicitations: {},
    notice: null,
    toast: null,
    replayCursor: null,
    hasMore: false,
    totalMessages: null,
    loadingEarlier: false,
    configOptions: [],
    currentModeId: null,
    usage: null,
    cacheHit: null,
    turnStats: null,
    availableCommands: [],
    usageStats: null,
    quotaPools: null,
    quotaDock: null,
    usageStatsAt: null,
    sessionStates: {},
    background: {},
    childTranscripts: {},
    subagentSheet: null,
    quotaUnavailable: false,
    fsCapable: false,
    quotaCapable: false,
    pageMarkerCapable: false,
    rewindCursor: null,
    cumulativeUsage: null,
    rewindMark: null,
    loadingSession: false,
    pinnedSessions: loadPinnedSessions(),
    unreadBySession: {},
    workflowHub: null,
    workflowActiveRuns: null,
    workflowRecentRuns: null,
    workflowHubError: null,
    workflowHubLoading: false,
    workflowRunTarget: null,
    composerPrefill: null,
    ...configSliceState,
    ...enginesSliceState,

    init: () => {
      const book = loadServerBook();
      const fontSize = loadFontSize();
      applyFontSize(fontSize);
      // Seed the channel mirror and the state together, so a stored "preview"
      // is in effect before the first app-update read.
      const channel = loadUpdateChannel();
      seedUpdateChannel(channel);
      set({
        savedServers: book?.servers ?? [],
        activeServerId: book?.activeId ?? null,
        profile: book ? activeProfile(book.servers, book.activeId) : null,
        fontSize,
        updateChannel: channel,
      });
      if (book) {
        startPolling();
        // Plain HTTP (no instance connection needed); slow-moving data.
        void get().refreshUsageStats();
      }
    },

    connectToHub: (input) => {
      // Normalize before the upsert so "http://hub" and "http://hub/" land
      // on the same entry instead of duplicating it.
      const hubUrl = input.hubUrl.trim().replace(/\/+$/, "");
      const token = input.token.trim();
      const label = input.name?.trim();
      const servers = [...get().savedServers];
      const idx = servers.findIndex((x) => x.hubUrl === hubUrl);
      let activeId: string;
      if (idx >= 0) {
        // An empty name keeps the entry's own — reconnecting to a saved URL
        // must not clobber a custom display name with the host default.
        servers[idx] = {
          ...servers[idx],
          hubUrl,
          token,
          ...(label ? { name: label } : {}),
        };
        activeId = servers[idx].id;
      } else {
        const server: SavedServer = {
          id: newServerId(),
          name: label || defaultServerName(hubUrl),
          hubUrl,
          token,
        };
        servers.push(server);
        activeId = server.id;
      }
      saveServerBook({ servers, activeId });
      discoveryFailures = 0;
      dropTerminalLink();
      set({
        savedServers: servers,
        activeServerId: activeId,
        profile: { hubUrl, token },
        instances: [],
        instancesError: null,
        hubOffline: false,
        manageOpen: false,
        terminalTarget: null,
      });
      startPolling();
      void get().refreshUsageStats();
    },

    disconnectHub: () => {
      teardownConnection();
      dropTerminalLink();
      saveServerBook({ servers: get().savedServers, activeId: null });
      savePending({});
      set({
        activeServerId: null,
        profile: null,
        instances: [],
        instancesError: null,
        hubOffline: false,
        manageOpen: false,
        terminalTarget: null,
        ...connectionResetPatch(),
      });
    },

    switchServer: (id) => {
      const target = get().savedServers.find((x) => x.id === id);
      if (!target) return;
      teardownConnection();
      dropTerminalLink();
      saveServerBook({ servers: get().savedServers, activeId: id });
      savePending({});
      discoveryFailures = 0;
      set({
        activeServerId: id,
        profile: { hubUrl: target.hubUrl, token: target.token },
        instances: [],
        instancesError: null,
        hubOffline: false,
        manageOpen: false,
        terminalTarget: null,
        ...connectionResetPatch(),
      });
      startPolling();
      void get().refreshUsageStats();
    },

    saveServer: (entry) => {
      const s = get();
      const idx = s.savedServers.findIndex((x) => x.id === entry.id);
      if (idx === -1) return;
      const hubUrl = entry.hubUrl.trim().replace(/\/+$/, "");
      const servers = [...s.savedServers];
      servers[idx] = {
        ...entry,
        hubUrl,
        name: entry.name.trim() || defaultServerName(hubUrl),
      };
      saveServerBook({ servers, activeId: s.activeServerId });
      set({ savedServers: servers });
      if (entry.id === s.activeServerId) {
        // The live connection still points at the old URL/token — re-run the
        // switch path so the edit takes effect immediately.
        get().switchServer(entry.id);
      }
    },

    deleteServer: (id) => {
      const s = get();
      const servers = s.savedServers.filter((x) => x.id !== id);
      if (servers.length === s.savedServers.length) return;
      if (s.activeServerId !== id) {
        saveServerBook({ servers, activeId: s.activeServerId });
        set({ savedServers: servers });
        return;
      }
      // Deleting the active server: disconnect back to the manager screen.
      teardownConnection();
      saveServerBook({ servers, activeId: null });
      savePending({});
      dropTerminalLink();
      set({
        savedServers: servers,
        activeServerId: null,
        profile: null,
        instances: [],
        instancesError: null,
        hubOffline: false,
        manageOpen: false,
        terminalTarget: null,
        ...connectionResetPatch(),
      });
    },

    openServerManager: () => set({ manageOpen: true }),

    closeServerManager: () => set({ manageOpen: false }),

    openTerminal: (sessionId, title) =>
      set({ terminalTarget: { sessionId: sessionId ?? null, title } }),

    closeTerminal: () => set({ terminalTarget: null }),

    openFileAt: (path) => set({ fileBrowserTarget: path }),

    clearFileBrowserTarget: () => set({ fileBrowserTarget: null }),

    setFontSize: (size) => {
      saveFontSize(size);
      applyFontSize(size);
      set({ fontSize: size });
    },

    refreshInstances: async (opts?: { probe?: boolean }) => {
      const client = hub();
      if (!client) return;
      // Compare by VALUE, not identity: every set() rebuilds the profile
      // object, so a reference compare would discard probe answers whenever
      // any await-spanning state write landed mid-flight — the manual
      // refresh silently did nothing.
      const { hubUrl, token } = get().profile!;
      try {
        const instances = await client.instances(opts?.probe === true);
        const cur = get().profile;
        if (!cur || cur.hubUrl !== hubUrl || cur.token !== token) return; // hub changed mid-flight
        discoveryFailures = 0;
        const next = filterClosedSessions(instances);
        set({ instancesLoaded: true });
        // Probe answers are a resync and always publish; background polls
        // skip the set when the list is unchanged (same content ⇒ same
        // render — re-setting an identical array re-renders every list
        // subscriber for nothing), and the ladder climbs one rung. A
        // lingering error flag or hubOffline verdict always publishes:
        // skipping would strand the banner after a recovery.
        if (
          opts?.probe !== true &&
          !get().instancesError &&
          !get().hubOffline &&
          sameDiscoveryList(get().instances, next)
        ) {
          if (pollStep < POLL_LADDER_MS.length - 1) pollStep++;
        } else {
          pollStep = 0;
          set({ instances: next, instancesError: null, hubOffline: false });
          if (opts?.probe === true) {
            // A probe is the promise that the ladder resets: re-arm the
            // chain at the bottom rung now, not whenever the previous
            // timer happens to have been scheduled. Bumping the generation
            // stands down the retired chain's continuation so it cannot
            // double-arm after this await.
            pollGen++;
            schedulePoll();
          }
        }
      } catch (e) {
        const cur = get().profile;
        if (!cur || cur.hubUrl !== hubUrl || cur.token !== token) return;
        set({ instancesLoaded: true });
        if (e instanceof HubApiError && e.network) {
          // Hub unreachable is expected while no editor runs (bridges
          // re-spawn it on demand) — but only say so once it has STAYED
          // unreachable: early polls race the phone's network stack, and a
          // transient blip must not flash the banner (or blank the list).
          discoveryFailures++;
          if (discoveryFailures >= DISCOVERY_FAIL_THRESHOLD) {
            set({ instances: [], instancesError: null, hubOffline: true });
          }
          // Stay at the ladder's bottom while the hub is not answering:
          // hubOffline detection is paced by this poll, and a 30s ceiling
          // would slow the banner three-fold.
          pollStep = 0;
          return;
        }
        const msg =
          e instanceof HubApiError
            ? e.message
            : `discovery failed: ${(e as Error).message}`;
        set({ instancesError: msg, hubOffline: false });
        pollStep = 0;
      }
    },

    // Trigger the hub's SELF-decided upgrade check (bridge 0.11.7): POST
    // /api/upgrade, and if the hub judged the on-disk code newer (it exits
    // ~500ms after replying, re-spawning onto the new dist), poll health
    // until the respawn answers, then refresh discovery. The restart
    // decision is entirely the hub's — this only triggers the check.
    upgradeHub: async () => {
      const client = hub();
      if (!client) throw new Error("not connected");
      const result = await client.upgrade();
      if (!result.restarting) return result;
      const deadline = Date.now() + 30_000;
      for (;;) {
        await new Promise((r) => setTimeout(r, 1000));
        try {
          await client.health();
          break;
        } catch {
          // Still down mid-respawn — keep polling until the deadline; the
          // 4s discovery poll heals the list even if we give up here.
          if (Date.now() > deadline) break;
        }
      }
      await get().refreshInstances({ probe: true });
      return result;
    },

    connectInstance: async (instanceId, attachSessionId, opts) => {
      const s = get();
      if (!s.profile) return;
      stopReconnect();
      reconnectAttempt = 0;
      pendingResponds.clear();
      pendingElicitResponds.clear();
      dropQueuedUpdates();
      set({
        instanceId,
        connState: "connecting",
        activeSessionId: null,
        messages: [],
        planEntries: null,
        permissions: {},
        elicitations: {},
        notice: null,
        replayCursor: null,
        hasMore: false,
        totalMessages: null,
        loadingEarlier: false,
        configOptions: [],
        currentModeId: null,
        usage: null,
        cacheHit: null,
        turnStats: null,
        availableCommands: [],
        fsCapable: false,
        quotaCapable: false,
        pageMarkerCapable: false,
        rewindCursor: null,
        cumulativeUsage: null,
        rewindMark: null,
        // usageStats stays: quota is hub-level (/api/quota), not tied to the
        // instance connection — switching instances must not blank the card.
        sessionStates: {},
        loadingSession: false,
      });
      await openConnection(s.profile, instanceId);
      // Attach to the requested session, else the most recently updated one.
      // noAttach (remote session-create): the caller opens a FRESH session
      // itself — never auto-attach a recycled instance's history.
      if (
        !opts?.noAttach &&
        get().connState === "open" &&
        !get().activeSessionId
      ) {
        const inst = get().instances.find((i) => i.id === instanceId);
        let target = attachSessionId ?? null;
        if (!target && inst?.sessions?.length) {
          target = [...inst.sessions].sort(
            (a, b) => (b.updatedAt ?? 0) - (a.updatedAt ?? 0),
          )[0].sessionId;
        }
        if (target) {
          // A caller-named session is the caller's gesture (user — the
          // dead-bridge revive passes auto); the "most recent" fallback is
          // OUR pick from a possibly stale list, so it is auto: the bridge
          // answers sessionClosed for a conversation closed elsewhere
          // instead of letting the pick resurrect it.
          const intent: SessionIntent =
            opts?.intent ?? (attachSessionId ? "user" : "auto");
          await get().loadSession(target, { intent });
        }
      }
    },

    // Remote session-create (bridge 0.17.0, ADR-0014): start a NEW CLI
    // session in one of the machine's known projects. Creates (or reuses) a
    // headless serve bridge for the workspace, connects it with noAttach,
    // and opens a fresh session whose cwd is the project directory. The new
    // conversation counts as "no activity" on the bridge until its first
    // prompt lands it in discovery — normal, not an error.
    createProjectSession: async (workspacePath, engine) => {
      const client = hub();
      if (!client) return false;
      let created: HubCreateInstanceResult;
      try {
        created = await client.createInstance(
          workspacePath,
          undefined,
          undefined,
          engine,
        );
      } catch (e) {
        set({
          notice:
            e instanceof HubApiError && e.status === 403
              ? "notice.projectUnknown"
              : `create session failed: ${e instanceof Error ? e.message : String(e)}`,
        });
        return false;
      }
      // Discovery refresh (best-effort) so the new instance shows in the
      // list; the connection itself does not depend on it.
      void get()
        .refreshInstances()
        .catch(() => undefined);
      await get().connectInstance(created.id, undefined, { noAttach: true });
      if (get().connState !== "open" || !acp) {
        // POST succeeded but the WS never opened (e.g. serve bridge died
        // between registration and connect); scheduleReconnect owns the
        // retry. Surface it or pick() silently restores its buttons.
        set({ notice: "create session failed: instance connection failed" });
        return false;
      }
      try {
        // cwd is REQUIRED by the ACP schema — a request without it is
        // rejected -32602 before the bridge's serve-mode handler (which
        // ignores the value in favor of the process cwd) ever runs.
        const result = (await acp.request("session/new", {
          cwd: workspacePath,
          mcpServers: [],
        })) as {
          sessionId: string;
          // V2 options carry `configId`; the store keeps its `id` spelling.
          configOptions?: Array<Omit<ConfigOption, "id"> & { configId?: string; id?: string }>;
          availableCommands?: SlashCommand[];
        };
        const configOptions = configOptionsFromWire(result.configOptions);
        set((s) => ({
          activeSessionId: result.sessionId,
          configOptions,
          // V2 folds the mode into the option list (no separate modes block).
          currentModeId:
            configOptions.find((o) => o.id === "mode")?.currentValue ?? null,
          ...(result.availableCommands ? { availableCommands: result.availableCommands } : {}),
          loadingSession: false,
          // Discovery skips the conversation until its first prompt — seed
          // it locally so the session list shows it right away.
          instances: mergeCreatedSession(s.instances, {
            instanceId: created.id,
            sessionId: result.sessionId,
            workspace: workspacePath,
            backendKind: engine,
          }),
        }));
        return true;
      } catch (e) {
        set({
          notice: `create session failed: ${e instanceof Error ? e.message : String(e)}`,
        });
        return false;
      }
    },

    // Resume a closed session from the project history listing (bridge
    // 0.19.0, ADR-0015): the store id (`sess_…`) rides the POST body so the
    // hub incubates a resume TUI that boots straight into the session
    // (ADR-0017) — a NEW instance, never the listing's live serve bridge,
    // unless the desktop app is present (app ADR-0010): then the hub answers
    // with the live bridge (`reused: true`) and no window opens. The attach
    // below session/loads the same id on whichever instance came back. A
    // human picked it: user intent (see resumeSession).
    resumeProjectSession: (workspacePath, sessionId, engine) =>
      resumeSession(workspacePath, sessionId, "user", engine),

    // One tap from the flat session list: may need to switch bridge instance
    // (new WS connection) before the session/load.
    openSession: async (instanceId, sessionId) => {
      const s = get();
      if (!s.profile) return;
      // A human picked the session: a close tombstone must not hide what
      // they just reopened (close retires, it never deletes).
      closedSessionTombstones.delete(sessionId);
      if (s.instanceId === instanceId && s.connState === "open") {
        if (s.activeSessionId !== sessionId) await get().loadSession(sessionId);
        return;
      }
      await get().connectInstance(instanceId, sessionId);
    },

    wakeProbe: () => {
      void wakeProbe();
    },

    applyVisibility: () => {
      if (
        typeof document !== "undefined" &&
        document.visibilityState !== "visible"
      ) {
        // Backgrounded: stop the discovery poll (the ladder's radio cost
        // only accrues while foregrounded; Android's own JS freeze makes
        // this belt-and-braces there, a real saving in a background SPA tab).
        stopPolling();
        return;
      }
      // Foreground return: validate the (possibly zombie) socket, then pull
      // the list once at the ladder's bottom rung and re-arm. startPolling
      // is exactly that: pollGen++ retires the stopped chain, pollStep=0,
      // one immediate refresh, then schedulePoll.
      void wakeProbe();
      if (get().profile) startPolling();
    },

    closeRemoteSession: async (instanceId, sessionId) => {
      const client = hub();
      if (!client) return;
      try {
        await client.closeSession(instanceId, sessionId);
      } catch (e) {
        if (e instanceof HubApiError && e.status === 409) {
          set({ notice: "notice.sessionRunning" });
        } else {
          set({
            notice: `close session failed: ${e instanceof Error ? e.message : String(e)}`,
          });
        }
        return;
      }
      // V2 `session/close` ends THIS connection's view of the conversation
      // (nothing more is sent for it here); the hub call above is what
      // retires it on the bridge and tombstones it across surfaces. Best-
      // effort: the conversation may already be gone from the bridge.
      if (acp && get().connState === "open") {
        void acp.request("session/close", { sessionId }).catch(() => undefined);
      }
      // The local half of the close: tombstone + row drop + leaving the
      // conversation if it is the one on screen (the connection stays). The
      // bridge's own broadcast reaches us too and does the same — idempotent.
      retireSessionLocally(sessionId);
    },

    shutdownInstance: async (instanceId) => {
      const client = hub();
      if (!client) return;
      try {
        await client.shutdownInstance(instanceId);
      } catch (e) {
        set({
          notice: `shutdown instance failed: ${e instanceof Error ? e.message : String(e)}`,
        });
        return;
      }
      // Drop the instance locally; the heartbeat list aligns within ~10s.
      set((state) => ({
        instances: state.instances.filter((i) => i.id !== instanceId),
      }));
      if (get().instanceId !== instanceId) {
        set({ notice: "notice.instanceShutdown" });
        return;
      }
      // We were connected to it: same teardown as tryReconnect's "instance
      // gone" branch — the sessions died with the bridge (contract).
      connSeq++;
      acp?.close();
      acp = null;
      dropQueuedUpdates();
      set({
        connState: "idle",
        instanceId: null,
        activeSessionId: null,
        messages: [],
        planEntries: null,
        permissions: {},
        elicitations: {},
        notice: "notice.instanceShutdown",
        fsCapable: false,
        quotaCapable: false,
        pageMarkerCapable: false,
        rewindCursor: null,
        cumulativeUsage: null,
        rewindMark: null,
        replayCursor: null,
        hasMore: false,
        totalMessages: null,
        loadingEarlier: false,
        configOptions: [],
        currentModeId: null,
        usage: null,
        cacheHit: null,
        turnStats: null,
        availableCommands: [],
        // usageStats stays (hub-level quota, not instance-scoped).
        sessionStates: {},
        ...backgroundResetPatch(),
        ...queueResetPatch(),
        loadingSession: false,
        isRunning: false,
        liveTps: null,
      });
      reconnectAttempt = 0;
    },

    deleteSession: async (instanceId, sessionId) => {
      const client = hub();
      if (!client) return false;
      try {
        await client.deleteSession(instanceId, sessionId);
      } catch (e) {
        // 409 = the conversation is still live somewhere (an editor or
        // another client holds it) or a turn is in flight; stopping it is
        // stop's job, this route only deletes history.
        if (e instanceof HubApiError && e.status === 409) {
          set({ notice: "notice.sessionDeleteLive" });
        } else {
          set({
            notice: `delete session failed: ${e instanceof Error ? e.message : String(e)}`,
          });
        }
        return false;
      }
      set({ notice: "notice.sessionDeleted" });
      removeSessionCache(sessionId);
      return true;
    },

    deleteProject: async (workspacePath) => {
      const client = hub();
      if (!client) return false;
      try {
        await client.deleteProject(workspacePath);
      } catch (e) {
        set({
          notice: `delete project failed: ${e instanceof Error ? e.message : String(e)}`,
        });
        return false;
      }
      set({ notice: "notice.projectDeleted" });
      return true;
    },

    renameSession: async (instanceId, sessionId, title) => {
      const trimmed = title.trim().slice(0, 80);
      if (!trimmed) return;
      let shown = trimmed;
      let viaRest = true;
      // A standard `session/set_title` on the V2 connection holding this
      // bridge (any session the bridge knows); the hub REST rename stays
      // for a connectionless/foreign instance and a -32002 answer.
      const conn = acp;
      if (conn && get().connState === "open" && get().instanceId === instanceId) {
        try {
          const result = (await conn.request("session/set_title", {
            sessionId,
            title: trimmed,
          })) as { title?: unknown } | null;
          if (typeof result?.title === "string" && result.title) {
            shown = result.title;
          }
          viaRest = false;
        } catch (e) {
          if (!(e instanceof AcpRequestError && e.code === -32002)) {
            set({ notice: "notice.sessionRenameFailed" });
            return;
          }
        }
      }
      if (viaRest) {
        const client = hub();
        if (!client) return;
        try {
          await client.renameSession(instanceId, sessionId, trimmed);
        } catch {
          set({ notice: "notice.sessionRenameFailed" });
          return;
        }
      }
      set((state) => ({
        instances: state.instances.map((i) =>
          i.id === instanceId
            ? {
                ...i,
                sessions: (i.sessions ?? []).map((s) =>
                  s.sessionId === sessionId ? { ...s, title: shown } : s,
                ),
              }
            : i,
        ),
      }));
      set({ notice: "notice.sessionRenamed" });
    },

    closeSession: () => {
      // Leave the open session but KEEP the instance connection: the list
      // screen renders live activity badges from sessionStates, which only
      // flow over the instance WS (broadcast-only, not in hub discovery).
      // Connection-level teardown (instance gone, forget hub) lives
      // elsewhere; this only resets session-scoped state. openSession's
      // fast path reuses the still-open socket.
      dropQueuedUpdates();
      const leaving = get().activeSessionId;
      // The leaving session's dialogs are gone — drop their respond handles
      // too (the bridge's race resolves elsewhere or dies with the turn).
      const leavingPerm = leaving ? get().permissions[leaving] : undefined;
      const leavingElicit = leaving ? get().elicitations[leaving] : undefined;
      if (leavingPerm) pendingResponds.delete(leavingPerm.requestId);
      if (leavingElicit) pendingElicitResponds.delete(leavingElicit.requestId);
      // A queued item being rewritten is handed back unfrozen; its view is
      // re-read the next time the session opens.
      if (get().queueEditing?.sessionId === leaving) get().cancelQueueEdit();
      if (get().heldChoice?.sessionId === leaving) set({ heldChoice: null });
      set((s) => {
        // Other sessions' pending dialogs stay: a request raised in session
        // A keeps waiting in the bridge's first-response-wins race, and the
        // awaitingPermission badge points the user back into A to answer.
        // The leaving session's prompts on the wire are not answered into
        // the next session's transcript: the replay shows what became of them.
        const permissions = { ...s.permissions };
        const elicitations = { ...s.elicitations };
        const serverQueues = { ...s.serverQueues };
        const sendingPrompts = { ...s.sendingPrompts };
        if (s.activeSessionId) {
          delete permissions[s.activeSessionId];
          delete elicitations[s.activeSessionId];
          delete serverQueues[s.activeSessionId];
          delete sendingPrompts[s.activeSessionId];
        }
        return {
          activeSessionId: null,
          messages: [],
          planEntries: null,
          permissions,
          elicitations,
          serverQueues,
          sendingPrompts,
          notice: null,
          replayCursor: null,
          hasMore: false,
          totalMessages: null,
          loadingEarlier: false,
          configOptions: [],
          currentModeId: null,
          usage: null,
          cacheHit: null,
          turnStats: null,
          availableCommands: [],
          subagentSheet: null,
          rewindCursor: null,
          cumulativeUsage: null,
          loadingSession: false,
          isRunning: false,
          liveTps: null,
        };
      });
      cursors.clear();
      pendingRewind = null;
      turnTokenUsage = null;
    },

    loadSession: async (sessionId, opts) => {
      if (!acp || get().connState !== "open") return;
      const intent: SessionIntent = opts?.intent ?? "user";
      // One load owns the session view: a newer call (a reconnect landing
      // mid-load) retires this one at its next await.
      const mySeq = ++loadSeq;
      const staleLoad = () => mySeq !== loadSeq;
      // Settle the coalescer into the view it belongs to before that view is
      // swapped out — its tail is the newest spelling of the leaving session,
      // and both that session's snapshot and the merge below read it. Replay
      // arrives as session/update notifications; reset the page collection
      // state after. A stale local dialog for THIS session dies here (a
      // still-pending request is re-sent by the bridge after the load and
      // lands as a fresh entry); other sessions' dialogs are untouched.
      flushUpdateBatch();
      dropQueuedUpdates();
      const before = get();
      const cached = readSessionCache(sessionId);
      // The session already on screen keeps its messages: they are newer than
      // any snapshot, and repainting an older one is the jump back the user
      // sees on every wake. Only a cold entry — a switch back, a view left
      // mid-load — paints the snapshot (the composer stays locked via
      // loadingSession).
      const resident =
        before.activeSessionId === sessionId &&
        before.messages.length > 0 &&
        !before.loadingSession;
      // What this client last knew of the history: the reconcile keys, and
      // whether that knowledge was taken between turns. A view left mid-turn
      // — still running, or snapshotted while running or while the link was
      // down — is unsettled: its tail may have grown under the same id.
      const known = resident
        ? {
            lastMessageId: snapshotTailId(before.messages),
            totalMessages: before.totalMessages,
            settled:
              !before.isRunning &&
              !localPromptActive &&
              cached?.settled !== false,
          }
        : cached;
      const knownMessages = resident ? before.messages : cached?.messages;
      const tailMsg = knownMessages?.[knownMessages.length - 1];
      const tailIncomplete =
        tailMsg?.role === "assistant" &&
        (!tailMsg.parts.some((p) =>
          p.type === "text" || p.type === "thought"
            ? p.text.trim().length > 0
            : true,
        ) ||
          tailMsg.parts.some(
            (p) =>
              (p.type === "tool-call" &&
                (p.status === "pending" || p.status === "in_progress")) ||
              (p.type === "compaction" && p.status === "in_progress"),
          ));
      set((s) => {
        const permissions = { ...s.permissions };
        const elicitations = { ...s.elicitations };
        const oldPerm = permissions[sessionId];
        const oldElicit = elicitations[sessionId];
        if (oldPerm) pendingResponds.delete(oldPerm.requestId);
        if (oldElicit) pendingElicitResponds.delete(oldElicit.requestId);
        delete permissions[sessionId];
        delete elicitations[sessionId];
        // Entering the session clears its unread count (requirements 0.4).
        const unreadBySession = { ...s.unreadBySession };
        delete unreadBySession[sessionId];
        return {
          activeSessionId: sessionId,
          unreadBySession,
          ...(s.activeSessionId !== sessionId &&
          s.notice?.startsWith("turn failed")
            ? { notice: null }
            : {}),
          // A cached snapshot paints instantly and carries the last turn's
          // readouts (cacheHit/turnStats) with it — without them a switch or
          // wake-reconnect blanks the title-bar segments until the next
          // locally-run turn.
          ...(resident
            ? null
            : {
                ...(cached ?? {
                  messages: [],
                  planEntries: null,
                  replayCursor: null,
                  hasMore: false,
                  totalMessages: null,
                  configOptions: [],
                  currentModeId: null,
                  usage: null,
                  cacheHit: null,
                  turnStats: null,
                }),
                // `availableCommands` is NOT cleared here: the V2 resume
                // response replaces it (readResumeCommands below), so a load
                // that fails mid-flight must not leave the "/" menu empty.
              }),
          permissions,
          elicitations,
          loadingEarlier: false,
          loadingSession: true,
          isRunning: false,
          liveTps: null,
          ...(s.activeSessionId !== sessionId
            ? { rewindCursor: null, cumulativeUsage: null }
            : {}),
          // Session switch or same-session reload: a boundary chip set by the
          // rewind actions is re-stamped AFTER this load resolves, so clearing
          // here is safe for both callers.
          rewindMark: null,
        };
      });
      if (before.activeSessionId !== sessionId) {
        cursors.clear();
        pendingRewind = null;
        turnTokenUsage = null;
      }
      if (get().isRunning === false) turnTokenUsage = null;
      // True once a replay streams straight into the store: the wire may have
      // applied part of its notification stream when a failure lands. A
      // captured replay never touches the store, so its failure keeps the
      // painted view.
      let streaming = false;
      // Live updates that overtook the captured batch on the wire and whose
      // message the batch does not carry — re-applied once the view settles.
      let spillover: CapturedUpdate[] = [];
      try {
        const ws = instanceWorkspace();
        const conn = acp;
        // ACP V2 (ADR-0011): the attach is `session/resume`. No `replayFrom`
        // = the bridge's metadata-only attach (response metadata only, no
        // replay); a tail replay rides the bridge's private cursor type
        // (`_zcode_tail`, turn-aligned message count — V2 requires the `_`
        // prefix on cursors it does not define). The replay ends with a
        // `replay_complete` update before the response. An "auto" intent
        // rides in _meta: the bridge then refuses to re-arm a remotely
        // closed conversation and flags the answer (sessionClosedAnswer).
        const load = (limit: number) =>
          conn.request("session/resume", {
            sessionId,
            // cwd is REQUIRED by the schema (no default) — omitting it fails
            // with -32602 Invalid params, e.g. when the hub list is still
            // stale right after a wake reconnect. The bridge ignores the
            // value (roots are backend-authoritative), so an unknown
            // workspace sends a "/" placeholder.
            cwd: ws ?? "/",
            mcpServers: [],
            ...(limit > 0 ? { replayFrom: { type: "_zcode_tail", limit } } : {}),
            _meta: {
              zcode: { ...(intent === "auto" ? { intent } : {}) },
            },
          });

        const resolvedTurnActive = (
          metaTurnActive: boolean | undefined,
          sinceSeq: number,
        ): boolean => {
          const live = lastNonLoadingState.get(sessionId);
          if (live && live.seq > sinceSeq) return live.running;
          return metaTurnActive === true;
        };

        if (known && !opts?.reload) {
          // Reconcile the painted view: "did anything happen while we were
          // gone". The tail id (bridge additive) is the primary key —
          // counts only refresh on replay, so a turn watched live leaves
          // the known totalMessages stale and a count-only check would force
          // a replay of an unchanged tail on every re-entry. Ids compare
          // verbatim: a thought-tailed turn has `thought_x` on both sides.
          // Bridges without the field, an id-less tail, or a LOCAL optimistic
          // tail (ensureMessage's m-counter never matches a backend id) fall
          // back to the count check. Either key only speaks for a settled
          // view with no turn running: mid-turn the last message grows under
          // the same id.
          const reconcileStateSeq = lastNonLoadingState.get(sessionId)?.seq ?? 0;
          const result = await load(0);
          if (staleLoad()) return;
          if (sessionClosedAnswer(result)) {
            retireSessionLocally(sessionId);
            return;
          }
          const meta = readReplayMeta(result);
          const serverTail = meta?.lastMessageId ?? null;
          const knownTail = isLocalMessageId(known.lastMessageId)
            ? null
            : known.lastMessageId;
          const turnActive = resolvedTurnActive(
            meta?.turnActive,
            reconcileStateSeq,
          );
          const unchanged =
            known.settled &&
            !tailIncomplete &&
            !turnActive &&
            (serverTail != null && knownTail != null
              ? serverTail === knownTail
              : typeof meta?.totalMessages === "number" &&
                meta.totalMessages === known.totalMessages);
          if (unchanged) {
            const { configOptions, currentModeId } = readResumeOptions(result);
            // Unchanged: keep the painted messages/cursor/hasMore — they
            // stay valid for load_earlier. The metadata-only cursor anchors
            // at history's END (a different convention than the tail slice's
            // START), so it must not be stored. The count refreshes even
            // though the id carried the verdict — an old-bridge fallback
            // reconcile reads it next.
            set((s) =>
              s.activeSessionId === sessionId
                ? {
                    configOptions,
                    currentModeId,
                    ...readResumeCommands(result),
                    totalMessages:
                      typeof meta?.totalMessages === "number"
                        ? meta.totalMessages
                        : s.totalMessages,
                    loadingSession: false,
                    isRunning: false,
                    liveTps: null,
                  }
                : {},
            );
            setActivity(sessionId, { running: false });
            if (get().activeSessionId === sessionId) cacheActiveSnapshot();
            settleAttach(sessionId);
            return;
          }

          // History moved, or a turn is still running. `reload` means the
          // caller knows the history was REWRITTEN, and a bridge without
          // tail ids gives the replay nothing to align on: both take the
          // streamed replay over a cleared view below.
          if (!opts?.reload && serverTail != null) {
            // Capture the tail replay instead of streaming it: the seam
            // against the painted messages is only known once the batch is
            // complete, and streaming it would double every shared message.
            const capturedStateSeq =
              lastNonLoadingState.get(sessionId)?.seq ?? 0;
            const sink = { sessionId, items: [] as CapturedUpdate[] };
            replaySink = sink;
            let timer: ReturnType<typeof setTimeout> | undefined;
            let replayed: unknown;
            try {
              replayed = await Promise.race([
                load(REPLAY_TAIL_LIMIT),
                new Promise<never>((_, reject) => {
                  timer = setTimeout(
                    () => reject(new Error("session/load timed out")),
                    REPLAY_CAPTURE_TIMEOUT_MS,
                  );
                }),
              ]);
            } finally {
              clearTimeout(timer);
              if (replaySink === sink) replaySink = null;
            }
            if (staleLoad()) return;
            if (sessionClosedAnswer(replayed)) {
              retireSessionLocally(sessionId);
              return;
            }
            if (get().activeSessionId !== sessionId) return; // left mid-replay
            // Nothing captured at all — not even an unmarked live overtake:
            // the held load(30) already IS the whole replay (its
            // notifications would sit in the sink), so adopt its metadata
            // over the cleared view instead of requesting the same tail a
            // second time.
            if (sink.items.length === 0) {
              const tailMeta = readReplayMeta(replayed);
              const { configOptions, currentModeId } = readResumeOptions(replayed);
              const tailRunning = resolvedTurnActive(
                tailMeta?.turnActive,
                capturedStateSeq,
              );
              set((s) =>
                s.activeSessionId === sessionId
                  ? {
                      messages: [],
                      planEntries: null,
                      ...readResumeCommands(replayed),
                      replayCursor: tailMeta?.cursor ?? null,
                      hasMore: tailMeta?.hasMore ?? false,
                      totalMessages:
                        typeof tailMeta?.totalMessages === "number"
                          ? tailMeta.totalMessages
                          : null,
                      configOptions,
                      currentModeId,
                      loadingSession: false,
                      isRunning: tailRunning,
                    }
                  : {},
              );
              setActivity(sessionId, { running: tailRunning });
              flushUpdateBatch();
              cacheActiveSnapshot();
              settleAttach(sessionId);
              return;
            }
            // Replay-only `_meta.zcode.mid` marks the batch: live updates
            // that overtook it on the wire carry none, and the batch — built
            // after them — is the newer spelling. Whatever the batch does not
            // carry (a bridge hint sent ahead of it, a row not yet written)
            // spills onto the settled view. A bridge that stamps nothing
            // cannot be split this way and streams below instead.
            const batchAt = sink.items.findIndex(
              (it) => zcodeMid(it.u, it.meta) !== null,
            );
            if (batchAt >= 0) {
              const fold = foldCapturedUpdates(sink.items, batchAt);
              spillover = sink.items
                .slice(0, batchAt)
                .filter((it) => !updateOnScreen(it.u, fold.messages));
              const merged = mergeTailReplay(
                get().messages,
                fold.messages,
                !known.settled && turnActive,
              );
              if (merged !== null) {
                const tail = readReplayMeta(replayed);
                const { configOptions, currentModeId } = readResumeOptions(replayed);
                const tailRunning = resolvedTurnActive(
                  typeof tail?.turnActive === "boolean"
                    ? tail.turnActive
                    : turnActive,
                  capturedStateSeq,
                );
                // The painted cursor/hasMore stay: the oldest loaded message
                // did not change.
                set((s) =>
                  s.activeSessionId === sessionId
                    ? {
                        messages: merged,
                        planEntries:
                          fold.planEntries !== undefined
                            ? fold.planEntries
                            : s.planEntries,
                        ...(fold.usage ? { usage: fold.usage } : {}),
                        ...(fold.availableCommands
                          ? { availableCommands: fold.availableCommands }
                          : readResumeCommands(replayed)),
                        totalMessages:
                          typeof tail?.totalMessages === "number"
                            ? tail.totalMessages
                            : s.totalMessages,
                        configOptions,
                        currentModeId,
                        loadingSession: false,
                        isRunning: tailRunning,
                      }
                    : {},
                );
                setActivity(sessionId, { running: tailRunning });
                for (const it of spillover)
                  applyUpdate(sessionId, it.u, it.meta);
                settleAttach(sessionId);
                cacheActiveSnapshot();
                return;
              }
            }
          }
          // Far Behind, rewritten, or unalignable: drop the painted view and
          // replay the tail wholesale.
          set((s) =>
            s.activeSessionId === sessionId
              ? {
                  messages: [],
                  planEntries: null,
                  replayCursor: null,
                  hasMore: false,
                  totalMessages: null,
                  availableCommands: [],
                }
              : {},
          );
        } else if (opts?.reload) {
          // The caller knows the history was REWRITTEN (edit/retry): no
          // metadata reconcile, no merge — clear the painted view straight to
          // the streamed replay below.
          set((s) =>
            s.activeSessionId === sessionId
              ? {
                  messages: [],
                  planEntries: null,
                  replayCursor: null,
                  hasMore: false,
                  totalMessages: null,
                  availableCommands: [],
                }
              : {},
          );
        }

        streaming = true;
        const streamedStateSeq = lastNonLoadingState.get(sessionId)?.seq ?? 0;
        const result = await load(REPLAY_TAIL_LIMIT);
        if (staleLoad()) return;
        if (sessionClosedAnswer(result)) {
          // The bridge replayed the tail we asked for, but the conversation
          // was closed from another surface while we were away: drop the
          // half-applied replay with it and retire — the close is the
          // answer, not a failure (no retry, no error notice).
          dropQueuedUpdates();
          retireSessionLocally(sessionId);
          return;
        }
        const meta = readReplayMeta(result);
        const { configOptions, currentModeId } = readResumeOptions(result);
        const finalRunning = resolvedTurnActive(
          meta?.turnActive,
          streamedStateSeq,
        );
        set((s) =>
          // The user may have switched sessions mid-replay — this tail
          // metadata belongs to THIS session's view and must not overwrite
          // the other session's load-earlier anchor (same guard as above).
          s.activeSessionId === sessionId
            ? {
                replayCursor: meta?.cursor ?? null,
                hasMore: meta?.hasMore ?? false,
                totalMessages:
                  typeof meta?.totalMessages === "number"
                    ? meta.totalMessages
                    : null,
                configOptions,
                currentModeId,
                ...readResumeCommands(result),
                loadingSession: false,
                // A turn that survived the reconnect is still running on the
                // bridge (V2 state_update or replayMeta.turnActive): restore
                // the running UI instead of the idle composer, which would
                // let a prompt collide with the turn.
                isRunning: finalRunning,
              }
            : {},
        );
        setActivity(sessionId, { running: finalRunning });
        // The replay's last notifications may still sit in the coalescer —
        // settle them before the view is read and snapshotted below.
        flushUpdateBatch();
        cacheActiveSnapshot();
        if (get().activeSessionId === sessionId) {
          // The streamed batch is newer than the captured one: only what it
          // still does not carry spills over.
          for (const it of spillover)
            if (!updateOnScreen(it.u, get().messages))
              applyUpdate(sessionId, it.u, it.meta);
        }
        // History is live: re-read the queue and send whatever queued while
        // the replay streamed (flushPending no-ops while a restored turn is
        // running — its turnState end event does the flushing then).
        settleAttach(sessionId);
      } catch (e) {
        if (staleLoad()) return;
        // Drop the in-flight batch AND the partially-applied replay: the
        // wire may have delivered half the tail notifications before the
        // failure, and flushing (or keeping) them paints a mid-conversation
        // stub that reads as reordered history until the next reload. The
        // reconnect replay is the only catch-up — until it lands, show
        // nothing rather than a half. A failed reconcile or captured replay
        // (streaming=false) keeps the painted view: nothing was applied, and
        // the next reconnect retries the load.
        dropQueuedUpdates();
        set((s) => ({
          // Transient connection failures stay quiet: the reconnect banner
          // owns them, and the post-reconnect replay supersedes this error.
          ...(isTransientConnError(e)
            ? null
            : { notice: `session/load failed: ${(e as Error).message}` }),
          loadingSession: false,
          ...(s.activeSessionId === sessionId && streaming
            ? { messages: [] }
            : {}),
        }));
      }
    },

    // Fetches one page of older history and prepends it. Returns true when a
    // page was applied (the UI re-anchors its scroll position on this).
    loadEarlier: async () => {
      const s = get();
      if (!acp || s.connState !== "open") return false;
      if (
        !s.activeSessionId ||
        !s.replayCursor ||
        !s.hasMore ||
        // Mid-reconcile/replay: the cursor belongs to the about-to-be
        // replaced view; the page would land on the wrong history.
        s.loadingSession ||
        s.loadingEarlier
      )
        return false;
      const sessionId = s.activeSessionId;
      set({ loadingEarlier: true });
      collectingEarlier = true;
      earlierBuffer = [];
      earlierStreamLastAt = Date.now();
      try {
        const result = await acp.request("_zcode/session/load_earlier", {
          sessionId,
          before: s.replayCursor,
          limit: EARLIER_PAGE_LIMIT,
        });
        if (get().pageMarkerCapable) {
          // Marked bridges close the window on the response: stragglers carry
          // the marker and take the late-page buffer (still a prepend).
          collectingEarlier = false;
        } else {
          // Legacy bridge: unmarked page updates and a response that can
          // overtake them — hold the window until the burst settles so the
          // whole page prepends instead of its tail appending.
          await settleEarlierWindow();
        }
        const page = earlierBuffer;
        earlierBuffer = [];
        // Build the page as its own segment (oldest -> newest), then prepend.
        set((state) => {
          if (state.activeSessionId !== sessionId) return state;
          let segment: ChatMessage[] = [];
          for (const { sessionId: sid, u, meta } of page) {
            if (sid !== sessionId) continue;
            const r = applyOne(segment, u, meta);
            if (r?.messages) segment = r.messages;
            // plan/config/usage in old pages are stale: take messages only
          }
          let rest = state.messages;
          if (
            segment.length &&
            rest.length &&
            segment[segment.length - 1].id === rest[0].id
          ) {
            // Seam dedupe: the same message split across pages.
            const seam = segment[segment.length - 1];
            segment = segment.slice(0, -1);
            rest = [
              { ...seam, parts: [...seam.parts, ...rest[0].parts] },
              ...rest.slice(1),
            ];
          }
          const meta = readReplayMeta(result);
          return {
            messages: [...segment, ...rest],
            replayCursor: meta?.cursor ?? null,
            hasMore: meta?.hasMore ?? false,
            loadingEarlier: false,
            // The prepend shifts message indices — the chip's anchor dies
            // with it (the discontinuity was for the immediate reload view).
            rewindMark: null,
          };
        });
        cacheActiveSnapshot();
        return true;
      } catch (e) {
        collectingEarlier = false;
        earlierBuffer = [];
        set({ loadingEarlier: false });
        const msg = (e as Error).message ?? "";
        if (msg.includes("cursor expired")) {
          // History shrank (compaction): rebuild from a fresh tail attach.
          await get().loadSession(sessionId, { reload: true });
        } else if (!isTransientConnError(e)) {
          set({ notice: `load_earlier failed: ${msg}` });
        }
        return false;
      }
    },

    // Model / mode / thought switching via the bridge's configOptions.
    setConfigOption: async (configId, value) => {
      const s = get();
      if (!acp || s.connState !== "open" || !s.activeSessionId) return;
      try {
        // V2 types the value (`type` beside it); V1 took a bare one. Every
        // option the bridge advertises is an id-valued select (model / mode /
        // thought level). Verified against the SDK's V2 schema: a bare value
        // answers -32602 there, unlike on the V1 face.
        const result = await acp.request("session/set_config_option", {
          sessionId: s.activeSessionId,
          configId,
          type: "id",
          value,
        });
        const opts = (result as { configOptions?: unknown } | null)?.configOptions;
        if (Array.isArray(opts)) set({ configOptions: configOptionsFromWire(opts) });
        // The bridge also broadcasts config_option_update / current_mode_update
        // to every client (editor included) — the store picks those up too.
      } catch (e) {
        if (!isTransientConnError(e))
          set({ notice: `config change failed: ${describeHubError(e)}` });
      }
    },

    // Combined quota via the hub's /api/quota (bridge 0.8.0, ADR-0005) — the
    // Combined quota: standard `quota/status` (pools + meters) on an open
    // V2 connection when the bridge declared `capabilities.quota`, else the
    // hub's REST `/api/quota` (a view with no V2 connection). Pull-only;
    // fetched on hub connect and on demand from the panels.
    refreshUsageStats: async () => {
      const profile = get().profile;
      if (!profile) return;
      void get().refreshQuotaDock();
      const conn = acp;
      const s = get();
      if (conn && s.connState === "open" && s.quotaCapable) {
        try {
          const result = (await conn.request("quota/status", {})) as {
            pools?: unknown;
          } | null;
          if (acp !== conn || get().profile !== profile) return;
          // The standard alone: the pools ARE the snapshot (an answer without
          // a `pools` array reads as none) and `_meta.zcode.usageStats` is not
          // read — the legacy sections belong to the REST lane below, so a
          // value the standard carries is never taken from the private one.
          set({
            quotaPools: keepGeminiPools(parseQuotaPools(result?.pools) ?? []),
            usageStats: null,
            quotaUnavailable: false,
            usageStatsAt: Date.now(),
          });
        } catch {
          if (acp === conn && get().profile === profile)
            set({ quotaPools: null, usageStats: null, quotaUnavailable: true });
        }
        return;
      }
      const client = hub();
      if (!client) return;
      try {
        const result = await client.quota();
        if (get().profile !== profile) return; // hub changed mid-flight
        set({
          usageStats: parseUsageStats(result),
          quotaPools: null,
          quotaUnavailable: false,
          usageStatsAt: Date.now(),
        });
      } catch {
        if (get().profile === profile)
          set({ usageStats: null, quotaUnavailable: true });
      }
    },

    // Title-bar quota dock line (ADR-0021). Sticky last-known on failure —
    // a transient hub hiccup must not blank the resident line (the TUI's
    // refresher keeps it the same way); only a successful `null` clears it.
    refreshQuotaDock: async () => {
      const client = hub();
      const profile = get().profile;
      if (!client || !profile) return;
      try {
        const formatted = await client.quotaDock();
        if (get().profile === profile) set({ quotaDock: formatted });
      } catch {
        // keep the last line
      }
    },

    // ---- Session Files (ADR-0005) ----

    fsList: async (path) => {
      const client = hub();
      const s = get();
      if (!client || !s.instanceId || !s.activeSessionId) return null;
      try {
        return await client.fsList(s.instanceId, s.activeSessionId, path);
      } catch (e) {
        if (e instanceof HubApiError && e.instanceDead) {
          const revived = await reviveDeadInstance();
          const cur = get();
          if (revived && cur.instanceId && cur.activeSessionId) {
            try {
              return await client.fsList(
                cur.instanceId,
                cur.activeSessionId,
                path,
              );
            } catch {
              return null;
            }
          }
        }
        return null;
      }
    },

    fsFileText: async (path, line, limit) => {
      const client = hub();
      const s = get();
      if (!client || !s.instanceId || !s.activeSessionId) return null;
      try {
        return await client.fsFileText(
          s.instanceId,
          s.activeSessionId,
          path,
          line,
          limit,
        );
      } catch (e) {
        if (e instanceof HubApiError && e.instanceDead) {
          const revived = await reviveDeadInstance();
          const cur = get();
          if (revived && cur.instanceId && cur.activeSessionId) {
            try {
              return await client.fsFileText(
                cur.instanceId,
                cur.activeSessionId,
                path,
                line,
                limit,
              );
            } catch {
              return null;
            }
          }
        }
        return null;
      }
    },

    fsFileUrl: (path) => {
      const client = hub();
      const s = get();
      if (!client || !s.instanceId || !s.activeSessionId) return null;
      return client.fsFileUrl(s.instanceId, s.activeSessionId, path);
    },

    // Attach-only client: sessions are created in the editor, never here.
    // While connected a prompt goes straight to the server: on an idle
    // session it starts the turn, during one it joins the server queue or is
    // guided into the running turn by the session's follow-up mode (upstream
    // decides; the answer's `delivery` says which). The local pendingPrompts
    // are the outbox for what cannot reach the server queue yet — the
    // connection is down, history is still replaying (phone woke mid-session),
    // or the draft carries images while the server would not start a turn
    // with them (the queued path is text-only). The composer is cleared
    // before this runs, so dropping instead of parking would lose the draft.
    sendPrompt: async (text, images) => {
      const s = get();
      const sid = s.activeSessionId;
      if (!sid) {
        set({ notice: "notice.noSession" });
        return;
      }
      // The composer is rewriting a queued item in place: its send edits that
      // item. A target that left the queue turns the text into a new message.
      const editing = s.queueEditing;
      if (editing && editing.sessionId === sid && editing.phase !== "locking") {
        if ((await submitQueueEdit(editing, text)) === "invalid") await get().sendPrompt(text);
        return;
      }
      const draft: PromptDraft = { text, images: images ?? [] };
      if (
        !acp ||
        s.connState !== "open" ||
        s.loadingSession ||
        (draft.images.length > 0 && (s.isRunning || routingOf(s.serverQueues[sid]) !== "startNow"))
      ) {
        setQueue(sid, [...(s.pendingPrompts[sid] ?? []), draft]);
        return;
      }
      if (routingOf(s.serverQueues[sid]) === "choice") {
        // The server queue is paused and holds items (upstream's held
        // state): the user chooses clear-and-send or keep-and-send first.
        set({ heldChoice: { sessionId: sid, draft, queueItemIds: heldQueueIds(sid) } });
        return;
      }
      await get().runPrompt(draft);
    },

    runPrompt: async (draft, opts) => {
      const s = get();
      if (
        !acp ||
        s.connState !== "open" ||
        !s.activeSessionId ||
        s.loadingSession
      )
        return;
      // A prompt going out ends what was on offer in the composer: the
      // continuation continued an unsent draft, and next-input suggestions
      // are for an idle, empty composer (the bridge re-offers at the next idle).
      clearPrediction();
      if (s.suggestions) set({ suggestions: null });
      // Live turns never echo the user's message back (only replay does), so
      // insert it optimistically; replay replaces the whole history anyway.
      // Always a NEW message: two prompts sent back-to-back are two turns
      // even when the first produced no assistant output before the queue
      // flushed (response racing the trailing chunks, or a failed turn) —
      // appending to the previous user bubble merged them into one and
      // garbled the transcript.
      let msg = newMessage("user");
      if (draft.text) msg = appendTextPart(msg, draft.text, "text");
      for (const img of draft.images) {
        // Display form is the data URL; the wire block stays base64.
        msg = {
          ...msg,
          parts: [
            ...msg.parts,
            {
              type: "image",
              image: `data:${img.mimeType};base64,${img.data}`,
            } as ChatPart,
          ],
        };
      }
      const sessionId = s.activeSessionId;
      // Behind a running turn — or where the server's routing already says
      // the input will not open a turn of its own — where it lands is the
      // bridge's to announce (the answer's `delivery`).
      const routing = routingOf(s.serverQueues[sessionId]);
      const behindTurn = s.isRunning || routing === "enqueue" || routing === "guide";
      if (behindTurn) {
        // Painted now, the message showed in the transcript AND in the queue
        // until the answer retracted the bubble. It waits as a sending row
        // instead, and is painted below only by a `started` answer.
        set((state) => ({
          sendingPrompts: {
            ...state.sendingPrompts,
            [sessionId]: [...(state.sendingPrompts[sessionId] ?? []), { id: msg.id, draft }],
          },
        }));
      } else {
        set((state) => ({ messages: [...state.messages, msg] }));
      }
      set({ isRunning: true });
      localPromptActive = true;
      // A server-rejected prompt (compaction busy window, "a prompt is
      // already running") never ran: the bubble is retracted and the draft
      // goes back to the HEAD of the queue — the next settle or a
      // force-send flushes it. No auto-flush below: a still-rejecting
      // bridge would livelock the queue into a reject-resend loop.
      try {
        // V2: the request answers `{messageId}` as soon as the input is
        // inserted; the turn runs on and the idle `state_update` settles it
        // (usage and clocks ride that snapshot).
        const result = (await acp.request("session/prompt", {
          sessionId,
          prompt: [
            ...(draft.text ? [{ type: "text", text: draft.text }] : []),
            ...draft.images.map((img) => ({
              type: "image",
              data: img.data,
              mimeType: img.mimeType,
            })),
          ],
          // Delivery hints the user asked for; absent, upstream routes by
          // the session's follow-up mode.
          ...(opts?.requestedDelivery || opts?.heldQueueDisposition
            ? {
                _meta: {
                  zcode: {
                    ...(opts.requestedDelivery
                      ? { requestedDelivery: opts.requestedDelivery }
                      : {}),
                    ...(opts.heldQueueDisposition
                      ? { heldQueueDisposition: opts.heldQueueDisposition }
                      : {}),
                    ...(opts.heldQueueItemIds?.length
                      ? { expectedHeldQueueItemIds: opts.heldQueueItemIds }
                      : {}),
                  },
                },
              }
            : {}),
        })) as {
          messageId?: string;
          _meta?: { zcode?: { delivery?: string } };
        } | null;
        // Inserted: from here the state snapshots own the turn.
        localPromptActive = false;
        const sending = dropSending(sessionId, msg.id);
        const delivery = result?._meta?.zcode?.delivery;
        if (delivery === "queued" || delivery === "guided") {
          // The input joined the server queue (shown from queue_changed) or
          // the running turn: it has no bubble of its own.
          set((state) => ({
            messages: state.messages.filter((m) => m.id !== msg.id),
          }));
          if (!get().sessionStates[sessionId]?.running) set({ isRunning: false, liveTps: null });
          return;
        }
        const wireId =
          typeof result?.messageId === "string" && result.messageId ? result.messageId : null;
        if (sending) {
          // A turn started under the input: its bubble lands only now, after
          // what the batched updates said so far, so it never cuts into the
          // turn it preempted. The bridge's echo (sent at the turn's start)
          // may have opened the message itself already — then it stays.
          flushUpdateBatch();
          set((state) => ({
            messages:
              wireId && state.messages.some((m) => m.id === wireId)
                ? state.messages
                : [...state.messages, wireId ? { ...msg, id: wireId, mid: wireId } : msg],
          }));
        } else if (wireId) {
          // The bridge echoes the inserted message under the backend's id
          // (the same id the history replay carries): adopt it so the echo
          // merges into this bubble instead of opening a second one. The
          // echo is sent at the turn's start and can flush before this
          // answer lands — it then opened the message itself, and this
          // bubble takes its place.
          set((state) => ({
            messages: state.messages.flatMap((m) => {
              if (m.id === msg.id) return [{ ...m, id: wireId, mid: wireId }];
              return m.id === wireId ? [] : [m];
            }),
          }));
        }
        if (turnEndedWhileLocal.delete(sessionId)) settleTurnEnd(sessionId);
      } catch (e) {
        // Whatever went wrong, the wire is done with it.
        dropSending(sessionId, msg.id);
        if (isTransientConnError(e)) {
          // A dropped connection kills the in-flight prompt, but the
          // reconnect replay rebuilds the truth — stay quiet and let the
          // banner speak. The turn may have run, so the draft is NOT
          // re-queued (a re-send could duplicate it). No request of ours is
          // in flight any more: leaving the flag up would make a later
          // force-send wait on a settle that never comes.
          localPromptActive = false;
        } else if (
          e instanceof AcpRequestError &&
          e.data?.reasonCode === "heldQueueDispositionRequired"
        ) {
          // The server queue is paused and holds items (upstream's held
          // state): the user chooses clear-and-send or keep-and-send first,
          // against the queue as it stands now.
          localPromptActive = false;
          set((state) => ({
            messages: state.messages.filter((m) => m.id !== msg.id),
            isRunning: false,
            liveTps: null,
            heldChoice: { sessionId, draft, queueItemIds: heldQueueIds(sessionId) },
          }));
        } else if (
          e instanceof AcpRequestError &&
          e.data?.reasonCode === "guard.heldQueueConfirmationStale"
        ) {
          // The queue moved while the choice was open (another client added
          // or removed items): ask again, against what is queued now.
          localPromptActive = false;
          set((state) => ({
            messages: state.messages.filter((m) => m.id !== msg.id),
            isRunning: false,
            liveTps: null,
            heldChoice: { sessionId, draft, queueItemIds: heldQueueIds(sessionId) },
            notice: "notice.heldQueueChanged",
          }));
        } else if (
          e instanceof AcpRequestError &&
          e.data?.reasonCode === "rewindLost"
        ) {
          // The rewound message can no longer be edited. Nothing is pending
          // any more; reload the session and keep the draft in the composer.
          pendingRewind = null;
          localPromptActive = false;
          set((state) => ({
            messages: state.messages.filter((m) => m.id !== msg.id),
            isRunning: false,
            liveTps: null,
          }));
          prefillSeq += 1;
          set({ composerPrefill: { text: draft.text, images: draft.images, nonce: prefillSeq } });
          if (get().activeSessionId === sessionId)
            await get().loadSession(sessionId, { reload: true });
        } else if (
          e instanceof AcpRequestError &&
          e.data?.reasonCode === "rewindNeedsText"
        ) {
          // The rewind is still pending: resend the text only.
          localPromptActive = false;
          set((state) => ({
            messages: state.messages.filter((m) => m.id !== msg.id),
            isRunning: false,
            liveTps: null,
          }));
          const retry: PromptDraft = { text: draft.text, images: [] };
          if (get().activeSessionId === sessionId)
            await get().runPrompt(retry);
          else setQueue(sessionId, [retry, ...(get().pendingPrompts[sessionId] ?? [])]);
        } else if (
          e instanceof AcpRequestError &&
          e.data?.reasonCode === "attachmentsNotQueued"
        ) {
          // The bridge carries text alone into a busy session (the queued
          // path is the v4 sendText): the draft waits in the outbox for the
          // send that can carry it, once the session is free.
          localPromptActive = false;
          set((state) => ({
            messages: state.messages.filter((m) => m.id !== msg.id),
            isRunning: false,
            liveTps: null,
          }));
          setQueue(sessionId, [draft, ...(get().pendingPrompts[sessionId] ?? [])]);
        } else {
          localPromptActive = false;
          set((state) => ({
            messages: state.messages.filter((m) => m.id !== msg.id),
            isRunning: false,
            liveTps: null,
          }));
          setQueue(sessionId, [
            draft,
            ...(get().pendingPrompts[sessionId] ?? []),
          ]);
          set({ notice: `prompt failed: ${(e as Error).message}` });
        }
      }
    },

    // The held-queue choice (V2 follow-up delivery): resend the draft with
    // the disposition — against the queue the choice showed — or drop it.
    answerHeldChoice: async (disposition) => {
      const choice = get().heldChoice;
      if (!choice) return;
      set({ heldChoice: null });
      if (disposition === "cancel") return;
      if (get().activeSessionId !== choice.sessionId) return;
      await get().runPrompt(choice.draft, {
        heldQueueDisposition: disposition,
        heldQueueItemIds: choice.queueItemIds,
      });
    },

    forceSendPending: (index) => {
      const s = get();
      const sid = s.activeSessionId;
      if (!sid) return;
      const queue = s.pendingPrompts[sid] ?? [];
      if (queue.length === 0) {
        // Nothing of ours is waiting: promote the server queue's first item
        // that is at rest and not frozen for an editor.
        const queueView = s.serverQueues[sid];
        const head = queueView?.queue.items.find(
          (item) => isQueueItemAtRest(item) && !item.editLock,
        );
        if (!head) return;
        const promotion = queueView?.availability?.sendQueuedNow;
        if (promotion && !promotion.allowed) {
          // Upstream refuses it — mid-turn for the relay's queue, which never
          // preempts. Said in upstream's own terms: silence here read as
          // "already sent".
          notifyQueueFailure(promotion.reasonCode);
          return;
        }
        void get().queueSendNow(sid, head.queueItemId);
        return;
      }
      // During replay there is no turn to interrupt; the queue fires on load.
      if (s.loadingSession) return;
      // Disconnected: runPrompt would silently swallow the draft — the
      // post-reconnect flush owns the outbox until the socket is back.
      if (s.connState !== "open") return;
      // Any bubble's button sends THAT draft, not the head (the order of the
      // rest is untouched). Under a running turn, text preempts on the
      // server — upstream's send-now is one atomic step, no client-side
      // cancel. An image draft cannot ride that path, so it takes the old
      // way: cancel, then send on the settle.
      const i = Math.min(Math.max(index ?? 0, 0), queue.length - 1);
      const draft = queue[i]!;
      const rest = queue.filter((_, j) => j !== i);
      if (s.isRunning && draft.images.length === 0) {
        setQueue(sid, rest);
        void get().runPrompt(draft, { requestedDelivery: "startNow" });
        return;
      }
      if (s.isRunning) {
        setQueue(sid, [draft, ...rest]);
        get().cancelTurn();
        if (!localPromptActive) {
          // Foreign/restored turn: the prompt response goes to the prompting
          // connection and a turn-end broadcast may never arrive here either
          // — waiting for the settle-flush dead-ends the queue. The cancel
          // stops the turn; anything still draining is preempted by the
          // prompt itself, so flush the head immediately.
          set({ isRunning: false, liveTps: null });
          cacheActiveSnapshot();
          flushPending();
        }
        return;
      }
      setQueue(sid, rest);
      void get().runPrompt(draft);
    },

    discardPending: (index) => {
      const s = get();
      const sid = s.activeSessionId;
      if (!sid) return;
      const queue = s.pendingPrompts[sid] ?? [];
      if (index < 0 || index >= queue.length) return;
      setQueue(
        sid,
        queue.filter((_, i) => i !== index),
      );
    },

    editPending: (index) => {
      const s = get();
      const sid = s.activeSessionId;
      if (!sid) return;
      const queue = s.pendingPrompts[sid] ?? [];
      if (index < 0 || index >= queue.length) return;
      const draft = queue[index];
      setQueue(
        sid,
        queue.filter((_, i) => i !== index),
      );
      prefillSeq += 1;
      set({
        composerPrefill: {
          text: draft.text,
          images: draft.images,
          nonce: prefillSeq,
        },
      });
    },

    // ---- the server prompt queue (ADR-0011 R6) ----

    refreshServerQueue: async (sessionId) => {
      const conn = acp;
      if (!conn || get().connState !== "open") return;
      try {
        const result = (await conn.request("_zcode/queue/get", {
          sessionId,
        })) as { view?: unknown } | null;
        if (acp !== conn) return;
        applyQueueView(sessionId, result?.view);
        releaseOrphanEditLocks(sessionId);
      } catch {
        // The next push carries the view.
      }
    },

    queueSendNow: async (sessionId, queueItemId) => {
      if (!queueAllows(get().serverQueues[sessionId], "sendQueuedNow")) return;
      await userQueueCommand(sessionId, "_zcode/queue/sendNow", { queueItemId });
    },

    queueReorder: async (sessionId, queueItemId, direction) => {
      const target = reorderTarget(
        get().serverQueues[sessionId]?.queue.items ?? [],
        queueItemId,
        direction,
      );
      if (target)
        await userQueueCommand(sessionId, "_zcode/queue/reorder", {
          queueItemId,
          ...target,
        });
    },

    queueDelete: async (sessionId, queueItemId) => {
      await userQueueCommand(sessionId, "_zcode/queue/delete", { queueItemId });
    },

    queueSetAutoDrain: async (sessionId, autoDrain) => {
      await userQueueCommand(sessionId, "_zcode/queue/setAutoDrain", { autoDrain });
    },

    queueSetFollowupMode: async (sessionId, mode) => {
      if (!queueAllows(get().serverQueues[sessionId], "setFollowupMode")) return;
      await userQueueCommand(sessionId, "_zcode/queue/setMode", { mode });
    },

    queueReleaseEdit: async (sessionId, queueItemId) => {
      await userQueueCommand(sessionId, "_zcode/queue/releaseEdit", { queueItemId });
    },

    requestPrediction,
    clearPrediction,

    // ---- change detail and file rewind (V2 `_zcode/rewind/*`) ----

    openChangeDetail: (sessionId, turnRef) => {
      const conn = acp;
      if (!conn) return;
      const base = { sessionId, turnRef };
      // The sheet belongs to the turn it was opened on; an answer for a turn
      // the user already left is dropped.
      const stale = () => get().changeDetail?.turnRef !== turnRef;
      set({ changeDetail: { ...base, status: "loading", files: [] } });
      void conn.request("_zcode/rewind/file_changes", { sessionId, ...turnRef }).then(
        (result) => {
          if (stale()) return;
          set({ changeDetail: { ...base, status: "ready", ...parseChangeDetail(result) } });
        },
        (e: Error) => {
          if (stale()) return;
          set({ changeDetail: { ...base, status: "error", files: [], error: e.message } });
        },
      );
    },

    closeChangeDetail: () => set({ changeDetail: null }),

    previewFileRewind: async () => {
      const d = get().changeDetail;
      const conn = acp;
      if (!d || !conn || d.previewLoading || d.applying) return;
      set({ changeDetail: { ...d, preview: undefined, previewLoading: true } });
      try {
        const preview = parseRewindPreview(
          await conn.request("_zcode/rewind/preview", {
            sessionId: d.sessionId,
            ...d.turnRef,
          }),
        );
        if (get().changeDetail?.turnRef !== d.turnRef) return;
        set({ changeDetail: { ...get().changeDetail!, preview, previewLoading: false } });
      } catch {
        if (get().changeDetail?.turnRef !== d.turnRef) return;
        set({ changeDetail: { ...get().changeDetail!, preview: null, previewLoading: false } });
      }
    },

    applyFileRewind: async () => {
      const d = get().changeDetail;
      const conn = acp;
      if (!d || !conn || !d.preview?.canApply || d.applying) return;
      set({ changeDetail: { ...d, applying: true } });
      try {
        const result = (await conn.request("_zcode/rewind/apply", {
          sessionId: d.sessionId,
          ...d.turnRef,
        })) as { ack?: { status?: unknown; message?: unknown } } | null;
        if (result?.ack?.status !== "accepted") {
          throw new Error(String(result?.ack?.status ?? "rewind was not applied"));
        }
        if (get().changeDetail?.turnRef === d.turnRef) set({ changeDetail: null });
        // The restore runs as a turn of its own: it streams in like any reply.
        set({ notice: "notice.filesRestored" });
      } catch (e) {
        if (get().changeDetail?.turnRef !== d.turnRef) return;
        set({ changeDetail: { ...get().changeDetail!, applying: false } });
        get().notify(`restore files failed: ${e instanceof Error ? e.message : String(e)}`);
      }
    },

    forkFrom: async (sessionId, cursorId) => {
      const conn = acp;
      const instanceId = get().instanceId;
      if (!conn || !instanceId || get().connState !== "open") {
        set({ notice: "notice.forkOffline" });
        return false;
      }
      try {
        // cwd is REQUIRED by the V2 schema (as on session/resume). The bridge
        // ignores it here — a fork runs where its source does — so a stale hub
        // list may fall back to "/".
        const result = (await conn.request("session/fork", {
          sessionId,
          cwd: instanceWorkspace() ?? "/",
          cursorId,
        })) as { sessionId?: unknown } | null;
        const forked = typeof result?.sessionId === "string" ? result.sessionId : "";
        if (!forked) throw new Error("fork returned no session");
        // The fork lives on the bridge that made it — the one we are on.
        await get().openSession(instanceId, forked);
        return true;
      } catch (e) {
        set({ notice: `fork failed: ${e instanceof Error ? e.message : String(e)}` });
        return false;
      }
    },

    archiveSession: async (instanceId, sessionId, archived) => {
      const client = hub();
      if (!client) return false;
      try {
        await client.archiveSession(instanceId, sessionId, archived);
        return true;
      } catch (e) {
        set({
          notice: `${archived ? "archive" : "unarchive"} failed: ${e instanceof Error ? e.message : String(e)}`,
        });
        return false;
      }
    },

    startQueueEdit: async (sessionId, queueItemId) => {
      const s = get();
      const item = s.serverQueues[sessionId]?.queue.items.find(
        (i) => i.queueItemId === queueItemId,
      );
      // The composer edits the open session; a frozen or departing item has
      // no edit entry.
      if (!item || !isQueueItemEditable(item) || s.activeSessionId !== sessionId) return;
      // One rewrite at a time: an edit already open is cancelled (its lock
      // released) before this one is asked for.
      if (s.queueEditing) get().cancelQueueEdit();
      set({ queueEditing: { sessionId, queueItemId, phase: "locking", lockSeen: false } });
      const out = await runQueueCommand(sessionId, "_zcode/queue/lockEdit", {
        queueItemId,
        editorId: queueEditorIdOf(),
      });
      const editing = get().queueEditing;
      // Cancelled (or replaced) while the lock was in flight: that path
      // already sent the release, which lands after the lock upstream.
      if (editing?.sessionId !== sessionId || editing.queueItemId !== queueItemId) return;
      if (!out.ok || out.ack?.status === "noop") {
        set({ queueEditing: null });
        if (!out.ok && !out.silent) notifyQueueFailure(out.reason);
        return;
      }
      // The lock's ACK and the view that shows it are not ordered: trust
      // whichever is already here.
      const locked = get().serverQueues[sessionId]?.queue.items.some(
        (i) => i.queueItemId === queueItemId && i.editLock?.editorId === queueEditorIdOf(),
      );
      set({
        queueEditing: { sessionId, queueItemId, phase: "editing", lockSeen: locked },
      });
      prefillSeq += 1;
      set({ composerPrefill: { text: item.text ?? "", nonce: prefillSeq } });
    },

    cancelQueueEdit: () => {
      const editing = get().queueEditing;
      if (!editing) return;
      set({ queueEditing: null });
      // The lock goes back even while it is still being asked for: commands
      // of one session run in order upstream, so the release lands after it.
      void runQueueCommand(editing.sessionId, "_zcode/queue/releaseEdit", {
        queueItemId: editing.queueItemId,
      });
    },

    cancelTurn: () => {
      const s = get();
      if (!acp || !s.activeSessionId) return;
      // session/cancel is a NOTIFICATION in ACP (no id, no response).
      acp.notify("session/cancel", { sessionId: s.activeSessionId });
    },

    cancelBackground: async (task) => {
      const conn = acp;
      const sid = get().activeSessionId;
      if (!conn || !sid || get().connState !== "open") return;
      try {
        if (task.type === "terminal") {
          await conn.request("terminal/cancel", {
            sessionId: sid,
            terminalId: task.terminalId,
          });
        } else if (task.type === "tool_call") {
          await conn.request("tool_call/cancel", {
            sessionId: sid,
            toolCallId: task.toolCallId,
          });
        } else {
          conn.notify("session/cancel", { sessionId: task.sessionId });
        }
        // Handed over — the final update confirms. The control goes now so a
        // second tap cannot race a second request.
        updateBackgroundTask(sid, task, (t) => ({ ...t, cancellable: false }));
      } catch (e) {
        if (e instanceof AcpRequestError && e.code === -32602) {
          // Unknown or already finished — the bridge's one answer for both.
          // A card still showing the item live missed its end: drop it.
          updateBackgroundTask(sid, task, () => null);
          return;
        }
        if (!isTransientConnError(e)) {
          get().notify(`stop failed: ${e instanceof Error ? e.message : String(e)}`);
        }
      }
    },

    dismissBackground: (task) => {
      const sid = get().activeSessionId;
      if (sid) updateBackgroundTask(sid, task, () => null);
      if (task.type === "subagent") {
        childParent.delete(task.sessionId);
        set((s) => {
          const hasTranscript = task.sessionId in s.childTranscripts;
          const closing = s.subagentSheet === task.sessionId;
          if (!hasTranscript && !closing) return {};
          const next: Partial<AppState> = {};
          if (hasTranscript) {
            const childTranscripts = { ...s.childTranscripts };
            delete childTranscripts[task.sessionId];
            next.childTranscripts = childTranscripts;
          }
          if (closing) next.subagentSheet = null;
          return next;
        });
      }
    },

    openSubagent: (sessionId) => set({ subagentSheet: sessionId }),

    // Standard rewind (ACP 2.16.0): `session/rewind` over the held cursor,
    // then the text-only replacement prompt after the answer. The optimistic
    // isRunning closes the composer gap until the bridge's own busy raise
    // lands; a failed request must undo it.
    editUserMessage: async (cursorIdOrMessageId, newText) => {
      const s = get();
      const sid = s.activeSessionId;
      const held = s.rewindCursor;
      if (!acp || s.connState !== "open" || !sid || !held) return;
      if (
        cursorIdOrMessageId !== held.cursorId &&
        cursorIdOrMessageId !== held.messageId
      )
        return;
      await beginRewind(sid, held.cursorId, "edit", newText);
    },

    retryTurn: async (cursorIdOrMessageId) => {
      const s = get();
      const sid = s.activeSessionId;
      const held = s.rewindCursor;
      if (!acp || s.connState !== "open" || !sid || !held) return;
      if (
        cursorIdOrMessageId &&
        cursorIdOrMessageId !== held.cursorId &&
        cursorIdOrMessageId !== held.messageId
      )
        return;
      // Regenerate sends the ORIGINAL text of the anchored user message,
      // captured now — before `session_rewound` removes the row.
      const anchor = s.messages.find(
        (m) => m.id === held.messageId || m.mid === held.messageId,
      );
      if (!anchor) return;
      const text = anchor.parts
        .filter((p): p is { type: "text"; text: string } => p.type === "text")
        .map((p) => p.text)
        .join("");
      await beginRewind(sid, held.cursorId, "retry", text);
    },

    retryConnection: () => {
      const s = get();
      if (s.connState !== "unsupported" || !s.profile || !s.instanceId) return;
      set({ connState: "connecting" });
      void openConnection(s.profile, s.instanceId);
    },

    abortConnection: () => {
      connSeq++;
      acp?.close();
      acp = null;
      stopReconnect();
      dropQueuedUpdates();
      pendingResponds.clear();
      pendingElicitResponds.clear();
      connectingSince = 0;
      reconnectRunSince = 0;
      reconnectAttempt = 0;
      set({
        connState: "idle",
        instanceId: null,
        activeSessionId: null,
        messages: [],
        planEntries: null,
        permissions: {},
        elicitations: {},
        notice: null,
        replayCursor: null,
        hasMore: false,
        totalMessages: null,
        loadingEarlier: false,
        configOptions: [],
        currentModeId: null,
        usage: null,
        cacheHit: null,
        turnStats: null,
        availableCommands: [],
        fsCapable: false,
        quotaCapable: false,
        pageMarkerCapable: false,
        rewindCursor: null,
        cumulativeUsage: null,
        rewindMark: null,
        sessionStates: {},
        ...backgroundResetPatch(),
        ...queueResetPatch(),
        loadingSession: false,
        isRunning: false,
        liveTps: null,
      });
    },

    toggleSessionPin: (sessionId) => {
      set((s) => {
        const pinnedSessions = s.pinnedSessions.includes(sessionId)
          ? s.pinnedSessions.filter((x) => x !== sessionId)
          : [...s.pinnedSessions, sessionId];
        savePinnedSessions(pinnedSessions);
        return { pinnedSessions };
      });
    },

    answerPermission: (requestId, optionId) => {
      const respond = pendingResponds.get(requestId);
      if (!respond) return;
      pendingResponds.delete(requestId);
      const cleared: string[] = [];
      set((s) => {
        const permissions = { ...s.permissions };
        for (const [sid, p] of Object.entries(permissions)) {
          if (p.requestId === requestId) {
            delete permissions[sid];
            cleared.push(sid);
          }
        }
        return { permissions };
      });
      for (const sid of cleared)
        setActivity(sid, { awaitingPermission: false });
      respond({ outcome: { outcome: "selected", optionId } });
    },

    answerElicitation: (requestId, content) => {
      const respond = pendingElicitResponds.get(requestId);
      if (!respond) return;
      pendingElicitResponds.delete(requestId);
      const cleared: string[] = [];
      set((s) => {
        const elicitations = { ...s.elicitations };
        for (const [sid, e] of Object.entries(elicitations)) {
          if (e.requestId === requestId) {
            delete elicitations[sid];
            cleared.push(sid);
          }
        }
        return { elicitations };
      });
      for (const sid of cleared)
        setActivity(sid, { awaitingPermission: false });
      // Wire shape (elicitation/create): accept carries the form content,
      // anything else declines. Absent fields = skipped questions.
      respond(content ? { action: "accept", content } : { action: "decline" });
    },

    dismissNotice: () => set({ notice: null }),

    notify: (text) => {
      const id = ++toastSeq;
      set({ toast: { id, text } });
      if (toastTimer) clearTimeout(toastTimer);
      // A newer toast (higher id) resets the timer; the stale one is a no-op.
      toastTimer = setTimeout(() => {
        toastTimer = null;
        set((s) => (s.toast?.id === id ? { toast: null } : s));
      }, TOAST_MS);
    },

    dismissToast: () => {
      if (toastTimer) {
        clearTimeout(toastTimer);
        toastTimer = null;
      }
      set({ toast: null });
    },

    // ---- ZCode configuration (ADR-0009) ----
    // Config-screen state and actions live in ./configSlice.
    ...createConfigSlice(set, get, hub),
    ...createEnginesSlice(set, get, hub),

    // ---- dynamic workflows (bridge 0.48.0, server ADR-0029) ----

    setComposerPrefill: (text) => {
      // Monotonic nonce: the same prompt text requested twice must still be
      // distinguishable, or the second request would not re-trigger the
      // composer's consumption effect.
      prefillSeq += 1;
      set({ composerPrefill: { text, nonce: prefillSeq } });
    },

    clearComposerPrefill: () => set({ composerPrefill: null }),

    workflowAction: async (label, fn, silent = false, onError, iidOverride) => {
      const client = hub();
      const instanceId = iidOverride ?? get().instanceId;
      if (!client || !instanceId) {
        const message = notConnectedMessage();
        if (!silent) get().notify(`${label} failed: ${message}`);
        onError?.(message);
        return null;
      }
      try {
        return await fn(client, instanceId);
      } catch (e) {
        const message = describeHubError(e);
        if (!silent) get().notify(`${label} failed: ${message}`);
        onError?.(message);
        return null;
      }
    },

    startWorkflow: async (input) => {
      const res = await get().workflowAction(
        "start workflow",
        (client, iid) =>
          client.workflowStart(iid, input.scope, input.name, {
            ...(input.args ? { args: input.args } : {}),
            ...(input.sessionId ? { sessionId: input.sessionId } : {}),
          }),
        false,
        undefined,
        input.instanceId,
      );
      if (!res) return null;
      // Remember the join the response just minted: `runId → acpSessionId`
      // exists nowhere else the app can read it (history rows carry the
      // BACKEND session id), and without it the run's rows could never be
      // opened, inspected, or resumed from this app later.
      if (res.runId) {
        rememberLaunch({
          runId: res.runId,
          acpSessionId: res.acpSessionId,
          instanceId: input.instanceId ?? get().instanceId ?? "",
          name: input.name,
          scope: input.scope,
          at: Date.now(),
        });
      }
      return res;
    },

    resumeWorkflowRun: async (input) => {
      const res = await get().workflowAction(
        "resume run",
        (client, iid) =>
          client.workflowResume(iid, input.runId, {
            sessionId: input.sessionId,
            ...(input.name ? { name: input.name } : {}),
          }),
        false,
        undefined,
        input.instanceId,
      );
      return res !== null;
    },

    amendWorkflowRun: async (input) => {
      return get().workflowAction(
        "amend run settings",
        (client, iid) =>
          client.amendRunSettings(
            iid,
            input.runId,
            input.sessionId,
            input.body,
          ),
        false,
        undefined,
        input.instanceId,
      );
    },

    stopWorkflowRun: async (runId, sessionId, instanceId) => {
      // The hub route reaches a run on ANY instance; the ACP socket below is
      // bound to the connected one only.
      if (instanceId) {
        const res = await get().workflowAction(
          "stop run",
          (client, iid) => client.workflowStop(iid, runId, { sessionId }),
          false,
          undefined,
          instanceId,
        );
        return res !== null;
      }
      // No owning instance to route through: the run must be one this
      // connection already lists for the session. V2 has no
      // `session/cancelBackgroundTask`; a run is cancelled through its tool
      // call, and the registration's task id is what ties it to the run id.
      const conn = acp;
      if (!conn) {
        get().notify("stop run failed: not connected");
        return false;
      }
      const task = get().background[sessionId]?.tasks.find(
        (t): t is WorkflowTask => t.type === "tool_call" && t.taskId === runId && t.cancellable,
      );
      if (!task) {
        get().notify("stop run failed: run not found or already settled");
        return false;
      }
      try {
        await conn.request("tool_call/cancel", {
          sessionId,
          toolCallId: task.toolCallId,
        });
        updateBackgroundTask(sessionId, task, (t) => ({ ...t, cancellable: false }));
        return true;
      } catch (e) {
        if (e instanceof AcpRequestError && e.code === -32602) {
          // Unknown or already finished: a card still showing the run live
          // missed its end.
          updateBackgroundTask(sessionId, task, () => null);
        }
        get().notify(
          `stop run failed: ${e instanceof Error ? e.message : String(e)}`,
        );
        return false;
      }
    },

    loadRunSummaries: async (sessionIds, iidOverride) => {
      const client = hub();
      const instanceId = iidOverride ?? get().instanceId;
      if (!client || !instanceId) return {};
      const out: Record<string, ConversationRunSummary[]> = {};
      await Promise.allSettled(
        sessionIds.map(async (sessionId) => {
          const res = await client.conversationRuns(instanceId, sessionId);
          if (res?.runs) out[sessionId] = res.runs;
        }),
      );
      return out;
    },

    openWorkflowRun: (target) => {
      set({ workflowRunTarget: target });
      get().openConfig("workflows");
    },

    clearWorkflowRunTarget: () => set({ workflowRunTarget: null }),

    refreshWorkflowHubIfLoaded: () => {
      if (get().workflowHub !== null) void get().loadWorkflowHub();
    },

    // The management page's machine-level list, served PRE-AGGREGATED by the
    // hub (/api/workflow-overview — bridge 0.60.0): one global group + one
    // project group per WORKSPACE (the hub dedupes the editor/serve bridge
    // pair and races the reads), each joined hub-side with its per-name
    // newest journal row, plus the machine-wide active-run list. The app
    // renders the answer as-is — no cross-instance merging here.
    loadWorkflowHub: async () => {
      const client = hub();
      if (!client) return;
      set({ workflowHubLoading: true });
      try {
        const res = await client.workflowOverview();
        set({
          workflowHub: res.groups ?? [],
          workflowActiveRuns: res.activeRuns ?? [],
          workflowRecentRuns: res.recentRuns ?? [],
          workflowHubError: null,
          workflowHubLoading: false,
        });
      } catch (e) {
        // 404 = the hub PREDATES the overview route: a version gap, not a
        // transient failure — surface the actionable "restart the hub" story.
        // Anything else is a blip: keep the last groups, no error paint over
        // working content (the FIRST load of a broken connection still needs
        // a story, so an empty list with nothing yet loaded takes the error).
        const message =
          e instanceof HubApiError && e.status === 404
            ? "the hub does not serve the workflow overview yet — restart the hub to update it"
            : e instanceof Error
              ? e.message
              : String(e);
        const hadData = get().workflowHub !== null;
        set({
          ...(hadData
            ? {}
            : {
                workflowHub: [],
                workflowActiveRuns: [],
                workflowRecentRuns: [],
              }),
          workflowHubError: hadData ? get().workflowHubError : message,
          workflowHubLoading: false,
        });
      }
    },
  };
});

// Zombie-socket guard: deep-sleep wake is the one moment connState can lie
// ("open" socket that died mid-sleep without an onclose). Validate on every
// foreground return — the probe is one tiny round-trip on a healthy pipe.
// The interval covers the wedge that lands AFTER the wake probe already ran
// (e.g. a reconnect attempt stuck on an unbounded await): without it the
// banner can stick on "reconnecting" until the user exits and re-enters,
// because nothing else re-examines the loop while the screen stays on.
if (typeof document !== "undefined") {
  document.addEventListener("visibilitychange", () => {
    useAppStore.getState().applyVisibility();
  });
  setInterval(() => {
    if (document.visibilityState === "visible")
      useAppStore.getState().wakeProbe();
  }, 20_000);
}
