import { X } from "lucide-react";
import { type ReactNode, type RefObject, useRef } from "react";

import {
  formatChartValue,
  formatChartValueParts,
} from "@/components/metrics/time-series-chart/chart-data";
import { Button } from "@/components/ui/button";
import { FieldMessageTag } from "@/components/ui/field-message";
import { Notice } from "@/components/ui/notice";
import { PageSectionHeading } from "@/components/ui/page-header";
import { Status } from "@/components/ui/status";
import { StatusBadge } from "@/components/ui/status-badge";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import type { RecentInferenceRequest } from "@/gen/dotcore/metrics/v1/inference_request_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { cn } from "@/lib/utils";

import { ReadingsStoppedTag } from "../card-panel";
import { durationMs, timestampMs } from "../metric-grid";
import {
  isFinished,
  type RecentRequestsScope,
  recentRequestStatus,
  rowElapsedMs,
  rowKey,
} from "./recent-requests";
import type { RecentRequestsRead } from "./use-recent-requests";

/** A chart interval whose finished rows the table lists, from its start up to its end. */
export interface FinishedInterval {
  endMs: number;
  startMs: number;
}

/**
 * The scope's requests, or a deployment's attempts, in one list: those in flight and the latest
 * finished ones, newest start first, so a row keeps its place when it finishes. With an interval,
 * only the rows that finished in it. In-flight elapsed time counts from admission, and fields
 * that an in-flight row can report but has not reported yet read as pending.
 */
export function RecentRequestsTable({
  counterpart,
  interval,
  onClearInterval,
  read,
  scope,
  serverNowMs,
}: {
  /**
   * The other side of a row: its deployment on a route, its route on a deployment; absent before
   * a route row's first dispatch.
   */
  counterpart: (row: RecentInferenceRequest) => ReactNode | undefined;
  interval: FinishedInterval | undefined;
  onClearInterval: () => void;
  read: RecentRequestsRead;
  scope: RecentRequestsScope;
  serverNowMs: number;
}) {
  const words = scopeWords[scope.kind];
  const { requests } = read;
  const loading = useDelayedLoading(requests === undefined && read.connection !== "unavailable");
  const lostUpdates = requests?.coverage?.lostUpdates ?? 0n;
  // Rows kept from before the watch dropped stop updating until it reopens.
  const stale = requests !== undefined && read.connection !== "live";
  const headingId = `recent-${words.plural}-heading`;
  const listRef = useRef<HTMLDivElement>(null);

  // The button goes away with the interval, so focus moves to the list it widened.
  const showEveryRow = () => {
    onClearInterval();
    listRef.current?.focus();
  };

  return (
    <section aria-labelledby={headingId} className="flex flex-col gap-3">
      <div className="flex min-h-control-sm flex-wrap items-center justify-between gap-x-3 gap-y-2">
        <div className="@container/field flex min-w-0 items-center gap-2">
          <PageSectionHeading id={headingId}>{words.title}</PageSectionHeading>
          {lostUpdates > 0n ? (
            <FieldMessageTag
              message={{
                tag: "Incomplete",
                text: `Some updates were lost, so ${words.plural} may be missing or out of date.`,
                tone: "warning",
              }}
            />
          ) : null}
          {stale ? <ReadingsStoppedTag subject={words.singularTitle} /> : null}
        </div>
        {interval ? (
          <Button
            aria-description={`Finished ${formatDateTime(interval.startMs)}–${formatDateTime(interval.endMs)}`}
            aria-label={`Show every ${words.singular} again`}
            onClick={showEveryRow}
            size="sm"
            type="button"
            variant="outline"
          >
            Finished {formatInterval(interval)}
            <X aria-hidden="true" data-icon="inline-end" />
          </Button>
        ) : null}
      </div>
      {requests ? (
        <RowsTable
          counterpart={counterpart}
          interval={interval}
          listRef={listRef}
          requests={requests}
          scope={scope}
          serverNowMs={serverNowMs}
        />
      ) : (
        <div className="flex min-h-48 items-center justify-center rounded-lg border bg-card p-6">
          {read.connection === "unavailable" ? (
            <Notice tone="destructive">{words.title} could not be read.</Notice>
          ) : loading ? (
            <Status>Loading {words.plural}…</Status>
          ) : null}
        </div>
      )}
    </section>
  );
}

