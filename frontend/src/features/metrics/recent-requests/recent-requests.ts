import {
  type RecentInferenceRequest,
  type RecentInferenceRequestKey,
  type RecentInferenceRequestsCoverage,
  RecentInferenceRequestState,
} from "@/gen/dotcore/metrics/v1/inference_request_pb";
import type { WatchRecentInferenceRequestsResponse } from "@/gen/dotcore/metrics/v1/service_pb";
import type { StatusProjection } from "@/lib/status-projection";
import { appendPanelHref } from "@/panels/panel-stack";

import { durationMs, timestampMs } from "../metric-grid";

/**
 * Whose recent requests a view lists: an inference route's public requests, or a model
 * deployment's attempts across every route that dispatched to it.
 */
export interface RecentRequestsScope {
  id: string;
  kind: "deployment" | "route";
}

/**
 * What a recent requests watch holds for its scope: every row in display order, newest start first,
 * the scope's coverage, and how far the site manager's clock is ahead of the browser's.
 */
export interface RecentRequests {
  /** Server clock minus browser clock when the latest message arrived, in milliseconds. */
  clockOffsetMs: number;
  coverage: RecentInferenceRequestsCoverage | undefined;
  rows: readonly RecentInferenceRequest[];
}

/** Where an inspector's link opens a request stats page, and the state marking it as the opener. */
export interface RequestStatsLink {
  state: RequestStatsOpener;
  to: string;
}

/** History state of a request stats page an inspector opened, so the page can return to it. */
interface RequestStatsOpener {
  requestStatsOpener: "inspector";
}

/** The search parameter carrying the chart range a request stats page shows. */
export const requestStatsRangeParameter = "range";

/** The stable deep link of a scope's request stats page. */
export function requestStatsPath(scope: RecentRequestsScope): string {
  const id = encodeURIComponent(scope.id);
  return scope.kind === "route" ? `/routes/${id}/requests` : `/models/${id}/requests`;
}

/** The link an inspector opens a scope's request stats page with, at the inspector's range. */
export function requestStatsLink(scope: RecentRequestsScope, range?: string): RequestStatsLink {
  const search = range ? `?${new URLSearchParams({ [requestStatsRangeParameter]: range })}` : "";
  return { state: { requestStatsOpener: "inspector" }, to: `${requestStatsPath(scope)}${search}` };
}

/** Whether the page at this history entry was opened from its scope's inspector. */
export function openedFromInspector(state: unknown): boolean {
  return (
    typeof state === "object" &&
    state !== null &&
    (state as Partial<RequestStatsOpener>).requestStatsOpener === "inspector"
  );
}

/** The page listing the scope's kind with the scope's inspector open. */
export function scopeInspectorPath(scope: RecentRequestsScope): string {
  return scope.kind === "route"
    ? appendPanelHref(
        { pathname: "/routes", search: "" },
        { page: "routes", resourceId: scope.id, screen: "route" },
      )
    : appendPanelHref(
        { pathname: "/models", search: "" },
        { page: "models", resourceId: scope.id, screen: "deployment" },
      );
}

/**
 * The rows after one watch message: a snapshot replaces everything held, an upsert replaces its row
 * in place or inserts it at its start position, a removal drops its row, and a coverage event
 * replaces the coverage. Events before the first snapshot have nothing to apply to and are ignored.
 */
export function applyRecentRequestsEvent(
  held: RecentRequests | undefined,
  response: WatchRecentInferenceRequestsResponse,
  receivedAtMs: number,
): RecentRequests | undefined {
  const { event } = response;
  const clockOffsetMs = response.sentAt
    ? timestampMs(response.sentAt) - receivedAtMs
    : (held?.clockOffsetMs ?? 0);

  if (event.case === "snapshot") {
    return {
      clockOffsetMs,
      coverage: event.value.coverage,
      rows: [...event.value.requests].sort(compareRows),
    };
  }
  if (!held) return undefined;

  switch (event.case) {
    case "upsert":
      return { ...held, clockOffsetMs, rows: upsertRow(held.rows, event.value) };
    case "removed":
      return { ...held, clockOffsetMs, rows: removeRow(held.rows, event.value) };
    case "coverage":
      return { ...held, clockOffsetMs, coverage: event.value };
    default:
      return { ...held, clockOffsetMs };
  }
}

