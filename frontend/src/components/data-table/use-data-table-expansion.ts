import { useState } from "react";

import type { DataTableRow } from "@/components/data-table/data-table-model";

/**
 * Which groups and rows of a data table show open, and the controls that open and close them. The
 * table draws from it, and a toolbar can offer opening or closing everything at once.
 */
export interface DataTableExpansion<R> {
  /** Whether every group and every row with children is open. */
  allOpen: boolean;
  groupOpen: (groupId: string) => boolean;
  /** The shown rows by group, in the order each group's first row shows; one section without groups. */
  sections: readonly { id?: string; rows: readonly R[] }[];
  rowOpen: (row: R) => boolean;
  setAllOpen: (open: boolean) => void;
  toggleGroup: (groupId: string) => void;
  toggleRow: (row: R) => void;
}

/**
 * Tracks what the user opened or closed over the table's own defaults: groups start open, and rows
 * with children start open when `defaultExpanded` says so. Opening or closing everything replaces
 * every earlier choice.
 */
export function useDataTableExpansion<R extends DataTableRow<unknown, unknown>>({
  defaultExpanded = false,
  groupId,
  rowId,
  rows,
}: {
  defaultExpanded?: boolean | ((row: R) => boolean);
  /** The group of a row; rows aren't grouped without it. */
  groupId?: (row: R) => string;
  rowId: (row: R) => string;
  rows: readonly R[];
}): DataTableExpansion<R> {
  const [choices, setChoices] = useState<Choices>(noChoices);

  const sections: DataTableExpansion<R>["sections"] = groupId
    ? groupRows(rows, groupId)
    : [{ rows }];
  const groupOpen = (id: string) => choices.groups.get(id) ?? choices.all ?? true;
  const rowOpen = (row: R) =>
    row.expandable &&
    (choices.rows.get(rowId(row)) ??
      choices.all ??
      (typeof defaultExpanded === "function" ? defaultExpanded(row) : defaultExpanded));

  return {
    allOpen:
      sections.every(({ id }) => id === undefined || groupOpen(id)) &&
      rows.every((row) => !row.expandable || rowOpen(row)),
    groupOpen,
    rowOpen,
    sections,
    setAllOpen: (open) => setChoices({ all: open, groups: new Map(), rows: new Map() }),
    toggleGroup: (id) =>
      setChoices((current) => ({
        ...current,
        groups: new Map(current.groups).set(id, !groupOpen(id)),
      })),
    toggleRow: (row) =>
      setChoices((current) => ({
        ...current,
        rows: new Map(current.rows).set(rowId(row), !rowOpen(row)),
      })),
  };
}

// What the user opened or closed: everything at once, then groups and rows one by one.
interface Choices {
  all?: boolean;
  groups: ReadonlyMap<string, boolean>;
  rows: ReadonlyMap<string, boolean>;
}

function noChoices(): Choices {
  return { groups: new Map(), rows: new Map() };
}

function groupRows<R>(
  rows: readonly R[],
  groupId: (row: R) => string,
): { id: string; rows: R[] }[] {
  const groups = new Map<string, R[]>();
  for (const row of rows) {
    const id = groupId(row);
    groups.set(id, [...(groups.get(id) ?? []), row]);
  }
  return [...groups].map(([id, grouped]) => ({ id, rows: grouped }));
}
