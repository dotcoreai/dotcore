import type { EngineLine } from "@/gen/dotcore/catalog/v1/engine_line_pb";
import type { EngineRelease } from "@/gen/dotcore/catalog/v1/engine_release_pb";

/**
 * The catalog's engine releases and the engine lines that give each its role. The server says
 * which release a configuration runs; the console looks it up here by ID.
 */
export interface EngineCatalog {
  readonly releases: readonly EngineRelease[];
  readonly lines: readonly EngineLine[];
}

/** An engine catalog without releases or lines, while the catalog is unread or unavailable. */
export const EMPTY_ENGINE_CATALOG: EngineCatalog = { releases: [], lines: [] };

/** The catalog's release with the given ID; undefined when the catalog doesn't hold it. */
export function engineReleaseById(
  engines: EngineCatalog,
  engineReleaseId: string | undefined,
): EngineRelease | undefined {
  if (!engineReleaseId) return undefined;

  return engines.releases.find((release) => release.engineReleaseId === engineReleaseId);
}
