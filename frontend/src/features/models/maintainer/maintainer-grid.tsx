import { CpuIcon } from "lucide-react";
import { useMemo } from "react";
import { useOutletContext } from "react-router-dom";

import {
  ColumnMenu,
  type DataTableNoun,
  type DataTableUiDefinition,
  ExpandButton,
} from "@/components/data-table/data-table";
import {
  buildDataTable,
  type DataTableResult,
  type DataTableRow,
} from "@/components/data-table/data-table-model";
import { DataTableToolbar } from "@/components/data-table/data-table-toolbar";
import { ariaSort, type DataTableView } from "@/components/data-table/data-table-view";
import {
  type DataTableExpansion,
  useDataTableExpansion,
} from "@/components/data-table/use-data-table-expansion";
import { useDataTableView } from "@/components/data-table/use-data-table-view";
import { Button } from "@/components/ui/button";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { IntelligenceValue } from "@/features/models/profiles/profile-cells";
import { sizingFieldUi } from "@/features/models/profiles/profile-fields";
import { sizingLevelLabel } from "@/features/models/profiles/sizing-status";
import { formatCount } from "@/lib/format";
import { cn } from "@/lib/utils";

import type {
  CatalogSupport,
  HardwareClassValue,
  ModelSupport,
  ProfileSupport,
  SupportRow,
} from "./catalog-support";
import { SizingSquare } from "./maintainer-cells";
import {
  type ModelsColumn,
  modelsDefinition,
  type ModelsField,
  modelsFields,
  modelsViewCodec,
} from "./maintainer-view-state";

/**
 * The Coverage view: a grid of each catalog model's profiles against every hardware class, in the
 * class hierarchy's order. A cell shows the profile's sizing on that class, or on a wider class it
 * runs on there; a blank cell means the profile doesn't run on the class. Models start open.
 */
export function CoverageView() {
  const support = useOutletContext<CatalogSupport>();
  const view = useDataTableView(modelsViewCodec);
  const models = useMemo(() => support.models.filter(({ profiles }) => profiles.length), [support]);
  const ui = useMemo(
    (): ModelsUi => ({
      child: {
        id: (profile) => profile.id,
        name: (profile) => profile.profileName,
        noun: profileNoun,
      },
      codec: modelsViewCodec,
      columns: { intelligence: { cell: () => null }, model: { cell: () => null } },
      definition: { ...modelsDefinition, fields: modelsFields(support) },
      fields: { engine: { icon: CpuIcon }, sizing: sizingFieldUi },
      fixedColumns: true,
      label: "Coverage",
      noun: modelNoun,
    }),
    [support],
  );
  const table = useMemo(
    () => buildDataTable(ui.definition, models, view.state),
    [models, ui, view.state],
  );
  const expansion = useDataTableExpansion({
    defaultExpanded: true,
    rowId: ({ row }: ModelRow) => row.modelId,
    rows: table.rows,
  });

  return (
    <section aria-label="Coverage" className="flex min-w-0 flex-col gap-2">
      <DataTableToolbar
        expansion={expansion}
        facets={table.facets}
        onViewChange={view.set}
        ui={ui}
        view={view.state}
      />
      <ModelsGrid
        classes={support.hardwareClasses}
        expansion={expansion}
        models={models}
        onSortChange={(sort) => view.set({ ...view.state, sort })}
        onReset={() =>
          view.set({
            ...view.state,
            predicates: modelsViewCodec.defaultView.predicates,
            search: "",
          })
        }
        sort={view.state.sort}
        table={table}
      />
    </section>
  );
}

type ModelRow = DataTableRow<ModelSupport, ProfileSupport>;

type ModelsSort = DataTableView<ModelsColumn, ModelsField>["sort"];

type ModelsUi = DataTableUiDefinition<ModelSupport, ProfileSupport, ModelsColumn, ModelsField>;

/**
 * The grid itself: a header of vertical class names, then each shown model's band over its shown
 * profiles while it is open. The grid scrolls sideways inside its card, profile names staying put.
 */
