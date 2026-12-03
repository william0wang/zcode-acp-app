import { ChevronUp } from "lucide-react";
import { useTranslation } from "react-i18next";

// Full-width bottom seam that folds an expanded card shut without scrolling
// back up to its header toggle (shared across chat cards and chat sheets).
export function CollapseFooter({
  onCollapse,
  className = "",
}: {
  onCollapse: () => void;
  className?: string;
}) {
  const { t } = useTranslation();
  return (
    <button
      type="button"
      onClick={onCollapse}
      className={`flex w-full cursor-pointer items-center justify-center gap-1 border-t border-hairline px-3 py-1.5 text-xs text-faint hover:bg-hover active:bg-active ${className}`}
    >
      <ChevronUp className="size-3.5 shrink-0" />
      {t("chat.toolRunCollapse")}
    </button>
  );
}
