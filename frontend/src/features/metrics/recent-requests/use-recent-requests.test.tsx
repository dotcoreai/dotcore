import { Code } from "@connectrpc/connect";
import { act, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { MetricsClient } from "@/api/metrics-client";
import { productionTiming, setTiming } from "@/lib/timing";

import { idleMetricsClient } from "../metric-test-support";
import { type RecentRequestsScope, rowKey } from "./recent-requests";
import {
  FakeRecentRequestsWatch,
  heartbeatEvent,
  recentEpochMs,
  recentRequest,
  snapshotEvent,
  upsertEvent,
} from "./recent-requests-test-support";
import { useRecentRequests, useServerNow } from "./use-recent-requests";

const routeA: RecentRequestsScope = { id: "route-a", kind: "route" };
const routeB: RecentRequestsScope = { id: "route-b", kind: "route" };

beforeEach(() => {
  setTiming(productionTiming);
  vi.useFakeTimers({ now: recentEpochMs });
});

afterEach(() => {
  setVisibility("visible");
  vi.useRealTimers();
});

describe("useRecentRequests", () => {
  it("opens one stream per scope, connecting until the snapshot lists its rows", async () => {
    const watch = new FakeRecentRequestsWatch();
    render(<Probe client={client(watch)} scope={routeA} />);
    await flush();

    expect(probe()).toBe("connecting|none");
    expect(watch.requests.map((request) => request.scope)).toEqual([
      { case: "inferenceRouteId", value: "route-a" },
    ]);

    watch.push(snapshotEvent([recentRequest("b", 20), recentRequest("a", 10)]));
    await flush();
    expect(probe()).toBe("live|b#0,a#0");
  });

  it("watches a deployment's attempts by its id", async () => {
    const watch = new FakeRecentRequestsWatch();
    render(<Probe client={client(watch)} scope={{ id: "dep-1", kind: "deployment" }} />);
    await flush();

    expect(watch.requests[0].scope).toEqual({ case: "modelDeploymentId", value: "dep-1" });
  });

  it("keeps the last rows while reconnecting, then takes the new snapshot whole", async () => {
    const watch = new FakeRecentRequestsWatch();
    render(<Probe client={client(watch)} scope={routeA} />);
    await flush();
    watch.push(snapshotEvent([recentRequest("b", 20), recentRequest("a", 10)]));
    await flush();

    watch.fail(Code.Aborted);
    await flush();
    expect(probe()).toBe("reconnecting|b#0,a#0");

    await act(() => vi.advanceTimersByTimeAsync(productionTiming.pollRetryMs[0]));
    expect(watch.requests).toHaveLength(2);
    watch.push(snapshotEvent([recentRequest("c", 30), recentRequest("b", 20)]));
    await flush();
    expect(probe()).toBe("live|c#0,b#0");
  });

  it("stops for good when the server doesn't serve the read or the scope doesn't exist", async () => {
    for (const code of [Code.Unimplemented, Code.NotFound]) {
      const watch = new FakeRecentRequestsWatch();
      const { unmount } = render(<Probe client={client(watch)} scope={routeA} />);
      await flush();

      watch.fail(code);
      await flush();
      await act(() => vi.advanceTimersByTimeAsync(60_000));

      expect(probe()).toBe("unavailable|none");
      expect(watch.requests).toHaveLength(1);
      unmount();
    }
  });

  it("closes while the page is hidden and reopens with a fresh snapshot when visible", async () => {
    const watch = new FakeRecentRequestsWatch();
    render(<Probe client={client(watch)} scope={routeA} />);
    await flush();
    watch.push(snapshotEvent([recentRequest("a", 10)]));
    await flush();

    setVisibility("hidden");
    await flush();
    expect(watch.signals[0].aborted).toBe(true);

    setVisibility("visible");
    await flush();
    expect(watch.requests).toHaveLength(2);
    expect(probe()).toBe("reconnecting|a#0");

    watch.push(heartbeatEvent(recentEpochMs));
    watch.push(upsertEvent(recentRequest("uninitialized", 25)));
    await flush();
    expect(probe()).toBe("reconnecting|a#0");

    watch.push(snapshotEvent([recentRequest("b", 20)]));
    await flush();
    expect(probe()).toBe("live|b#0");
  });

  it("closes its stream on unmount", async () => {
    const watch = new FakeRecentRequestsWatch();
    const { unmount } = render(<Probe client={client(watch)} scope={routeA} />);
    await flush();

    unmount();
    expect(watch.signals[0].aborted).toBe(true);
  });

  it("rejects a response delivered by an aborted stream after the replacement snapshot", async () => {
    const watch = new FakeRecentRequestsWatch();
    const replacement = watch.watch();
    const nextPending = vi.fn();
    const delivered = vi.fn();
    const closed = vi.fn();
    const initial = snapshotEvent([recentRequest("a", 10)]);
    const late = snapshotEvent([recentRequest("old", 5)]);
    let release!: (message: typeof late) => void;
    const pending = new Promise<typeof late>((resolve) => (release = resolve));
    let initialSignal: AbortSignal | undefined;
    const watched = client(watch);
    watched.metrics.watchRecentInferenceRequests = (request, options) => {
      if (initialSignal) return replacement(request, options);
      initialSignal = options?.signal;
      // This iterator intentionally resolves a pending read even if its signal was aborted.
      return (async function* () {
        try {
          yield initial;
          nextPending();
          const response = await pending;
          delivered(response, initialSignal?.aborted);
          yield response;
        } finally {
          closed();
        }
      })();
    };
    render(<Probe client={watched} scope={routeA} />);
    await flush();
    expect(nextPending).toHaveBeenCalledOnce();
    expect(probe()).toBe("live|a#0");

    setVisibility("hidden");
    await flush();
    expect(initialSignal?.aborted).toBe(true);
    expect(delivered).not.toHaveBeenCalled();

    setVisibility("visible");
    await flush();
    expect(watch.requests).toHaveLength(1);
    watch.push(snapshotEvent([recentRequest("b", 20)]));
    await flush();
    expect(probe()).toBe("live|b#0");

    release(late);
    await flush();
    expect(delivered).toHaveBeenCalledExactlyOnceWith(late, true);
    expect(closed).toHaveBeenCalledOnce();
    expect(probe()).toBe("live|b#0");
  });

  it("drops the previous scope's rows at once and opens the new scope", async () => {
    const watch = new FakeRecentRequestsWatch();
    const watched = client(watch);
    const { rerender } = render(<Probe client={watched} scope={routeA} />);
    await flush();
    watch.push(snapshotEvent([recentRequest("a", 10)]), 0);
    await flush();

    rerender(<Probe client={watched} scope={routeB} />);
    expect(probe()).toBe("connecting|none");
    await flush();
    expect(watch.signals[0].aborted).toBe(true);
    expect(watch.requests[1].scope).toEqual({ case: "inferenceRouteId", value: "route-b" });

    watch.push(snapshotEvent([recentRequest("b", 20)]), 1);
    await flush();
    expect(probe()).toBe("live|b#0");
  });
});

describe("useServerNow", () => {
  it("ticks the server's time while asked, and stops ticking when not", async () => {
    render(<Clock offsetMs={5_000} ticking />);
    await flush();
    expect(screen.getByTestId("clock")).toHaveTextContent(String(recentEpochMs + 5_000));

    await act(() => vi.advanceTimersByTimeAsync(productionTiming.liveElapsedTickMs));
    expect(screen.getByTestId("clock")).toHaveTextContent(
      String(recentEpochMs + 5_000 + productionTiming.liveElapsedTickMs),
    );
  });

  it("holds the last time while not ticking", async () => {
    const { rerender } = render(<Clock offsetMs={0} ticking />);
    await flush();
    rerender(<Clock offsetMs={0} ticking={false} />);

    await act(() => vi.advanceTimersByTimeAsync(10_000));
    expect(screen.getByTestId("clock")).toHaveTextContent(String(recentEpochMs));
  });
});

function Probe({ client, scope }: { client: MetricsClient; scope: RecentRequestsScope }) {
  const read = useRecentRequests(client, scope);
  const rows = read.requests ? read.requests.rows.map(rowKey).join(",") : "none";

  return <span data-testid="probe">{`${read.connection}|${rows}`}</span>;
}

function Clock({ offsetMs, ticking }: { offsetMs: number; ticking: boolean }) {
  return <span data-testid="clock">{useServerNow(offsetMs, ticking)}</span>;
}

function client(watch: FakeRecentRequestsWatch): MetricsClient {
  return {
    metrics: { ...idleMetricsClient().metrics, watchRecentInferenceRequests: watch.watch() },
  };
}

function probe(): string {
  return screen.getByTestId("probe").textContent ?? "";
}

function setVisibility(state: "hidden" | "visible") {
  Object.defineProperty(document, "visibilityState", { configurable: true, value: state });
  document.dispatchEvent(new Event("visibilitychange"));
}

async function flush() {
  await act(() => vi.advanceTimersByTimeAsync(0));
}
