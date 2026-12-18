import type {
  DataTableColumn,
  DataTableDefinition,
  DataTableField,
} from "@/components/data-table/data-table-model";
import {
  createDataTableViewCodec,
  type DataTablePredicate,
  type DataTableValueDomain,
} from "@/components/data-table/data-table-view";
import { sizingLevels } from "@/features/models/profiles/sizing-status";

import {
  type CatalogSupport,
  type EngineReleaseSupport,
  type FilterValue,
  type ModelSupport,
  type ProfileSupport,
  type RecommendationEntrySupport,
  type RecommendationListSupport,
  type ReleaseSetup,
  type SupportRow,
} from "./catalog-support";

/** A column of the Sizing view. */
export type SizingWorkColumn =
  "rank" | "model" | "hardwareClass" | "engine" | "sizing" | "recommended";

/** A column of the Engines view: the release, opening on the setups that run it. */
export type EnginesColumn = "model" | "hardwareClass" | "sizing";

/** A filter field of the Engines view: the engine and role read each release, the sizing each setup. */
export type EnginesField = "engine" | "role" | "sizing" | "deprecated";

/** A column of the Coverage view: the model, opening on its profiles, and its intelligence score. */
export type ModelsColumn = "model" | "intelligence";

/** A filter field of the Coverage view, which reads each profile's rows. */
export type ModelsField = Extract<MaintainerField, "engine" | "sizing">;

/** A column of the Recommendations view: the list, opening on its entries. */
export type RecommendationsColumn =
  "list" | "position" | "profile" | "engine" | "needs" | "context" | "sizing";

/** A filter field of the Recommendations view: the shared ones, but where an entry is recommended. */
export type RecommendationsField = Exclude<MaintainerField, "recommended" | "deprecated">;

/** A filter field every maintainer view shares. */
export type MaintainerField = "hardwareClass" | "engine" | "sizing" | "recommended" | "deprecated";

/**
 * The Sizing view: every row in the server's work order, rows that need work first. Its default view
 * keeps the not sized and rough rows of models that aren't deprecated. The URL carries `q`, `f`,
 * `class`, `engine`, `sizing`, `rec`, `deprecated`, `sort` and `cols`.
 */
export const sizingWorkDefinition: DataTableDefinition<
  SupportRow,
  SupportRow,
  SizingWorkColumn,
  MaintainerField
> = {
  columns: [
    rankColumn(),
    {
      id: "model",
      key: "model",
      label: "Model · profile",
      pinned: true,
      sort: { key: "name", kind: "name" },
    },
    {
      defaultVisible: true,
      id: "hardwareClass",
      key: "class",
      label: "Hardware class",
      sort: { kind: "value", value: (row) => row.hardwareClassOrder },
    },
    {
      defaultVisible: true,
      id: "engine",
      key: "engine",
      label: "Engine",
      sort: { kind: "text", value: (row) => row.engineLineName },
    },
    sizingColumn(),
    recommendedColumn(),
  ],
  defaultPredicates: [...workLevels(), ...hideDeprecated()],
  defaultSort: { column: "rank", direction: "asc" },
  fields: fieldsWith(),
  rowId: (row) => row.id,
  rowName: (row) => `${row.modelName} · ${row.profileName}`,
  searchText: rowSearchText,
};

/**
 * The Engines view: each live engine release, newest upstream date first, opening on the setups
 * that run it, weakest sizing first. Releases keep their order under every sort; facets count
 * releases, and a release shows when one of its setups matches. A release with no setups, such as
 * a new candidate, matches on its engine and role, whatever the sizing filter. Like the Sizing view,
 * its default view keeps the not sized and rough setups of models that aren't deprecated.
 */
export const enginesDefinition: DataTableDefinition<
  EngineReleaseSupport,
  ReleaseSetup,
  EnginesColumn,
  EnginesField
