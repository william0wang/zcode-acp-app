import { useMemo } from "react";
import { Pause, Zap } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Sheet } from "../ui";
import { haptic } from "../lib/haptic";
import { useAppStore } from "../store/appStore";
import { queueItemText } from "../store/serverQueue";

// The held-queue choice (ADR-0011 R6): the server queue is paused with
// items in it, so an input sent now does not go out silently — upstream's
// `inputRouting.mode` is "choice" and the user clears the queue and sends,
// or keeps it and sends anyway. Rendered for the session it belongs to, like
// the permission dialogs. The choice is made against the queue listed here:
// upstream refuses it if that queue moves before the tap, and the question
// is asked again.
export function HeldQueueDialog() {
  const { t } = useTranslation();
  const activeSessionId = useAppStore((s) => s.activeSessionId);
  const serverQueues = useAppStore((s) => s.serverQueues);
  const choice = useAppStore((s) => s.heldChoice);
  const answerHeldChoice = useAppStore((s) => s.answerHeldChoice);
  const heldChoice =
    choice && activeSessionId && choice.sessionId === activeSessionId ? choice : null;
  // The items the choice was asked against, as the queue lists them now.
  const items = useMemo(() => {
    const ids = new Set(heldChoice?.queueItemIds ?? []);
    return (activeSessionId ? serverQueues[activeSessionId]?.queue.items ?? [] : []).filter(
      (item) => ids.has(item.queueItemId),
    );
  }, [heldChoice, serverQueues, activeSessionId]);
  if (!heldChoice) return null;
  const choose = (disposition: "clearQueueAndSend" | "keepQueueAndSend" | "cancel") => {
    haptic();
    void answerHeldChoice(disposition);
  };
  return (
    <Sheet
      open
      blocking
      onClose={() => choose("cancel")}
      className="flex max-h-[75vh] w-full flex-col overflow-hidden"
    >
      <div className="-mx-4 min-h-0 flex-1 overflow-y-auto px-4">
        <h2 className="flex items-center gap-1.5 pt-1 text-sm font-semibold text-ink">
          <Pause className="size-4 shrink-0 text-warning" />
          {t("heldQueue.title")}
        </h2>
        <p className="mt-1 text-sm text-dim">{t("heldQueue.body", { count: items.length })}</p>
        {items.length > 0 && (
          <ul className="mt-2 flex flex-col gap-1.5">
            {items.slice(0, 5).map((item) => (
              <li
                key={item.queueItemId}
                className="truncate rounded-lg bg-raised px-3 py-1.5 text-xs text-dim"
              >
                {queueItemText(item, t("chat.queueCompactItem"))}
              </li>
            ))}
            {items.length > 5 && (
              <li className="px-3 text-xs text-faint">
                {t("heldQueue.more", { count: items.length - 5 })}
              </li>
            )}
          </ul>
        )}
      </div>
      <div className="pb-1 pt-3">
        <button
          onClick={() => choose("keepQueueAndSend")}
          className="w-full rounded-xl bg-ink px-4 py-3 text-sm font-semibold text-canvas active:brightness-90"
        >
          {t("heldQueue.keep")}
        </button>
        <button
          onClick={() => choose("clearQueueAndSend")}
          className="mt-2 w-full rounded-xl bg-danger-wash px-4 py-3 text-sm font-medium text-danger ring-1 ring-inset ring-danger/40 active:brightness-125"
        >
          <Zap className="mr-1.5 inline size-3.5" />
          {t("heldQueue.clear", { count: items.length })}
        </button>
        <button
          onClick={() => choose("cancel")}
          className="mt-2 w-full rounded-xl bg-raised px-4 py-3 text-sm font-medium text-ink ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active"
        >
          {t("common.cancel")}
        </button>
      </div>
    </Sheet>
  );
}
