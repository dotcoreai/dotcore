import { type Timestamp, timestampDate, timestampMs } from "@bufbuild/protobuf/wkt";
import type { ReactNode } from "react";

import { Button } from "@/components/ui/button";
import { StatusBadge } from "@/components/ui/status-badge";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import type { ApiKey } from "@/gen/dotcore/access/v1/api_keys_pb";
import { formatRelativeTime } from "@/lib/format";
import type { StatusProjection } from "@/lib/status-projection";
import { cn } from "@/lib/utils";

/** A metadata-only list that keeps each key's dates and action available on narrow screens. */
export function ApiKeysTable({
  keys,
  onRevoke,
}: {
  keys: readonly ApiKey[];
  onRevoke: (key: ApiKey, opener: HTMLButtonElement) => void;
}) {
  return (
    <Table
      aria-labelledby="api-keys-heading"
      className="@max-[42rem]:block"
      container={{ className: "@container rounded-lg border bg-card" }}
      role="table"
    >
      <TableHeader className="@max-[42rem]:sr-only" role="rowgroup">
        <TableRow className="hover:bg-transparent" role="row">
          {["Name", "Status", "Created", "Last used", "Expires"].map((heading) => (
            <TableHead className="px-3" key={heading} role="columnheader" scope="col">
              {heading}
            </TableHead>
          ))}
          <TableHead className="px-3" role="columnheader" scope="col">
            <span className="sr-only">Actions</span>
          </TableHead>
        </TableRow>
      </TableHeader>
      <TableBody className="@max-[42rem]:block" role="rowgroup">
        {keys.map((key) => (
          <ApiKeyRow key={key.apiKeyId} item={key} onRevoke={onRevoke} />
        ))}
      </TableBody>
    </Table>
  );
}

function ApiKeyRow({
  item,
  onRevoke,
}: {
  item: ApiKey;
  onRevoke: (key: ApiKey, opener: HTMLButtonElement) => void;
}) {
  const state = keyState(item);

  return (
    <TableRow
      className="@max-[42rem]:grid @max-[42rem]:grid-cols-[repeat(2,minmax(0,1fr))_minmax(4.75rem,1fr)_5rem] @max-[42rem]:items-center @max-[42rem]:gap-2 @max-[42rem]:p-3 @max-[20rem]:gap-x-1.5 @max-[20rem]:px-2 motion-reduce:transition-none"
      role="row"
    >
      <TableHead
        className="h-auto px-3 py-2 font-semibold wrap-anywhere whitespace-normal @max-[42rem]:col-span-2 @max-[42rem]:col-start-1 @max-[42rem]:row-start-1 @max-[42rem]:p-0"
        role="rowheader"
        scope="row"
      >
        {item.name}
      </TableHead>
      <TableCell
        className="px-3 @max-[42rem]:col-start-3 @max-[42rem]:row-start-1 @max-[42rem]:p-0"
        role="cell"
      >
        <StatusBadge status={status[state]} />
      </TableCell>
      <DateCell label="Created">{formatDate(item.createdAt, "—")}</DateCell>
      <DateCell label="Last used">{formatLastUsed(item.lastUsedAt)}</DateCell>
      <DateCell label="Expires" span>
        {formatDate(item.expiresAt, "No expiry")}
      </DateCell>
      <TableCell
        className="px-3 text-right @max-[42rem]:col-start-4 @max-[42rem]:row-start-1 @max-[42rem]:p-0"
        role="cell"
      >
        {state === "active" ? (
          <Button
            className="text-destructive hover:bg-destructive/10 hover:text-destructive @max-[42rem]:px-2 motion-reduce:transition-none"
            aria-label={`Revoke ${item.name}`}
            onClick={(event) => onRevoke(item, event.currentTarget)}
            size="sm"
            type="button"
            variant="ghost"
          >
            Revoke…
          </Button>
        ) : null}
      </TableCell>
    </TableRow>
  );
}

function DateCell({
  children,
  label,
  span = false,
}: {
  children: ReactNode;
  label: string;
  span?: boolean;
}) {
  return (
    <TableCell
      className={cn(
        "px-3 text-muted-foreground @max-[42rem]:row-start-2 @max-[42rem]:self-start @max-[42rem]:p-0 @max-[42rem]:text-xs @max-[42rem]:wrap-anywhere @max-[42rem]:whitespace-normal",
        span && "@max-[42rem]:col-span-2",
      )}
      role="cell"
    >
      <span aria-hidden="true" className="hidden text-xs @max-[42rem]:block">
        {label}
      </span>
      {children}
    </TableCell>
  );
}

function formatLastUsed(value: Timestamp | undefined) {
  if (!value) return "Never";
  const { text, title } = formatRelativeTime(value);
  return (
    <time dateTime={timestampDate(value).toISOString()} title={title}>
      {text}
    </time>
  );
}

function formatDate(value: Timestamp | undefined, fallback: string) {
  if (!value) return fallback;
  const date = timestampDate(value);
  return <time dateTime={date.toISOString()}>{dateFormat.format(date)}</time>;
}

function keyState(item: ApiKey) {
  if (item.revokedAt) return "revoked";
  if (item.expiresAt && timestampMs(item.expiresAt) <= Date.now()) return "expired";
  return "active";
}

const dateFormat = new Intl.DateTimeFormat(undefined, { dateStyle: "medium" });
const status = {
  active: { label: "Active", tone: "success" },
  expired: { label: "Expired", tone: "warning" },
  revoked: { label: "Revoked", tone: "neutral" },
} satisfies Record<string, StatusProjection>;
