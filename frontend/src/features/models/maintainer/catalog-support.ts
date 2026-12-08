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
 * One model profile on one hardware class, as the server answers it: the configuration and release
 * it runs, its default binding's sizing, where it is recommended, and the sizing work it needs next.
 */
export interface SupportRow {
  bindingId: string;
  configurationId: string;
  engineLineId: string;
  engineLineName: string;
  engineReleaseId: string;
  /** Version of the release it runs. */
  engineVersion: string;
  /** Version, or name once retired, of the release the sizing was established on; absent when not sized. */
  establishedOnVersion?: string;
  hardwareClassId: string;
  hardwareClassName: string;
  /** Position of the hardware class in the class hierarchy. */
  hardwareClassOrder: number;
  hardwareClassPath: ClassPath;
  /** Unique among rows: model, profile and hardware class. */
  id: string;
  intelligence?: number;
  modelId: string;
  modelName: string;
  /** Whether the row is sized on another release than the one it runs. */
  needsRecheck: boolean;
  nextStep: WorkStep;
  /** Position in the server's answer, which is the work order. */
  order: number;
  pinned: boolean;
  profileId: string;
  profileName: string;
  recommendedIn: readonly RecommendationPlace[];
  /** Hardware classes equal to, wider or narrower than the row's, which the class filter matches. */
  relatedHardwareClassIds: readonly string[];
  sizing: SupportSizing;
  /** Date the sizing was established; absent when it isn't sized. */
  sizingDate?: string;
  /** Position in the catalog-wide work order; absent when the row needs no work. */
  workRank?: number;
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
 * One model profile on one hardware class that a release lists, with its default binding's sizing
 * on that release as the server answers it.
 */
export interface ReleaseSetup {
  configurationId: string;
  /** Version, or name once retired, of the release the sizing was established on, when recorded. */
  establishedOnVersion?: string;
  hardwareClassId: string;
  hardwareClassName: string;
  /** Position of the hardware class in the class hierarchy. */
  hardwareClassOrder: number;
  hardwareClassPath: ClassPath;
  /** Unique among a release's setups: model, profile and hardware class. */
  id: string;
  /** Sizing level, whatever release it was established on. */
  level: SizingLevelKey;
  modelId: string;
  modelName: string;
  /** Position in the release's setups, which is the server's order. */
  order: number;
  pinnedHere: boolean;
  /** The release that lists it, which its filters read. */
  release: EngineReleaseSupport;
  /** Date the sizing was established; absent when it isn't sized. */
  sizingDate?: string;
  status: SetupStatus;
}

/** Where a setup's sizing stands on a release, least established first. */
export type SetupStatus = "not-sized" | "other-release" | "on-release";

/** The setup statuses, least established first, as the server orders a release's setups. */
export const setupStatuses: readonly SetupStatus[] = ["not-sized", "other-release", "on-release"];

/** A catalog model and its profiles that have rows, in the catalog's order. */
export interface ModelSupport {
  displayName: string;
  intelligence?: number;
  modelId: string;
  profiles: readonly ProfileSupport[];
}

/** A model profile and its rows, one per hardware class its configurations are declared on. */
export interface ProfileSupport {
  /** Unique among profiles: model and profile. */
  id: string;
  modelId: string;
  modelName: string;
  profileId: string;
  profileName: string;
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
  /** The class it is nested in; absent for a widest class. */
  parentId?: string;
  path: ClassPath;
}

/**
 * A hardware class's name after the names of its wider classes, widest first. A class under another
 * is named by what its name adds to the widest one's.
 */
export type ClassPath = readonly string[];

// A class's names, as every row, setup, list and place carries them.
type ClassLookup = (id: string) => { hardwareClassName: string; hardwareClassPath: ClassPath };

// What a row needs to name its class and releases: the class's names and place in the hierarchy,
// and each release's version.
interface RowNames {
  classOf: ClassLookup;
  classOrder: Map<string, number>;
  versions: Map<string, string>;
}

/** Why a row needs sizing work, by its next step, in work order: the Sizing view's groups. */
export const workReasons: readonly { step: Exclude<WorkStep, "none">; title: string }[] = [
  { step: "size", title: "Never sized" },
  { step: "recheck", title: "Engine changed" },
  { step: "fit", title: "Rough only" },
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
  const classOrder = new Map([...classPaths.keys()].map((id, order) => [id, order]));
  const versions = new Map(
    engines.releases.map(({ engineReleaseId, version }) => [engineReleaseId, version]),
  );
  const rows = support.rows.map((row, order) =>
    supportRow(row, order, modelsById.get(row.modelId), { classOf, classOrder, versions }),
  );

  const rowsById = new Map(rows.map((row) => [row.id, row]));
  const defaultDates = new Map(
    support.engineReleases
      .filter(({ role }) => role === EngineReleaseRole.DEFAULT)
      .map(({ engineLineId, releasedOn }) => [engineLineId, releasedOn]),
  );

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
      parentId: parentHardwareClassIds[id],
      path,
      value: id,
    })),
    models: models.map((model) => ({
      displayName: model.displayName,
      intelligence: model.intelligence?.overall,
      modelId: model.modelId,
      profiles: modelProfiles(
        model,
        rows.filter(({ modelId }) => modelId === model.modelId),
      ),
    })),
    recommendationLists: support.recommendationLists.map((list, order) =>
      recommendationList(list, order, { classOf, models: modelsById, rowsById }),
    ),
    rows,
  };
}

