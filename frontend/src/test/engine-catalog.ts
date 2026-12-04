import { create } from "@bufbuild/protobuf";

import type { EngineCatalog } from "@/domain/engine-catalog";
import { EngineLineSchema } from "@/gen/dotcore/catalog/v1/engine_line_pb";
import type { EngineRelease } from "@/gen/dotcore/catalog/v1/engine_release_pb";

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
