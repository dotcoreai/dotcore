import { CpuIcon, ListTodoIcon, RefreshCwIcon, ServerIcon, StarIcon, TagIcon } from "lucide-react";
import { useMemo } from "react";
import { useOutletContext } from "react-router-dom";

import {
  DataTable,
  type DataTableChildUi,
  type DataTableFieldUi,
  type DataTableNoun,
  type DataTableProps,
  type DataTableUiDefinition,
} from "@/components/data-table/data-table";
import {
  buildDataTable,
  type DataTableDefinition,
  type DataTableField,
  type DataTableResult,
  type DataTableRow,
  type FacetValue,
} from "@/components/data-table/data-table-model";
import { DataTableToolbar } from "@/components/data-table/data-table-toolbar";
import type { DataTableViewCodec } from "@/components/data-table/data-table-view";
import { useDataTableExpansion } from "@/components/data-table/use-data-table-expansion";
import { useDataTableView } from "@/components/data-table/use-data-table-view";
import { IntelligenceValue } from "@/features/models/profiles/profile-cells";
import { sizingFieldUi } from "@/features/models/profiles/profile-fields";
import { formatCount } from "@/lib/format";

import {
  type CatalogSupport,
  type EngineReleaseSupport,
  type HardwareClassValue,
  type ModelSupport,
  type RecommendationEntrySupport,
  type RecommendationListSupport,
  type ReleaseSetup,
  type SupportRow,
  workReasons,
} from "./catalog-support";
import {
  ClassCell,
  ClassMenuValue,
  ConfigurationCell,
  ContextCell,
  EngineCell,
  EngineLineCell,
  EngineReleaseCell,
  EngineReleaseRowCell,
  EntryEngineCell,
  EntryModelCell,
  EntryProfileCell,
  EntrySizingCell,
  ListCell,
  ModelCell,
  NeedsCell,
  NextStepCell,
  PositionCell,
  RankCell,
  RecommendedCell,
  RecommendedPlacesCell,
  RowNameCell,
  SetupClassCell,
  SetupModelCell,
  SetupStatusCell,
  SizingCell,
  SizingDateCell,
  SizingLevelCell,
  WorkReasonCell,
} from "./maintainer-cells";
import {
  type EnginesColumn,
  enginesDefinition,
  type EnginesField,
  enginesFields,
  enginesViewCodec,
  type MaintainerField,
  type ModelsColumn,
  modelsDefinition,
  modelsViewCodec,
  recommendationFields,
  type RecommendationsColumn,
  recommendationsDefinition,
  type RecommendationsField,
  recommendationsViewCodec,
  type RowColumn,
  type SizingWorkColumn,
  sizingWorkDefinition,
  sizingWorkViewCodec,
  supportFields,
} from "./maintainer-view-state";

/** The Sizing view: the rows that need sizing work, in work order, grouped by why they need it. */
export function SizingWorkView() {
  const support = useOutletContext<CatalogSupport>();
  const rows = useMemo(() => support.rows.filter(({ workRank }) => workRank), [support]);

  return (
    <MaintainerTable
      codec={sizingWorkViewCodec}
      definition={sizingWorkDefinition}
      label="Sizing"
      noun={profileNoun}
      rows={rows}
      support={support}
      ui={sizingWorkUi}
    />
  );
}

/**
 * The Engines view: each engine line, newest release first, over its live releases, each opening
 * on the setups it lists. Lines start open; only the newest release starts open.
 */
export function EnginesView() {
  const support = useOutletContext<CatalogSupport>();
  const ui = useMemo(() => enginesUi(support), [support]);

  return (
    <MaintainerTable
      codec={enginesViewCodec}
      definition={enginesDefinition}
      label="Engine releases"
      noun={releaseNoun}
      rows={support.engineReleases}
      support={support}
      ui={ui}
    />
  );
}

/** The Models view: each catalog model, opening on its rows. */
export function ModelsView() {
  const support = useOutletContext<CatalogSupport>();

  return (
    <MaintainerTable
      codec={modelsViewCodec}
      definition={modelsDefinition}
      label="Models"
      noun={modelNoun}
      rows={support.models}
      support={support}
      ui={modelsUi}
    />
  );
}

/** The Recommendations view: each declared list, opening on its entries in order. */
export function RecommendationsView() {
  const support = useOutletContext<CatalogSupport>();

  return (
    <MaintainerTable
      codec={recommendationsViewCodec}
      definition={recommendationsDefinition}
      label="Recommendation lists"
      noun={listNoun}
      rows={support.recommendationLists}
      support={support}
      ui={recommendationsUi}
    />
  );
}

type ViewUi<Row, Unit, C extends string, F extends string> = Pick<
  DataTableUiDefinition<Row, Unit, C, F>,
  "child" | "columns" | "group"
