import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { ArrowLeft, History, Loader2, Search } from "lucide-react";
import { HubApiError, HubClient } from "../lib/hub";
import { useBackHandler } from "../lib/backNav";
import { loadCachedProjects, saveCachedProjects } from "../lib/storage";
import type {
  HubHistoryCursor,
  HubHistorySession,
  HubProject,
} from "../lib/types";
import { fmtRelative } from "../lib/time";
import { DEFAULT_ENGINE, isDefaultEngine, offeredEngines } from "../lib/engines";
import { useAppStore } from "../store/appStore";
import { Badge } from "../ui/Badge";
import { SessionList, useLongPress, type SessionRowItem } from "./SessionList";
import { projectName } from "./ProjectCreateDialog";

// Per-project session history (bridge 0.19.0, ADR-0015): browse a project's
// backend session store — closed conversations included — and resume one
// with a tap. Two surfaces, deliberately not reconciled (ADR-0015 §5):
// discovery stays the live-attention list, this is the browse/resume one,
// so the same conversation may appear in both under different ids.
// The listing is fetched strictly on demand for the chosen project: a cold
// project's first page incubates its serve bridge (~12s), so prefetching
// every project would spawn bridges for all of them.

// First page of an opened project, remembered in memory: re-entering a
// project repaints instantly instead of waiting out the serve-bridge
// incubation again. The fresh fetch still runs behind the remembered page —
// the page is as old as the app, and one shown as final kept a session closed
// since it was remembered out of the history until a restart. Deliberately
// NOT persisted — sessions churn far faster than the project list.
interface CachedFirstPage {
  rows: HubHistorySession[];
  instanceId: string;
  cursor: HubHistoryCursor | null;
}
const FIRST_PAGE_CACHE_LIMIT = 16;
const firstPageCache = new Map<string, CachedFirstPage>();

// Pages are per engine (server ADR-0040): one project's ZCode history and
// its Antigravity history are different listings, served by different bridges.
function pageKey(workspacePath: string, engine: string): string {
  return `${engine}\n${workspacePath}`;
}

function cacheFirstPage(key: string, page: CachedFirstPage): void {
  firstPageCache.delete(key);
  firstPageCache.set(key, page);
  while (firstPageCache.size > FIRST_PAGE_CACHE_LIMIT) {
    const oldest = firstPageCache.keys().next().value;
    if (oldest === undefined) break;
    firstPageCache.delete(oldest);
  }
}

/** A deleted project has no history left to remember — under any engine. */
function forgetProject(workspacePath: string): void {
  for (const key of firstPageCache.keys()) {
    if (key.endsWith(`\n${workspacePath}`)) firstPageCache.delete(key);
  }
}

