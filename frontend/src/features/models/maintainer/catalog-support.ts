import type { EngineCatalog } from "@/domain/engine-catalog";
import { engineKindLabel } from "@/features/models/profiles/model-row";
import { type SizingLevelKey, sizingLevelKey } from "@/features/models/profiles/sizing-status";
import type { HardwareClass } from "@/gen/dotcore/catalog/v1/hardware_class_pb";
import type { Model } from "@/gen/dotcore/catalog/v1/model_pb";
import { UseCase } from "@/gen/dotcore/catalog/v1/recommendation_pb";
import type { SizingStatus } from "@/gen/dotcore/model/v1/deployment_pb";
import {
  type CatalogEngineRelease,
  type CatalogRecommendationEntry,
  type CatalogRecommendationList,
  type CatalogReleaseSetup,
  type CatalogSupportRow,
  EngineReleaseRole,
  type ListCatalogSupportResponse,
  SizingEstablishment,
  SizingWorkStep,
} from "@/gen/dotcore/model/v1/service_pb";
import { formatBytes } from "@/lib/format";

/**
 * What the Maintainer page draws: the server's support rows in work order, the live engine
 * releases with the setups each lists, the model parents rows group under, and the values the
 * filters offer.
 */
export interface CatalogSupport {
  engineLines: readonly FilterValue[];
  engineReleases: readonly EngineReleaseSupport[];
  /** Each class listed after its wider class, depth first. */
  hardwareClasses: readonly HardwareClassValue[];
  models: readonly ModelSupport[];
  recommendationLists: readonly RecommendationListSupport[];
  rows: readonly SupportRow[];
}

/**
 * One model configuration on one hardware class it supports, as the server answers it: the release
 * it runs, its rolled-up sizing, where it is recommended, and the sizing work it needs next.
 */
export interface SupportRow {
  /** Each binding's sizing; empty when every binding is sized the same. */
  bindings: readonly SupportBinding[];
  configurationId: string;
  engineLineId: string;
  engineReleaseId: string;
  hardwareClassId: string;
  hardwareClassName: string;
  hardwareClassPath: ClassPath;
  /** Unique among rows: model, configuration and hardware class. */
  id: string;
  intelligence?: number;
  modelId: string;
  modelName: string;
  /** Whether the row or one of its bindings is sized on another release than the one it runs. */
  needsRecheck: boolean;
  nextStep: WorkStep;
  /** Position in the server's answer, which is the work order. */
  order: number;
  pinned: boolean;
  profileIds: readonly string[];
  recommendedIn: readonly RecommendationPlace[];
  /** Hardware classes equal to, wider or narrower than the row's, which the class filter matches. */
  relatedHardwareClassIds: readonly string[];
  sizing: SupportSizing;
  /** Oldest date of the bindings' sizing; absent when any binding isn't sized. */
  sizingDate?: string;
  /** Position in the catalog-wide work order; absent when the row needs no work. */
  workRank?: number;
}

export interface SupportBinding {
  bindingId: string;
  nextStep: WorkStep;
  sizing: SupportSizing;
}

/** How far a sizing is established, and whether it was on another release than the one run. */
export interface SupportSizing {
  level: SizingLevelKey;
  onOtherRelease: boolean;
}

/** One place a row is recommended: a list's hardware class and use case, and its position there. */
interface RecommendationPlace {
  hardwareClassId: string;
  hardwareClassName: string;
  hardwareClassPath: ClassPath;
  position: number;
  useCase: string;
}

/** The next sizing work step, in work order; `none` when the row needs no work. */
export type WorkStep = "size" | "recheck" | "fit" | "none";

/** A live engine release and the setups it lists, each with its sizing on this release. */
export interface EngineReleaseSupport {
  engineLineId: string;
  engineLineName: string;
  engineReleaseId: string;
  /** Position in the server's answer: newest upstream date first. */
  order: number;
  /** Models with a configuration that pins the release, by name. */
  pinnedBy: readonly string[];
  releasedOn: string;
  role: ReleaseRole;
  setups: readonly ReleaseSetup[];
  /** How many of its setups have each status. */
  statusCounts: Readonly<Record<SetupStatus, number>>;
  version: string;
}

