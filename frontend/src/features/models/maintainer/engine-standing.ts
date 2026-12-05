import type { EngineCatalog } from "@/domain/engine-catalog";
import { profileConfiguration } from "@/domain/profile-configuration";
import type { ModelRow } from "@/features/models/profiles/model-row";
import type { Model } from "@/gen/dotcore/catalog/v1/model_pb";

/** The role an engine line gives one of its live releases. */
export type EngineStandingRole = "default" | "candidate" | "pinned";

/**
 * Where one live engine release stands: its role in its line and the catalog profiles whose
 * configuration runs it, counted by how well the catalog sizes them.
 */
export interface EngineStandingRow {
  /** Profiles whose sizing is established on another release and reused here unchecked. */
  carriedOver: number;
  engineLineId: string;
  /** Distinct models with a profile on the release. */
  models: number;
  /** Profiles the catalog doesn't size. */
  notSized: number;
  /** Profiles whose configuration pins the release rather than following the line's default. */
  pinned: number;
  releaseId: string;
  role: EngineStandingRole;
  /** Profiles sized on the release itself, at any level. */
  sized: number;
}

/**
 * One row per live release of each engine line, default first, then the candidate and the pinned
 * releases. A profile counts on the release its first configuration runs, by the status the
 * profile rows carry; profiles still without a sizing status are left out of the sizing counts.
 */
export function engineStanding(
  engines: EngineCatalog,
  models: readonly Model[],
  rows: readonly ModelRow[],
): EngineStandingRow[] {
  const modelsById = new Map(models.map((model) => [model.modelId, model]));
  const profiles = rows.flatMap(({ profiles: modelProfiles }) => modelProfiles);

  return engines.lines.flatMap((line) => {
    const releases: { releaseId: string; role: EngineStandingRole }[] = [
      { releaseId: line.default, role: "default" },
      ...(line.candidate ? [{ releaseId: line.candidate, role: "candidate" as const }] : []),
      ...line.pinned.map((releaseId) => ({ releaseId, role: "pinned" as const })),
    ];
    return releases.map(({ releaseId, role }) => {
      const onRelease = profiles.filter((profile) => profile.engineReleaseId === releaseId);
      const standing: EngineStandingRow = {
        carriedOver: 0,
        engineLineId: line.engineLineId,
        models: new Set(onRelease.map(({ modelId }) => modelId)).size,
        notSized: 0,
        pinned: 0,
        releaseId,
        role,
        sized: 0,
      };
      for (const profile of onRelease) {
        const model = modelsById.get(profile.modelId);
        const profileModel = model?.profiles.find(
          ({ profileId }) => profileId === profile.profileId,
        );
        if (model && profileConfiguration(model, profileModel)?.pinnedEngineReleaseId === releaseId)
          standing.pinned += 1;

        const status = profile.sizing?.status;
        if (!status) continue;
        if (status.level === "not-sized") standing.notSized += 1;
        else if (status.carriedOver) standing.carriedOver += 1;
        else standing.sized += 1;
      }
      return standing;
    });
  });
}
