import { create } from "@bufbuild/protobuf";
import { Code } from "@connectrpc/connect";
import { act, screen, waitFor, within } from "@testing-library/react";
import { createMemoryRouter, RouterProvider } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";

import type { MetricsClient } from "@/api/metrics-client";
import {
  gridStartSeconds,
  metricsClientWith,
  queryResult,
  staticWatch,
} from "@/features/metrics/metric-test-support";
import {
  duration,
  FakeRecentRequestsWatch,
  recentEpochMs,
  recentRequest,
  removedEvent,
  snapshotEvent,
  timestamp,
  upsertEvent,
} from "@/features/metrics/recent-requests/recent-requests-test-support";
import {
  InferenceRouteSchema,
  InferenceRouteViewSchema,
  ListRoutesResponseSchema,
} from "@/gen/dotcore/inference/v1/routes_pb";
import { RecentInferenceRequestState } from "@/gen/dotcore/metrics/v1/inference_request_pb";
import { ModelDeploymentSchema } from "@/gen/dotcore/model/v1/deployment_pb";
import { ListModelDeploymentsResponseSchema } from "@/gen/dotcore/model/v1/service_pb";
import { ResourceWatchProvider } from "@/resource-watch/resource-watch-provider";
import { FakeResourceWatch } from "@/test/fake-resource-watch";
import { renderWithClients } from "@/test/render-with-clients";
import { setupUser } from "@/test/user";

import { RouteRequestStatsPage } from "./route-request-stats-page";

vi.mock("uplot", () => ({
  default: class {
    bbox = { height: 100, left: 0, top: 0, width: 600 };
    cursor = { idx: null };
    over = document.createElement("div");
    setData = vi.fn();
    redraw = vi.fn();
    setCursor = vi.fn();
    setSize = vi.fn();
    valToPos = vi.fn(() => 0);
    destroy = vi.fn();
  },
}));

/** Seconds from the rows' epoch to the chart grid's start, so rows land on chart steps. */
const grid = gridStartSeconds - recentEpochMs / 1000;
const gridMs = gridStartSeconds * 1000;

const succeeded = recentRequest("r1", grid + 10, {
  attemptCount: 2,
  cachedInputTokens: 200n,
  elapsed: duration(2_000),
  finishedAt: timestamp(gridMs + 12_000),
  firstTokenLatency: duration(450),
  generationTokensPerSecond: 42.3,
  inputTokens: 1_200n,
  modelDeploymentId: "dep-a",
  outputTokens: 300n,
  promptTokensPerSecond: 2_500,
  state: RecentInferenceRequestState.SUCCEEDED,
});
const failed = recentRequest("r4", grid + 30, {
  elapsed: duration(800),
  finishedAt: timestamp(gridMs + 40_000),
  modelDeploymentId: "dep-a",
  state: RecentInferenceRequestState.FAILED,
});
const generating = recentRequest("r2", grid + 100, {
  firstTokenLatency: duration(300),
  modelDeploymentId: "dep-gone",
  state: RecentInferenceRequestState.GENERATING,
});
const waiting = recentRequest("r3", grid + 110, {
  state: RecentInferenceRequestState.WAITING,
  streaming: false,
});
const rows = [waiting, generating, failed, succeeded];
// The server clock when the snapshot is sent: 125 s after the generating row started.
const sentAtMs = gridMs + 225_000;

