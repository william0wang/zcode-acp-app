import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useVirtualizer } from "@tanstack/react-virtual";
import {
  ArrowLeft,
  AtSign,
  ChevronRight,
  Eye,
  EyeOff,
  FileText,
  Folder,
  FolderOpen,
  Link2,
  RefreshCw,
  X,
} from "lucide-react";
import type { FsEntry, FsListing } from "../lib/types";
import { formatSessionFileReference } from "../chat/mention";
import { useBackHandler } from "../lib/backNav";
import {
  inTauriShell,
  isLoopbackHub,
  openLocalPath,
} from "../lib/localOpen";
import { useAppStore } from "../store/appStore";
import { FileViewer, fmtSize } from "./FileViewer";
import { Skeleton } from "../ui";

function joinPath(dir: string, name: string): string {
  return dir ? `${dir}/${name}` : name;
}

// Directory listings remembered across navigation: going back up or
// re-entering a directory repaints instantly instead of re-paying the
// fs/list round-trip. Keyed by instanceId+path — a respawned bridge is a
// NEW instance and must not inherit the dead one's cached listings. The
// header's refresh button bypasses the cache; a fresh listing overwrites
// its entry. Bounded, oldest-first eviction.
const LISTING_CACHE_LIMIT = 32;
const listingCache = new Map<string, FsListing>();

function cacheListing(path: string, listing: FsListing): void {
  listingCache.delete(path);
  listingCache.set(path, listing);
  while (listingCache.size > LISTING_CACHE_LIMIT) {
    const oldest = listingCache.keys().next().value;
    if (oldest === undefined) break;
    listingCache.delete(oldest);
  }
}

function EntryIcon({ kind }: { kind: FsEntry["kind"] }) {
  if (kind === "dir")
    return <Folder className="size-4.5 shrink-0 text-info" />;
  if (kind === "symlink")
    return <Link2 className="size-4.5 shrink-0 text-faint" />;
  return <FileText className="size-4.5 shrink-0 text-faint" />;
}

interface FileBrowserProps {
  onClose: () => void;
  /** Deep link (requirements 1.5): open straight at one file — the parent
   *  directory lists and the file enters the viewer. */
  initialPath?: string;
}