/**
 * What a live release is to its line: the default; next, when newer than the default (the
 * candidate, or a release some models pin ahead of it); or pinned, when kept for the models that
 * pin it.
 */
export type ReleaseRole = "next" | "default" | "pinned";

/**
 * One model configuration on one hardware class that a release lists, with its sizing on that
 * release as the server answers it.
 */
export interface ReleaseSetup {
  /** Each binding's sizing, from the configuration's support row; empty when they are the same. */
  bindings: readonly SupportBinding[];
  configurationId: string;
  /** Version, or name once retired, of the release the sizing was established on, when recorded. */
  establishedOnVersion?: string;
  hardwareClassId: string;
  hardwareClassName: string;
  /** Position of the hardware class in the class hierarchy. */
  hardwareClassOrder: number;
  hardwareClassPath: ClassPath;
  /** Unique among a release's setups: model, configuration and hardware class. */
  id: string;
  /** Sizing level of the weakest binding, whatever release it was established on. */
  level: SizingLevelKey;
  modelId: string;
  modelName: string;
  /** Position in the release's setups, which is the server's order. */
  order: number;
  pinnedHere: boolean;
  /** The release that lists it, which its filters read. */
  release: EngineReleaseSupport;
  /** Oldest date of the bindings' sizing; absent when any binding isn't sized. */
  sizingDate?: string;
  status: SetupStatus;
}

/** Where a setup's sizing stands on a release, least established first. */
export type SetupStatus = "not-sized" | "other-release" | "no-release" | "on-release";

/** The setup statuses, least established first, as the server orders a release's setups. */
export const setupStatuses: readonly SetupStatus[] = [
  "not-sized",
  "other-release",
  "no-release",
  "on-release",
];

/** A catalog model and its rows. */
export interface ModelSupport {
  displayName: string;
  intelligence?: number;
  modelId: string;
  rows: readonly SupportRow[];
}

/** One declared recommendation list: a hardware class and use case, entries best first. */
export interface RecommendationListSupport {
  entries: readonly RecommendationEntrySupport[];
  hardwareClassId: string;
  hardwareClassName: string;
  hardwareClassPath: ClassPath;
  /** Position among the declared lists. */
  order: number;
  useCase: string;
}

/**
 * One declared entry of a list and the support rows it resolves to, which carry its engine
 * releases and sizing.
 */
export interface RecommendationEntrySupport {
  /** Context per request the entry declares; absent when the profile's default applies. */
  contextTokensPerRequest?: number;
  /** Hardware classes the list's class matches: its own and those of the rows it resolves to. */
  hardwareClassIds: readonly string[];
  /** Unique among entries: the list and the position. */
  id: string;
  modelId: string;
  modelName: string;
  /** The memory minimums the entry's targets compare, one text per distinct requirement. */
  needs: readonly string[];
  /** Position in the list, from 1 for the best. */
  position: number;
  profileId: string;
  profileName: string;
  rows: readonly SupportRow[];
}

/** A value a filter offers, in the catalog's order. */
export interface FilterValue {
  label: string;
  value: string;
}

/** A hardware class the class filter offers, with its place under its wider classes. */
export interface HardwareClassValue extends FilterValue {
  path: ClassPath;
}

/**
 * A hardware class's name after the names of its wider classes, widest first. A class under another
 * is named by what its name adds to the widest one's.
 */
export type ClassPath = readonly string[];

// A class's names, as every row, setup, list and place carries them.
type ClassLookup = (id: string) => { hardwareClassName: string; hardwareClassPath: ClassPath };

/** The work steps in work order, with how a count of rows reads for each. */
export const workSteps: readonly { label: string; step: Exclude<WorkStep, "none"> }[] = [
  { label: "to size", step: "size" },
  { label: "to re-check", step: "recheck" },
  { label: "to fit", step: "fit" },
];

/**
 * Projects the server's support answer onto the catalog's names: rows, engine releases and their
 * setups keep the server's order, and models keep the catalog's order.
 */
