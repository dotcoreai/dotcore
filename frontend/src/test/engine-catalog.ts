import { create } from "@bufbuild/protobuf";

import type { EngineCatalog } from "@/domain/engine-catalog";
import { EngineLineSchema } from "@/gen/dotcore/catalog/v1/engine_line_pb";
import type { EngineRelease } from "@/gen/dotcore/catalog/v1/engine_release_pb";
import type { Model } from "@/gen/dotcore/catalog/v1/model_pb";

/**
 * An engine catalog of `releases`, each the default of an engine line named after it, the way
 * synthetic models name their release's line.
 */
export function singleReleaseLines(releases: readonly EngineRelease[]): EngineCatalog {
  return {
    releases,
    lines: releases.map((release) =>
      create(EngineLineSchema, {
        default: release.engineReleaseId,
        engineLineId: release.engineReleaseId,
      }),
    ),
  };
}

/**
 * The release a synthetic profile's first configuration runs, as the server answers it: its pin,
 * else the release its line is named after (see `singleReleaseLines`).
 */
export function syntheticReleaseId(model: Model, profileId: string): string | undefined {
  const profile = model.profiles.find((candidate) => candidate.profileId === profileId);
  const configuration = model.configurations.find(
    (candidate) => candidate.configurationId === profile?.configurationIds[0],
  );
  return configuration && (configuration.pinnedEngineReleaseId ?? configuration.engineLineId);
}