describe("RouteRequestStatsPage", () => {
  it("lists the route's requests, newest first, with their deployment and measurements", async () => {
    const recent = new FakeRecentRequestsWatch();
    renderPage({ recent });

    expect(await screen.findByRole("heading", { level: 1, name: "Request stats" })).toBeVisible();
    expect(await screen.findByText("desk-assistant")).toBeVisible();
    await waitFor(() => expect(recent.requests).toHaveLength(1));
    expect(recent.requests[0].scope).toEqual({ case: "inferenceRouteId", value: "route-a" });

    recent.push(snapshotEvent(rows, { coverage: retained, sentAtMs }));

    expect(await rowTexts()).toEqual([
      [
        "Started",
        "State",
        "Deployment",
        "Elapsed",
        "Tokensin / cache / out",
        "First token",
        "Prompttokens/s",
        "Generationtokens/s",
      ],
      [
        clock(waiting),
        "Waiting",
        "Pending",
        "1.92 min",
        "Pending/Pending/Pending",
        "Not measured",
        "Not measured",
        "Not measured",
      ],
      [
        clock(generating),
        "Generating",
        "Removed",
        "2.08 min",
        "Pending/Pending/Pending",
        "300 ms",
        "Pending",
        "Pending",
      ],
      [
        clock(failed),
        "Failed",
        "Cedar A",
        "800 ms",
        "Not measured/Not measured/Not measured",
        "Not measured",
        "Not measured",
        "Not measured",
      ],
      [
        clock(succeeded),
        "Succeeded",
        "Cedar A2 attempts",
        "2 s",
        "1,200/200/300",
        "450 ms",
        "2.5k",
        "42.3",
      ],
    ]);
    expect(screen.getByRole("radio", { name: "15m" })).toBeChecked();
    expect(screen.queryByRole("button", { name: /^Out of date/ })).not.toBeInTheDocument();
  });

  it("marks its kept requests out of date while the watch reconnects", async () => {
    const recent = new FakeRecentRequestsWatch();
    renderPage({ recent });
    await waitFor(() => expect(recent.requests).toHaveLength(1));
    recent.push(snapshotEvent(rows, { coverage: retained, sentAtMs }));
    await rowTexts();

    recent.fail(Code.Unavailable);

    expect(await screen.findByRole("button", { name: /^Out of date/ })).toBeVisible();
    expect(screen.getAllByRole("row")).toHaveLength(5);
  });

  it("keeps a finishing row in place and focus where it was, and drops evicted rows", async () => {
    const recent = new FakeRecentRequestsWatch();
    renderPage({ recent });
    await waitFor(() => expect(recent.requests).toHaveLength(1));
    recent.push(snapshotEvent(rows, { coverage: retained, sentAtMs }));
    const list = await screen.findByRole("region", { name: "Requests list" });
    act(() => list.focus());
    const before = screen.getAllByRole("row")[2];

    recent.push(
      upsertEvent(
        recentRequest("r2", grid + 100, {
          elapsed: duration(3_000),
          finishedAt: timestamp(gridMs + 103_000),
          inputTokens: 10n,
          modelDeploymentId: "dep-gone",
          outputTokens: 5n,
          state: RecentInferenceRequestState.SUCCEEDED,
        }),
      ),
    );
    recent.push(removedEvent("r4"));

    await waitFor(() => expect(within(before).getByText("Succeeded")).toBeVisible());
    expect(screen.getAllByRole("row")[2]).toBe(before);
    expect(screen.getAllByRole("row").map((row) => cellsOf(row)[0]?.textContent)).toEqual([
      "Started",
      clock(waiting),
      clock(generating),
      clock(succeeded),
    ]);
    expect(spokenText(cellsOf(before)[4])).toBe("10/Not measured/5");
    expect(list).toHaveFocus();
  });

  it("lists only the requests that finished in the selected chart interval", async () => {
    const user = setupUser();
    const recent = new FakeRecentRequestsWatch();
    renderPage({ recent });
    await waitFor(() => expect(recent.requests).toHaveLength(1));
    recent.push(snapshotEvent(rows, { coverage: retained, sentAtMs }));
    await rowTexts();

    const plot = await screen.findByRole("group", { name: "Time to first token history plot" });
    act(() => plot.focus());
    await user.keyboard("{Home}{Enter}");

    const clear = await screen.findByRole("button", { name: "Show every request again" });
    expect(clear).toHaveTextContent(`Finished ${minute(gridMs)}–${minute(gridMs + 60_000)}`);
    expect(
      screen
        .getAllByRole("row")
        .slice(1)
        .map((row) => cellsOf(row)[0]?.textContent),
    ).toEqual([clock(failed), clock(succeeded)]);

    await user.keyboard("{End}{Enter}");
    expect(await screen.findByText("No requests finished in this interval")).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Show every request again" }));
    expect(screen.getAllByRole("row")).toHaveLength(5);
    expect(screen.getByRole("region", { name: "Requests list" })).toHaveFocus();
  });

  it("keeps its charts when its requests can't be read", async () => {
    const recent = new FakeRecentRequestsWatch();
    renderPage({ recent });
    await waitFor(() => expect(recent.requests).toHaveLength(1));

    recent.fail(Code.Unimplemented);

    expect(await screen.findByText("Requests could not be read.")).toBeVisible();
    expect(screen.getByRole("button", { name: /^Time to first token/ })).toBeVisible();
  });

  it("keeps its requests when its charts can't be read", async () => {
    const recent = new FakeRecentRequestsWatch();
    renderPage({
      metricsClient: {
        metrics: {
          ...metricsClientWith(staticWatch(emptyAnswer), recent.watch()).metrics,
          listMetricDescriptors: () => Promise.reject(new Error("unavailable")),
        },
      },
      recent,
    });
    await waitFor(() => expect(recent.requests).toHaveLength(1));
    recent.push(snapshotEvent([succeeded], { coverage: retained, sentAtMs }));

    expect(await screen.findByText("Request metrics could not be read.")).toBeVisible();
    expect(await screen.findByRole("cell", { name: "Succeeded" })).toBeVisible();
  });

  it("marks requests that may be missing after lost updates, and states an empty route", async () => {
    const recent = new FakeRecentRequestsWatch();
    renderPage({ recent });
    await waitFor(() => expect(recent.requests).toHaveLength(1));

    recent.push(snapshotEvent([], { coverage: { ...retained, lostUpdates: 2n } }));

    expect(await screen.findByRole("cell", { name: "No requests" })).toBeVisible();
    expect(screen.getByRole("button", { name: /^Incomplete/ })).toBeVisible();
  });

  it("shows a long route name whole in its heading and truncates long deployment names", async () => {
    const recent = new FakeRecentRequestsWatch();
    const name = "a-route-name-that-goes-on-well-past-the-width-of-a-narrow-screen";
    renderPage({ recent, routeName: name });
    expect(await screen.findByText(name)).toHaveClass("truncate");

    await waitFor(() => expect(recent.requests).toHaveLength(1));
    recent.push(snapshotEvent([succeeded], { coverage: retained, sentAtMs }));
    const row = (await screen.findAllByRole("row"))[1];
    expect(within(cellsOf(row)[2]).getByText("Cedar A")).toHaveClass("truncate");
  });

  it("states a route that no longer exists, and stops watching it", async () => {
    const recent = new FakeRecentRequestsWatch();
    renderPage({ path: "/routes/route-gone/requests", recent });

    expect(await screen.findByText("This route no longer exists.")).toBeVisible();
    expect(recent.signals.every((signal) => signal.aborted)).toBe(true);
    expect(screen.queryByRole("button", { name: /^Time to first token/ })).not.toBeInTheDocument();
  });

  it("switches route without showing the previous route's requests", async () => {
    const recent = new FakeRecentRequestsWatch();
    const router = renderPage({ recent });
    await waitFor(() => expect(recent.requests).toHaveLength(1));
    recent.push(snapshotEvent(rows, { coverage: retained, sentAtMs }));
    await rowTexts();

    await act(() => router.navigate("/routes/route-b/requests"));

    expect(await screen.findByText("helpdesk")).toBeVisible();
    expect(screen.queryByText("desk-assistant")).not.toBeInTheDocument();
    expect(screen.queryByRole("table")).not.toBeInTheDocument();
    expect(recent.signals[0].aborted).toBe(true);
    await waitFor(() =>
      expect(recent.requests[1]?.scope).toEqual({ case: "inferenceRouteId", value: "route-b" }),
    );

    recent.push(snapshotEvent(rows), 0);
    recent.push(snapshotEvent([failed], { sentAtMs }), 1);
    expect(await rowTexts()).toHaveLength(2);
  });
});