/** A row's identity, stable for the life of the site manager: its request and attempt. */
export function rowKey(row: RecentInferenceRequest): string {
  return keyOf(row.key);
}

/** Whether the row has reached its one finished state. */
export function isFinished(row: RecentInferenceRequest): boolean {
  return !inFlightStates.has(row.state);
}

/** The duration after admission, using the reported measurement once available. */
export function rowElapsedMs(row: RecentInferenceRequest, serverNowMs: number): number | undefined {
  if (row.state === RecentInferenceRequestState.WAITING) return undefined;
  if (row.elapsed) return durationMs(row.elapsed);
  if (isFinished(row) || !row.startedAt) return undefined;

  return Math.max(0, serverNowMs - timestampMs(row.startedAt) - durationMs(row.waited));
}

/** The state a row's badge shows, in the tone every console status of that kind uses. */
export function recentRequestStatus(state: RecentInferenceRequestState): StatusProjection {
  return statusByState[state] ?? unknownStatus;
}

const inFlightStates = new Set([
  RecentInferenceRequestState.WAITING,
  RecentInferenceRequestState.PROCESSING,
  RecentInferenceRequestState.GENERATING,
]);

const statusByState: Partial<Record<RecentInferenceRequestState, StatusProjection>> = {
  [RecentInferenceRequestState.WAITING]: { inProgress: true, label: "Waiting", tone: "warning" },
  [RecentInferenceRequestState.PROCESSING]: { inProgress: true, label: "Processing", tone: "info" },
  [RecentInferenceRequestState.GENERATING]: { inProgress: true, label: "Generating", tone: "info" },
  [RecentInferenceRequestState.SUCCEEDED]: { label: "Succeeded", tone: "success" },
  [RecentInferenceRequestState.FAILED]: { label: "Failed", tone: "destructive" },
  [RecentInferenceRequestState.CANCELLED]: { label: "Cancelled", tone: "neutral" },
  [RecentInferenceRequestState.REJECTED]: { label: "Rejected", tone: "destructive" },
  [RecentInferenceRequestState.TIMED_OUT_WAITING]: { label: "Timed out", tone: "destructive" },
};

const unknownStatus: StatusProjection = { label: "Unknown", tone: "neutral" };

/** Display order: start time, then request identity, then attempt, all descending. */
function compareRows(left: RecentInferenceRequest, right: RecentInferenceRequest): number {
  return (
    timestampMs(right.startedAt) - timestampMs(left.startedAt) ||
    compareText(right.key?.requestId ?? "", left.key?.requestId ?? "") ||
    (right.key?.attempt ?? 0) - (left.key?.attempt ?? 0)
  );
}

function upsertRow(
  rows: readonly RecentInferenceRequest[],
  row: RecentInferenceRequest,
): RecentInferenceRequest[] {
  const key = rowKey(row);
  const index = rows.findIndex((held) => rowKey(held) === key);
  const next = [...rows];
  if (index >= 0) {
    next[index] = row;
    return next;
  }

  const position = rows.findIndex((held) => compareRows(row, held) < 0);
  next.splice(position < 0 ? rows.length : position, 0, row);
  return next;
}

function removeRow(
  rows: readonly RecentInferenceRequest[],
  key: RecentInferenceRequestKey,
): readonly RecentInferenceRequest[] {
  const removed = keyOf(key);
  const next = rows.filter((row) => rowKey(row) !== removed);
  return next.length === rows.length ? rows : next;
}

function keyOf(key: RecentInferenceRequestKey | undefined): string {
  return `${key?.requestId ?? ""}#${key?.attempt ?? 0}`;
}

function compareText(left: string, right: string): number {
  return left < right ? -1 : left > right ? 1 : 0;
}
