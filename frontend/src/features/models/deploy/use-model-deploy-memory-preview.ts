import { useState } from "react";

import { executionTargetName } from "@/domain/execution-target";
import {
  memoryCapacityMessage,
  previewMemory,
} from "@/features/models/deploy/memory/model-deploy-memory";
import type { ProfileCompatibility } from "@/features/models/profiles/profile-compatibility";
import {
  CONTEXT_PER_REQUEST_PARAMETER_ID,
  TOTAL_CONTEXT_PARAMETER_ID,
} from "@/features/models/runtime/engine-parameter-values";
import type { LocalDeploymentConfigurationValues } from "@/features/models/runtime/local-deployment-configuration";
import { deploymentMemoryMode, type MemoryModeKind } from "@/features/models/runtime/memory-mode";
import type { ApplicationDeployment } from "@/gen/dotcore/application/v1/deployment_pb";
import type { Model, ModelOptionValues, ModelProfile } from "@/gen/dotcore/catalog/v1/model_pb";
import type { ParameterValues } from "@/gen/dotcore/catalog/v1/parameter_pb";
import type { ExactPlacement } from "@/gen/dotcore/deployment/v1/placement_pb";
import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";
import { LocalModelDeploymentAdvisory } from "@/gen/dotcore/model/v1/service_pb";
import type { AcceleratorMemoryArchitecture } from "@/gen/dotcore/observation/v1/observation_pb";
import type { ConfiguredExecutionTarget } from "@/gen/dotcore/site/v1/service_pb";
import { useKeyedRead } from "@/hooks/use-keyed-read";
import type { FieldMessage } from "@/lib/field-message";
import { formatBytes } from "@/lib/format";

import {
  estimateFor,
  type LocalResourceEstimateValues,
  type ResourceEstimateLoader,
  useResourceEstimate,
} from "./use-resource-estimate";

/**
 * The deploy dialog's memory picture of the launch: the resource estimate of the configuration on
 * the selected target, the memory strip's prediction built on it, what full GPU claims there, and a
 * background deployment preview that names the target's memory architecture, advisories and
 * selected engine release.
 */
