import { type Timestamp, timestampDate, timestampMs } from "@bufbuild/protobuf/wkt";
import { Ban } from "lucide-react";
import { type ReactNode, useEffect, useRef, useState } from "react";

import { ActionsMenu } from "@/components/inspector-actions/inspector-actions";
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
import { createPollTimer } from "@/lib/poll-timer";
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
  const now = useExpiryClock(keys);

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
          <ApiKeyRow key={key.apiKeyId} item={key} now={now} onRevoke={onRevoke} />
        ))}
      </TableBody>
    </Table>
  );
}

function ApiKeyRow({
  item,
  now,
  onRevoke,
}: {
  item: ApiKey;
  now: number;
  onRevoke: (key: ApiKey, opener: HTMLButtonElement) => void;
}) {
  const state = keyState(item, now);
  const opener = useRef<HTMLButtonElement>(null);

  return (
    <TableRow
      className="@max-[42rem]:grid @max-[42rem]:grid-cols-[repeat(2,minmax(0,1fr))_minmax(4.75rem,1fr)_auto] @max-[42rem]:items-center @max-[42rem]:gap-2 @max-[42rem]:p-3 @max-[20rem]:gap-x-1.5 @max-[20rem]:px-2 motion-reduce:transition-none"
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
        className="px-3 text-right @max-[42rem]:col-start-4 @max-[42rem]:row-start-1 @max-[42rem]:w-control-sm @max-[42rem]:p-0"
        role="cell"
      >
        {!item.revokedAt ? (
          <ActionsMenu
            actions={[
              {
                destructive: true,
                focusRef: opener,
                icon: Ban,
                label: "Revoke",
                onSelect: () => {
                  if (opener.current) onRevoke(item, opener.current);
                },
              },
            ]}
            label={`Actions for ${item.name}`}
            row
          />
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

/** Updates every badge together at the next expiry or when the tab becomes visible. */
function useExpiryClock(keys: readonly ApiKey[]) {
  const [now, setNow] = useState(Date.now);

  useEffect(() => {
    const timer = createPollTimer(refresh, { onVisible: refresh });

    function refresh() {
      const current = Date.now();
      setNow(current);

      let next = Infinity;
      for (const key of keys) {
        if (!key.expiresAt || key.revokedAt) continue;
        const expiry = timestampMs(key.expiresAt);
        if (expiry > current) next = Math.min(next, expiry);
      }

      // Browser timeouts accept only signed 32-bit delays, even for distant expiries.
      if (next !== Infinity) timer.arm(Math.min(next - current, 2_147_483_647));
    }

    refresh();
    return timer.dispose;
  }, [keys]);

  return now;
}

function keyState(item: ApiKey, now: number) {
  if (item.revokedAt) return "revoked";
  if (item.expiresAt && timestampMs(item.expiresAt) <= now) return "expired";
  return "active";
}

const dateFormat = new Intl.DateTimeFormat(undefined, { dateStyle: "medium" });
const status = {
  active: { label: "Active", tone: "success" },
  expired: { label: "Expired", tone: "warning" },
  revoked: { label: "Revoked", tone: "neutral" },
} satisfies Record<string, StatusProjection>;
