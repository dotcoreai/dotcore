import type {
  ContextFieldBound,
  ParameterLaunchRejection,
} from "@/features/models/runtime/context-answers";
import type { EngineReleaseChoices } from "@/features/models/runtime/engine-release-choices";
import { type LocalDeploymentConfigurationValues } from "@/features/models/runtime/local-deployment-configuration";
import type { MemoryModeKind, MemoryModeOffers } from "@/features/models/runtime/memory-mode";
import type { MemoryParameterSizes } from "@/features/models/runtime/memory-parameter-sizes";
import { type PlacementPreview } from "@/gen/dotcore/capacity/v1/placement_preview_pb";
import { type ExactPlacement } from "@/gen/dotcore/deployment/v1/placement_pb";
import type { ContextOvercommitConsequence } from "@/gen/dotcore/model/v1/deployment_pb";
import { useKeyedRead } from "@/hooks/use-keyed-read";

/**
 * Estimates one local deployment configuration on its target, the request's key naming it. A
 * result shows only for the configuration it was asked for, and an unchanged key reuses the
 * request in flight, so re-running effects ask once. A new revision reads the same configuration
 * again in the background, so the target's memory stays current.
 */
export function useResourceEstimate(
  onEstimate: ResourceEstimateLoader | undefined,
  request: ResourceEstimateRequest | undefined,
): ResourceEstimate {
  const read = useKeyedRead(
    onEstimate && request
      ? {
          failureLabel: "Resource estimate unavailable",
          key: request.key,
          load: async () => ({
            engineReleaseId: request.values.configuration.engineReleaseId,
            estimate: await onEstimate(request.values),
            placement: request.values.placement,
            profileId: request.values.profileId,
            requestedMemoryMode: request.values.configuration.memoryMode?.mode.case,
          }),
          revision: request.revision,
        }
      : undefined,
  );

  return {
    contextPerRequestBound: read.value?.estimate.contextPerRequestBound,
    derivedTotalContext: read.value?.estimate.derivedTotalContext,
    engineReleaseId: read.value?.engineReleaseId,
    engineReleases: read.value?.estimate.engineReleases,
    error: read.error,
    filledContextPerRequest: read.value?.estimate.filledContextPerRequest,
    launchRejection: read.value?.estimate.launchRejection,
    loadingVisible: read.loadingVisible,
    memoryModes: read.value?.estimate.memoryModes,
    memoryParameterSizes: read.value?.estimate.memoryParameterSizes,
    overcommit: read.value?.estimate.overcommit,
    sharedContextContention: read.value?.estimate.sharedContextContention,
    pending: read.pending,
    placement: read.value?.placement,
    placementPreview: read.value?.estimate.placementPreview,
    profileId: read.value?.profileId,
    requestedMemoryMode: read.value?.requestedMemoryMode,
    stale: read.refreshFailed,
    totalContextBound: read.value?.estimate.totalContextBound,
  };
}

/**
 * The estimate's answers when they were read for `profileId` on `placement`; undefined otherwise,
 * such as while the first read for a new selection loads.
 */
export function estimateFor(
  estimate: ResourceEstimate,
  profileId: string,
  placement: ExactPlacement | null,
): ResourceEstimate | undefined {
  return placement !== null &&
    estimate.profileId === profileId &&
    estimate.placement?.siteNodeId === placement.siteNodeId &&
    estimate.placement.executionTargetId === placement.executionTargetId
    ? estimate
    : undefined;
}

/** Asks the model service for the estimate of one configuration. */
export type ResourceEstimateLoader = (
  values: LocalResourceEstimateValues,
) => Promise<LocalResourceEstimate>;

/** What the model service estimated for one configuration. */
export interface LocalResourceEstimate extends ContextAnswers {
  /** The engine releases the configuration can run on the placement's target; absent without one. */
  engineReleases?: EngineReleaseChoices;
  /** The context per request resolution fills when the configuration leaves it out. */
  filledContextPerRequest?: number;
  /** The memory modes the configuration offers on the placement's target; absent without one. */
  memoryModes?: MemoryModeOffers;
  /** The memory parameters' largest fits on the placement and the values sizing picks. */
  memoryParameterSizes?: MemoryParameterSizes;
  /** The placement's target memory with the configuration added; absent without a placement. */
  placementPreview?: PlacementPreview;
}

/**
 * What capacity answers about one configuration's context: each context field's bound, the
 * derived total, whether the values are overcommitted, and why a launch would reject them.
 */
interface ContextAnswers {
  /** The context per request's upper bound with the other values, and what sets it. */
  contextPerRequestBound?: ContextFieldBound;
  /** The total context the engine derives from the context per request and parallel requests. */
  derivedTotalContext?: number;
  /** Why a launch would reject the values; absent when it wouldn't. */
  launchRejection?: ParameterLaunchRejection;
  /** What the engine does when requests fill the pool; present only while overcommitted. */
  overcommit?: ContextOvercommitConsequence;
  sharedContextContention?: boolean;
  /** The total context's upper bound with the other values, and what sets it. */
  totalContextBound?: ContextFieldBound;
}

/** One configuration to estimate, with a key that changes whenever its values do. */
export interface ResourceEstimateRequest {
  key: string;
  /** Reads the configuration again when it changes, such as on each compatibility poll. */
  revision?: number;
  values: LocalResourceEstimateValues;
}

export interface LocalResourceEstimateValues {
  configuration: LocalDeploymentConfigurationValues;
  /** The selected target, whose hardware decides the estimate when the profile supports several. */
  placement?: ExactPlacement;
  profileId: string;
}

/**
 * The estimate of the current configuration: the placement preview, why a deploy would be
 * rejected, and whether the read is pending or failed. While a read is pending, the values are the
 * previous configuration's last successful estimate, if any, and `placement` names where it was
 * read for.
 */
export interface ResourceEstimate extends ContextAnswers {
  /** The engine release the shown values' read named; absent when it left it to the server. */
  engineReleaseId?: string;
  /** The engine releases the configuration can run on the placement's target. */
  engineReleases?: EngineReleaseChoices;
  error?: string;
  /** The context per request resolution fills when the configuration leaves it out. */
  filledContextPerRequest?: number;
  /** Whether pending feedback should show, after the reveal delay and for its minimum time. */
  loadingVisible: boolean;
  /** The memory modes the configuration offers on the placement's target. */
  memoryModes?: MemoryModeOffers;
  memoryParameterSizes?: MemoryParameterSizes;
  pending: boolean;
  /** The placement the shown values were estimated for. */
  placement?: ExactPlacement;
  placementPreview?: PlacementPreview;
  /** The profile the shown values were estimated for. */
  profileId?: string;
  /** The memory mode the shown values' read named; absent when it left the pick to the server. */
  requestedMemoryMode?: MemoryModeKind;
  /** Whether the latest refresh failed, so the values may be outdated. */
  stale?: boolean;
}
