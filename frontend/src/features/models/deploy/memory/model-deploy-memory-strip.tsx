import { type ReactNode, useMemo } from "react";

import { FieldMessageTag } from "@/components/ui/field-message";
import type { FieldMessage } from "@/components/ui/field-message-model";
import { MemoryRows } from "@/features/memory/memory-rows";
import { cn } from "@/lib/utils";
import { ResourceColorContext, useResourceColors } from "@/theme/resource-color-context";

import { type PredictedMemory } from "./model-deploy-memory";

/**
 * The model deploy dialog's memory strip: the selected target's memory rows with this deployment
 * drawn on top of what occupies them, or why they can't show, and the memory warnings that belong
 * to no field as tags in its header line. It informs and never blocks.
 */
export function ModelDeployMemoryStrip({
  memory,
  warnings = [],
}: {
  memory: PredictedMemory;
  /** Memory warnings tied to no field, such as the deployment exceeding capacity. */
  warnings?: readonly FieldMessage[];
}) {
  const header = memory.kind === "noTarget" ? "No execution target" : memory.targetName;

  return (
    <section aria-label="Predicted memory" className="grid gap-2">
      {header || warnings.length ? (
        // The header line is always one line, so a warning tag appearing in it moves nothing.
        <div className="@container/field flex min-w-0 items-center gap-3">
          <p
            className={cn(
              "truncate text-xs font-semibold",
              memory.kind === "noTarget" ? "text-muted-foreground" : "text-foreground",
            )}
          >
            {header}
          </p>
          <span className="ml-auto flex min-w-0 items-center gap-2">
            {warnings.map((warning, index) => (
              <FieldMessageTag id={`memory-warning-${index}`} key={warning.tag} message={warning} />
            ))}
          </span>
        </div>
      ) : null}
      {memory.kind === "ready" ? (
        <PredictedColor deploymentId={memory.deploymentId}>
          <MemoryRows
            capacity={memory.capacity}
            focusDeploymentId={memory.deploymentId}
            focusStatus={memory.focusStatus}
            rows={memory.rows}
            surface="panel"
            unavailable={memory.unavailable}
          />
        </PredictedColor>
      ) : memory.kind === "loading" ? (
        // Every target has RAM; its other rows join once its memory is read.
        <MemoryRows pending={["ram"]} rows={[]} surface="panel" />
      ) : memory.kind === "unavailable" ? (
        <p className="text-xs text-muted-foreground">{memory.message}</p>
      ) : null}
    </section>
  );
}

/** Draws the deployment being created in the color it would most likely get once it exists. */
function PredictedColor({ children, deploymentId }: { children: ReactNode; deploymentId: string }) {
  const colors = useResourceColors();
  const predicted = useMemo(
    () => ({
      ...colors,
      colorOf: (key: string) => (key === deploymentId ? colors.nextColor : colors.colorOf(key)),
    }),
    [colors, deploymentId],
  );

  return (
    <ResourceColorContext.Provider value={predicted}>{children}</ResourceColorContext.Provider>
  );
}
