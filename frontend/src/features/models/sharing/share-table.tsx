import { type Timestamp, timestampMs } from "@bufbuild/protobuf/wkt";
import { ActivityIcon } from "lucide-react";

import type { DataTableUiDefinition } from "@/components/data-table/data-table";
import type { DataTableDefinition } from "@/components/data-table/data-table-model";
import { createDataTableViewCodec } from "@/components/data-table/data-table-view";
import { ResourceMarker } from "@/components/ui/resource-marker";
import { StatusBadge } from "@/components/ui/status-badge";
import { type ModelShareState, modelShareState, modelShareStatus } from "@/domain/model-shares";
import type { ModelShareView } from "@/gen/dotcore/access/v1/model_shares_pb";
import { formatRelativeTime } from "@/lib/format";

import { sharePanelId } from "./use-share-sidebar-host";

/** A column of the shares table, in display order. */
export type ShareColumnId = "lastUsed" | "model" | "requests" | "sharedWith" | "state";

/** A filter field of the shares table. */
export type ShareField = "state";

/** One model share as the table shows it. */
export interface ShareRow {
  lastUsedAt?: Timestamp;
  /** The shared route's current name, or the name it was shared as once the route is gone. */
  modelName: string;
  requests: number;
  shareId: string;
  sharedWith: string;
  state: ModelShareState;
}

/**
 * The model shares as a data table: one row per share, filtered on its state. By default, shares
 * waiting for the friend come first and revoked ones last, kept as history.
 */
export const shareTableDefinition: DataTableDefinition<
  ShareRow,
  ShareRow,
  ShareColumnId,
  ShareField
> = {
  columns: [
    {
      id: "sharedWith",
      key: "shared-with",
      label: "Shared with",
      pinned: true,
      sort: { kind: "name" },
    },
    {
      defaultVisible: true,
      id: "model",
      key: "model",
      label: "Model",
      sort: { kind: "text", value: (row) => row.modelName },
    },
    {
      defaultVisible: true,
      id: "state",
      key: "state",
      label: "State",
      sort: { kind: "value", value: (row) => stateOrder[row.state] },
    },
    {
      defaultVisible: true,
      id: "lastUsed",
      key: "last-used",
      label: "Last used",
      sort: { kind: "value", value: (row) => row.lastUsedAt && timestampMs(row.lastUsedAt) },
    },
    {
      defaultVisible: true,
      id: "requests",
      key: "requests",
      label: "Requests",
      sort: { kind: "value", value: (row) => row.requests },
    },
  ],
  defaultSort: { column: "state", direction: "asc" },
  fields: [
    {
      domain: {
        kind: "closed",
        values: (["waiting", "added", "revoked"] as const).map((state) => ({
          label: modelShareStatus(state).label,
          value: state,
        })),
      },
      id: "state",
      key: "state",
      label: "State",
      match: "any",
      values: (row) => [row.state],
    },
  ],
  rowId: (row) => row.shareId,
  rowName: (row) => row.sharedWith,
  searchText: (row) => [row.sharedWith, row.modelName],
};

/** The shares table view in the URL: `q`, `f`, `state`, `sort`, and `cols`. */
export const shareViewCodec = createDataTableViewCodec(shareTableDefinition);

/** The shares as a rendered data table. */
export const shareTableUi: DataTableUiDefinition<ShareRow, ShareRow, ShareColumnId, ShareField> = {
  codec: shareViewCodec,
  columns: {
    lastUsed: { cell: ({ row }) => lastUsed(row.lastUsedAt), showFrom: "46rem" },
    model: {
      cell: ({ row }) => <span className="text-sm">{row.modelName}</span>,
      showFrom: "34rem",
    },
    requests: {
      cell: ({ row }) => <span className="tabular-nums">{row.requests}</span>,
      showFrom: "56rem",
    },
    sharedWith: {
      cell: ({ row }) => (
        <div className="text-sm font-semibold">
          <ResourceMarker colorKey={row.shareId} />
          {row.sharedWith}
        </div>
      ),
    },
    state: { cell: ({ row }) => <StatusBadge status={modelShareStatus(row.state)} /> },
  },
  definition: shareTableDefinition,
  fields: { state: { icon: ActivityIcon } },
  label: "Model shares",
  noun: { one: "share", other: "shares" },
  panelId: sharePanelId,
};

/**
 * The table rows of the listed shares. `routeNames` gives each route's current name by identity; a
 * share whose route is gone keeps the name it was shared as.
 */
export function shareRows(
  views: readonly ModelShareView[],
  routeNames: ReadonlyMap<string, string>,
): ShareRow[] {
  return views.flatMap((view) => {
    const share = view.share;
    if (!share) return [];

    return [
      {
        lastUsedAt: view.usage?.lastUsedAt,
        modelName: routeNames.get(share.inferenceRouteId) ?? share.sharedName,
        requests: Number(view.usage?.requestCount ?? 0n),
        shareId: share.modelShareId,
        sharedWith: share.sharedWith,
        state: modelShareState(share),
      },
    ];
  });
}

const stateOrder: Record<ModelShareState, number> = { added: 1, revoked: 2, waiting: 0 };

function lastUsed(value: Timestamp | undefined) {
  if (!value) return <span className="text-muted-foreground">—</span>;

  const { text, title } = formatRelativeTime(value);
  return <span title={title}>{text}</span>;
}