function supportRow(
  row: CatalogSupportRow,
  order: number,
  model: Model | undefined,
  { classOf, classOrder, versions }: RowNames,
): SupportRow {
  const sizing = supportSizing(row.sizingStatus, row.sizingEstablishment);
  const profile = model?.profiles.find(({ profileId }) => profileId === row.profileId);

  return {
    bindingId: row.bindingId,
    configurationId: row.configurationId,
    engineLineId: row.engineLineId,
    engineLineName: engineKindLabel(row.engineLineId),
    engineReleaseId: row.engineReleaseId,
    engineVersion: versionOf(row.engineReleaseId, versions),
    establishedOnVersion: row.establishedOnEngineReleaseId
      ? versionOf(row.establishedOnEngineReleaseId, versions)
      : undefined,
    hardwareClassId: row.hardwareClassId,
    ...classOf(row.hardwareClassId),
    hardwareClassOrder: classOrder.get(row.hardwareClassId) ?? classOrder.size,
    id: `${row.modelId}/${row.profileId}/${row.hardwareClassId}`,
    intelligence: model?.intelligence?.overall,
    modelId: row.modelId,
    modelName: model?.displayName || row.modelId,
    needsRecheck: sizing.onOtherRelease,
    nextStep: workStep(row.nextStep),
    order,
    pinned: row.pinned,
    profileId: row.profileId,
    profileName: profile?.displayName || row.profileId,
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

// A model's profiles that have rows, in the catalog's order, each with its rows in work order.
// Rows naming a profile the catalog doesn't list come last.
function modelProfiles(model: Model, rows: readonly SupportRow[]): ProfileSupport[] {
  const declared = model.profiles.map(({ profileId }) => profileId);
  const profileIds = [...new Set([...declared, ...rows.map(({ profileId }) => profileId)])];
  return profileIds.flatMap((profileId) => {
    const own = rows.filter((row) => row.profileId === profileId);
    if (!own.length) return [];
    return [
      {
        id: `${model.modelId}/${profileId}`,
        modelId: model.modelId,
        modelName: own[0].modelName,
        profileId,
        profileName: own[0].profileName,
        rows: own,
      },
    ];
  });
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
    const row = rowsById.get(`${entry.modelId}/${entry.profileId}/${target.hardwareClassId}`);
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
  const id = `${setup.modelId}/${setup.profileId}/${setup.hardwareClassId}`;
  const row = rowsById.get(id);
  const status = setupStatusKeys[setup.sizingEstablishment] ?? "not-sized";
  const establishedOn = setup.establishedOnEngineReleaseId;

  return {
    configurationId: setup.configurationId,
    establishedOnVersion: establishedOn ? versionOf(establishedOn, versions) : undefined,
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

// A release's version, or its name once retired, when the catalog no longer declares it.
function versionOf(engineReleaseId: string, versions: Map<string, string>): string {
  return versions.get(engineReleaseId) || engineReleaseId;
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
  [SizingEstablishment.ON_OTHER_RELEASE]: "other-release",
  [SizingEstablishment.ON_RELEASE]: "on-release",
  [SizingEstablishment.UNSPECIFIED]: "not-sized",
};

const useCaseLabels: Partial<Record<UseCase, string>> = {
  [UseCase.CHAT_ASSISTANT]: "Chat",
  [UseCase.CODING]: "Coding",
  [UseCase.IMAGE_GENERATION]: "Image",
};