const retained = { retainedSince: timestamp(gridMs) };

function emptyAnswer() {
  return queryResult({ series: [], stepCount: 15, stepSeconds: 60 });
}

function renderPage({
  metricsClient,
  path = "/routes/route-a/requests",
  recent,
  routeName = "desk-assistant",
}: {
  metricsClient?: MetricsClient;
  path?: string;
  recent: FakeRecentRequestsWatch;
  routeName?: string;
}) {
  const watch = new FakeResourceWatch({
    sources: {
      modelDeployments: () =>
        Promise.resolve(
          create(ListModelDeploymentsResponseSchema, {
            deployments: [
              create(ModelDeploymentSchema, {
                modelDeploymentId: "dep-a",
                modelDeploymentName: "Cedar A",
              }),
            ],
          }),
        ),
      routes: () =>
        Promise.resolve(
          create(ListRoutesResponseSchema, {
            routes: [route("route-a", routeName), route("route-b", "helpdesk")],
          }),
        ),
    },
  });
  const router = createMemoryRouter(
    [{ element: <RouteRequestStatsPage />, path: "/routes/:inferenceRouteId/requests" }],
    { initialEntries: [path] },
  );

  renderWithClients(
    <ResourceWatchProvider client={watch.client()}>
      <RouterProvider router={router} />
    </ResourceWatchProvider>,
    { metricsClient: metricsClient ?? metricsClientWith(staticWatch(emptyAnswer), recent.watch()) },
  );

  return router;
}

function route(inferenceRouteId: string, name: string) {
  return create(InferenceRouteViewSchema, {
    route: create(InferenceRouteSchema, { enabled: true, inferenceRouteId, name }),
  });
}

/** Every row's cell texts, the header first, once the rows are listed. */
async function rowTexts(): Promise<string[][]> {
  await screen.findByRole("table", { name: "Requests" });
  return screen.getAllByRole("row").map((row) => cellsOf(row).map(spokenText));
}

/** An element's text without the marks hidden from assistive technology. */
function spokenText(element: Element): string {
  const copy = element.cloneNode(true) as Element;
  copy.querySelectorAll('[aria-hidden="true"]').forEach((hidden) => hidden.remove());
  return copy.textContent ?? "";
}

function clock(row: { startedAt?: { seconds: bigint; nanos: number } }): string {
  return new Date(Number(row.startedAt!.seconds) * 1000).toLocaleTimeString(undefined, {
    hour: "2-digit",
    hourCycle: "h23",
    minute: "2-digit",
    second: "2-digit",
  });
}

function minute(epochMs: number): string {
  return new Date(epochMs).toLocaleTimeString(undefined, {
    hour: "2-digit",
    hourCycle: "h23",
    minute: "2-digit",
  });
}

function cellsOf(row: HTMLElement): HTMLTableCellElement[] {
  return [...(row as HTMLTableRowElement).cells];
}