> & {
  /** Whether facets and the footer count rows rather than the children they open on. */
  countsRows?: boolean;
  /** Which rows with children start open: all of them, or those the function picks. */
  defaultExpanded?: DataTableProps<Row, Unit, C, F, Result<Row, Unit, F>>["defaultExpanded"];
  /** The filter fields over the support answer. */
  fields: (support: CatalogSupport) => DataTableField<Unit, F>[];
  /** How each filter field looks, over the support answer. */
  fieldUi: (support: CatalogSupport) => Record<F, DataTableFieldUi>;
};

/**
 * One maintainer view: the filter toolbar over the table counting its rows and, with children, the
 * rows they open on, which the toolbar then opens or closes all at once.
 */
function MaintainerTable<Row, Unit, C extends string, F extends string>({
  codec,
  definition,
  label,
  noun,
  rows,
  support,
  ui,
}: {
  codec: DataTableViewCodec<C, F>;
  definition: DataTableDefinition<Row, Unit, C, F>;
  label: string;
  noun: DataTableNoun;
  rows: readonly Row[];
  support: CatalogSupport;
  ui: ViewUi<Row, Unit, C, F>;
}) {
  const view = useDataTableView(codec);
  const tableUi = useMemo(
    (): DataTableUiDefinition<Row, Unit, C, F> => ({
      child: ui.child,
      codec,
      columns: ui.columns,
      definition: { ...definition, fields: ui.fields(support) },
      fields: ui.fieldUi(support),
      group: ui.group,
      label,
      noun,
    }),
    [codec, definition, label, noun, support, ui],
  );
  const table = useMemo(
    () => buildDataTable(tableUi.definition, rows, view.state),
    [rows, tableUi, view.state],
  );
  const expansion = useDataTableExpansion({
    defaultExpanded: ui.defaultExpanded,
    groupId: ui.group?.id,
    rowId: (row: DataTableRow<Row, Unit>) => definition.rowId(row.row),
    rows: table.rows,
  });
  const children = definition.children;
  const countNoun = (!ui.countsRows && ui.child?.noun) || noun;
  const footnote =
    children &&
    !ui.countsRows &&
    `${table.rows.reduce((total, row) => total + row.children.length, 0)} of ${formatCount(
      rows.reduce((total, row) => total + children(row).length, 0),
      countNoun.one,
      countNoun.other,
    )}`;

  return (
    <section aria-label={label} className="flex min-w-0 flex-col gap-2">
      <DataTableToolbar
        expansion={children ? expansion : undefined}
        facets={table.facets}
        onViewChange={view.set}
        ui={tableUi}
        view={view.state}
      />
      <DataTable
        expansion={expansion}
        footnote={footnote}
        onViewChange={view.set}
        table={table}
        ui={tableUi}
        view={view.state}
      />
    </section>
  );
}

const rowNoun: DataTableNoun = { one: "configuration", other: "configurations" };

const profileNoun: DataTableNoun = { one: "profile", other: "profiles" };

const releaseNoun: DataTableNoun = { one: "engine release", other: "engine releases" };

const setupNoun: DataTableNoun = { one: "setup", other: "setups" };

const listNoun: DataTableNoun = { one: "list", other: "lists" };

const entryNoun: DataTableNoun = { one: "entry", other: "entries" };

const modelNoun: DataTableNoun = { one: "model", other: "models" };

type Result<Row, Unit = SupportRow, F extends string = MaintainerField> = DataTableResult<
  DataTableRow<Row, Unit>,
  F
>;

const childUi: DataTableChildUi<Result<unknown>> = {
  id: (row: SupportRow) => row.id,
  name: (row: SupportRow) => `${row.modelName} ${row.configurationId} on ${row.hardwareClassName}`,
  noun: rowNoun,
};

// The columns every view shows for a row, as a parent's child; the parent's own cells stay empty.
const childColumns = {
  next: { cell: empty, childCell: (row: SupportRow) => <NextStepCell row={row} /> },
  rank: { cell: empty, childCell: (row: SupportRow) => <RankCell row={row} /> },
  recommended: { cell: empty, childCell: (row: SupportRow) => <RecommendedCell row={row} /> },
  sizing: { cell: empty, childCell: (row: SupportRow) => <SizingCell row={row} /> },
  sizingDate: { cell: empty, childCell: (row: SupportRow) => <SizingDateCell row={row} /> },
} satisfies Record<RowColumn, unknown>;

function fieldUi(support: CatalogSupport): Record<MaintainerField, DataTableFieldUi> {
  return {
    engine: { icon: CpuIcon },
    hardwareClass: { icon: ServerIcon, renderValue: classMenuValue(support.hardwareClasses) },
    recheck: { icon: RefreshCwIcon },
    recommended: { icon: StarIcon },
    sizing: sizingFieldUi,
  };
}