/** The row list in its scrolling panel, with the reason when no row is listed. */
function RowsTable({
  counterpart,
  interval,
  listRef,
  requests,
  scope,
  serverNowMs,
}: {
  counterpart: (row: RecentInferenceRequest) => ReactNode | undefined;
  interval: FinishedInterval | undefined;
  listRef: RefObject<HTMLDivElement | null>;
  requests: NonNullable<RecentRequestsRead["requests"]>;
  scope: RecentRequestsScope;
  serverNowMs: number;
}) {
  const words = scopeWords[scope.kind];
  const rows = interval ? requests.rows.filter((row) => finishedIn(row, interval)) : requests.rows;

  return (
    <div className="overflow-hidden rounded-lg border bg-card">
      <Table
        aria-label={words.title}
        className="text-[12.5px]"
        container={{
          "aria-label": `${words.title} list`,
          className: "max-h-[min(31rem,60dvh)] min-h-48 overflow-y-auto",
          ref: listRef,
          role: "region",
          // Keyboard users scroll the list itself, so the region takes focus.
          tabIndex: 0,
        }}
      >
        <TableHeader className="sticky top-0 z-10 bg-card">
          <TableRow className="hover:bg-transparent">
            <Head>Started</Head>
            <Head>State</Head>
            <Head>{scope.kind === "route" ? "Deployment" : "Route"}</Head>
            <Head numeric>Elapsed</Head>
            <Head numeric unit="in / cache / out">
              Tokens
            </Head>
            <Head numeric>First token</Head>
            <Head numeric unit="tokens/s">
              Prompt
            </Head>
            <Head numeric unit="tokens/s">
              Generation
            </Head>
          </TableRow>
        </TableHeader>
        <TableBody>
          {rows.length ? (
            rows.map((row) => (
              <RequestRow
                counterpart={counterpart(row)}
                key={rowKey(row)}
                row={row}
                scope={scope}
                serverNowMs={serverNowMs}
              />
            ))
          ) : (
            <TableRow className="hover:bg-transparent">
              <TableCell
                className="py-5 text-center whitespace-normal text-muted-foreground"
                colSpan={8}
              >
                {emptyText(words, interval, requests)}
              </TableCell>
            </TableRow>
          )}
        </TableBody>
      </Table>
    </div>
  );
}

/** A column heading, with its unit below in smaller type when it has one. */
function Head({
  children,
  numeric = false,
  unit,
}: {
  children: ReactNode;
  numeric?: boolean;
  unit?: string;
}) {
  return (
    <TableHead
      className={cn(
        "h-auto px-2 py-2 align-bottom text-xs text-muted-foreground first:pl-3 last:pr-3",
        numeric && "text-right",
      )}
    >
      {children}
      {unit ? <span className="block text-[11px] font-normal">{unit}</span> : null}
    </TableHead>
  );
}

/** One request or attempt; a field it has yet to report reads as pending while it is in flight. */
function RequestRow({
  counterpart,
  row,
  scope,
  serverNowMs,
}: {
  counterpart: ReactNode | undefined;
  row: RecentInferenceRequest;
  scope: RecentRequestsScope;
  serverNowMs: number;
}) {
  const inFlight = !isFinished(row);
  // Non-streamed responses never report a first token or speeds.
  const streamed = (value: number | undefined) => (row.streaming ? value : undefined);
  const notes = rowNotes(row, scope);
  const firstTokenMs = row.firstTokenLatency ? durationMs(row.firstTokenLatency) : undefined;
  const cell = "px-2 py-1.5 first:pl-3 last:pr-3";
  const numeric = cn(cell, "text-right tabular-nums");

  return (
    <TableRow>
      <TableCell
        aria-label={formatDateTime(timestampMs(row.startedAt))}
        className={cn(cell, "text-muted-foreground tabular-nums")}
      >
        <time
          dateTime={new Date(timestampMs(row.startedAt)).toISOString()}
          title={formatDateTime(timestampMs(row.startedAt))}
        >
          {formatClock(timestampMs(row.startedAt))}
        </time>
      </TableCell>
      <TableCell className={cell}>
        <StatusBadge status={recentRequestStatus(row.state)} />
      </TableCell>
      <TableCell className={cn(cell, "max-w-72 min-w-28")}>
        <span className="block truncate">
          {counterpart ?? <Measured pending={inFlight} value={undefined} />}
        </span>
        {notes ? <span className="block text-[11px] text-muted-foreground">{notes}</span> : null}
      </TableCell>
      <TableCell className={numeric}>
        <Measured pending={inFlight} value={formatDuration(rowElapsedMs(row, serverNowMs))} />
      </TableCell>
      <TableCell className={numeric}>
        <Measured pending={inFlight} value={formatTokens(row.inputTokens)} />
        <Separator />
        <Measured pending={inFlight} value={formatTokens(row.cachedInputTokens)} />
        <Separator />
        <Measured pending={inFlight} value={formatTokens(row.outputTokens)} />
      </TableCell>
      <TableCell className={numeric}>
        <Measured
          pending={inFlight && row.streaming}
          value={formatDuration(streamed(firstTokenMs))}
        />
      </TableCell>
      <TableCell className={numeric}>
        <Measured
          pending={inFlight && row.streaming}
          value={formatRate(streamed(row.promptTokensPerSecond))}
        />
      </TableCell>
      <TableCell className={numeric}>
        <Measured
          pending={inFlight && row.streaming}
          value={formatRate(streamed(row.generationTokensPerSecond))}
        />
      </TableCell>
    </TableRow>
  );
}

