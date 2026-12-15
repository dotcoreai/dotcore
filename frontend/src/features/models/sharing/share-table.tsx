import type { Timestamp } from "@bufbuild/protobuf/wkt";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import type { ModelShareView } from "@/gen/dotcore/access/v1/model_shares_pb";
import { formatCount, formatRelativeTime } from "@/lib/format";
import { cn } from "@/lib/utils";

/**
 * The model shares as a table, newest first. Narrow screens fold the model, last use and request
 * count under who the share is for, and keep the revoke action on the row.
 */
export function ShareTable({
  onRevoke,
  routeNames,
  shares,
}: {
  onRevoke: (view: ModelShareView, opener: HTMLElement) => void;
  /** The current name of each route by identity; a share falls back to the name it was shared as. */
  routeNames: ReadonlyMap<string, string>;
  shares: readonly ModelShareView[];
}) {
  return (
    <Table aria-label="Model shares">
      <TableHeader>
        <TableRow className="hover:bg-transparent">
          <TableHead>Shared with</TableHead>
          <TableHead className="max-md:hidden">Model</TableHead>
          <TableHead className="max-lg:hidden">First used</TableHead>
          <TableHead className="max-md:hidden">Last used</TableHead>
          <TableHead className="max-md:hidden">Requests</TableHead>
          <TableHead>
            <span className="sr-only">Actions</span>
          </TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {shares.map((view) => (
          <ShareRow
            key={view.share?.modelShareId}
            modelName={
              routeNames.get(view.share?.inferenceRouteId ?? "") ?? view.share?.sharedName ?? ""
            }
            onRevoke={onRevoke}
            view={view}
          />
        ))}
      </TableBody>
    </Table>
  );
}

function ShareRow({
  modelName,
  onRevoke,
  view,
}: {
  modelName: string;
  onRevoke: (view: ModelShareView, opener: HTMLElement) => void;
  view: ModelShareView;
}) {
  const share = view.share;
  if (!share) return null;

  const active = !share.revokedAt;
  const requests = Number(view.usage?.requestCount ?? 0n);

  return (
    <TableRow className={cn(!active && "text-muted-foreground")}>
      <TableCell className="max-w-0 min-w-40 whitespace-normal">
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
          <span className={cn("text-sm font-semibold", active && "text-foreground")}>
            {share.sharedWith}
          </span>
          {active ? null : <Badge variant="outline">Revoked</Badge>}
        </div>
        {/* Below md the other columns fold into one line under the name. */}
        <p className="mt-0.5 text-xs md:hidden">
          {[modelName, requestsText(requests), lastUsedText(view.usage?.lastUsedAt)].join(" · ")}
        </p>
      </TableCell>
      <TableCell className="max-md:hidden">{modelName}</TableCell>
      <TableCell className="max-lg:hidden">
        <TimeText empty="Never" value={share.firstUsedAt} />
      </TableCell>
      <TableCell className="max-md:hidden">
        <TimeText empty="Not since start" value={view.usage?.lastUsedAt} />
      </TableCell>
      <TableCell className="tabular-nums max-md:hidden">{requests}</TableCell>
      <TableCell className="text-right">
        {active ? (
          <Button
            aria-label={`Revoke share for ${share.sharedWith}`}
            onClick={(event) => onRevoke(view, event.currentTarget)}
            size="sm"
            type="button"
            variant="outline"
          >
            Revoke
          </Button>
        ) : null}
      </TableCell>
    </TableRow>
  );
}

function TimeText({ empty, value }: { empty: string; value?: Timestamp }) {
  if (!value) return <span className="text-muted-foreground">{empty}</span>;

  const { text, title } = formatRelativeTime(value);
  return <span title={title}>{text}</span>;
}

function requestsText(requests: number): string {
  return formatCount(requests, "request");
}

function lastUsedText(lastUsedAt: Timestamp | undefined): string {
  return lastUsedAt ? `used ${formatRelativeTime(lastUsedAt).text}` : "not used yet";
}