// The class filter's values, each drawn at its place in the class hierarchy.
function classMenuValue(classes: readonly HardwareClassValue[]) {
  const paths = new Map(classes.map(({ path, value }) => [value, path]));
  // A render function of the menu, not a component of its own.
  return function renderClassValue({ label, value }: FacetValue) {
    return <ClassMenuValue label={label} path={paths.get(value) ?? [label]} />;
  };
}

const sizingWorkUi: ViewUi<SupportRow, SupportRow, SizingWorkColumn, MaintainerField> = {
  fields: supportFields,
  fieldUi,
  columns: {
    engine: { cell: ({ row }) => <EngineCell row={row} /> },
    hardwareClass: { cell: ({ row }) => <ClassCell row={row} /> },
    model: { cell: ({ row }) => <RowNameCell row={row} /> },
    rank: { cell: ({ row }) => <RankCell row={row} /> },
    recommended: { cell: ({ row }) => <RecommendedPlacesCell row={row} /> },
    sizing: { cell: ({ row }) => <SizingLevelCell row={row} /> },
  },
  group: {
    cell: (step, table) => (
      <WorkReasonCell
        count={table.rows.filter(({ row }) => row.nextStep === step).length}
        title={reasonTitle(step)}
      />
    ),
    id: ({ row }) => row.nextStep,
    name: reasonTitle,
  },
};

// Builds over the support answer, since each line's band reads its newest release whatever the
// filters show.
function enginesUi(
  support: CatalogSupport,
): ViewUi<EngineReleaseSupport, ReleaseSetup, EnginesColumn, EnginesField> {
  const newest = new Map<string, EngineReleaseSupport>();
  for (const release of support.engineReleases) {
    if (!newest.has(release.engineLineId)) newest.set(release.engineLineId, release);
  }
  const first = support.engineReleases[0]?.engineReleaseId;

  return {
    child: {
      id: (setup: ReleaseSetup) => setup.id,
      name: (setup: ReleaseSetup) => `${setup.modelName} on ${setup.hardwareClassName}`,
      noun: setupNoun,
    },
    columns: {
      hardwareClass: { cell: empty, childCell: (setup) => <SetupClassCell setup={setup} /> },
      model: {
        cell: ({ row }) => <EngineReleaseRowCell release={row} />,
        childCell: (setup) => <SetupModelCell setup={setup} />,
      },
      status: { cell: empty, childCell: (setup) => <SetupStatusCell setup={setup} /> },
    },
    countsRows: true,
    defaultExpanded: ({ row }) => row.engineReleaseId === first,
    fields: enginesFields,
    fieldUi: () => ({
      engine: { icon: CpuIcon },
      left: { icon: ListTodoIcon },
      role: { icon: TagIcon },
    }),
    group: {
      cell: (lineId) => {
        const release = newest.get(lineId);
        return release ? <EngineLineCell newest={release} /> : null;
      },
      id: ({ row }) => row.engineLineId,
      name: (lineId) => newest.get(lineId)?.engineLineName ?? lineId,
    },
  };
}

const modelsUi: ViewUi<ModelSupport, SupportRow, ModelsColumn, MaintainerField> = {
  fields: supportFields,
  fieldUi,
  child: childUi,
  columns: {
    ...childColumns,
    engineRelease: {
      cell: empty,
      childCell: (row: SupportRow) => <EngineReleaseCell row={row} />,
    },
    intelligence: { cell: ({ row }) => <IntelligenceValue score={row.intelligence} /> },
    model: {
      cell: ({ row }) => <ModelCell model={row} />,
      childCell: (row: SupportRow) => <ConfigurationCell row={row} />,
    },
  },
};

const recommendationsUi: ViewUi<
  RecommendationListSupport,
  RecommendationEntrySupport,
  RecommendationsColumn,
  RecommendationsField
> = {
  child: {
    id: (entry: RecommendationEntrySupport) => entry.id,
    name: (entry: RecommendationEntrySupport) => `#${entry.position} ${entry.modelName}`,
    noun: entryNoun,
  },
  columns: {
    context: { cell: empty, childCell: (entry) => <ContextCell entry={entry} /> },
    engine: { cell: empty, childCell: (entry) => <EntryEngineCell entry={entry} /> },
    list: {
      cell: ({ row }) => <ListCell list={row} />,
      childCell: (entry) => <EntryModelCell entry={entry} />,
    },
    needs: { cell: empty, childCell: (entry) => <NeedsCell entry={entry} /> },
    position: { cell: empty, childCell: (entry) => <PositionCell entry={entry} /> },
    profile: { cell: empty, childCell: (entry) => <EntryProfileCell entry={entry} /> },
    sizing: { cell: empty, childCell: (entry) => <EntrySizingCell entry={entry} /> },
  },
  defaultExpanded: true,
  fields: recommendationFields,
  fieldUi,
};

function empty() {
  return null;
}

// A Sizing view group's title, from the work step its rows share.
function reasonTitle(step: string): string {
  return workReasons.find((reason) => reason.step === step)?.title ?? step;
}
