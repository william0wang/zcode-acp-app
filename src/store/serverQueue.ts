/**
 * The server prompt queue (ADR-0011 R6): pure reads over the view the bridge
 * pushes (`_zcode/queue_changed`, `_zcode/queue/*` answers).
 *
 * Upstream computes everything the UI needs to decide — which input routing
 * applies right now, whether an action is allowed, which item is frozen for
 * editing — so nothing here derives product rules; this normalizes the wire
 * shape and names the reads.
 */

import type {
  InputRoutingMode,
  QueueAction,
  ServerQueueItem,
  ServerQueueView,
} from "../lib/types";

export const EMPTY_QUEUE_VIEW: ServerQueueView = {
  queue: { items: [], autoDrain: true },
};

const ROUTING_MODES: readonly InputRoutingMode[] = [
  "startNow",
  "enqueue",
  "guide",
  "reject",
  "choice",
];

function isQueueItem(value: unknown): value is ServerQueueItem {
  return (
    !!value &&
    typeof value === "object" &&
    typeof (value as { queueItemId?: unknown }).queueItemId === "string"
  );
}

/**
 * Normalize a `_zcode/queue_changed` payload or a `{view}` answer. The
 * compare-and-set watermark is left out: the bridge owns it, and it moves
 * with every frame.
 */
export function parseQueueView(raw: unknown): ServerQueueView {
  if (!raw || typeof raw !== "object") return EMPTY_QUEUE_VIEW;
  const p = raw as Record<string, unknown>;
  const source = (p.view && typeof p.view === "object" ? p.view : p) as Record<
    string,
    unknown
  >;
  const queue = (
    source.queue && typeof source.queue === "object" ? source.queue : {}
  ) as Record<string, unknown>;
  const routing = source.inputRouting as { mode?: unknown; reasonCode?: unknown } | undefined;
  const rawMode = routing?.mode;
  const mode = ROUTING_MODES.includes(rawMode as InputRoutingMode)
    ? (rawMode as InputRoutingMode)
    : undefined;
  const reasonCode = typeof routing?.reasonCode === "string" ? routing.reasonCode : undefined;
  const rawPause = queue.pauseReason;
  const pauseReason =
    rawPause === "stopped" || rawPause === "manual" || rawPause === "error"
      ? rawPause
      : undefined;
  const availability = source.availability;
  return {
    queue: {
      items: (Array.isArray(queue.items) ? queue.items : []).filter(isQueueItem),
      autoDrain: queue.autoDrain !== false,
      ...(pauseReason ? { pauseReason } : {}),
    },
    ...(mode || reasonCode ? { inputRouting: { ...(mode ? { mode } : {}), ...(reasonCode ? { reasonCode } : {}) } } : {}),
    followupMode: source.followupMode === "guide" ? "guide" : "queue",
    ...(availability && typeof availability === "object"
      ? { availability: availability as ServerQueueView["availability"] }
      : {}),
  };
}

/** True when two views say the same thing — every push re-sends the whole view. */
export function sameQueueView(a: ServerQueueView | undefined, b: ServerQueueView): boolean {
  return JSON.stringify(a ?? EMPTY_QUEUE_VIEW) === JSON.stringify(b);
}

/**
 * The `queueBusy` key of a command: its item, or — for a session-wide
 * setting (auto-drain, follow-up mode) — the method and the session.
 */
export function queueBusyKey(sessionId: string, method: string, queueItemId?: string): string {
  return queueItemId ?? `${method}:${sessionId}`;
}

/** How an input sent right now would be placed; unknown reads as a free session. */
export function routingOf(view: ServerQueueView | undefined): InputRoutingMode {
  return view?.inputRouting?.mode ?? "startNow";
}

/** Whether upstream allows a queue action on the session (absent = allowed). */
export function queueAllows(
  view: ServerQueueView | undefined,
  action: QueueAction,
): boolean {
  return view?.availability?.[action]?.allowed !== false;
}

/** The item is at rest in the queue — not reserved, not on its way into a turn. */
export function isQueueItemAtRest(item: ServerQueueItem): boolean {
  return (item.dispatch?.state ?? "queued") === "queued";
}

/**
 * Upstream's editability rule (docs/ui/composer-edit-mode.md): queued, not a
 * maintenance intent, not frozen by another editor.
 */
export function isQueueItemEditable(item: ServerQueueItem): boolean {
  return isQueueItemAtRest(item) && item.kind !== "compact" && !item.editLock;
}

/**
 * What `_zcode/queue/reorder` needs to move an item one slot: the item it
 * goes before (null = the tail). Null when the item cannot move that way.
 */
export function reorderTarget(
  items: ServerQueueItem[],
  queueItemId: string,
  direction: -1 | 1,
): { beforeQueueItemId: string | null } | null {
  const i = items.findIndex((item) => item.queueItemId === queueItemId);
  if (i < 0) return null;
  if (direction < 0) return i > 0 ? { beforeQueueItemId: items[i - 1]!.queueItemId } : null;
  return i + 2 < items.length
    ? { beforeQueueItemId: items[i + 2]!.queueItemId }
    : i + 1 < items.length
      ? { beforeQueueItemId: null }
      : null;
}

/** The item's text to show; a queued maintenance intent has a label instead. */
export function queueItemText(
  item: ServerQueueItem,
  maintenanceLabel: string,
): string {
  return item.kind === "compact" ? maintenanceLabel : (item.text ?? "");
}
