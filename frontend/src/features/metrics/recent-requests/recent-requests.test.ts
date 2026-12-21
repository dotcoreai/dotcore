import { describe, expect, it } from "vitest";

import {
  type RecentInferenceRequest,
  RecentInferenceRequestState,
} from "@/gen/dotcore/metrics/v1/inference_request_pb";

import {
  applyRecentRequestsEvent,
  type RecentRequests,
  recentRequestStatus,
  requestStatsLink,
  requestStatsPath,
  rowElapsedMs,
  rowKey,
  scopeInspectorPath,
} from "./recent-requests";
import {
  coverageEvent,
  duration,
  heartbeatEvent,
  recentEpochMs,
  recentRequest,
  removedEvent,
  snapshotEvent,
  timestamp,
  upsertEvent,
} from "./recent-requests-test-support";

const receivedAt = recentEpochMs + 60_000;

describe("applyRecentRequestsEvent", () => {
  it("orders a snapshot by start, then request, then attempt, newest first", () => {
    const held = apply(undefined, [
      snapshotEvent([
        recentRequest("a", 10, { attempt: 1 }),
        recentRequest("c", 20),
        recentRequest("a", 10, { attempt: 2 }),
        recentRequest("b", 10, { attempt: 1 }),
      ]),
    ]);

    expect(keys(held)).toEqual(["c#0", "b#1", "a#2", "a#1"]);
  });

  it("replaces an updated row in place, so a finishing row keeps its position", () => {
    const held = apply(undefined, [
      snapshotEvent([recentRequest("b", 20), recentRequest("a", 10)]),
      upsertEvent(
        recentRequest("a", 10, {
          elapsed: duration(1_500),
          finishedAt: timestamp(recentEpochMs + 11_500),
          state: RecentInferenceRequestState.SUCCEEDED,
        }),
      ),
    ]);

    expect(keys(held)).toEqual(["b#0", "a#0"]);
    expect(held?.rows[1].state).toBe(RecentInferenceRequestState.SUCCEEDED);
    expect(held?.rows).toHaveLength(2);
  });

  it("inserts a new row at its start position, even when it started earlier than newer rows", () => {
    const held = apply(undefined, [
      snapshotEvent([recentRequest("c", 30), recentRequest("a", 10)]),
      upsertEvent(recentRequest("b", 20)),
      upsertEvent(recentRequest("d", 40)),
      upsertEvent(recentRequest("z", 5)),
    ]);

    expect(keys(held)).toEqual(["d#0", "c#0", "b#0", "a#0", "z#0"]);
  });

  it("drops a removed row and leaves the rest as they were", () => {
    const before = apply(undefined, [
      snapshotEvent([recentRequest("b", 20), recentRequest("a", 10)]),
    ]);
    const after = apply(before, [removedEvent("a")]);

    expect(keys(after)).toEqual(["b#0"]);
    expect(after?.rows[0]).toBe(before?.rows[0]);
    expect(apply(after, [removedEvent("missing")])?.rows).toBe(after?.rows);
  });

  it("replaces every held row with the next snapshot", () => {
    const held = apply(undefined, [
      snapshotEvent([recentRequest("a", 10), recentRequest("b", 20)]),
      snapshotEvent([recentRequest("c", 30)]),
    ]);

    expect(keys(held)).toEqual(["c#0"]);
  });

  it("ignores events before the first snapshot", () => {
    expect(apply(undefined, [upsertEvent(recentRequest("a", 10))])).toBeUndefined();
  });

  it("replaces the coverage and follows the server clock from each message's send time", () => {
    const held = apply(undefined, [
      snapshotEvent([], { coverage: { lostUpdates: 0n }, sentAtMs: receivedAt + 2_000 }),
    ]);
    expect(held?.clockOffsetMs).toBe(2_000);

    const next = apply(held, [
      coverageEvent({ lostUpdates: 3n, retainedSince: timestamp(recentEpochMs) }),
      heartbeatEvent(receivedAt - 500),
    ]);
    expect(next?.coverage?.lostUpdates).toBe(3n);
    expect(next?.clockOffsetMs).toBe(-500);
    expect(next?.rows).toBe(held?.rows);
  });
});

describe("rowElapsedMs", () => {
  it("leaves elapsed pending until admission, then counts only processing and generation", () => {
    const waiting = recentRequest("waiting", 10, { state: RecentInferenceRequestState.WAITING });
    const processing = recentRequest("waiting", 10, { waited: duration(20_000) });
    const generating = { ...processing, state: RecentInferenceRequestState.GENERATING };

    expect(rowElapsedMs(waiting, recentEpochMs + 29_000)).toBeUndefined();
    expect(rowElapsedMs(processing, recentEpochMs + 30_000)).toBe(0);
    expect(rowElapsedMs(generating, recentEpochMs + 34_000)).toBe(4_000);
  });

  it("counts an in-flight row from its start after any wait, and a finished row by its elapsed", () => {
    const now = recentEpochMs + 30_000;

    expect(rowElapsedMs(recentRequest("a", 10), now)).toBe(20_000);
    expect(rowElapsedMs(recentRequest("b", 10, { waited: duration(4_000) }), now)).toBe(16_000);
    expect(
      rowElapsedMs(
        recentRequest("c", 10, {
          elapsed: duration(2_250),
          state: RecentInferenceRequestState.SUCCEEDED,
        }),
        now,
      ),
    ).toBe(2_250);
    expect(
      rowElapsedMs(recentRequest("d", 10, { state: RecentInferenceRequestState.REJECTED }), now),
    ).toBeUndefined();
  });
});

describe("recentRequestStatus", () => {
  it("labels every state in the tone of its outcome", () => {
    expect(
      Object.values(RecentInferenceRequestState)
        .filter((state) => typeof state === "number")
        .map((state) => {
          const { inProgress, label, tone } = recentRequestStatus(state);
          return [label, tone, inProgress ?? false];
        }),
    ).toEqual([
      ["Unknown", "neutral", false],
      ["Waiting", "warning", true],
      ["Processing", "info", true],
      ["Generating", "info", true],
      ["Succeeded", "success", false],
      ["Failed", "destructive", false],
      ["Cancelled", "neutral", false],
      ["Rejected", "destructive", false],
      ["Timed out", "destructive", false],
      ["Unknown", "neutral", false],
    ]);
  });
});

describe("request stats links", () => {
  it("links each scope to its page and back to its inspector", () => {
    expect(requestStatsPath({ id: "route a", kind: "route" })).toBe("/routes/route%20a/requests");
    expect(requestStatsPath({ id: "dep-1", kind: "deployment" })).toBe("/models/dep-1/requests");
    expect(requestStatsLink({ id: "dep-1", kind: "deployment" }, "6h")).toEqual({
      state: { requestStatsOpener: "inspector" },
      to: "/models/dep-1/requests?range=6h",
    });
    expect(scopeInspectorPath({ id: "route-a", kind: "route" })).toBe(
      "/routes?panel=routes%2Froute%3Aroute-a",
    );
    expect(scopeInspectorPath({ id: "dep-1", kind: "deployment" })).toBe(
      "/models?panel=models%2Fdeployment%3Adep-1",
    );
  });
});

function apply(
  held: RecentRequests | undefined,
  events: Parameters<typeof applyRecentRequestsEvent>[1][],
): RecentRequests | undefined {
  return events.reduce<RecentRequests | undefined>(
    (current, event) => applyRecentRequestsEvent(current, event, receivedAt),
    held,
  );
}

function keys(held: RecentRequests | undefined): string[] {
  return (held?.rows ?? []).map((row: RecentInferenceRequest) => rowKey(row));
}