export function ProjectHistoryDialog({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const profile = useAppStore((s) => s.profile);
  const resumeProjectSession = useAppStore((s) => s.resumeProjectSession);
  const deleteSession = useAppStore((s) => s.deleteSession);
  const archiveSession = useAppStore((s) => s.archiveSession);
  const deleteProject = useAppStore((s) => s.deleteProject);
  // The engine switch (server ADR-0040): another engine's history is
  // reachable only while that engine may be picked. The default engine's
  // view is the listing this dialog always showed.
  const engines = useAppStore((s) => s.engines);
  const loadEngines = useAppStore((s) => s.loadEngines);
  const offered = useMemo(() => offeredEngines(engines), [engines]);

  // Project chooser state.
  const [projects, setProjects] = useState<HubProject[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  const [selected, setSelected] = useState<string | null>(null);

  // Session list state: accumulated pages + the server's composite cursor.
  const [rows, setRows] = useState<HubHistorySession[] | null>(null);
  const [instanceId, setInstanceId] = useState("");
  const [cursor, setCursor] = useState<HubHistoryCursor | null>(null);
  const [listError, setListError] = useState<string | null>(null);
  const [loadingPage, setLoadingPage] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const [resuming, setResuming] = useState<string | null>(null);
  const [deleting, setDeleting] = useState<string | null>(null);
  // The archive filter (V2 archive, ADR-0039 B9): archived conversations stay
  // in the store and in this listing, out of the default view.
  const [archivedOnly, setArchivedOnly] = useState(false);
  // The engine whose history the open project is listing.
  const [engine, setEngine] = useState<string>(DEFAULT_ENGINE);

  // Project-level delete (server ADR-0031): the chooser row's long-press
  // target + its in-flight guard.
  const [projAction, setProjAction] = useState<HubProject | null>(null);
  const [projDeleting, setProjDeleting] = useState(false);

  // Invalidates in-flight listing responses across view switches (back /
  // another project): a late page must never land in the wrong list — its
  // cursor would corrupt the new project's pagination.
  const listSeq = useRef(0);
  // Bumped by every page appended: a first page that arrives behind a
  // remembered one must not reset a list the user has paged on.
  const viewRev = useRef(0);

  // This sheet now also opens from inside a session. A post-connect failure
  // leaves activeSessionId null, so the route to InstancePicker takes over and
  // unmounts us before the action resolves — consuming the notice here would
  // swallow it. When we are already gone, let the destination banner show it.
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  // The switch appears when the catalog lands; the default engine's listing
  // never waits for it.
  useEffect(() => {
    void loadEngines();
  }, [loadEngines]);

  useEffect(() => {
    if (!profile) return;
    // Paint the persisted list at once (null → the loading placeholder);
    // the fetch below refreshes and re-persists it.
    setProjects(loadCachedProjects(profile.hubUrl));
    const client = new HubClient(profile.hubUrl, profile.token);
    let alive = true;
    client
      .projects()
      .then((list) => {
        if (!alive) return;
        setProjects(list);
        saveCachedProjects(profile.hubUrl, list);
      })
      .catch((e) => {
        if (!alive) return;
        setError(`projects: ${e instanceof Error ? e.message : String(e)}`);
      });
    return () => {
      alive = false;
    };
  }, [profile]);

  const describeListError = (e: unknown): string => {
    if (e instanceof HubApiError) {
      // Older bridge (<0.19.0): the route doesn't exist.
      if (e.status === 404) return t("historyDialog.tooOld");
      // The project dropped off the known list — refresh and re-pick.
      if (e.status === 403) return t("notice.projectUnknown");
    }
    return `history: ${e instanceof Error ? e.message : String(e)}`;
  };

  // `replace` is the engine switch: it takes the view over even while a page
  // is still waking — the sequence bump retires that load, and this one owns
  // the spinner from here.
  const openProject = async (
    workspacePath: string,
    engine: string = DEFAULT_ENGINE,
    replace = false,
  ) => {
    if (!profile || (loadingPage && !replace)) return;
    const mySeq = ++listSeq.current;
    // Any load-more still in flight belongs to the view being replaced: it
    // can no longer clear its own flag.
    setLoadingMore(false);
    setSelected(workspacePath);
    setListError(null);
    // A remembered first page paints at once, so re-entering a project never
    // waits on the incubation again — and the fetch below runs either way:
    // the page is as old as the app (a session closed since it was
    // remembered stayed missing from the history until a restart, observed
    // live 2026-12-04 on both engines).
    const key = pageKey(workspacePath, engine);
    const hit = firstPageCache.get(key);
    if (hit) {
      // Same for a first page this view just retired.
      setLoadingPage(false);
      setRows(hit.rows);
      setInstanceId(hit.instanceId);
      setCursor(hit.cursor);
    } else {
      setRows(null);
      setCursor(null);
      setLoadingPage(true);
    }
    const myRev = viewRev.current;
    const client = new HubClient(profile.hubUrl, profile.token);
    try {
      // A cold project blocks ~12s while the hub incubates its serve bridge
      // — no client-side timeout, the spinner owns the wait.
      const page = await client.projectSessions(
        workspacePath,
        undefined,
        engine,
      );
      // Paged on meanwhile: the user's list stands, cursor and all.
      if (listSeq.current !== mySeq || viewRev.current !== myRev) return;
      setRows(page.sessions);
      setInstanceId(page.instance.id);
      setCursor(page.nextCursor);
      cacheFirstPage(key, {
        rows: page.sessions,
        instanceId: page.instance.id,
        cursor: page.nextCursor,
      });
    } catch (e) {
      if (listSeq.current !== mySeq) return;
      // A remembered page stays on screen when only its refresh failed.
      if (hit) return;
      setListError(describeListError(e));
    } finally {
      if (listSeq.current === mySeq) setLoadingPage(false);
    }
  };

  const loadMore = async () => {
    if (!profile || !selected || !cursor || loadingMore) return;
    // NOT incremented: this view owns the sequence until back/openProject.
    const mySeq = listSeq.current;
    setLoadingMore(true);
    setListError(null);
    const client = new HubClient(profile.hubUrl, profile.token);
    try {
      // The cursor rides verbatim — recomputing it from the last row's
      // updatedAt (an ISO string) would drop rows tied across the boundary.
      const page = await client.projectSessions(selected, cursor, engine);
      if (listSeq.current !== mySeq) return;
      // From here the view holds more than its first page.
      viewRev.current++;
      setRows((prev) => [...(prev ?? []), ...page.sessions]);
      setCursor(page.nextCursor);
    } catch (e) {
      if (listSeq.current !== mySeq) return;
      setListError(describeListError(e));
    } finally {
      if (listSeq.current === mySeq) setLoadingMore(false);
    }
  };

  const resume = async (sessionId: string) => {
    if (resuming || !selected) return;
    setResuming(sessionId);
    setListError(null);
    // Opening an archived conversation takes it out of the archive: it is
    // about to be used again, and an archived conversation stays out of every
    // list — the user would lose it right after leaving it.
    const row = rows?.find((r) => r.sessionId === sessionId);
    if (row?.archived && !(await archiveSession(instanceId, sessionId, false))) {
      setResuming(null);
      return;
    }
    if (row?.archived) {
      setRows((prev) =>
        (prev ?? []).map((r) => (r.sessionId === sessionId ? { ...r, archived: false } : r)),
      );
    }
    // The action reports success itself: this sheet can open from the entry
    // screen (route swap unmounts it) OR from the in-session drawer, where
    // nothing unmounts and a route-swap heuristic would misread the result.
    const ok = await resumeProjectSession(selected, sessionId, engine);
    if (ok) {
      onClose();
      return;
    }
    // Unmounted mid-flight: the destination screen owns the notice.
    if (!mounted.current) return;
    // Failure sets `notice` — surface it HERE as well: this dialog's
    // full-screen overlay hides the picker's (or the chat's) notice banner.
    const n = useAppStore.getState().notice;
    if (n) {
      setListError(n.startsWith("notice.") ? t(n) : n);
      // Consumed here — don't repeat it on the banner after close.
      useAppStore.getState().dismissNotice();
    }
    setResuming(null);
  };

  const back = () => {
    // A load-more still in flight belongs to the view we are leaving.
    listSeq.current++;
    setSelected(null);
    setRows(null);
    setCursor(null);
    setListError(null);
    setArchivedOnly(false);
    setEngine(DEFAULT_ENGINE);
    // A first page still waking was retired above and never clears this: the
    // chooser's rows stay clickable.
    setLoadingPage(false);
  };

  // Switching replaces the view even while a page is still waking: the
  // sequence bump retires the old load, the new one owns the spinner.
  const switchEngine = (next: string) => {
    if (!selected || next === engine) return;
    setArchivedOnly(false);
    setEngine(next);
    void openProject(selected, next, true);
  };

  // ADR-0031 delete: tombstones the row from every listing. This dialog
  // owns its rows locally, so success just drops the row from view; a
  // failure surfaces inline like resume's (the overlay hides the banner).
  const removeRow = async (sessionId: string) => {
    if (deleting || !instanceId) return;
    setDeleting(sessionId);
    setListError(null);
    const ok = await deleteSession(instanceId, sessionId);
    setDeleting(null);
    if (ok) {
      // A listing that started before this tombstone (the first page's
      // refresh, a load-more) still holds the row: retire it — the view
      // stands as it is, minus the row.
      listSeq.current++;
      setLoadingMore(false);
      setRows((prev) =>
        prev ? prev.filter((r) => r.sessionId !== sessionId) : prev,
      );
      // Keep the remembered first page in lockstep so a re-open does not
      // resurrect the tombstoned row.
      if (selected) {
        const key = pageKey(selected, engine);
        const cached = firstPageCache.get(key);
        if (cached)
          cacheFirstPage(key, {
            ...cached,
            rows: cached.rows.filter((r) => r.sessionId !== sessionId),
          });
      }
      return;
    }
    if (!mounted.current) return;
    const n = useAppStore.getState().notice;
    if (n) {
      setListError(n.startsWith("notice.") ? t(n) : n);
      // Consumed here — don't repeat it on the banner after close.
      useAppStore.getState().dismissNotice();
    }
  };

  // Project delete (server ADR-0031): tombstones the whole workspace — the
  // chooser owns its list locally, so success just drops the row; a failure
  // surfaces in the chooser's error slot like resume's does in the list's.
  const removeProject = async (workspacePath: string) => {
    if (projDeleting) return;
    setProjDeleting(true);
    setError(null);
    const ok = await deleteProject(workspacePath);
    setProjDeleting(false);
    if (ok) {
      setProjAction(null);
      forgetProject(workspacePath);
      const next = projects
        ? projects.filter((p) => p.workspacePath !== workspacePath)
        : null;
      setProjects(next);
      if (next && profile) saveCachedProjects(profile.hubUrl, next);
      return;
    }
    if (!mounted.current) return;
    const n = useAppStore.getState().notice;
    if (n) {
      setError(n.startsWith("notice.") ? t(n) : n);
      useAppStore.getState().dismissNotice();
    }
  };

  // The gesture mirrors the header's back button: one level up while a
  // project's session list is open, otherwise close the sheet. Both consume.
  useBackHandler(() => {
    if (projAction) {
      setProjAction(null);
    } else if (selected) {
      if (resuming === null) back();
    } else {
      onClose();
    }
    return true;
  });

  const archivedCount = useMemo(
    () => (rows ?? []).filter((s) => s.archived === true).length,
    [rows],
  );
  const items: SessionRowItem[] = useMemo(
    () =>
      (rows ?? [])
        .filter((s) => (archivedOnly ? s.archived === true : s.archived !== true))
        .map((s) => ({
          sessionId: s.sessionId,
          instanceId,
          // The listing is one engine's (server ADR-0040): its rows carry it.
          backendKind: engine,
          title: s.title,
          // The listing's updatedAt is an ISO string; rows render epoch ms.
          updatedAt: s.updatedAt
            ? Date.parse(s.updatedAt) || undefined
            : undefined,
          workspace: s.cwd,
          status: s.running ? "running" : undefined,
          workflowActive: s.workflowActivity?.active,
          archived: s.archived === true,
        })),
    [rows, instanceId, archivedOnly, engine],
  );

  // Archive from a row the sheet owns: the flag is the bridge's (any bridge
  // can flip it), the row state is ours.
  const archiveRow = (item: SessionRowItem, archived: boolean) => {
    void archiveSession(item.instanceId, item.sessionId, archived).then((ok) => {
      if (!ok) return;
      setRows((prev) =>
        (prev ?? []).map((r) => (r.sessionId === item.sessionId ? { ...r, archived } : r)),
      );
    });
  };

  const visible = (projects ?? []).filter((p) =>
    p.workspacePath.toLowerCase().includes(filter.trim().toLowerCase()),
  );
  // The engine switch rides above the list in every state of an open project:
  // a page still waking (or one that failed) is exactly when the other engine
  // is the way out.
  const engineSwitch =
    offered.length > 1 ? (
      <div className="shrink-0 px-4 pb-2">
        <div className="flex items-center gap-1.5">
          <span className="shrink-0 text-2xs text-faint">
            {t("engines.label")}
          </span>
          <div className="flex min-w-0 flex-1 flex-wrap gap-1.5">
            {offered.map((e) => (
              <button
                key={e.kind}
                onClick={() => switchEngine(e.kind)}
                disabled={resuming !== null || deleting !== null}
                aria-pressed={engine === e.kind}
                className={`flex shrink-0 items-center gap-1.5 rounded-full px-3 py-1 text-xs font-medium ring-1 ring-inset disabled:opacity-50 ${
                  engine === e.kind
                    ? "bg-ink text-canvas ring-ink"
                    : "bg-raised text-dim ring-hairline hover:bg-hover active:bg-active"
                }`}
              >
                {e.label}
                {e.probe.status === "warning" && <Badge tone="warning" dot />}
              </button>
            ))}
          </div>
        </div>
      </div>
    ) : null;

  return (
    <div className="fixed inset-0 z-50 flex items-end justify-center bg-black/60 p-3 pb-[max(var(--safe-bottom),1rem)]">
      <div className="flex max-h-[75vh] w-full max-w-md flex-col overflow-hidden rounded-2xl border border-hairline bg-surface">
        <div className="flex items-center gap-2 px-4 pt-3">
          {selected ? (
            <button
              onClick={back}
              disabled={resuming !== null}
              aria-label={t("files.back")}
              className="-ml-1 flex size-6 items-center justify-center rounded-full text-dim hover:bg-hover active:bg-active disabled:opacity-50"
            >
              <ArrowLeft className="size-4" />
            </button>
          ) : (
            <History className="size-4 shrink-0 text-info" />
          )}
          <h2 className="min-w-0 flex-1 truncate text-sm font-semibold text-ink">
            {selected ? projectName(selected) : t("historyDialog.title")}
          </h2>
          <button onClick={onClose} className="text-faint" aria-label="close">
            ✕
          </button>
        </div>
        <p className="px-4 pt-1 text-xs text-faint">
          {selected
            ? resuming
              ? // Resume POST may incubate the project's serve bridge — the
                // same wait as session-create, so the same engine-aware line.
                isDefaultEngine(engine)
                  ? t("projectDialog.creatingHint")
                  : t("projectDialog.creatingHintEngine", {
                      engine: offered.find((e) => e.kind === engine)?.label ?? engine,
                    })
              : t("historyDialog.listHint")
            : t("historyDialog.hint")}
        </p>

        {selected ? (
          rows === null ? (
            <>
              {engineSwitch}
              <div className="min-h-0 flex-1 px-4 py-8">
                {listError ? (
                  <div className="flex flex-col items-center gap-3">
                    <p className="rounded-lg bg-warning-wash px-3 py-2 text-xs text-warning ring-1 ring-warning/30">
                      {listError}
                    </p>
                    <button
                      onClick={() => void openProject(selected, engine)}
                      className="rounded-xl bg-raised px-4 py-2 text-xs font-medium text-ink ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active"
                    >
                      {t("historyDialog.retry")}
                    </button>
                  </div>
                ) : (
                  <div className="flex flex-col items-center gap-2 text-xs text-faint">
                    <Loader2 className="size-4 animate-spin" />
                    {t("historyDialog.waking")}
                  </div>
                )}
              </div>
            </>
          ) : (
            <>
              {engineSwitch}
              {listError && (
                <p className="mx-4 mb-1 shrink-0 rounded-lg bg-warning-wash px-3 py-2 text-xs text-warning ring-1 ring-warning/30">
                  {listError}
                </p>
              )}
              {archivedCount > 0 && (
                <div className="flex shrink-0 items-center gap-1.5 px-4 pb-1.5">
                  {(
                    [
                      [false, t("historyDialog.filterAll")],
                      [true, t("historyDialog.filterArchived", { n: archivedCount })],
                    ] as const
                  ).map(([on, label]) => (
                    <button
                      key={label}
                      onClick={() => setArchivedOnly(on)}
                      aria-pressed={archivedOnly === on}
                      className={`shrink-0 rounded-full px-3 py-1 text-xs font-medium ring-1 ring-inset ${
                        archivedOnly === on
                          ? "bg-ink text-canvas ring-ink"
                          : "bg-raised text-dim ring-hairline hover:bg-hover active:bg-active"
                      }`}
                    >
                      {label}
                    </button>
                  ))}
                </div>
              )}
              <SessionList
                sessions={items}
                activeKey={null}
                connecting={resuming !== null}
                onSelect={(_instanceId, sessionId) => void resume(sessionId)}
                emptyHint={t(
                  archivedOnly ? "historyDialog.archivedEmpty" : "historyDialog.listEmpty",
                )}
                readOnly
                onDelete={(item) => void removeRow(item.sessionId)}
                onArchive={archiveRow}
                footer={
                  cursor ? (
                    <button
                      onClick={() => void loadMore()}
                      disabled={loadingMore}
                      className="mx-auto mb-3 mt-1 flex items-center gap-2 rounded-xl bg-raised px-4 py-2 text-xs font-medium text-dim ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active disabled:opacity-50"
                    >
                      {loadingMore && (
                        <Loader2 className="size-3.5 animate-spin" />
                      )}
                      {t(
                        loadingMore
                          ? "historyDialog.loadingMore"
                          : "historyDialog.loadMore",
                      )}
                    </button>
                  ) : items.length > 0 ? (
                    <p className="py-3 text-center text-2xs text-faint">
                      {t("historyDialog.end")}
                    </p>
                  ) : null
                }
              />
            </>
          )
        ) : (
          <>
            <div className="flex items-center gap-2 px-4 py-2">
              <Search className="size-3.5 shrink-0 text-faint" />
              <input
                value={filter}
                onChange={(e) => setFilter(e.target.value)}
                placeholder={t("historyDialog.filter")}
                className="w-full bg-transparent text-sm text-ink outline-none placeholder:text-faint"
              />
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto px-2 pb-2">
              {error && (
                <p className="mx-2 rounded-lg bg-warning-wash px-3 py-2 text-xs text-warning ring-1 ring-warning/30">
                  {error}
                </p>
              )}
              {!projects && !error && (
                <div className="flex items-center justify-center gap-2 px-4 py-8 text-xs text-faint">
                  <Loader2 className="size-4 animate-spin" />
                  {t("historyDialog.loading")}
                </div>
              )}
              {projects && visible.length === 0 && !error && (
                <p className="px-4 py-6 text-center text-xs text-faint">
                  {t("historyDialog.empty")}
                </p>
              )}
              {visible.map((p) => (
                <ProjectRow
                  key={p.workspacePath}
                  project={p}
                  disabled={loadingPage}
                  onOpen={() => void openProject(p.workspacePath)}
                  onLongPress={() => setProjAction(p)}
                />
              ))}
            </div>
          </>
        )}
      </div>

      {projAction && (
        <div
          className="fixed inset-0 z-50 flex items-end justify-center bg-black/60 p-3 pb-[max(var(--safe-bottom),1rem)]"
          onClick={() => (projDeleting ? undefined : setProjAction(null))}
        >
          <div
            className="w-full max-w-md overflow-hidden rounded-2xl border border-hairline bg-surface"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="px-4 pt-4">
              <h2 className="truncate text-sm font-semibold text-ink">
                {projectName(projAction.workspacePath)}
              </h2>
              <p className="mt-1 text-xs text-faint">
                {t("historyDialog.deleteProjectHint")}
              </p>
            </div>
            <div className="flex flex-col gap-2 px-4 pb-4 pt-3">
              <button
                onClick={() => void removeProject(projAction.workspacePath)}
                disabled={projDeleting}
                className="flex items-center justify-center gap-2 rounded-xl bg-danger-wash px-4 py-3 text-sm font-medium text-danger ring-1 ring-inset ring-danger/40 active:brightness-125 disabled:opacity-50"
              >
                {projDeleting && <Loader2 className="size-4 animate-spin" />}
                {t("historyDialog.deleteProject")}
              </button>
              <button
                onClick={() => setProjAction(null)}
                disabled={projDeleting}
                className="rounded-xl bg-raised px-4 py-3 text-sm font-medium text-ink ring-1 ring-inset ring-hairline hover:bg-hover active:bg-active disabled:opacity-50"
              >
                {t("common.cancel")}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

// Chooser row: tap opens the project, long-press offers its delete — the
// same gesture + sheet pattern as the session rows.
function ProjectRow({
  project,
  disabled,
  onOpen,
  onLongPress,
}: {
  project: HubProject;
  disabled?: boolean;
  onOpen: () => void;
  onLongPress: () => void;
}) {
  const { t, i18n } = useTranslation();
  const press = useLongPress(onLongPress);
  return (
    <button
      onClick={onOpen}
      disabled={disabled}
      {...press}
      className="mb-1 flex w-full flex-col items-start gap-0.5 rounded-xl px-3 py-2.5 text-left select-none [-webkit-touch-callout:none] hover:bg-hover active:bg-active disabled:opacity-50"
    >
      <span className="flex w-full items-center gap-2">
        <span className="min-w-0 flex-1 truncate text-sm text-ink">
          {projectName(project.workspacePath)}
        </span>
        <span className="shrink-0 text-2xs text-faint">
          {t("projectDialog.sessionCount", { count: project.sessions })}
        </span>
      </span>
      <span className="flex w-full items-center gap-2 text-2xs text-faint">
        <span className="min-w-0 flex-1 truncate font-mono">
          {project.workspacePath}
        </span>
        <span className="shrink-0">
          {fmtRelative(project.lastActive, i18n.language)}
        </span>
      </span>
    </button>
  );
}
