import { Fragment, useEffect } from "react";
import { useTranslation } from "react-i18next";
import { RefreshCw } from "lucide-react";
import { useAppStore } from "../store/appStore";
import type {
  AntigravityUsageStats,
  GoWindowEntry,
  QuotaMeter,
  QuotaPool,
} from "../lib/types";

// Local `MM-DD HH:MM` reset stamp — the same layout the zcode-quota CLI card
// uses, so the app reads identically to the terminal output.
function fmtResetTime(ms: number): string {
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return "";
  const p = (n: number) => String(n).padStart(2, "0");
  return `${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

// Last-refresh stamp: `HH:MM` today, `MM-DD HH:MM` otherwise.
function fmtRefreshedAt(ms: number): string {
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return "";
  if (d.toDateString() === new Date().toDateString()) {
    const p = (n: number) => String(n).padStart(2, "0");
    return `${p(d.getHours())}:${p(d.getMinutes())}`;
  }
  return fmtResetTime(ms);
}

function capitalise(s: string): string {
  return s ? s.charAt(0).toUpperCase() + s.slice(1) : s;
}

// CLI parity (zcode-quota's roundTenth): the hub ships raw percents (Ollama
// is `fraction * 100`, unrounded), so cap the display at one decimal — `12.3`,
// not `12.34567`; integral values print without the trailing `.0`.
function fmtPercent(pct: number): string {
  return String(Math.round(pct * 10) / 10);
}

// Status lines, verbatim from the CLI card's non-success prose.
const GLM_STATUS: Record<string, string> = {
  auth_error: "🔒 Quota auth expired — re-login in the ZCode app",
  rate_limited: "⏳ Quota service busy, try again shortly",
  unavailable: "⚠ Quota info unavailable",
};
const GO_STATUS: Record<string, string> = {
  auth_error: "auth expired — refresh your opencode.ai cookie",
  unavailable: "unavailable",
};
// Mirrors the CLI card's Ollama Cloud prose (cloud.ollama.ai keys).
const OC_STATUS: Record<string, string> = {
  auth_error: "auth expired — refresh your Ollama Cloud API key",
  unavailable: "unavailable",
};
// The Antigravity engine has no sign-in kind of its own here — the hub
// answers `unavailable` when its CLI fails or is not logged in.
const AG_STATUS: Record<string, string> = {
  unavailable: "unavailable",
};

// One bar line — CLI layout: label, bar, then `NN% · reset · count` trailing.
// The per-item MCP breakdown is deliberately dropped; the totals suffice.
// CLI-parity heat color (zcode-quota's heatColor): green → yellow → red,
// piecewise-linear at 0/50/100% — Tailwind green-500 / yellow-500 / red-500.
function heatColor(pct: number): string {
  const p = Math.max(0, Math.min(100, pct));
  const lerp = (a: number, b: number, t: number) => Math.round(a + (b - a) * t);
  const [r, g, b] =
    p < 50
      ? [lerp(34, 234, p / 50), lerp(197, 179, p / 50), lerp(94, 8, p / 50)]
      : [
          lerp(234, 239, (p - 50) / 50),
          lerp(179, 68, (p - 50) / 50),
          lerp(8, 68, (p - 50) / 50),
        ];
  return `rgb(${r}, ${g}, ${b})`;
}

// One quota bar line. Exported for the plan-quota configuration screen
// (ADR-0009), which renders the same allowance with spend controls under it —
// one row implementation, so the two surfaces cannot drift apart visually.
// `compact` (the side panels' card) lays the CLI's single line out literally —
// label, bar, then the trailing `NN% · reset · count` beside it; the page
// keeps the bar under the label.
export function QuotaRow({
  label,
  percent,
  resetMs,
  used,
  total,
  compact = false,
}: {
  label: string;
  percent: number;
  resetMs?: number;
  used?: number;
  total?: number;
  compact?: boolean;
}) {
  const clamped = Math.min(100, Math.max(0, percent));
  const bar = (
    <div
      className={`h-1 overflow-hidden rounded-full bg-selected ${
        compact ? "min-w-8 flex-1" : "mt-1"
      }`}
    >
      <div
        className="h-full rounded-full"
        style={{ width: `${clamped}%`, backgroundColor: heatColor(clamped) }}
      />
    </div>
  );
  // `used / total` when the API carries counts (GLM); the Go source only
  // exposes a percentage, so those rows stay on `NN%`.
  const value = (
    <span className="shrink-0 truncate text-xs tabular-nums text-faint">
      {used != null && total != null
        ? `${used} / ${total}`
        : `${fmtPercent(percent)}%`}
      {resetMs != null && ` · ${fmtResetTime(resetMs)}`}
    </span>
  );
  if (compact) {
    return (
      <div className="flex items-center gap-2 px-4 py-1.5">
        <span className="min-w-0 truncate font-mono text-xs text-dim">
          {label}
        </span>
        {bar}
        {value}
      </div>
    );
  }
  return (
    <div className="px-4 py-1.5">
      <div className="flex items-baseline justify-between gap-3">
        <span className="shrink-0 font-mono text-xs text-dim">{label}</span>
        {value}
      </div>
      {bar}
    </div>
  );
}

export function SectionLabel({
  title,
  divided,
}: {
  title: string;
  divided?: boolean;
}) {
  return (
    <h3
      className={`px-4 pb-0.5 pt-2 text-2xs font-medium uppercase tracking-wide text-faint ${
        divided ? "mt-2 border-t border-hairline" : ""
      }`}
    >
      {title}
    </h3>
  );
}

// The Antigravity engine's limits (bridge 0.105): one row per limit window. A
// caption per group only when there is more than one — the rows then need
// saying whose they are. `not_configured` (the engine's CLI is not installed
// on the hub's machine) hides the section, like an unconfigured provider.
function AntigravitySection({ section }: { section: AntigravityUsageStats }) {
  if (section.kind === "not_configured") return null;
  return (
    <>
      <SectionLabel title="Antigravity" divided />
      {section.kind === "success" ? (
        section.groups?.map((g) => (
          <Fragment key={g.name}>
            {(section.groups?.length ?? 0) > 1 && (
              <p className="px-4 pt-1 text-xs text-dim">{g.name}</p>
            )}
            {g.buckets.map((b) => (
              <QuotaRow
                key={b.id}
                label={b.label}
                percent={b.usagePercent}
                resetMs={b.resetsAt}
                compact
              />
            ))}
          </Fragment>
        ))
      ) : (
        <p className="px-4 py-1 text-xs text-faint">
          {AG_STATUS[section.kind] ?? AG_STATUS.unavailable}
        </p>
      )}
    </>
  );
}

// The standard `quota/status` allowance: one section per pool, one row per
// meter, every value optional (show only what is reported). The bridge owns
// the ordering and the pool verdicts; the card renders them as given.
function QuotaPools({ pools }: { pools: QuotaPool[] }) {
  return (
    <>
      {pools.map((pool, i) => {
        const label = pool.label ?? pool.poolId;
        const title =
          pool.description &&
          (pool.state === "available" || pool.state === "exhausted")
            ? `${label} · ${capitalise(pool.description)}`
            : pool.state === "exhausted"
              ? `${label} · exhausted`
              : label;
        return (
          <Fragment key={pool.poolId}>
            <SectionLabel title={title} divided={i > 0} />
            {pool.state === "unavailable" ? (
              <p className="px-4 py-1 text-xs text-faint">
                {pool.description ?? ""}
              </p>
            ) : (
              pool.meters.map((m: QuotaMeter) => (
                <QuotaRow
                  key={m.meterId}
                  label={m.label ?? m.meterId}
                  percent={m.usedPercent ?? 0}
                  resetMs={
                    m.resetsAt ? Date.parse(m.resetsAt) || undefined : undefined
                  }
                  used={m.used}
                  total={m.limit}
                  compact
                />
              ))
            )}
          </Fragment>
        );
      })}
    </>
  );
}

// Account-level quota card. A V2 connection renders the standard
// `quota/status` pools; a view with no V2 connection falls back to the hub
// REST `/api/quota` answer (ADR-0005). Session-independent: rendered by both
// the chat-side SessionPanel and the global SettingsPanel. Mounting the card
// (a panel just opened) refreshes the data so it is current without a manual
// tap.
export function QuotaSection() {
  const { t } = useTranslation();
  const quotaPools = useAppStore((s) => s.quotaPools);
  const usageStats = useAppStore((s) => s.usageStats);
  const usageStatsAt = useAppStore((s) => s.usageStatsAt);
  const quotaUnavailable = useAppStore((s) => s.quotaUnavailable);
  const refreshUsageStats = useAppStore((s) => s.refreshUsageStats);

  useEffect(() => {
    void refreshUsageStats();
  }, [refreshUsageStats]);

  if (!quotaUnavailable && !usageStats && !quotaPools) return null;

  return (
    <>
      <div className="mt-1 flex items-center justify-between border-t border-hairline px-4 pb-1 pt-2">
        <h3 className="text-2xs font-medium uppercase tracking-wide text-faint">
          {t("quota.title")}
        </h3>
        <div className="flex items-center gap-1.5">
          {usageStatsAt != null && (
            <span className="text-2xs tabular-nums text-faint">
              {t("quota.updated")} {fmtRefreshedAt(usageStatsAt)}
            </span>
          )}
          <button
            onClick={() => void refreshUsageStats()}
            aria-label={t("quota.refresh")}
            className="flex size-7 items-center justify-center rounded-full text-faint hover:bg-hover active:bg-active"
          >
            <RefreshCw className="size-3.5" />
          </button>
        </div>
      </div>
      {quotaUnavailable ? (
        <p className="px-4 py-1 text-xs text-faint">{t("quota.unavailable")}</p>
      ) : quotaPools ? (
        <QuotaPools pools={quotaPools} />
      ) : (
        usageStats && (
          <>
            <SectionLabel
              title={`GLM Coding Plan${
                usageStats.glm.level
                  ? ` · ${capitalise(usageStats.glm.level)}`
                  : ""
              }`}
            />
            {usageStats.glm.kind === "success" ? (
              usageStats.glm.items?.map((it) => (
                <QuotaRow
                  key={it.key}
                  label={it.label}
                  percent={it.usedPercent}
                  resetMs={it.nextResetTime}
                  // CLI parity: only the MCP limit renders its absolute
                  // used/total; every other row stays on `NN%`.
                  used={it.key === "mcp" ? it.usedCount : undefined}
                  total={it.key === "mcp" ? it.totalCount : undefined}
                  compact
                />
              ))
            ) : (
              <p className="px-4 py-1 text-xs text-faint">
                {GLM_STATUS[usageStats.glm.kind] ?? GLM_STATUS.unavailable}
              </p>
            )}

            {usageStats.opencode.kind !== "not_configured" && (
              <>
                <SectionLabel title="Opencode Go" divided />
                {usageStats.opencode.kind === "success" ? (
                  usageStats.opencode.windows?.map((w: GoWindowEntry) => (
                    <QuotaRow
                      key={w.key}
                      label={w.label}
                      percent={w.usagePercent}
                      resetMs={w.resetsAt}
                      compact
                    />
                  ))
                ) : (
                  <p className="px-4 py-1 text-xs text-faint">
                    {GO_STATUS[usageStats.opencode.kind] ??
                      GO_STATUS.unavailable}
                  </p>
                )}
              </>
            )}

            {usageStats.ollama &&
              usageStats.ollama.kind !== "not_configured" && (
                <>
                  <SectionLabel title="Ollama Cloud" divided />
                  {usageStats.ollama.kind === "success" ? (
                    usageStats.ollama.windows?.map((w) => (
                      <QuotaRow
                        key={w.key}
                        label={w.label}
                        percent={w.usagePercent}
                        resetMs={w.resetsAt}
                        compact
                      />
                    ))
                  ) : (
                    <p className="px-4 py-1 text-xs text-faint">
                      {OC_STATUS[usageStats.ollama.kind] ??
                        OC_STATUS.unavailable}
                    </p>
                  )}
                </>
              )}

            {usageStats.antigravity && (
              <AntigravitySection section={usageStats.antigravity} />
            )}
          </>
        )
      )}
    </>
  );
}