function ModelsGrid({
  classes,
  expansion,
  models,
  onReset,
  onSortChange,
  sort,
  table,
}: {
  classes: readonly HardwareClassValue[];
  expansion: DataTableExpansion<ModelRow>;
  models: readonly ModelSupport[];
  onReset: () => void;
  onSortChange: (sort: ModelsSort) => void;
  sort: ModelsSort;
  table: DataTableResult<ModelRow, ModelsField>;
}) {
  // The name and score columns, a column per class, and a filler taking the spare width.
  const columnSpan = classes.length + 3;
  const profileCount = (rows: readonly { profiles: readonly unknown[] }[]) =>
    rows.reduce((total, { profiles }) => total + profiles.length, 0);
  const shownProfiles = table.rows.reduce((total, { children }) => total + children.length, 0);

  return (
    <div className="min-w-0 overflow-hidden rounded-xl border border-border bg-card">
      <Table aria-label="Coverage">
        <TableHeader>
          <TableRow className="hover:bg-transparent">
            <TableHead
              aria-sort={ariaSort(sort, "model")}
              className="sticky left-0 z-10 h-auto bg-card px-3 py-2 align-bottom text-xs text-muted-foreground"
            >
              <SortHeader
                column="model"
                label="Model · profile"
                nameSort
                onSort={onSortChange}
                sort={sort}
              />
            </TableHead>
            <TableHead
              aria-sort={ariaSort(sort, "intelligence")}
              className="h-auto px-3 py-2 align-bottom text-xs text-muted-foreground"
            >
              <SortHeader
                column="intelligence"
                label="Intelligence"
                onSort={onSortChange}
                sort={sort}
              />
            </TableHead>
            {classes.map(({ label, value }) => (
              <TableHead className="h-auto w-12 min-w-12 px-1 py-2 align-bottom" key={value}>
                <span className="mx-auto block rotate-180 text-xs font-medium whitespace-nowrap text-muted-foreground [writing-mode:vertical-rl]">
                  {label}
                </span>
              </TableHead>
            ))}
            {/* Takes the spare width, so the class columns sit next to the profile names. */}
            <TableHead aria-hidden="true" className="w-full" />
          </TableRow>
        </TableHeader>
        <TableBody>
          {table.rows.length ? (
            table.rows.flatMap((row) => {
              const open = expansion.rowOpen(row);
              const name = row.row.displayName;
              return [
                <TableRow
                  aria-label={name}
                  className={cn(
                    "group/band bg-muted/40 hover:bg-muted/60",
                    row.expandable && "cursor-pointer",
                  )}
                  key={row.row.modelId}
                  onClick={(event) => {
                    // The chevron toggles on its own.
                    if (!(event.target as Element).closest("button") && row.expandable) {
                      expansion.toggleRow(row);
                    }
                  }}
                >
                  <TableCell className="sticky left-0 z-10 bg-card p-0">
                    {/* Tinted inside the opaque cell, so the classes scrolling under it stay hidden. */}
                    <div className="flex h-full max-w-40 items-center whitespace-normal gap-2 bg-muted/40 px-3 py-1.5 group-hover/band:bg-muted/60 sm:max-w-none">
                      {row.expandable ? (
                        <ExpandButton
                          expanded={open}
                          label={`${open ? "Hide" : "Show"} profiles for ${name}`}
                          onToggle={() => expansion.toggleRow(row)}
                        />
                      ) : (
                        <span aria-hidden="true" className="w-control-xs shrink-0" />
                      )}
                      <span className="min-w-0 text-[13px] font-semibold sm:whitespace-nowrap">
                        {name}
                      </span>
                    </div>
                  </TableCell>
                  <TableCell className="px-3 py-1.5">
                    <IntelligenceValue score={row.row.intelligence} />
                  </TableCell>
                  <TableCell className="px-3 py-1.5" colSpan={columnSpan - 2}>
                    <SizedCount model={row.row} />
                  </TableCell>
                </TableRow>,
                ...(open
                  ? row.children.map((profile) => (
                      <TableRow
                        aria-label={`${name} · ${profile.profileName}`}
                        className="hover:bg-transparent"
                        key={profile.id}
                      >
                        <TableCell className="sticky left-0 z-10 bg-card px-3 py-1.5 text-[12.5px]">
                          <div className="max-w-40 pl-8 whitespace-normal sm:max-w-none sm:whitespace-nowrap">
                            {profile.profileName}
                          </div>
                        </TableCell>
                        <TableCell />
                        {classes.map((hardwareClass) => (
                          <TableCell
                            className="w-12 min-w-12 px-1 py-1.5 text-center"
                            key={hardwareClass.value}
                          >
                            <GridCell
                              cell={gridCell(profile, hardwareClass, classes)}
                              hardwareClass={hardwareClass}
                            />
                          </TableCell>
                        ))}
                        <TableCell aria-hidden="true" />
                      </TableRow>
                    ))
                  : []),
              ];
            })
          ) : (
            <TableRow className="hover:bg-transparent">
              <TableCell
                className="px-3 py-8 text-center text-[13px] text-muted-foreground"
                colSpan={columnSpan}
              >
                <div className="sticky left-3 w-fit">
                  No profiles match.{" "}
                  <Button onClick={onReset} size="xs" type="button" variant="link">
                    Reset filters
                  </Button>
                </div>
              </TableCell>
            </TableRow>
          )}
        </TableBody>
      </Table>
      <div className="border-t border-border px-3.5 py-2.5 text-xs text-muted-foreground">
        {`${table.shownCount} of ${formatCount(models.length, modelNoun.one, modelNoun.other)}`}
        {` · ${shownProfiles} of ${formatCount(
          profileCount(models),
          profileNoun.one,
          profileNoun.other,
        )}`}
      </div>
    </div>
  );
}

