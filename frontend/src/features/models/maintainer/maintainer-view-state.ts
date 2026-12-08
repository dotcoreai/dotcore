import type {
  DataTableColumn,
  DataTableDefinition,
  DataTableField,
} from "@/components/data-table/data-table-model";
import {
  createDataTableViewCodec,
  type DataTableValueDomain,
} from "@/components/data-table/data-table-view";
import { sizingLevels } from "@/features/models/profiles/sizing-status";

import {
  type CatalogSupport,
  type EngineReleaseSupport,
  type FilterValue,
  type ModelSupport,
  type RecommendationEntrySupport,
  type RecommendationListSupport,
  type ReleaseSetup,
  setupStatuses,
  type SupportRow,
  type WorkStep,
} from "./catalog-support";

/** A column of the Sizing view. */
export type SizingWorkColumn =
  "rank" | "model" | "hardwareClass" | "engine" | "sizing" | "recommended";

/** A column of the Engines view: the release, opening on the setups it lists. */
export type EnginesColumn = "model" | "hardwareClass" | "status";

/** A filter field of the Engines view, which reads each release. */
export type EnginesField = "engine" | "role" | "left";

/** A column of the Models view: the model, opening on its rows. */
export type ModelsColumn = RowColumn | "model" | "intelligence" | "engineRelease";

/** A column of the Recommendations view: the list, opening on its entries. */
export type RecommendationsColumn =
  "list" | "position" | "profile" | "engine" | "needs" | "context" | "sizing";

/** A filter field of the Recommendations view: the shared ones, but where an entry is recommended. */
export type RecommendationsField = Exclude<MaintainerField, "recommended">;

/** A column every maintainer view shows for each row. */
export type RowColumn = "rank" | "next" | "sizing" | "sizingDate" | "recommended";

/** A filter field every maintainer view shares. */
export type MaintainerField = "hardwareClass" | "engine" | "sizing" | "recheck" | "recommended";

/**
 * The Sizing view: the rows that need work, in the server's work order. The URL carries `q`, `f`,
 * `class`, `engine`, `sizing`, `recheck`, `rec`, `sort` and `cols`.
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
  defaultSort: { column: "rank", direction: "asc" },
  fields: fieldsWith(),
  rowId: (row) => row.id,
  rowName: (row) => `${row.modelName} · ${row.profileName}`,
  searchText: rowSearchText,
};

/**
 * The Engines view: each live engine release, newest upstream date first, opening on the setups it
 * lists, least sized on it first. Releases keep their order under every sort; filters and facets
 * read and count releases.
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
    setup.configurationId,
    setup.hardwareClassName,
  ],
  columns: [
    {
      id: "model",
      key: "model",
      label: "Model",
      pinned: true,
      sort: { kind: "text", value: (setup) => setup.modelName },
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
      id: "status",
      key: "status",
      label: "Status",
      sort: { kind: "value", value: (setup) => setupStatuses.indexOf(setup.status) },
    },
  ],
  compareChildren: (left, right) => left.order - right.order,
  defaultSort: { column: "status", direction: "asc" },
  fields: enginesFieldsWith(),
  rowId: (release) => release.engineReleaseId,
  rowName: (release) => `${release.engineLineName} ${release.version}`,
  rowOrder: (release) => release.order,
  searchText: (release) => [release.engineReleaseId, release.engineLineName, release.version],
};

/**
 * The Models view: each catalog model by intelligence, highest first and unscored ones before
 * them, opening on its rows in work order. Facets count rows, not models.
 */
export const modelsDefinition: DataTableDefinition<
  ModelSupport,
  SupportRow,
  ModelsColumn,
  MaintainerField