export function projectCatalogSupport({
  engines,
  hardwareClasses,
  models,
  parentHardwareClassIds,
  support,
}: {
  engines: EngineCatalog;
  hardwareClasses: readonly HardwareClass[];
  models: readonly Model[];
  parentHardwareClassIds: Readonly<Record<string, string>>;
  support: ListCatalogSupportResponse;
}): CatalogSupport {
  const modelsById = new Map(models.map((model) => [model.modelId, model]));
  const classNames = new Map(
    hardwareClasses.map(({ displayName, hardwareClassId }) => [hardwareClassId, displayName]),
  );
  const classPaths = hardwareClassPaths(hardwareClasses, parentHardwareClassIds);
  const classOf: ClassLookup = (id) => {
    const hardwareClassName = classNames.get(id) || id;
    return { hardwareClassName, hardwareClassPath: classPaths.get(id) ?? [hardwareClassName] };
  };
  const rows = support.rows.map((row, order) =>
    supportRow(row, order, modelsById.get(row.modelId), classOf),
  );

  const rowsById = new Map(rows.map((row) => [row.id, row]));
  const versions = new Map(
    engines.releases.map(({ engineReleaseId, version }) => [engineReleaseId, version]),
  );
  const defaultDates = new Map(
    support.engineReleases
      .filter(({ role }) => role === EngineReleaseRole.DEFAULT)
      .map(({ engineLineId, releasedOn }) => [engineLineId, releasedOn]),
  );
  const classOrder = new Map([...classPaths.keys()].map((id, order) => [id, order]));

  return {
    engineLines: engines.lines.map(({ engineLineId }) => ({
      label: engineKindLabel(engineLineId),
      value: engineLineId,
    })),
    engineReleases: support.engineReleases.map((release, order) =>
      engineRelease(release, order, {
        classOf,
        classOrder,
        defaultReleasedOn: defaultDates.get(release.engineLineId),
        rowsById,
        versions,
      }),
    ),
    hardwareClasses: [...classPaths].map(([id, path]) => ({
      label: classOf(id).hardwareClassName,
      path,
      value: id,
    })),
    models: models.map((model) => ({
      displayName: model.displayName,
      intelligence: model.intelligence?.overall,
      modelId: model.modelId,
      rows: rows.filter(({ modelId }) => modelId === model.modelId),
    })),
    recommendationLists: support.recommendationLists.map((list, order) =>
      recommendationList(list, order, { classOf, models: modelsById, rowsById }),
    ),
    rows,
  };
}

/** How many rows wait on each work step, in work order, leaving out steps without any. */
export function workCounts(
  rows: readonly SupportRow[],
): { count: number; label: string; step: WorkStep }[] {
  return workSteps
    .map(({ label, step }) => ({
      count: rows.filter((row) => row.nextStep === step).length,
      label,
      step,
    }))
    .filter(({ count }) => count > 0);
}

function supportRow(
  row: CatalogSupportRow,
  order: number,
  model: Model | undefined,
  classOf: ClassLookup,
): SupportRow {
  const sizing = supportSizing(row.sizingStatus, row.sizingEstablishment);
  const bindings = row.bindings.map((binding) => ({
    bindingId: binding.bindingId,
    nextStep: workStep(binding.nextStep),
    sizing: supportSizing(binding.sizingStatus, binding.sizingEstablishment),
  }));

  return {
    bindings,
    configurationId: row.configurationId,
    engineLineId: row.engineLineId,
    engineReleaseId: row.engineReleaseId,
    hardwareClassId: row.hardwareClassId,
    ...classOf(row.hardwareClassId),
    id: `${row.modelId}/${row.configurationId}/${row.hardwareClassId}`,
    intelligence: model?.intelligence?.overall,
    modelId: row.modelId,
    modelName: model?.displayName || row.modelId,
    needsRecheck:
      sizing.onOtherRelease || bindings.some((binding) => binding.sizing.onOtherRelease),
    nextStep: workStep(row.nextStep),
    order,
    pinned: row.pinned,
    profileIds: row.profileIds,
    recommendedIn: row.recommendedIn.map((place) => ({
      hardwareClassId: place.hardwareClassId,
      ...classOf(place.hardwareClassId),
      position: place.position,
      useCase: useCaseLabels[place.useCase] ?? "",
    })),
    relatedHardwareClassIds: row.relatedHardwareClassIds,
    sizing,
    sizingDate: row.sizingDate || undefined,
    workRank: row.workRank || undefined,
  };
}

