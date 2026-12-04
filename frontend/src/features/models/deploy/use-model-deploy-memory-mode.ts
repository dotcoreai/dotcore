import { useState } from "react";

import { executionTargetKey } from "@/domain/execution-target";
import {
  type MemoryModeKind,
  type MemoryModeOffers,
  offersMemoryMode,
} from "@/features/models/runtime/memory-mode";
import type { ExactPlacement } from "@/gen/dotcore/deployment/v1/placement_pb";

import { estimateFor, type ResourceEstimate } from "./use-resource-estimate";

/**
 * The deploy dialog's memory mode for the selected profile on the selected target. It starts
 * unknown, so the first estimate names none and the server picks; the dialog then takes the mode
 * that answer picks, and the operator may choose another the answers offer. A chosen mode an answer
 * stops offering, such as full GPU once the target has no free memory, gives way to the server's
 * pick again. A new profile or target starts over, since the offers are theirs.
 */
export function useModelDeployMemoryMode(profileId: string, placement: ExactPlacement | null) {
  const key = placement ? `${profileId}\0${executionTargetKey(placement)}` : undefined;
  const [chosen, setChosen] = useState<{ key?: string; mode?: MemoryModeKind }>({});
  const mode = key !== undefined && chosen.key === key ? chosen.mode : undefined;

  return {
    /** The launch's mode; undefined until an answer names one. */
    mode,
    choose: (next: MemoryModeKind) => setChosen({ key, mode: next }),
    /**
     * Follows the latest estimate, during render: takes the server's pick while the mode is
     * unknown, and drops a mode the answer read for it no longer offers. Returns the modes the
     * answer for this profile and target offers, while a newer one loads too.
     */
    follow: (estimate: ResourceEstimate): MemoryModeOffers | undefined => {
      const answers = estimateFor(estimate, profileId, placement);
      const offers = answers?.memoryModes;
      if (!answers || !offers || key === undefined) return offers;

      if (mode === undefined) {
        // Only an answer that left the pick to the server says which mode it picks.
        if (answers.requestedMemoryMode === undefined && offers.defaultMode !== undefined)
          setChosen({ key, mode: offers.defaultMode });
      } else if (answers.requestedMemoryMode === mode && !offersMemoryMode(offers, mode)) {
        setChosen({ key });
      }
      return offers;
    },
  };
}
