// Engine selectors over the store (server ADR-0040): what the ACTIVE
// connection's bridge announced, for the surfaces bound to it. Each hook
// selects primitives only — a fresh object per read would re-render on every
// store write.
import { engineLabel, sessionOps } from "../lib/engines";
import { useAppStore } from "./appStore";

export type SessionOpKey = "fork" | "title" | "delete";

/** Whether the active session may be forked / renamed / deleted from here. */
export function useActiveSessionOp(key: SessionOpKey): boolean {
  const instanceId = useAppStore((s) => s.instanceId);
  const advertised = useAppStore(
    (s) => s.instanceCaps[instanceId ?? ""]?.[key] === true,
  );
  const engine = useAppStore(
    (s) => s.instanceCaps[instanceId ?? ""]?.engine?.kind,
  );
  return sessionOps(engine, {
    fork: advertised,
    title: advertised,
    delete: advertised,
  })[key];
}

/**
 * The name the empty-session heading shows: the engine behind the active
 * bridge.
 */
export function useActiveEngineLabel(): string {
  const instanceId = useAppStore((s) => s.instanceId);
  const engine = useAppStore((s) => s.instanceCaps[instanceId ?? ""]?.engine);
  const kind = engine?.kind;
  const announced = engine?.label;
  const catalogLabel = useAppStore((s) =>
    kind === undefined
      ? undefined
      : s.engines?.find((e) => e.kind === kind)?.label,
  );
  return engineLabel(kind, [
    { kind, label: catalogLabel },
    { kind, label: announced },
  ]);
}