function recommendationList(
  list: CatalogRecommendationList,
  order: number,
  context: {
    classOf: ClassLookup;
    models: Map<string, Model>;
    rowsById: Map<string, SupportRow>;
  },
): RecommendationListSupport {
  const listId = `${list.hardwareClassId}/${list.useCase}`;
  return {
    entries: list.entries.map((entry, index) =>
      recommendationEntry(entry, index + 1, listId, list.hardwareClassId, context),
    ),
    hardwareClassId: list.hardwareClassId,
    ...context.classOf(list.hardwareClassId),
    order,
    useCase: useCaseLabels[list.useCase] ?? "",
  };
}

function recommendationEntry(
  entry: CatalogRecommendationEntry,
  position: number,
  listId: string,
  listClassId: string,
  { models, rowsById }: { models: Map<string, Model>; rowsById: Map<string, SupportRow> },
): RecommendationEntrySupport {
  const model = models.get(entry.modelId);
  const profile = model?.profiles.find(({ profileId }) => profileId === entry.profileId);
  const rows = entry.rows.flatMap((target) => {
    const row = rowsById.get(
      `${entry.modelId}/${target.configurationId}/${target.hardwareClassId}`,
    );
    return row ? [row] : [];
  });
  const needs = entry.rows.flatMap(({ comparedRequirements }) => {
    const parts = [
      comparedRequirements?.minimumSystemMemoryBytes &&
        `${formatBytes(comparedRequirements.minimumSystemMemoryBytes)} system`,
      comparedRequirements?.minimumMemoryBytesPerDevice &&
        `${formatBytes(comparedRequirements.minimumMemoryBytesPerDevice)} per GPU`,
    ].filter(Boolean);
    return parts.length ? [parts.join(" · ")] : [];
  });

  return {
    contextTokensPerRequest:
      entry.contextTokensPerRequest === undefined
        ? undefined
        : Number(entry.contextTokensPerRequest),
    hardwareClassIds: [
      ...new Set([listClassId, ...rows.flatMap((row) => row.relatedHardwareClassIds)]),
    ],
    id: `${listId}/${position}`,
    modelId: entry.modelId,
    modelName: model?.displayName || entry.modelId,
    needs: [...new Set(needs)],
    position,
    profileId: entry.profileId,
    profileName: profile?.displayName || entry.profileId,
    rows,
  };
}

function engineRelease(
  release: CatalogEngineRelease,
  order: number,
  context: {
    classOf: ClassLookup;
    classOrder: Map<string, number>;
    /** Upstream date of the line's default release. */
    defaultReleasedOn?: string;
    rowsById: Map<string, SupportRow>;
    versions: Map<string, string>;
  },
): EngineReleaseSupport {
  const statusCounts = Object.fromEntries(setupStatuses.map((status) => [status, 0])) as Record<
    SetupStatus,
    number
  >;
  const setups: ReleaseSetup[] = [];
  const pinnedBy: string[] = [];
  const projected: EngineReleaseSupport = {
    engineLineId: release.engineLineId,
    engineLineName: engineKindLabel(release.engineLineId),
    engineReleaseId: release.engineReleaseId,
    order,
    pinnedBy,
    releasedOn: release.releasedOn,
    role: releaseRole(release, context.defaultReleasedOn),
    setups,
    statusCounts,
    version: release.engineVersion,
  };
  for (const [index, setup] of release.setups.entries()) {
    const projectedSetup = releaseSetup(setup, index, projected, context);
    setups.push(projectedSetup);
    statusCounts[projectedSetup.status] += 1;
    if (projectedSetup.pinnedHere && !pinnedBy.includes(projectedSetup.modelName)) {
      pinnedBy.push(projectedSetup.modelName);
    }
  }
  return projected;
}

