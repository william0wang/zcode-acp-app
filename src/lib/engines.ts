// Engines (server ADR-0040, step one). A Supported Engine is one this client
// release offers in its picker — a subset of the hub machine's registry.
// Every rule about which engine UI shows, and what a session of an engine may
// do, lives here: no screen carries an engine kind of its own.
import type { AcpInitializeResult } from "./acp";
import type { EngineProbe, InstanceCaps } from "./types";

/**
 * The engines this release lists. The hub may register more (custom agents);
 * this app does not show them yet.
 */
export const SUPPORTED_ENGINES: readonly string[] = ["zcode", "antigravity"];

/**
 * The engine every request means when it names none — and what a hub row
 * without `backendKind` runs.
 */
export const DEFAULT_ENGINE = "zcode";

export function isDefaultEngine(kind: string | undefined): boolean {
  return kind === undefined || kind === DEFAULT_ENGINE;
}

/**
 * A probe verdict that lets an engine be picked: it answered its handshake,
 * possibly wanting something from the user first.
 */
export function engineOffered(
  probe: Pick<EngineProbe, "kind" | "probe"> | undefined,
): boolean {
  if (!probe) return false;
  // The default engine is never held back: the app's baseline must not hang
  // on a verdict.
  return (
    isDefaultEngine(probe.kind) ||
    probe.probe.status === "ready" ||
    probe.probe.status === "warning"
  );
}

/** Stable: the default engine first, the catalog's order otherwise. */
function defaultFirst(a: EngineProbe, b: EngineProbe): number {
  return Number(isDefaultEngine(b.kind)) - Number(isDefaultEngine(a.kind));
}

/**
 * The catalog reduced to the engines this client offers and may pick, the
 * default engine first.
 */
export function offeredEngines(engines: EngineProbe[] | null): EngineProbe[] {
  if (!engines) return [];
  return engines
    .filter((e) => SUPPORTED_ENGINES.includes(e.kind) && engineOffered(e))
    .sort(defaultFirst);
}

/** What a session's bridge lets this app do with it beyond chat. */
export interface SessionOps {
  fork: boolean;
  title: boolean;
  delete: boolean;
}

/**
 * Which of the session ops an entry may offer. The default engine keeps every
 * entry it always had — its bridge serves rename and delete over HTTP and
 * declares neither. Any other engine gets an entry only when its bridge
 * advertised the matching capability; what an engine does not provide is
 * hidden, never shown failing.
 */
export function sessionOps(
  backendKind: string | undefined,
  advertised: Partial<InstanceCaps> | undefined,
): SessionOps {
  if (isDefaultEngine(backendKind)) {
    return { fork: true, title: true, delete: true };
  }
  return {
    fork: advertised?.fork === true,
    title: advertised?.title === true,
    delete: advertised?.delete === true,
  };
}

/** A place an engine's name may come from. */
type LabelSource = { kind?: string; label?: string } | null | undefined;

/**
 * The display name of an engine: the first source that knows it, else its
 * kind.
 */
export function engineLabel(
  kind: string | undefined,
  sources: LabelSource[],
): string {
  for (const source of sources) {
    if (source && source.kind === kind && source.label) return source.label;
  }
  return isDefaultEngine(kind) ? "ZCode" : String(kind);
}

/**
 * A V2 capability key that the bridge actually declared (present, and not
 * null or false).
 */
function declared(value: unknown): boolean {
  return value !== undefined && value !== null && value !== false;
}

/**
 * Reads one bridge's `initialize` answer. The engine is the one the bridge
 * announced; a bridge that announced none is read as its discovery row's
 * engine, and a row that names none is the default engine.
 */
export function instanceCapsOf(
  init: AcpInitializeResult,
  rowKind: string | undefined,
): InstanceCaps {
  const session = init.capabilities?.session ?? {};
  const announced = init.info?._meta?.engine;
  const kind =
    typeof announced?.kind === "string" && announced.kind
      ? announced.kind
      : typeof rowKind === "string" && rowKind
        ? rowKind
        : undefined;
  const label = typeof announced?.label === "string" ? announced.label : "";
  return {
    fork: declared(session["fork"]),
    title: declared(session["title"]),
    delete: declared(session["delete"]),
    engine: kind === undefined ? null : { kind, label },
  };
}
