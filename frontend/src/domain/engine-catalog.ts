import type { EngineLine } from "@/gen/dotcore/catalog/v1/engine_line_pb";
import type { EngineRelease } from "@/gen/dotcore/catalog/v1/engine_release_pb";
import type { ModelEngineConfiguration } from "@/gen/dotcore/catalog/v1/model_pb";

/**
 * The catalog's engine releases and the engine lines that give each its role. A model
 * configuration names a line, so its release is read through the line.
 */
export interface EngineCatalog {
  readonly releases: readonly EngineRelease[];
  readonly lines: readonly EngineLine[];
}

/** An engine catalog without releases or lines, while the catalog is unread or unavailable. */
export const EMPTY_ENGINE_CATALOG: EngineCatalog = { releases: [], lines: [] };

/**
 * The release a configuration runs: its pinned release, else its engine line's default. Undefined
 * when the catalog doesn't hold the line or the release.
 */
export function configurationEngineRelease(
  engines: EngineCatalog,
  configuration: ModelEngineConfiguration | undefined,
): EngineRelease | undefined {
  if (!configuration) return undefined;

  const line = engines.lines.find(
    (candidate) => candidate.engineLineId === configuration.engineLineId,
  );
  const releaseId = configuration.pinnedEngineReleaseId ?? line?.default;
  return engines.releases.find((release) => release.engineReleaseId === releaseId);
}