export function useModelDeployMemoryPreview({
  applications,
  compatibilityRead,
  customArgumentTokens,
  deployments,
  launchValuesPending,
  memoryMode,
  model,
  name,
  onEstimate,
  onPreviewMemory,
  optionOverrides,
  placement,
  profile,
  profileId,
  selectedExecutionTarget,
  targetsLoading,
  targetsLoadingPresentation,
  totalFollows,
  values,
}: ModelDeployMemoryPreviewOptions) {
  const placementNodeId = placement?.siteNodeId;
  const placementTargetId = placement?.executionTargetId;

  // Until the server names the mode, a total that only follows the context per request isn't the
  // operator's, so the estimate leaves it out and the server picks the mode it would without it.
  const totalOnlyFollows =
    totalFollows &&
    values?.values.some(({ parameterId }) => parameterId === CONTEXT_PER_REQUEST_PARAMETER_ID);
  const estimateValues =
    values && memoryMode === undefined && totalOnlyFollows
      ? {
          ...values,
          values: values.values.filter((value) => value.parameterId !== TOTAL_CONTEXT_PARAMETER_ID),
        }
      : values;
  const estimateConfiguration: LocalDeploymentConfigurationValues | undefined =
    profile && estimateValues
      ? {
          customArgumentTokens,
          engineParameterValues: estimateValues,
          memoryMode: memoryMode && deploymentMemoryMode(memoryMode),
          // Left unset, so resolution takes the profile's weights.
          modelArtifactBindingId: "",
          optionOverrides: optionOverrides ?? [],
        }
      : undefined;
  const estimateKey =
    // The selected target decides the estimate of a profile supporting several hardware classes,
    // so the estimate waits for the targets instead of asking twice.
    profile && estimateValues && optionOverrides && !targetsLoading && !launchValuesPending
      ? [
          profileId,
          estimateValues.values
            .map((value) => `${value.parameterId}=${String(value.value.value)}`)
            .join("|"),
          memoryMode ?? "",
          JSON.stringify(customArgumentTokens),
          optionOverrides
            .map(
              (override) =>
                `${override.optionId}=${override.values.map((value) => String(value.value.value)).join(",")}`,
            )
            .join("|"),
          placementNodeId ?? "",
          placementTargetId ?? "",
        ].join("\0")
      : undefined;
  // Memory occupancy moves on its own, such as when another model starts, so every compatibility
  // read also refreshes the placement preview.
  const [compatibilityReads, setCompatibilityReads] = useState({
    count: 0,
    read: compatibilityRead,
  });
  if (compatibilityReads.read !== compatibilityRead)
    setCompatibilityReads({
      count: compatibilityReads.count + 1,
      read: compatibilityRead,
    });
  const estimate = useResourceEstimate(
    onEstimate,
    estimateKey && estimateConfiguration
      ? {
          key: estimateKey,
          revision: compatibilityReads.count,
          values: {
            configuration: estimateConfiguration,
            placement: placement ?? undefined,
            profileId,
          },
        }
      : undefined,
  );
  const predictedMemory = deployments
    ? previewMemory({
        applications,
        deployment: { name: name.trim() || model.displayName, profileId },
        deployments,
        // Without a selected profile, such as when none runs on the target, nothing is previewed.
        // The estimate waits for the launch values, so the preview is pending until they land.
        estimate: profile
          ? { ...estimate, pending: estimate.pending || launchValuesPending }
          : { loadingVisible: false, pending: false },
        target: selectedExecutionTarget && {
          executionTargetId: selectedExecutionTarget.executionTargetId,
          name: executionTargetName(selectedExecutionTarget),
          nodeName:
            selectedExecutionTarget.siteNodeDisplayName || selectedExecutionTarget.siteNodeId,
          siteNodeId: selectedExecutionTarget.siteNodeId,
        },
        targetsLoading: targetsLoadingPresentation,
      })
    : undefined;
  // One preview runs per distinct configuration and target. It reads the launch in the mode it
  // deploys in, so it waits while the estimate is about to name that mode.
  const modeComing =
    memoryMode === undefined &&
    !estimate.error &&
    (estimate.pending || estimate.memoryModes?.defaultMode !== undefined);
  const previewKey = estimateKey && placement && !modeComing ? estimateKey : undefined;
  const previewRead = useKeyedRead<MemoryPreviewResult>(
    previewKey && onPreviewMemory && estimateConfiguration && placement
      ? {
          failureLabel: "Could not preview the deployment",
          key: previewKey,
          load: () =>
            onPreviewMemory({ configuration: estimateConfiguration, placement, profileId }).then(
              (preview) => ({ placement, preview, profileId }),
              // The Command step's command preview reports rejections; this background read only
              // drops its facts.
              () => ({ placement, profileId }),
            ),
        }
      : undefined,
  );
  const memoryPreviewResult = previewRead.value;
  // The latest result for the selected target stays visible while a newer one resolves, so the
  // wording does not flicker as parameters are typed; the architecture depends only on the target.
  const memoryPreview =
    placement &&
    memoryPreviewResult?.placement?.executionTargetId === placement.executionTargetId &&
    memoryPreviewResult?.placement?.siteNodeId === placement.siteNodeId
      ? memoryPreviewResult.preview
      : undefined;
  const hostKvOffloadSharesMemory = Boolean(
    memoryPreview?.advisories.includes(LocalModelDeploymentAdvisory.HOST_KV_OFFLOAD_SHARES_MEMORY),
  );
  const poolBelowDeviceMinimum = Boolean(
    memoryPreview?.advisories.includes(
      LocalModelDeploymentAdvisory.UNIFIED_MEMORY_POOL_BELOW_DEVICE_MINIMUM,
    ),
  );
  const capacity = predictedMemory && memoryCapacityMessage(predictedMemory);
  const claimBytes =
    memoryMode === "fullGpu"
      ? estimateFor(estimate, profileId, placement)?.memoryModes?.fullGpuClaimBytes
      : undefined;
  const claim: FieldMessage | undefined =
    claimBytes !== undefined && predictedMemory?.targetName
      ? {
          tag: "Claims free memory",
          text: `Full GPU claims ${formatBytes(claimBytes)} on ${predictedMemory.targetName}, all the memory free there less headroom, and holds it while the deployment runs.`,
          tone: "note",
        }
      : undefined;
  const memoryWarnings: FieldMessage[] = [
    ...(capacity ? [capacity] : []),
    ...(poolBelowDeviceMinimum && memoryPreview
      ? [
          {
            tag: "Below memory minimum",
            text: poolBelowDeviceMinimumMessage(memoryPreview),
            tone: "warning" as const,
          },
        ]
      : []),
    ...(hostKvOffloadSharesMemory
      ? [
          {
            tag: "Offload adds no room",
            text: "KV cache offload adds no capacity on this machine. Its GPU already uses shared system memory, so offloaded cache takes memory from the same pool.",
            tone: "warning" as const,
          },
        ]
      : []),
  ];
  return {
    /** What full GPU claims on the target, for the memory strip; absent in by context. */
    claim,
    estimate,
    memoryPreview,
    /** The launch's memory warnings tied to no field, for the memory strip and the review step. */
    memoryWarnings,
    predictedMemory,
  };
}

