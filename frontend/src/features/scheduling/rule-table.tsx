import { Shapes } from "lucide-react";

import type { DataTableUiDefinition } from "@/components/data-table/data-table";
import type { DataTableDefinition } from "@/components/data-table/data-table-model";
import { createDataTableViewCodec } from "@/components/data-table/data-table-view";
import { ResourceMarker } from "@/components/ui/resource-marker";
import { ruleBehaviorLabels, ruleKindLabel } from "@/domain/scheduling-rules";
import type { SchedulingRuleView } from "@/gen/dotcore/scheduling/v1/rules_pb";

import { rulePanelId } from "./use-rule-sidebar-host";

/** A column of the rules table, in display order. */
export type RuleColumnId = "rule" | "kind" | "models" | "behavior";

/** A filter field of the rules table. */
export type RuleField = "kind";

/** One scheduling rule as the table shows it. */
export interface RuleRow {
  behavior: string[];
  kind: string;
  /** The names of the models the rule targets, or their IDs when the console can't name them. */
  modelNames: string[];
  name: string;
  ruleId: string;
}

/** The rules as a data table: one row per rule, filtered on its kind. */
export const ruleTableDefinition: DataTableDefinition<RuleRow, RuleRow, RuleColumnId, RuleField> = {
  columns: [
    { id: "rule", key: "rule", label: "Rule", pinned: true, sort: { kind: "name" } },
    {
      defaultVisible: true,
      id: "kind",
      key: "kind",
      label: "Kind",
      sort: { kind: "text", value: (row) => row.kind },
    },
    { defaultVisible: true, id: "models", key: "models", label: "Models" },
    { defaultVisible: true, id: "behavior", key: "behavior", label: "Behavior" },
  ],
  defaultSort: { column: "rule", direction: "asc" },
  fields: [
    {
      domain: { kind: "open" },
      id: "kind",
      key: "kind",
      label: "Kind",
      match: "any",
      values: (row) => [row.kind],
    },
  ],
  rowId: (row) => row.ruleId,
  rowName: (row) => row.name,
  searchText: (row) => [row.name, row.ruleId, ...row.modelNames],
};

/** The rules table view in the URL: `q`, `f`, `kind`, `sort`, and `cols`. */
export const ruleViewCodec = createDataTableViewCodec(ruleTableDefinition);

/** The rules as a rendered data table. */
export const ruleTableUi: DataTableUiDefinition<RuleRow, RuleRow, RuleColumnId, RuleField> = {
  codec: ruleViewCodec,
  columns: {
    behavior: { cell: ({ row }) => lines(row.behavior) },
    kind: { cell: ({ row }) => <span className="text-sm">{row.kind}</span>, showFrom: "46rem" },
    models: {
      cell: ({ row }) =>
        row.modelNames.length ? (
          lines(row.modelNames)
        ) : (
          <span className="text-muted-foreground">—</span>
        ),
      showFrom: "34rem",
    },
    rule: {
      cell: ({ row }) => (
        <div className="text-sm font-semibold">
          <ResourceMarker colorKey={row.ruleId} />
          {row.name}
        </div>
      ),
    },
  },
  definition: ruleTableDefinition,
  fields: { kind: { icon: Shapes } },
  label: "Scheduling rules",
  noun: { one: "rule", other: "rules" },
  panelId: rulePanelId,
};

/** The table rows of the listed rules; `deploymentName` names a model deployment by its ID. */
export function ruleRows(
  views: readonly SchedulingRuleView[],
  deploymentName: (id: string) => string | undefined,
): RuleRow[] {
  return views.flatMap((view) => {
    const rule = view.rule;
    if (!rule) return [];

    return [
      {
        behavior: ruleBehaviorLabels(rule),
        kind: ruleKindLabel(rule),
        modelNames: rule.modelDeploymentIds.map((id) => deploymentName(id) ?? id),
        name: rule.displayName,
        ruleId: rule.schedulingRuleId,
      },
    ];
  });
}

function lines(texts: readonly string[]) {
  return (
    <span className="flex flex-col text-[12.5px]">
      {texts.map((text) => (
        <span key={text}>{text}</span>
      ))}
    </span>
  );
}
