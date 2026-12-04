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
 * stops offering, such as full GPU once the target has no free memory, or one whose estimate fails,
 * gives way to the server's pick again; a failed mode isn't taken back from that pick. A new profile,
 * target or picked engine release starts over, since the offers are theirs.
 */
export function useModelDeployMemoryMode(
  profileId: string,
  placement: ExactPlacement | null,
  engineReleaseId: string | undefined,
) {
  const key = placement
    ? `${profileId}\0${executionTargetKey(placement)}\0${engineReleaseId ?? ""}`
    : undefined;
  const [chosen, setChosen] = useState<ChosenMode>({});
  const current: ChosenMode = key !== undefined && chosen.key === key ? chosen : { key };
  const { mode } = current;
  const update = (next: Omit<ChosenMode, "key">) => setChosen({ ...current, ...next, key });

  return {
    /** The launch's mode; undefined until an answer names one. */
    mode,
    /** The parameters the launch leaves to the engine: in full GPU, those its offer names. */
    engineDecided: (mode === "fullGpu" && current.engineDecided) || noParameters,
    choose: (next: MemoryModeKind) => update({ failed: undefined, mode: next }),
    /**
     * Follows the latest estimate, during render: takes the server's pick while the mode is
     * unknown, and drops a mode the answer read for it no longer offers, or whose read failed.
     * Returns the modes the answer for this profile and target offers, while a newer one loads too.
     */
    follow: (estimate: ResourceEstimate): MemoryModeOffers | undefined => {
      const answers = estimateFor(estimate, profileId, placement);
      const offers = answers?.memoryModes;
      if (key === undefined) return offers;

      // The read in flight always names the current mode, so its failure is that mode's.
      if (mode !== undefined && estimate.error !== undefined) {
        update({ failed: mode, mode: undefined });
        return offers;
      }
      if (!answers || !offers) return offers;

      // Only an answer offering full GPU says what it leaves to the engine.
      const decided = offers.engineDecidedParameterIds;
      const decidedChanged =
        decided !== undefined && !sameParameters(current.engineDecided, decided);
      const engineDecided = decidedChanged ? new Set(decided) : current.engineDecided;
      if (mode === undefined) {
        // Only an answer that left the pick to the server says which mode it picks.
        const pick =
          answers.requestedMemoryMode === undefined &&
          answers.engineReleaseId === engineReleaseId &&
          offers.defaultMode !== current.failed
            ? offers.defaultMode
            : undefined;
        if (pick !== undefined || decidedChanged) update({ engineDecided, mode: pick });
      } else if (answers.requestedMemoryMode === mode && !offersMemoryMode(offers, mode)) {
        update({ engineDecided, mode: undefined });
      } else if (decidedChanged) {
        update({ engineDecided });
      }
      return offers;
    },
  };
}

/** The mode chosen for one profile and target, and what the answers for them said. */
interface ChosenMode {
  /** The parameters the latest full GPU offer leaves to the engine. */
  engineDecided?: ReadonlySet<string>;
  /** The mode whose estimate last failed, which the server's pick doesn't bring back. */
  failed?: MemoryModeKind;
  key?: string;
  mode?: MemoryModeKind;
}

const noParameters: ReadonlySet<string> = new Set();

function sameParameters(known: ReadonlySet<string> | undefined, ids: readonly string[]): boolean {
  return known !== undefined && known.size === ids.length && ids.every((id) => known.has(id));
}
