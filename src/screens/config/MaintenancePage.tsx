import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Trash2 } from "lucide-react";
import { useAppStore } from "../../store/appStore";
import { ConfigBlock, ConfigPageFrame } from "../../components/config/ConfigPage";

// Maintenance (hub route /api/maintenance/orphan-archives): drop task-index
// rows whose session data the backend no longer has.
//
// Why this page exists at all: the desktop App's archive management can only
// permanently delete a session the CLI store still holds — its preview
// answers `not-found` otherwise, and upstream has no "the bytes are gone,
// drop the index row" path. A store that was rebuilt or migrated therefore
// strands archived rows that can never be removed from the App, each one
// reporting "Original session data was not found" forever. This is the way
// out, and it is deliberately two-step: the scan is a dry run, and the
// removable count it returns must be confirmed before anything is deleted.
// Only index rows ever go — conversation bytes are never touched here.
export function MaintenancePage() {
  const { t } = useTranslation();
  const sweep = useAppStore((s) => s.configOrphanSweep);
  const sweepLive = useAppStore((s) => s.configOrphanSweepLive);
  const busy = useAppStore((s) => s.configOrphanSweepBusy);
  const sweepOrphanArchives = useAppStore((s) => s.sweepOrphanArchives);
  const [includeLive, setIncludeLive] = useState(false);
  const [confirming, setConfirming] = useState(false);

  const scan = async () => {
    setConfirming(false);
    await sweepOrphanArchives({ dryRun: true, includeLive });
  };
  const apply = async () => {
    setConfirming(false);
    await sweepOrphanArchives({ includeLive });
  };

  // A result belongs to the scope it was produced with. The checkbox can
  // move afterwards, and a removal must execute exactly the scope that was
  // counted — so a result from another scope is not shown, and cannot be
  // confirmed, until the page is scanned again.
  const resultCurrent = sweepLive === includeLive;
  // A dry-run result is the only thing worth confirming: a real run has
  // nothing left to ask about.
  const scanned = sweep !== null && sweep.dryRun && resultCurrent;
  const removable = sweep?.removed ?? 0;

  return (
    <ConfigPageFrame
      title={t("zconfig.maintenance")}
      onBack={() => useAppStore.getState().backFromConfigSection()}
      loading={busy}
      hasLoaded
    >
      <ConfigBlock title={t("zconfig.maintenanceOrphans")}>
        <div className="px-4 py-3">
          <p className="text-xs text-faint">{t("zconfig.maintenanceOrphansHint")}</p>
          <label className="mt-3 flex items-start gap-2 text-xs text-dim">
            <input
              type="checkbox"
              checked={includeLive}
              disabled={busy}
              onChange={(e) => {
                setIncludeLive(e.target.checked);
                setConfirming(false);
              }}
              className="mt-0.5"
            />
            <span>
              {t("zconfig.maintenanceIncludeLive")}
              <span className="block text-2xs text-faint">
                {t("zconfig.maintenanceIncludeLiveHint")}
              </span>
            </span>
          </label>
          <div className="mt-3">
            <button
              onClick={() => void scan()}
              disabled={busy}
              className="rounded-lg bg-hover px-3 py-1.5 text-2xs font-medium text-dim active:bg-active disabled:opacity-50"
            >
              {busy ? t("zconfig.maintenanceScanning") : t("zconfig.maintenanceScan")}
            </button>
          </div>
        </div>

        {sweep && resultCurrent && (
          <div className="mx-4 mb-3 rounded-xl bg-surface px-3 py-2.5 ring-1 ring-hairline">
            {sweep.dryRun ? (
              <p className="text-xs text-dim">
                {t("zconfig.maintenanceWouldRemove", {
                  removed: removable,
                  checked: sweep.checked,
                  kept: sweep.kept.length,
                })}
              </p>
            ) : (
              <p className="text-xs text-dim">
                {t("zconfig.maintenanceRemoved", { removed: sweep.removed })}
              </p>
            )}
            {sweep.skipped.length > 0 && (
              <p className="mt-1 text-2xs text-faint">
                {t("zconfig.maintenanceSkipped", { n: sweep.skipped.length })}
              </p>
            )}
            {scanned && removable > 0 && (
              <div className="mt-2 flex items-center gap-1.5">
                {confirming ? (
                  <>
                    <button
                      onClick={() => setConfirming(false)}
                      className="rounded-lg px-2 py-1 text-2xs text-faint"
                    >
                      {t("common.cancel")}
                    </button>
                    <button
                      onClick={() => void apply()}
                      className="flex items-center gap-1.5 rounded-lg bg-warning-wash px-2.5 py-1 text-2xs font-medium text-warning"
                    >
                      <Trash2 className="size-3" />
                      {t("zconfig.maintenanceConfirm", { n: removable })}
                    </button>
                  </>
                ) : (
                  <button
                    onClick={() => setConfirming(true)}
                    className="flex items-center gap-1.5 rounded-lg bg-hover px-2.5 py-1 text-2xs text-dim active:bg-active"
                  >
                    <Trash2 className="size-3" />
                    {t("zconfig.maintenanceRemove", { n: removable })}
                  </button>
                )}
              </div>
            )}
          </div>
        )}
      </ConfigBlock>

      <p className="px-4 pt-3 text-center text-2xs text-faint">
        {t("zconfig.maintenanceScope")}
      </p>
    </ConfigPageFrame>
  );
}