> = {
  children: (release) => release.setups,
  childSearchText: (setup) => [
    setup.modelName,
    setup.modelId,
    setup.profileName,
    setup.profileId,
    setup.configurationId,
    setup.hardwareClassName,
  ],
  columns: [
    {
      id: "model",
      key: "model",
      label: "Model · profile",
      pinned: true,
      sort: { kind: "text", value: (setup) => `${setup.modelName} ${setup.profileName}` },
    },
    {
      defaultVisible: true,
      id: "hardwareClass",
      key: "class",
      label: "Hardware class",
      sort: { kind: "value", value: (setup) => setup.hardwareClassOrder },
    },
    {
      defaultVisible: true,
      id: "sizing",
      key: "sizing",
      label: "Sizing",
      sort: { kind: "value", value: levelSortValue },
    },
  ],
  compareChildren: (left, right) => left.order - right.order,
  defaultPredicates: [...workLevels(), ...hideDeprecated()],
  defaultSort: { column: "sizing", direction: "asc" },
  fields: enginesFieldsWith(),
  rowId: (release) => release.engineReleaseId,
  rowName: (release) => `${release.engineLineName} ${release.version}`,
  rowOrder: (release) => release.order,
  searchText: (release) => [release.engineReleaseId, release.engineLineName, release.version],
};

/**
 * The Coverage view: each catalog model by intelligence, highest first and unscored ones last,
 * opening on its profiles in the catalog's order. A profile matches a filter when one of its rows
 * does, and facets count profiles. The URL carries `q`, `f`, `engine`, `sizing` and `sort`.
 */
export const modelsDefinition: DataTableDefinition<
  ModelSupport,
  ProfileSupport,
  ModelsColumn,
  ModelsField
> = {
  children: (model) => model.profiles,
  childSearchText: (profile) => profile.rows.flatMap(rowSearchText),
  columns: [
    {
      id: "model",
      key: "model",
      label: "Model · profile",
      pinned: true,
      sort: { key: "name", kind: "name" },
    },
    {
      defaultVisible: true,
      id: "intelligence",
      key: "intelligence",
      label: "Intelligence",
      // The model's own score; profiles keep the catalog's order.
      sort: { kind: "value", row: (model) => model.intelligence, value: () => undefined },
    },
  ],
  defaultSort: { column: "intelligence", direction: "desc" },
  facetCounts: "children",
  fields: profileFields(fieldsWith()),
  rowId: (model) => model.modelId,
  rowName: (model) => model.displayName,
  searchText: (model) => [model.displayName, model.modelId],
};

/**
 * The Recommendations view: each declared list in declared order, opening on its entries best
 * first. An entry matches a filter when one of the rows it resolves to does, or its list's class
 * does. Facets count entries.
 */
export const recommendationsDefinition: DataTableDefinition<
  RecommendationListSupport,
  RecommendationEntrySupport,
  RecommendationsColumn,
  RecommendationsField
> = {
  children: (list) => list.entries,
  childSearchText: (entry) => [
    entry.modelName,
    entry.modelId,
    entry.profileName,
    entry.profileId,
    ...entry.rows.map(({ engineReleaseId }) => engineReleaseId),
  ],
  columns: [
    {
      id: "list",
      key: "list",
      label: "List",
      pinned: true,
      // Lists keep their declared order; entries keep theirs.
      sort: { kind: "value", row: (list) => list.order, value: () => undefined },
    },
    {
      defaultVisible: true,
      id: "position",
      key: "position",
      label: "#",
      sort: { kind: "value", value: (entry) => entry.position },
    },
    {
      defaultVisible: true,
      id: "profile",
      key: "profile",
      label: "Profile",
      sort: { kind: "text", value: (entry) => entry.profileName },
    },
    {
      defaultVisible: true,
      id: "engine",
      key: "engine",
      label: "Engine",
      sort: { kind: "text", value: (entry) => entry.rows[0]?.engineReleaseId },
    },
    {
      defaultVisible: true,
      id: "needs",
      key: "needs",
      label: "Needs",
      sort: { kind: "text", value: (entry) => entry.needs[0] },
    },
    {
      defaultVisible: true,
      id: "context",
      key: "context",
      label: "Context per request",
      sort: { kind: "value", value: (entry) => entry.contextTokensPerRequest },
    },
    {
      defaultVisible: true,
      id: "sizing",
      key: "sizing",
      label: "Sizing",
      // The weakest of the entry's rows, as a row sorts.
      sort: {
        kind: "value",
        value: (entry) =>
          entry.rows.length ? Math.min(...entry.rows.map(levelSortValue)) : undefined,
      },
    },
  ],
  compareChildren: (left, right) => left.position - right.position,
  defaultSort: { column: "list", direction: "asc" },
  facetCounts: "children",
  fields: entryFields(fieldsWith()),
  rowId: (list) => `${list.hardwareClassId}/${list.useCase}`,
  rowName: (list) => `${list.hardwareClassName} · ${list.useCase}`,
  searchText: (list) => [list.hardwareClassName, list.useCase],
};

