import { create } from "@bufbuild/protobuf";

import { withResolvedReleases } from "@/features/models/profiles/resolved-release-test-support";
import type { ProfileCompatibilityLoader } from "@/features/models/profiles/use-profile-compatibility";
import { maximumContext } from "@/features/models/runtime/engine-parameter-values";
import type { MemoryModeOffers } from "@/features/models/runtime/memory-mode";
import type { Model } from "@/gen/dotcore/catalog/v1/model_pb";
import {
  ContextBoundReason,
  type ListModelProfileCompatibilityResponse,
  ListModelProfileCompatibilityResponseSchema,
} from "@/gen/dotcore/model/v1/service_pb";
import { syntheticReleaseId } from "@/test/engine-catalog";

import type {
  LocalResourceEstimate,
  LocalResourceEstimateValues,
  ResourceEstimateLoader,
} from "./use-resource-estimate";

/**
 * An estimate loader for `model` that answers with the context per request the backend fills for
 * engines whose requests share the total context: the total context, capped by the maximum context,
 * when the configuration leaves the context per request out. It offers both memory modes and picks
 * by context, as for a sized profile, and answers the profile's release as its only choice.
 */
export function sharedContextEstimate(model: Model): ResourceEstimateLoader {
  return ({ configuration, profileId }) => {
    const values = configuration.engineParameterValues.values;
    const unsigned = (parameterId: string) => {
      const value = values.find((candidate) => candidate.parameterId === parameterId)?.value;
      return value?.case === "unsignedInteger" ? Number(value.value) : undefined;
    };
    const total = unsigned("total-context");
    const profile = model.profiles.find((candidate) => candidate.profileId === profileId);
    const modelConfiguration = model.configurations.find(
      (candidate) => candidate.configurationId === profile?.configurationIds[0],
    );
    const maximum = maximumContext(model, modelConfiguration);
    const filled =
      total === undefined || unsigned("context-per-request") !== undefined
        ? undefined
        : Math.min(total, maximum ?? total);
    const resolvedId = syntheticReleaseId(model, profileId);
    return Promise.resolve({
      engineReleases: resolvedId
        ? {
            choices: [
              {
                engineReleaseId: resolvedId,
                notSized: false,
                releasedOn: "2026-11-01",
                version: resolvedId,
              },
            ],
            resolvedId,
          }
        : undefined,
      filledContextPerRequest: filled,
      memoryModes: sizedMemoryModes,
    });
  };
}

/**
 * Pairs `listProfileCompatibility` with an estimate loader answering like the backend at a
 * profile's values: the context per request `sharedContextEstimate` fills, and the largest total
 * context of the latest compatibility read's entry for the profile and placement as the total
 * context's bound. The pass-through loader records each read without adding calls, so tests keep
 * counting the reads they asked for, and answers the release each profile runs. Without a loader,
 * a site that evaluates no target answers the releases alone.
 */
export function compatibilityFitEstimates(
  model: Model,
  listProfileCompatibility: ProfileCompatibilityLoader | undefined,
): {
  listProfileCompatibility: ProfileCompatibilityLoader;
  onEstimate: ResourceEstimateLoader;
} {
  let latest: ListModelProfileCompatibilityResponse | undefined;
  const filled = sharedContextEstimate(model);
  return {
    listProfileCompatibility: async (...read: Parameters<ProfileCompatibilityLoader>) => {
      const response = withResolvedReleases(
        await (listProfileCompatibility ?? noTargets)(...read),
        [model],
      );
      latest = response;
      return response;
    },
    onEstimate: async (values) => {
      const entry = latest?.entries.find(
        (candidate) =>
          candidate.profileId === values.profileId &&
          candidate.target?.siteNodeId === values.placement?.siteNodeId &&
          candidate.target?.executionTargetId === values.placement?.executionTargetId,
      );
      const number = (value: bigint | undefined) =>
        value === undefined ? undefined : Number(value);
      const largestTotal = number(entry?.largestTotalContextTokens);
      return {
        ...(await filled(values)),
        totalContextBound:
          largestTotal === undefined
            ? undefined
            : { reason: ContextBoundReason.LARGEST_FIT, tokens: largestTotal },
      };
    },
  };
}

// A compatibility read of a site that evaluates no target.
function noTargets(): Promise<ListModelProfileCompatibilityResponse> {
  return Promise.resolve(create(ListModelProfileCompatibilityResponseSchema));
}

/**
 * An estimate loader for `model` that fills the context per request like `sharedContextEstimate`
 * and answers capacity's context answers and memory modes as given, for every configuration or per configuration.
 * The answers need not follow any engine's rule, so a test shows the console draws them as they
 * come.
 */
export function answeringEstimate(
  model: Model,
  answers: LocalResourceEstimate | ((values: LocalResourceEstimateValues) => LocalResourceEstimate),
): ResourceEstimateLoader {
  const filled = sharedContextEstimate(model);
  return async (values) => ({
    ...(await filled(values)),
    ...(typeof answers === "function" ? answers(values) : answers),
  });
}

/** The memory modes a sized profile offers on a target with free memory: both, by context first. */
export const sizedMemoryModes: MemoryModeOffers = {
  byContext: true,
  defaultMode: "byContext",
  fullGpuClaimBytes: 30n * 1024n ** 3n,
};