/**
 * What a grid cell shows for a profile on a class: the row declared on the class, or else the row
 * of the nearest wider class, which the profile runs on there too.
 */
interface ResolvedCell {
  /** The wider class the row is declared on, for a cell it covers. */
  from?: HardwareClassValue;
  /** Whether a list on the class or a wider one recommends the row. */
  recommended: boolean;
  row: SupportRow;
}

/** One cell: the profile's sizing on the class as a square, with the details in its tooltip. */
function GridCell({
  cell,
  hardwareClass,
}: {
  cell?: ResolvedCell;
  hardwareClass: HardwareClassValue;
}) {
  if (!cell) return null;

  const { from, recommended, row } = cell;
  const level = sizingLevelLabel(row.level);
  const places = [
    ...new Set(row.recommendedIn.map(({ position, useCase }) => `${useCase} #${position}`)),
  ];
  const label = [
    `${hardwareClass.label}: ${level}`,
    from && `from ${from.label}`,
    recommended && "recommended",
  ]
    .filter(Boolean)
    .join(", ");

  return (
    <SizingSquare
      label={label}
      level={row.level}
      muted={Boolean(from)}
      recommended={recommended}
      tooltip={
        <>
          <span className="font-semibold">
            {hardwareClass.label} · {level}
          </span>
          {from ? <span>From {from.label}</span> : null}
          {row.level === "not-sized" ? null : (
            <span>
              Sized on {row.establishedOnVersion ?? row.engineVersion}
              {row.sizingDate ? ` · ${row.sizingDate}` : ""}
            </span>
          )}
          {recommended ? <span>Recommended: {places.join(", ")}</span> : null}
        </>
      }
    />
  );
}

// A header cell's sort menu: the view's sort marks it when it sorts the grid.
function SortHeader({
  column,
  label,
  nameSort = false,
  onSort,
  sort,
}: {
  column: ModelsColumn;
  label: string;
  nameSort?: boolean;
  onSort: (sort: ModelsSort) => void;
  sort: ModelsSort;
}) {
  return (
    <ColumnMenu
      hideable={false}
      label={label}
      nameSort={nameSort}
      onHide={() => undefined}
      onSort={(direction) => onSort({ column, direction })}
      sort={sort.column === column ? sort.direction : undefined}
    />
  );
}

// How many of the cells a model's profiles declare have a sizing record, at any level.
function SizedCount({ model }: { model: ModelSupport }) {
  const rows = model.profiles.flatMap((profile) => profile.rows);
  const sized = rows.filter(({ level }) => level !== "not-sized").length;
  return (
    <span className="text-xs text-muted-foreground">
      <span className="font-semibold text-foreground">{sized}</span> of {rows.length} sized
    </span>
  );
}

// The cell of a profile on a class; absent when the profile runs nowhere in the class.
function gridCell(
  profile: ProfileSupport,
  hardwareClass: HardwareClassValue,
  classes: readonly HardwareClassValue[],
): ResolvedCell | undefined {
  const lineage = classLineage(hardwareClass, classes);
  for (const covering of lineage) {
    const row = profile.rows.find(({ hardwareClassId }) => hardwareClassId === covering.value);
    if (!row) continue;
    return {
      from: covering === hardwareClass ? undefined : covering,
      recommended: row.recommendedIn.some(({ hardwareClassId }) =>
        lineage.some(({ value }) => value === hardwareClassId),
      ),
      row,
    };
  }
  return undefined;
}

// The class, then each wider class it is nested in, nearest first.
function classLineage(
  hardwareClass: HardwareClassValue,
  classes: readonly HardwareClassValue[],
): HardwareClassValue[] {
  const lineage = [hardwareClass];
  for (let parentId = hardwareClass.parentId; parentId;) {
    const parent = classes.find(({ value }) => value === parentId);
    if (!parent || lineage.includes(parent)) break;
    lineage.push(parent);
    parentId = parent.parentId;
  }
  return lineage;
}

const modelNoun: DataTableNoun = { one: "model", other: "models" };

const profileNoun: DataTableNoun = { one: "profile", other: "profiles" };