export const sizingWorkViewCodec = createDataTableViewCodec(sizingWorkDefinition);

export const enginesViewCodec = createDataTableViewCodec(enginesDefinition);

export const modelsViewCodec = createDataTableViewCodec(modelsDefinition);

export const recommendationsViewCodec = createDataTableViewCodec(recommendationsDefinition);

/**
 * The filter fields over a support answer: the hardware class and engine fields list the catalog's
 * classes and engine lines in its order, so every value shows even when no row carries it.
 */
export function supportFields(
  support: Pick<CatalogSupport, "engineLines" | "hardwareClasses">,
): DataTableField<SupportRow, MaintainerField>[] {
  return fieldsWith({
    engines: support.engineLines,
    hardwareClasses: support.hardwareClasses,
  });
}

/** The Coverage view's filter fields, listing the catalog's engine lines. */
export function modelsFields(
  support: Pick<CatalogSupport, "engineLines" | "hardwareClasses">,
): DataTableField<ProfileSupport, ModelsField>[] {
  return profileFields(supportFields(support));
}

/** The Engines view's filter fields, listing the catalog's engine lines. */
export function enginesFields(
  support: Pick<CatalogSupport, "engineLines">,
): DataTableField<ReleaseSetup, EnginesField, EngineReleaseSupport>[] {
  return enginesFieldsWith(support.engineLines);
}

/** The Recommendations view's filter fields, listing the catalog's classes and engine lines. */
export function recommendationFields(
  support: Pick<CatalogSupport, "engineLines" | "hardwareClasses">,
): DataTableField<RecommendationEntrySupport, RecommendationsField>[] {
  return entryFields(supportFields(support));
}

// The shared fields over an entry: the values of the rows it resolves to, and for the hardware
// class also the class of its list, which holds even when no row resolves.
function entryFields(
  fields: readonly DataTableField<SupportRow, MaintainerField>[],
): DataTableField<RecommendationEntrySupport, RecommendationsField>[] {
  return fields.flatMap((field) =>
    field.id === "recommended" || field.id === "deprecated"
      ? []
      : [
          {
            ...field,
            id: field.id,
            values: (entry: RecommendationEntrySupport) => [
              ...new Set([
                ...(field.id === "hardwareClass" ? entry.hardwareClassIds : []),
                ...entry.rows.flatMap(field.values),
              ]),
            ],
          },
        ],
  );
}

// The shared engine and sizing fields over a profile: the values of its rows.
function profileFields(
  fields: readonly DataTableField<SupportRow, MaintainerField>[],
): DataTableField<ProfileSupport, ModelsField>[] {
  return fields.flatMap((field) =>
    field.id === "engine" || field.id === "sizing"
      ? [
          {
            ...field,
            id: field.id,
            values: (profile: ProfileSupport) => [...new Set(profile.rows.flatMap(field.values))],
          },
        ]
      : [],
  );
}

// The Engines view's fields. The engine and role read the setup's release, so a release matches as
// a whole, and read a release with no setups too; the sizing reads only the setup's own level.
function enginesFieldsWith(
  engines?: readonly FilterValue[],
): DataTableField<ReleaseSetup, EnginesField, EngineReleaseSupport>[] {
  return [
    {
      domain: engines ? { kind: "closed", values: engines } : { kind: "open" },
      id: "engine",
      key: "engine",
      label: "Engine",
      match: "any",
      rowValues: (release) => [release.engineLineId],
      values: (setup) => [setup.release.engineLineId],
    },
    {
      domain: {
        kind: "closed",
        values: [
          { label: "Candidate", value: "candidate" },
          { label: "Default", value: "default" },
          { label: "Pinned", value: "pinned" },
        ],
      },
      id: "role",
      key: "role",
      label: "Role",
      match: "any",
      rowValues: (release) => [release.role],
      values: (setup) => [setup.release.role],
    },
    {
      domain: { kind: "closed", values: sizingLevels },
      id: "sizing",
      key: "sizing",
      label: "Sizing",
      match: "any",
      values: (setup) => [setup.level],
    },
    {
      domain: { kind: "closed", values: deprecatedValues() },
      id: "deprecated",
      key: "deprecated",
      label: "Deprecated",
      match: "any",
      values: (setup) => [setup.deprecated ? "yes" : "no"],
    },
  ];
}