> = {
  children: (model) => model.rows,
  childSearchText: rowSearchText,
  columns: [
    {
      id: "model",
      key: "model",
      label: "Model",
      pinned: true,
      sort: { key: "name", kind: "name" },
    },
    {
      defaultVisible: true,
      id: "intelligence",
      key: "intelligence",
      label: "Intelligence",
      // A model without a score reads as the highest, so it is never buried at the end.
      sort: {
        kind: "value",
        row: (model) => model.intelligence ?? Number.POSITIVE_INFINITY,
        value: () => undefined,
      },
    },
    rankColumn(),
    engineReleaseColumn(),
    sizingColumn(),
    // Off until asked for: this view's columns already fill a laptop screen.
    sizingDateColumn(),
    nextColumn(),
    recommendedColumn(),
  ],
  compareChildren: byWorkOrder,
  defaultSort: { column: "intelligence", direction: "desc" },
  facetCounts: "children",
  fields: fieldsWith(),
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
          entry.rows.length ? Math.min(...entry.rows.map(sizingSortValue)) : undefined,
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

/** The Engines view's filter fields, listing the catalog's engine lines. */
export function enginesFields(
  support: Pick<CatalogSupport, "engineLines">,
): DataTableField<ReleaseSetup, EnginesField>[] {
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
    field.id === "recommended"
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

// The Engines view's fields. Each reads the setup's release, so a release matches as a whole.
function enginesFieldsWith(
  engines?: readonly FilterValue[],
): DataTableField<ReleaseSetup, EnginesField>[] {
  return [
    {
      domain: engines ? { kind: "closed", values: engines } : { kind: "open" },
      id: "engine",
      key: "engine",
      label: "Engine",
      match: "any",
      values: (setup) => [setup.release.engineLineId],
    },
    {
      domain: {
        kind: "closed",
        values: [
          { label: "Next", value: "next" },
          { label: "Default", value: "default" },
          { label: "Pinned", value: "pinned" },
        ],
      },
      id: "role",
      key: "role",
      label: "Role",
      match: "any",
      values: (setup) => [setup.release.role],
    },
    {
      domain: { kind: "closed", values: yesNo() },
      id: "left",
      key: "left",
      label: "To size",
      match: "any",
      values: (setup) => [
        setup.release.statusCounts["on-release"] < setup.release.setups.length ? "yes" : "no",
      ],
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
      values: (row) => [row.sizing.level],
    },
    {
      domain: { kind: "closed", values: yesNo() },
      id: "recheck",
      key: "recheck",
      label: "Needs re-check",
      match: "any",
      values: (row) => [row.needsRecheck ? "yes" : "no"],
    },
    {
      domain: { kind: "closed", values: yesNo() },
      id: "recommended",
      key: "rec",
      label: "Recommended",
      match: "any",
      values: (row) => [row.recommendedIn.length ? "yes" : "no"],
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

function nextColumn(): DataTableColumn<SupportRow, "next"> {
  return {
    defaultVisible: true,
    id: "next",
    key: "next",
    label: "Next step",
    // By step, then in work order within a step.
    sort: {
      kind: "value",
      value: (row) =>
        row.nextStep === "none" ? undefined : stepOrder[row.nextStep] * 100_000 + row.order,
    },
  };
}

function engineReleaseColumn(): DataTableColumn<SupportRow, "engineRelease"> {
  return {
    defaultVisible: true,
    id: "engineRelease",
    key: "engine-release",
    label: "Engine release",
    sort: { kind: "text", value: (row) => row.engineReleaseId },
  };
}

function sizingSortValue(row: SupportRow): number {
  return (
    sizingLevels.findIndex(({ value }) => value === row.sizing.level) * 2 +
    (row.sizing.onOtherRelease ? 0 : 1)
  );
}

function sizingColumn(): DataTableColumn<SupportRow, "sizing"> {
  return {
    defaultVisible: true,
    id: "sizing",
    key: "sizing",
    label: "Sizing",
    // By level, weakest first; of one level, sized on another release first.
    sort: { kind: "value", value: sizingSortValue },
  };
}

function sizingDateColumn(): DataTableColumn<SupportRow, "sizingDate"> {
  return {
    id: "sizingDate",
    key: "sizing-date",
    label: "Sizing date",
    // Dates are written so that their text sorts as they do.
    sort: { kind: "text", value: (row) => row.sizingDate },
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

function byWorkOrder(left: SupportRow, right: SupportRow): number {
  return left.order - right.order;
}

const stepOrder: Record<Exclude<WorkStep, "none">, number> = {
  fit: 2,
  recheck: 1,
  size: 0,
};

// A function, since the module's definitions read it while the module loads.
function yesNo(): FilterValue[] {
  return [
    { label: "Yes", value: "yes" },
    { label: "No", value: "no" },
  ];
}
