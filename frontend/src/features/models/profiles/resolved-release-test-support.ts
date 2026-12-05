import { clone, create } from "@bufbuild/protobuf";

import type { Model } from "@/gen/dotcore/catalog/v1/model_pb";
import {
  type ListModelProfileCompatibilityResponse,
  ListModelProfileCompatibilityResponseSchema,
  ModelProfileSizingSchema,
} from "@/gen/dotcore/model/v1/service_pb";
import { syntheticReleaseId } from "@/test/engine-catalog";

import { profileEstimateKey } from "./model-row";

/** The release each synthetic profile of `models` runs, keyed like profile estimates. */
export function resolvedReleaseIds(models: readonly Model[]): ReadonlyMap<string, string> {
  return new Map(
    models.flatMap((model) =>
      model.profiles.flatMap(({ profileId }) => {
        const engineReleaseId = syntheticReleaseId(model, profileId);
        return engineReleaseId
          ? [[profileEstimateKey(model.modelId, profileId), engineReleaseId] as const]
          : [];
      }),
    ),
  );
}

/**
 * A compatibility read answering, as the server does, the release each profile of `models` runs:
 * on its own sizing entry, or on a new entry holding only the release for a profile without one.
 * A release the read already answers stays.
 */
export function withResolvedReleases(
  response: ListModelProfileCompatibilityResponse,
  models: readonly Model[],
): ListModelProfileCompatibilityResponse {
  const answered = clone(ListModelProfileCompatibilityResponseSchema, response);
  const ids = resolvedReleaseIds(models);
  for (const profile of answered.profiles)
    profile.engineReleaseId ||=
      ids.get(profileEstimateKey(profile.modelId, profile.profileId)) ?? "";
  for (const model of models)
    for (const { profileId } of model.profiles) {
      const engineReleaseId = ids.get(profileEstimateKey(model.modelId, profileId));
      const listed = answered.profiles.some(
        (profile) => profile.modelId === model.modelId && profile.profileId === profileId,
      );
      if (engineReleaseId && !listed)
        answered.profiles.push(
          create(ModelProfileSizingSchema, { engineReleaseId, modelId: model.modelId, profileId }),
        );
    }
  return answered;
}