// The shared fields. Without catalog values, the hardware class and engine fields are open, which
// is what the URL codecs read before the catalog lands.
function fieldsWith(values?: {
  engines: readonly FilterValue[];
  hardwareClasses: readonly FilterValue[];
}): DataTableField<SupportRow, MaintainerField>[] {
  const domain = (known: readonly FilterValue[] | undefined): DataTableValueDomain =>
    known ? { kind: "closed", values: known } : { kind: "open" };
  return [
    {
      domain: domain(values?.hardwareClasses),
      id: "hardwareClass",
      key: "class",
      label: "Hardware class",
      match: "any",
      values: (row) => row.relatedHardwareClassIds,
    },
    {
      domain: domain(values?.engines),
      id: "engine",
      key: "engine",
      label: "Engine",
      match: "any",
      values: (row) => [row.engineLineId],
    },
    {
      domain: { kind: "closed", values: sizingLevels },
      id: "sizing",
      key: "sizing",
      label: "Sizing",
      match: "any",
      values: (row) => [row.level],
    },
    {
      domain: { kind: "closed", values: yesNo() },
      id: "recommended",
      key: "rec",
      label: "Recommended",
      match: "any",
      values: (row) => [row.recommendedIn.length ? "yes" : "no"],
    },
    {
      domain: { kind: "closed", values: deprecatedValues() },
      id: "deprecated",
      key: "deprecated",
      label: "Deprecated",
      match: "any",
      values: (row) => [row.deprecated ? "yes" : "no"],
    },
  ];
}

function rankColumn(): DataTableColumn<SupportRow, "rank"> {
  return {
    defaultVisible: true,
    id: "rank",
    key: "rank",
    label: "Rank",
    sort: { kind: "value", value: (row) => row.workRank },
  };
}

// A sizing level's place in work order, weakest first.
function levelSortValue({ level }: Pick<SupportRow, "level">): number {
  return sizingLevels.findIndex(({ value }) => value === level);
}

function sizingColumn(): DataTableColumn<SupportRow, "sizing"> {
  return {
    defaultVisible: true,
    id: "sizing",
    key: "sizing",
    label: "Sizing",
    // By level, weakest first.
    sort: { kind: "value", value: levelSortValue },
  };
}

function recommendedColumn(): DataTableColumn<SupportRow, "recommended"> {
  return {
    defaultVisible: true,
    id: "recommended",
    key: "recommended",
    label: "Recommended",
    // By best position; rows recommended nowhere last.
    sort: {
      kind: "value",
      value: (row) =>
        row.recommendedIn.length
          ? Math.min(...row.recommendedIn.map(({ position }) => position))
          : undefined,
    },
  };
}

function rowSearchText(row: SupportRow): string[] {
  return [
    row.modelName,
    row.modelId,
    row.configurationId,
    row.engineReleaseId,
    row.hardwareClassName,
    row.profileId,
    row.profileName,
  ];
}

// The default chip of the Sizing and Engines views: the levels that still call for work. A
// function, since the module's definitions read it while the module loads.
function workLevels(): DataTablePredicate<"sizing">[] {
  return [{ field: "sizing", values: ["not-sized", "rough"] }];
}

// The default chip that hides deprecated models' rows. A function, like `workLevels`.
function hideDeprecated(): DataTablePredicate<"deprecated">[] {
  return [{ field: "deprecated", values: ["no"] }];
}

function deprecatedValues(): FilterValue[] {
  return [
    { label: "No", value: "no" },
    { label: "Yes", value: "yes" },
  ];
}

// A function, since the module's definitions read it while the module loads.
function yesNo(): FilterValue[] {
  return [
    { label: "Yes", value: "yes" },
    { label: "No", value: "no" },
  ];
}