/**
 * A measured value, or its absence: pending while the row may still report it, else not measured.
 * Each reads aloud as its word, while the view shows a muted mark.
 */
function Measured({ pending, value }: { pending: boolean; value: string | undefined }) {
  if (value !== undefined) return value;

  return (
    <span className="text-muted-foreground" title={pending ? "Pending" : "Not measured"}>
      <span aria-hidden="true">{pending ? "…" : "—"}</span>
      <span className="sr-only">{pending ? "Pending" : "Not measured"}</span>
    </span>
  );
}

function Separator() {
  return <span className="px-1 text-muted-foreground">/</span>;
}

/** The words a scope's rows go by: requests on a route, attempts on a deployment. */
const scopeWords = {
  deployment: {
    plural: "attempts",
    singular: "attempt",
    singularTitle: "Attempt",
    title: "Attempts",
  },
  route: { plural: "requests", singular: "request", singularTitle: "Request", title: "Requests" },
} as const;

/** The latest finished rows the site manager keeps per scope. */
const keptFinishedRows = 100;

/** What a route row adds below its deployment: its retries and its wait for a member. */
function rowNotes(row: RecentInferenceRequest, scope: RecentRequestsScope): string | undefined {
  if (scope.kind !== "route") return undefined;

  const notes = [
    row.attemptCount > 1 ? `${row.attemptCount} attempts` : "",
    row.waited && durationMs(row.waited) > 0
      ? `Waited ${formatChartValue("seconds", durationMs(row.waited) / 1000)}`
      : "",
  ].filter(Boolean);

  return notes.length ? notes.join(" · ") : undefined;
}

/** The row in place of the list when nothing is listed, at all or in the selected interval. */
function emptyText(
  words: (typeof scopeWords)[keyof typeof scopeWords],
  interval: FinishedInterval | undefined,
  requests: NonNullable<RecentRequestsRead["requests"]>,
): string {
  if (!interval) return `No ${words.plural}`;

  return intervalNoLongerKept(interval, requests)
    ? `${words.title} from this interval are no longer kept`
    : `No ${words.plural} finished in this interval`;
}

function finishedIn(row: RecentInferenceRequest, interval: FinishedInterval): boolean {
  if (!isFinished(row) || !row.finishedAt) return false;

  const finishedMs = timestampMs(row.finishedAt);
  return finishedMs >= interval.startMs && finishedMs < interval.endMs;
}

/**
 * Whether the interval ended before what the scope still keeps: before it started being kept, or
 * before the oldest of a full set of kept finished rows.
 */
function intervalNoLongerKept(
  interval: FinishedInterval,
  requests: NonNullable<RecentRequestsRead["requests"]>,
): boolean {
  const retainedSince = requests.coverage?.retainedSince;
  if (retainedSince && interval.endMs <= timestampMs(retainedSince)) return true;

  const finished = requests.rows.filter((row) => isFinished(row) && row.finishedAt);
  if (finished.length < keptFinishedRows) return false;

  const oldest = Math.min(...finished.map((row) => timestampMs(row.finishedAt)));
  return interval.endMs <= oldest;
}

/** A clock time with seconds, in the browser's time zone on a 24-hour clock. */
function formatClock(epochMs: number): string {
  return new Date(epochMs).toLocaleTimeString(undefined, {
    hour: "2-digit",
    hourCycle: "h23",
    minute: "2-digit",
    second: "2-digit",
  });
}

/** A local date and 24-hour time, including seconds. */
function formatDateTime(epochMs: number): string {
  return new Date(epochMs).toLocaleString(undefined, {
    year: "numeric",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    hourCycle: "h23",
    minute: "2-digit",
    second: "2-digit",
  });
}

/** An interval's bounds as clock times, with seconds when a bound falls within a minute. */
function formatInterval({ endMs, startMs }: FinishedInterval): string {
  const seconds = startMs % 60_000 !== 0 || endMs % 60_000 !== 0;
  const time = (epochMs: number) =>
    new Date(epochMs).toLocaleTimeString(undefined, {
      hour: "2-digit",
      hourCycle: "h23",
      minute: "2-digit",
      second: seconds ? "2-digit" : undefined,
    });
  return `${time(startMs)}–${time(endMs)}`;
}

function formatDuration(ms: number | undefined): string | undefined {
  return ms === undefined ? undefined : formatChartValue("seconds", ms / 1000);
}

function formatTokens(tokens: bigint | undefined): string | undefined {
  return tokens === undefined ? undefined : tokens.toLocaleString();
}

/** A speed without its unit, which the column heading carries, unless it reads in another unit. */
function formatRate(perSecond: number | undefined): string | undefined {
  if (perSecond === undefined) return undefined;

  const { unit, value } = formatChartValueParts("tokensPerSecond", perSecond);
  return unit === "tokens/s" ? value : `${value} ${unit}`;
}