// The server's role, with a pinned release newer than the line's default reading as next.
function releaseRole(release: CatalogEngineRelease, defaultReleasedOn?: string): ReleaseRole {
  if (release.role === EngineReleaseRole.DEFAULT) return "default";
  if (release.role === EngineReleaseRole.CANDIDATE) return "next";
  return defaultReleasedOn !== undefined && release.releasedOn > defaultReleasedOn
    ? "next"
    : "pinned";
}

function releaseSetup(
  setup: CatalogReleaseSetup,
  order: number,
  release: EngineReleaseSupport,
  {
    classOf,
    classOrder,
    rowsById,
    versions,
  }: {
    classOf: ClassLookup;
    classOrder: Map<string, number>;
    rowsById: Map<string, SupportRow>;
    versions: Map<string, string>;
  },
): ReleaseSetup {
  const id = `${setup.modelId}/${setup.configurationId}/${setup.hardwareClassId}`;
  const row = rowsById.get(id);
  const status = setupStatusKeys[setup.sizingEstablishment] ?? "not-sized";
  const establishedOn = setup.establishedOnEngineReleaseId;

  return {
    bindings: row?.bindings ?? [],
    configurationId: setup.configurationId,
    establishedOnVersion: establishedOn ? versions.get(establishedOn) || establishedOn : undefined,
    hardwareClassId: setup.hardwareClassId,
    ...classOf(setup.hardwareClassId),
    hardwareClassOrder: classOrder.get(setup.hardwareClassId) ?? classOrder.size,
    id,
    level: sizingLevelKey(setup.sizingLevel) ?? "not-sized",
    modelId: setup.modelId,
    modelName: row?.modelName ?? setup.modelId,
    order,
    pinnedHere: setup.pinnedHere,
    release,
    sizingDate: setup.sizingDate || undefined,
    status,
  };
}

// Each class's path, listed depth first with siblings in the catalog's order, from the parent the
// server answers for each.
function hardwareClassPaths(
  classes: readonly HardwareClass[],
  parentIds: Readonly<Record<string, string>>,
): Map<string, ClassPath> {
  const paths = new Map<string, ClassPath>();
  const visit = (parentId: string | undefined, above: ClassPath) => {
    for (const { displayName, hardwareClassId } of classes) {
      if (parentIds[hardwareClassId] !== parentId) continue;
      const name = displayName || hardwareClassId;
      const path = [...above, above.length ? nameUnder(name, above[0]) : name];
      paths.set(hardwareClassId, path);
      visit(hardwareClassId, path);
    }
  };
  visit(undefined, []);
  return paths;
}

// "NVIDIA · unified memory" under "NVIDIA" reads "Unified memory".
function nameUnder(name: string, widest: string): string {
  if (!name.startsWith(`${widest} `)) return name;
  const added = name.slice(widest.length).replace(/^[\s·]+/, "");
  return added.charAt(0).toUpperCase() + added.slice(1);
}

function supportSizing(
  status: SizingStatus | undefined,
  establishment: SizingEstablishment,
): SupportSizing {
  return {
    level: (status && sizingLevelKey(status.level)) || "not-sized",
    onOtherRelease: establishment === SizingEstablishment.ON_OTHER_RELEASE,
  };
}

function workStep(step: SizingWorkStep): WorkStep {
  return workStepKeys[step] ?? "none";
}

const workStepKeys: Partial<Record<SizingWorkStep, WorkStep>> = {
  [SizingWorkStep.FIT]: "fit",
  [SizingWorkStep.NONE]: "none",
  [SizingWorkStep.RECHECK]: "recheck",
  [SizingWorkStep.SIZE]: "size",
};

const setupStatusKeys: Partial<Record<SizingEstablishment, SetupStatus>> = {
  [SizingEstablishment.NO_RELEASE_RECORDED]: "no-release",
  [SizingEstablishment.ON_OTHER_RELEASE]: "other-release",
  [SizingEstablishment.ON_RELEASE]: "on-release",
  [SizingEstablishment.UNSPECIFIED]: "not-sized",
};

const useCaseLabels: Partial<Record<UseCase, string>> = {
  [UseCase.CHAT_ASSISTANT]: "Chat",
  [UseCase.CODING]: "Coding",
  [UseCase.IMAGE_GENERATION]: "Image",
};