export interface ModelDeployMemoryPreviewOptions {
  applications?: readonly ApplicationDeployment[];
  /** The dialog's latest compatibility read; each new one refreshes the estimate. */
  compatibilityRead?: ProfileCompatibility;
  customArgumentTokens: string[];
  deployments?: readonly ModelDeployment[];
  launchValuesPending: boolean;
  /** The launch's memory mode; undefined leaves the pick to the server. */
  memoryMode?: MemoryModeKind;
  model: Model;
  name: string;
  onEstimate?: ResourceEstimateLoader;
  onPreviewMemory?: (values: LocalMemoryPreviewValues) => Promise<LocalDeploymentMemoryPreview>;
  optionOverrides?: ModelOptionValues[];
  placement: ExactPlacement | null;
  profile?: ModelProfile;
  profileId: string;
  selectedExecutionTarget?: ConfiguredExecutionTarget;
  targetsLoading: boolean;
  targetsLoadingPresentation: boolean;
  /** Whether the total context follows the context per request and parallel requests. */
  totalFollows: boolean;
  /** The engine parameter values the launch submits; undefined while one is invalid. */
  values?: ParameterValues;
}

export interface LocalMemoryPreviewValues extends LocalResourceEstimateValues {
  placement: ExactPlacement;
}

/**
 * The facts of a background deployment preview: whether the selected execution target shares host
 * memory with its accelerators, the non-blocking advisories for the previewed configuration, and
 * the sizes a memory advisory compares.
 */
export interface LocalDeploymentMemoryPreview {
  acceleratorMemoryArchitecture: AcceleratorMemoryArchitecture;
  advisories: readonly LocalModelDeploymentAdvisory[];
  /** The selected target's memory-pool total, absent when unknown. */
  memoryPoolTotalBytes?: bigint;
  /** The profile's largest per-device accelerator memory minimum, absent when it declares none. */
  minimumMemoryBytesPerDevice?: bigint;
}

interface MemoryPreviewResult {
  preview?: LocalDeploymentMemoryPreview;
  placement: ExactPlacement;
  profileId: string;
}

/** The warning for system memory below the profile's minimum, with sizes when known. */
function poolBelowDeviceMinimumMessage({
  memoryPoolTotalBytes,
  minimumMemoryBytesPerDevice,
}: LocalDeploymentMemoryPreview): string {
  const comparison =
    memoryPoolTotalBytes !== undefined && minimumMemoryBytesPerDevice !== undefined
      ? `This machine's system memory (${formatBytes(memoryPoolTotalBytes)}) is below this profile's ${formatBytes(minimumMemoryBytesPerDevice)} minimum.`
      : "This machine's system memory is below this profile's minimum.";

  return `${comparison} The model may fail to load or slow down the machine.`;
}
