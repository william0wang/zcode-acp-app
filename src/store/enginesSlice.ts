// Engines slice (server ADR-0040, step one): the hub machine's engine
// catalog with each engine's probe verdict — what the engine picker and the
// history switch are built from. The same slice pattern as the configuration
// slice: composed into the single useAppStore at the assembly site.
import type { StoreApi } from "zustand";
import { HubClient } from "../lib/hub";
import type { EngineProbe } from "../lib/types";
import type { AppState } from "./appStore";

export interface EnginesSliceState {
  // The hub machine's engine catalog, or null until the hub answered it.
  engines: EngineProbe[] | null;
  // The hub predates the engine routes: no engine UI anywhere.
  enginesUnsupported: boolean;
  enginesLoading: boolean;
}

export interface EnginesSliceActions {
  // Reads the catalog (a repeat read is cached hub-side); `force` asks the
  // hub to probe every engine again. A 404 marks the hub unsupported; a
  // failed read leaves the last catalog in place.
  loadEngines: (opts?: { force?: boolean }) => Promise<void>;
}

export type EnginesSlice = EnginesSliceState & EnginesSliceActions;

export const enginesSliceState: EnginesSliceState = {
  engines: null,
  enginesUnsupported: false,
  enginesLoading: false,
};

// Identifies the read that currently owns `enginesLoading`: one started on a
// server just switched to must not have its flag cleared by the previous
// server's read landing late.
let enginesSeq = 0;

export function createEnginesSlice(
  set: StoreApi<AppState>["setState"],
  get: StoreApi<AppState>["getState"],
  hub: () => HubClient | null,
): EnginesSliceActions {
  return {
    loadEngines: async (opts) => {
      const client = hub();
      // One read at a time: a dialog opening over a running read simply
      // misses it — the next open asks again.
      if (!client || get().enginesLoading) return;
      const { hubUrl, token } = get().profile!;
      const seq = ++enginesSeq;
      set({ enginesLoading: true });
      try {
        const res = await client.settingsBackends(opts?.force === true);
        // The catalog describes one machine: an answer that lands after a
        // server switch belongs to the hub that was left.
        const cur = get().profile;
        if (!cur || cur.hubUrl !== hubUrl || cur.token !== token) return;
        if (res === null) set({ enginesUnsupported: true });
        else set({ engines: res.engines, enginesUnsupported: false });
      } catch {
        // Offline or timed out: unknown, not unsupported — the last catalog
        // stands and the next open asks again.
      } finally {
        if (seq === enginesSeq) set({ enginesLoading: false });
      }
    },
  };
}
