import { useId } from "react";

import type {
  DataTableResult,
  DataTableRow,
  FacetValue,
} from "@/components/data-table/data-table-model";
import type { DataTablePredicate, DataTableView } from "@/components/data-table/data-table-view";
import { Button } from "@/components/ui/button";
import { cn } from "@/lib/utils";

import type { DataTableNoun, DataTableUiDefinition } from "./data-table";

export interface DataTableFacetRailProps<
  Row,
  Unit,
  C extends string,
  F extends string,
  T extends DataTableResult<DataTableRow<Row, unknown>, F>,
> {
  className?: string;
  facets: T["facets"];
  /** What a facet count counts, such as the table's rows or its children. */
  noun: DataTableNoun;
  onViewChange: (view: DataTableView<C, F>) => void;
  ui: DataTableUiDefinition<Row, Unit, C, F, T>;
  view: DataTableView<C, F>;
}

/**
 * The filters of a data table as a rail of facets: each field lists every value with a checkbox and
 * its count, and selects into the same predicates its toolbar chips edit. Clearing a field drops
 * its predicate, so the chips and the URL hold only fields with values.
 */
export function DataTableFacetRail<
  Row,
  Unit,
  C extends string,
  F extends string,
  T extends DataTableResult<DataTableRow<Row, unknown>, F>,
>({
  className,
  facets,
  noun,
  onViewChange,
  ui,
  view,
}: DataTableFacetRailProps<Row, Unit, C, F, T>) {
  const selected = (field: F) =>
    view.predicates.find((predicate) => predicate.field === field)?.values ?? [];
  const filtered = view.predicates.some(({ values }) => values.length > 0);

  const setValues = (field: F, values: string[]) => {
    const others = view.predicates.filter((predicate) => predicate.field !== field);
    const at = view.predicates.findIndex((predicate) => predicate.field === field);
    const next: DataTablePredicate<F>[] = values.length
      ? at < 0
        ? [...others, { field, values }]
        : view.predicates.map((predicate) =>
            predicate.field === field ? { field, values } : predicate,
          )
      : others;
    onViewChange({ ...view, predicates: next });
  };

  return (
    // Filter controls are panel navigation targets, so changing the view keeps an open panel.
    <aside
      aria-label="Filters"
      className={cn("rounded-xl border border-border bg-card py-1.5", className)}
      data-panel-navigation=""
    >
      <div className="flex min-h-control-sm items-center justify-between px-3 text-xs text-muted-foreground">
        <span>Filters</span>
        {filtered ? (
          <Button
            onClick={() =>
              onViewChange({
                ...view,
                predicates: view.predicates.filter(({ values }) => values.length === 0),
              })
            }
            size="xs"
            type="button"
            variant="link"
          >
            Clear all
          </Button>
        ) : null}
      </div>
      {ui.definition.fields.map(({ id: field, label }) => {
        const values = selected(field);
        return (
          <FacetGroup
            facets={facets[field]}
            key={field}
            label={label}
            noun={noun}
            onValuesChange={(next) => setValues(field, next)}
            values={values}
          />
        );
      })}
    </aside>
  );
}

function FacetGroup({
  facets,
  label,
  noun,
  onValuesChange,
  values,
}: {
  facets: readonly FacetValue[];
  label: string;
  noun: DataTableNoun;
  onValuesChange: (values: string[]) => void;
  values: readonly string[];
}) {
  const headingId = useId();

  return (
    <div aria-labelledby={headingId} className="border-t border-border px-1.5 py-2" role="group">
      <div className="flex min-h-control-xs items-center justify-between px-1.5">
        <h3 className="text-xs font-semibold" id={headingId}>
          {label}
        </h3>
        {values.length ? (
          <Button
            aria-label={`Clear ${label}`}
            onClick={() => onValuesChange([])}
            size="xs"
            type="button"
            variant="link"
          >
            Clear
          </Button>
        ) : null}
      </div>
      {facets.map((facet) => {
        const checked = values.includes(facet.value);
        return (
          <label
            className={cn(
              "flex min-h-menu-row-sm cursor-pointer items-center gap-2 rounded-md px-1.5 text-[13px] hover:bg-muted has-focus-visible:ring-2 has-focus-visible:ring-ring",
              facet.count === 0 && !checked && "text-muted-foreground",
            )}
            key={facet.value}
          >
            <input
              checked={checked}
              className="size-3.5 shrink-0 accent-primary outline-none"
              onChange={(event) =>
                onValuesChange(
                  event.target.checked
                    ? [...values, facet.value]
                    : values.filter((value) => value !== facet.value),
                )
              }
              type="checkbox"
            />
            <span className="min-w-0 flex-1 truncate">{facet.label}</span>
            <span
              aria-label={`${facet.count} ${facet.count === 1 ? noun.one : noun.other}`}
              className="font-mono text-[11.5px] text-muted-foreground"
            >
              {facet.count}
            </span>
          </label>
        );
      })}
    </div>
  );
}
