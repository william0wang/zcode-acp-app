import { engineLabel, isDefaultEngine } from "../lib/engines";
import { useAppStore } from "../store/appStore";
import { Badge } from "../ui/Badge";

// The engine behind a list row (server ADR-0040). Only an engine other than
// the default one is tagged — the default engine's rows read as they always
// did. The name is the engine's label from the catalog, else the one the
// bridge announced, else the kind itself.
export function EngineTag({
  kind,
  instanceId,
}: {
  kind?: string;
  instanceId?: string;
}) {
  const engines = useAppStore((s) => s.engines);
  const announced = useAppStore((s) =>
    instanceId ? s.instanceCaps[instanceId]?.engine : undefined,
  );
  if (isDefaultEngine(kind)) return null;
  return (
    <Badge tone="neutral" className="shrink-0">
      {engineLabel(kind, [engines?.find((e) => e.kind === kind), announced])}
    </Badge>
  );
}
