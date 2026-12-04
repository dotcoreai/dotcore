import { create } from "@bufbuild/protobuf";

import {
  type DeploymentMemoryMode,
  DeploymentMemoryModeSchema,
} from "@/gen/dotcore/model/v1/deployment_pb";
import type { MemoryModes } from "@/gen/dotcore/model/v1/service_pb";

/**
 * How a deployment's memory is decided: by context, where the context values size the engine, or
 * full GPU, where the engine sizes itself to the memory the deployment claims.
 */
export type MemoryModeKind = NonNullable<DeploymentMemoryMode["mode"]["case"]>;

/**
 * The memory modes one configuration offers on one target, as the server answers them, and the
 * mode it picks for a launch that names none.
 */
export interface MemoryModeOffers {
  byContext: boolean;
  /** The mode a launch naming none gets; absent when neither mode is offered. */
  defaultMode?: MemoryModeKind;
  /** The memory a full GPU deployment would claim now; absent when full GPU isn't offered. */
  fullGpuClaimBytes?: bigint;
}

/** What each mode is called, in the order the console offers them. */
export const memoryModeLabels: Readonly<Record<MemoryModeKind, string>> = {
  byContext: "By context",
  fullGpu: "Full GPU",
};

/** A deployment's memory mode as the operator reads it; undefined when none is recorded. */
export function memoryModeLabel(mode: DeploymentMemoryMode | undefined): string | undefined {
  const kind = mode?.mode.case;
  return kind ? memoryModeLabels[kind] : undefined;
}

/** The offers of a resource estimate's answer; undefined when it answers none, without a target. */
export function memoryModeOffers(modes: MemoryModes | undefined): MemoryModeOffers | undefined {
  if (!modes) return undefined;

  return {
    byContext: modes.byContext !== undefined,
    defaultMode: modes.defaultMode?.mode.case,
    fullGpuClaimBytes: modes.fullGpu?.wholePoolClaimBytes,
  };
}

/** Whether `offers` include `mode`. */
export function offersMemoryMode(offers: MemoryModeOffers, mode: MemoryModeKind): boolean {
  return mode === "byContext" ? offers.byContext : offers.fullGpuClaimBytes !== undefined;
}

/** The mode as a launch's configuration names it. */
export function deploymentMemoryMode(mode: MemoryModeKind): DeploymentMemoryMode {
  return create(DeploymentMemoryModeSchema, { mode: { case: mode, value: {} } });
}
