import type {
  ContextFieldBound,
  ParameterLaunchRejection,
} from "@/features/models/runtime/context-answers";
import { type LocalDeploymentConfigurationValues } from "@/features/models/runtime/local-deployment-configuration";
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
            estimate: await onEstimate(request.values),
            placement: request.values.placement,
            profileId: request.values.profileId,
          }),
          revision: request.revision,
        }
      : undefined,
  );

  return {
    contextPerRequestBound: read.value?.estimate.contextPerRequestBound,
    derivedTotalContext: read.value?.estimate.derivedTotalContext,
    error: read.error,
    filledContextPerRequest: read.value?.estimate.filledContextPerRequest,
    launchRejection: read.value?.estimate.launchRejection,
    loadingVisible: read.loadingVisible,
    memoryParameterSizes: read.value?.estimate.memoryParameterSizes,
    overcommit: read.value?.estimate.overcommit,
    pending: read.pending,
    placement: read.value?.placement,
    placementPreview: read.value?.estimate.placementPreview,
    profileId: read.value?.profileId,
    stale: read.refreshFailed,
    totalContextBound: read.value?.estimate.totalContextBound,
  };
}

/** Asks the model service for the estimate of one configuration. */
export type ResourceEstimateLoader = (
  values: LocalResourceEstimateValues,
) => Promise<LocalResourceEstimate>;

/** What the model service estimated for one configuration. */
export interface LocalResourceEstimate extends ContextAnswers {
  /** The context per request resolution fills when the configuration leaves it out. */
  filledContextPerRequest?: number;
  /** The memory parameters' largest fits on the placement and the values sizing picks. */
  memoryParameterSizes?: MemoryParameterSizes;
  /** The placement's target memory with the configuration added; absent without a placement. */
  placementPreview?: PlacementPreview;
}

/**
 * What capacity answers about one configuration's context: each context field's bound, the
 * derived total, whether the values are overcommitted, and why a launch would reject them.
 */
export interface ContextAnswers {
  /** The context per request's upper bound with the other values, and what sets it. */
  contextPerRequestBound?: ContextFieldBound;
  /** The total context the engine derives from the context per request and parallel requests. */
  derivedTotalContext?: number;
  /** Why a launch would reject the values; absent when it wouldn't. */
  launchRejection?: ParameterLaunchRejection;
  /** What the engine does when requests fill the pool; present only while overcommitted. */
  overcommit?: ContextOvercommitConsequence;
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
  error?: string;
  /** The context per request resolution fills when the configuration leaves it out. */
  filledContextPerRequest?: number;
  /** Whether pending feedback should show, after the reveal delay and for its minimum time. */
  loadingVisible: boolean;
  memoryParameterSizes?: MemoryParameterSizes;
  pending: boolean;
  /** The placement the shown values were estimated for. */
  placement?: ExactPlacement;
  placementPreview?: PlacementPreview;
  /** The profile the shown values were estimated for. */
  profileId?: string;
  /** Whether the latest refresh failed, so the values may be outdated. */
  stale?: boolean;
}