export function FileBrowser({ onClose, initialPath }: FileBrowserProps) {
  const { t } = useTranslation();
  const fsList = useAppStore((s) => s.fsList);
  // Cache key ingredient: a listing belongs to the INSTANCE that served it.
  // After a dead bridge is respawned (new instanceId), the old root's cached
  // listing must not paint over the fresh fetch — it masked exactly the
  // "every subdirectory fails" state that revived underneath it.
  const instanceId = useAppStore((s) => s.instanceId);
  const profile = useAppStore((s) => s.profile);
  const notify = useAppStore((s) => s.notify);
  const [path, setPath] = useState(
    initialPath ? initialPath.split("/").slice(0, -1).join("/") : "",
  );
  const [listing, setListing] = useState<FsListing | null>(null);
  const [loading, setLoading] = useState(true);
  const [failed, setFailed] = useState(false);
  const [showHidden, setShowHidden] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const [viewing, setViewing] = useState<{
    entry: FsEntry;
    path: string;
  } | null>(null);
  const scrollRef = useRef<HTMLDivElement>(null);

  // Desktop app next to a loopback hub: the browsed directories exist on
  // this machine, so one header button opens the CURRENT directory in
  // Finder (entries are <button>s — a per-row control would nest buttons,
  // which HTML forbids — so navigating in is the row's only action).
  const canLocal =
    !!listing && !!profile && isLoopbackHub(profile.hubUrl) && inTauriShell();
  const openCurrentDir = async () => {
    if (!listing) return;
    const abs = `${listing.root.replace(/\/+$/, "")}/${path}`;
    try {
      await openLocalPath(abs, false);
    } catch (e) {
      notify(
        t("viewer.openLocalFailed", {
          reason: e instanceof Error ? e.message : String(e),
        }),
      );
    }
  };

  // Distinguishes "the refresh button fired for THIS directory" (bypass the
  // cache) from "navigated to a directory" (use it). Null path = first mount.
  const lastLoad = useRef<{ path: string | null; attempt: number }>({
    path: null,
    attempt: -1,
  });

  useEffect(() => {
    let alive = true;
    const cacheKey = `${instanceId ?? "-"}:${path}`;
    const isRefresh =
      lastLoad.current.path === path &&
      lastLoad.current.attempt !== attempt;
    lastLoad.current = { path, attempt };
    const hit = isRefresh ? undefined : listingCache.get(cacheKey);
    if (hit) {
      setListing(hit);
      setLoading(false);
      setFailed(false);
      return;
    }
    setLoading(true);
    setFailed(false);
    // Drop the previous directory while loading: stale rows stay clickable
    // otherwise and would join against the NEW path on tap.
    setListing(null);
    fsList(path).then((res) => {
      if (!alive) return;
      setLoading(false);
      if (!res) {
        setFailed(true);
        return;
      }
      cacheListing(cacheKey, res);
      setListing(res);
    });
    return () => {
      alive = false;
    };
  }, [path, attempt, fsList, instanceId]);

  // A new directory must start at the top, not wherever the last one scrolled.
  useEffect(() => {
    scrollRef.current?.scrollTo({ top: 0 });
  }, [path, attempt]);

  // Deep link (requirements 1.5): once the PARENT directory's listing is in,
  // open the named file straight into the viewer. Once per mount — the user
  // navigating away and back must not re-trigger it.
  const openedInitial = useRef(false);
  useEffect(() => {
    if (openedInitial.current || !initialPath || !listing) return;
    const name = initialPath.split("/").pop() ?? "";
    const entry = listing.entries.find(
      (e) => e.name === name && e.kind === "file",
    );
    openedInitial.current = true;
    if (entry) setViewing({ entry, path: initialPath });
  }, [initialPath, listing]);

  const entries = (listing?.entries ?? []).filter(
    (e) => showHidden || !e.name.startsWith("."),
  );

  // Same ladder as the header's back arrow: up one directory, and at the
  // root close the browser. A viewer mounted on top registers later and so
  // answers the gesture first.
  useBackHandler(() => {
    if (segments.length) setPath(segments.slice(0, -1).join("/"));
    else onClose();
    return true;
  });

  const virtualizer = useVirtualizer({
    count: entries.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => 52,
    overscan: 8,
  });

  const segments = path ? path.split("/") : [];
  const rootName = listing?.root
    ? listing.root.replace(/\/+$/, "").split("/").pop() || "/"
    : t("files.root");

  return (
    <div className="fixed inset-0 z-50 flex flex-col bg-canvas text-ink">
      <header className="flex items-center gap-1 border-b border-hairline px-1.5 pb-2 pt-[max(var(--safe-top),0.5rem)]">
        <button
          onClick={
            segments.length
              ? () => setPath(segments.slice(0, -1).join("/"))
              : onClose
          }
          aria-label={t("files.back")}
          className="flex size-9 shrink-0 items-center justify-center rounded-full text-dim hover:bg-hover active:bg-active"
        >
          <ArrowLeft className="size-5" />
        </button>
        <nav className="flex min-w-0 flex-1 items-center gap-0.5 overflow-x-auto text-sm text-dim">
          <button
            onClick={() => setPath("")}
            className="shrink-0 truncate text-ink active:text-info"
          >
            {rootName}
          </button>
          {segments.map((seg, i) => (
            <span key={i} className="flex shrink-0 items-center gap-0.5">
              <span className="text-faint">/</span>
              <button
                onClick={() => setPath(segments.slice(0, i + 1).join("/"))}
                className={
                  i === segments.length - 1
                    ? "truncate text-ink"
                    : "truncate active:text-info"
                }
              >
                {seg}
              </button>
            </span>
          ))}
        </nav>
        <button
          onClick={() => setShowHidden((v) => !v)}
          aria-label={t("files.showHidden")}
          className={`flex size-9 shrink-0 items-center justify-center rounded-full hover:bg-hover active:bg-active ${
            showHidden ? "text-info" : "text-dim"
          }`}
        >
          {showHidden ? (
            <Eye className="size-4.5" />
          ) : (
            <EyeOff className="size-4.5" />
          )}
        </button>
        {canLocal && (
          <button
            onClick={() => void openCurrentDir()}
            aria-label={t("files.openLocalDir")}
            className="flex size-9 shrink-0 items-center justify-center rounded-full text-dim hover:bg-hover active:bg-active"
          >
            <FolderOpen className="size-4.5" />
          </button>
        )}
        <button
          onClick={() => setAttempt((n) => n + 1)}
          aria-label={t("files.retry")}
          className="flex size-9 shrink-0 items-center justify-center rounded-full text-dim hover:bg-hover active:bg-active"
        >
          <RefreshCw className="size-4.5" />
        </button>
        {/* Back arrow pops one directory level; X exits the whole browser. */}
        <button
          onClick={onClose}
          aria-label={t("files.close")}
          className="flex size-9 shrink-0 items-center justify-center rounded-full text-dim hover:bg-hover active:bg-active"
        >
          <X className="size-5" />
        </button>
      </header>

      {listing?.truncated && (
        <div className="bg-warning-wash px-4 py-1 text-center text-2xs text-warning">
          {t("files.truncated")}
        </div>
      )}

      {loading && !listing ? (
        <div className="flex flex-1 flex-col px-4 py-2">
          {/* Row skeletons matching the entry-row shape: icon dot + name bar. */}
          {[0.9, 0.65, 0.8, 0.5, 0.75, 0.6, 0.85, 0.45, 0.7, 0.55].map((w, i) => (
            <div
              key={i}
              className="flex items-center gap-2.5 border-b border-hairline py-3"
            >
              <Skeleton shape="circle" className="size-4 shrink-0" />
              <Skeleton className="h-3.5" style={{ width: `${w * 100}%` }} />
            </div>
          ))}
        </div>
      ) : failed && !listing ? (
        <div className="flex flex-1 flex-col items-center justify-center gap-2 px-6 text-sm text-dim">
          <span>{t("files.loadError")}</span>
          <button
            onClick={() => setAttempt((n) => n + 1)}
            className="text-xs text-info active:text-info"
          >
            {t("files.retry")}
          </button>
        </div>
      ) : entries.length === 0 ? (
        <div className="flex flex-1 items-center justify-center text-sm text-faint">
          {t("files.empty")}
        </div>
      ) : (
        <div ref={scrollRef} className="min-h-0 flex-1 overflow-y-auto">
          <div
            style={{ height: virtualizer.getTotalSize(), position: "relative" }}
          >
            {virtualizer.getVirtualItems().map((item) => {
              const entry = entries[item.index];
              const target = joinPath(path, entry.name);
              const insertIntoChat = () => {
                const refText = formatSessionFileReference(
                  target,
                  entry.kind === "dir",
                );
                window.dispatchEvent(
                  new CustomEvent("chat:text-dropped", {
                    detail: { text: refText },
                  }),
                );
                onClose();
              };
              return (
                <div
                  key={item.key}
                  style={{
                    position: "absolute",
                    top: 0,
                    left: 0,
                    width: "100%",
                    height: item.size,
                    transform: `translateY(${item.start}px)`,
                  }}
                  className="flex items-center border-b border-hairline"
                >
                  <button
                    onClick={() =>
                      entry.kind === "dir"
                        ? setPath(target)
                        : setViewing({ entry, path: target })
                    }
                    className="flex h-full min-w-0 flex-1 items-center gap-2.5 pl-4 pr-2 text-left hover:bg-hover active:bg-active"
                  >
                    <EntryIcon kind={entry.kind} />
                    <span className="min-w-0 flex-1 truncate text-[14px]">
                      {entry.name}
                    </span>
                    {entry.kind === "file" && (
                      <span className="shrink-0 text-2xs text-faint">
                        {fmtSize(entry.size)}
                      </span>
                    )}
                    {entry.kind === "dir" && (
                      <ChevronRight className="size-4 shrink-0 text-faint" />
                    )}
                  </button>
                  <button
                    type="button"
                    onClick={insertIntoChat}
                    aria-label={t("files.insertToChat")}
                    title={t("files.insertToChat")}
                    className="mr-1.5 flex size-9 shrink-0 items-center justify-center rounded-full text-dim hover:bg-hover active:bg-active"
                  >
                    <AtSign className="size-4" />
                  </button>
                </div>
              );
            })}
          </div>
        </div>
      )}

      {viewing && (
        <FileViewer
          file={viewing.entry}
          path={viewing.path}
          // Absolute machine path, only when the hub itself is loopback: the
          // desktop app then runs on the same machine as the bridge, so the
          // file can be opened locally instead of streamed.
          localPath={
            listing && inTauriShell() && profile && isLoopbackHub(profile.hubUrl)
              ? `${listing.root.replace(/\/+$/, "")}/${viewing.path}`
              : undefined
          }
          onClose={() => setViewing(null)}
          onExit={onClose}
        />
      )}
    </div>
  );
}
