import { create } from "@bufbuild/protobuf";
import { screen, waitFor, within } from "@testing-library/react";
import { createMemoryRouter, RouterProvider } from "react-router-dom";
import { beforeAll, describe, expect, it, vi } from "vitest";

import {
  metricsClientWith,
  queryResult,
  staticWatch,
} from "@/features/metrics/metric-test-support";
import {
  duration,
  FakeRecentRequestsWatch,
  recentRequest,
  snapshotEvent,
} from "@/features/metrics/recent-requests/recent-requests-test-support";
import {
  InferenceRouteSchema,
  InferenceRouteViewSchema,
  ListRoutesResponseSchema,
} from "@/gen/dotcore/inference/v1/routes_pb";
import { RecentInferenceRequestState } from "@/gen/dotcore/metrics/v1/inference_request_pb";
import { ModelDeploymentSchema } from "@/gen/dotcore/model/v1/deployment_pb";
import { ListModelDeploymentsResponseSchema } from "@/gen/dotcore/model/v1/service_pb";
import { FakeResourceWatch } from "@/test/fake-resource-watch";

vi.mock("uplot", async () => ({ default: (await import("@/test/fake-uplot")).FakeUPlot }));

let DeploymentRequestStatsPage: typeof import("./deployment-request-stats-page").DeploymentRequestStatsPage;
let ResourceWatchProvider: typeof import("@/resource-watch/resource-watch-provider").ResourceWatchProvider;
let renderWithClients: typeof import("@/test/render-with-clients").renderWithClients;

beforeAll(async () => {
  vi.resetModules();
  ({ DeploymentRequestStatsPage } = await import("./deployment-request-stats-page"));
  ({ ResourceWatchProvider } = await import("@/resource-watch/resource-watch-provider"));
  ({ renderWithClients } = await import("@/test/render-with-clients"));
});

describe("DeploymentRequestStatsPage", () => {
  it("lists the deployment's attempts, each naming the route that sent it", async () => {
    const recent = new FakeRecentRequestsWatch();
    renderPage(recent);

    expect(await screen.findByText("Cedar A")).toBeVisible();
    await waitFor(() => expect(recent.requests).toHaveLength(1));
    expect(recent.requests[0].scope).toEqual({ case: "modelDeploymentId", value: "dep-a" });

    recent.push(
      snapshotEvent([
        recentRequest("r1", 20, {
          attempt: 2,
          elapsed: duration(1_000),
          inferenceRouteId: "route-a",
          modelDeploymentId: "dep-a",
          state: RecentInferenceRequestState.SUCCEEDED,
        }),
        recentRequest("r2", 10, {
          attempt: 1,
          elapsed: duration(500),
          inferenceRouteId: "route-gone",
          modelDeploymentId: "dep-a",
          state: RecentInferenceRequestState.FAILED,
        }),
      ]),
    );

    const table = await screen.findByRole("table", { name: "Attempts" });
    const rows = within(table).getAllByRole("row");
    expect(within(rows[0]).getAllByRole("columnheader")[2]).toHaveTextContent("Route");
    expect(
      rows.slice(1).map((row) => [cellsOf(row)[1].textContent, cellsOf(row)[2].textContent]),
    ).toEqual([
      ["Succeeded", "desk-assistant"],
      ["Failed", "Removed"],
    ]);
    expect(screen.getByRole("heading", { level: 2, name: "Attempts" })).toBeVisible();
  });
});

function renderPage(recent: FakeRecentRequestsWatch) {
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
            routes: [
              create(InferenceRouteViewSchema, {
                route: create(InferenceRouteSchema, {
                  enabled: true,
                  inferenceRouteId: "route-a",
                  name: "desk-assistant",
                }),
              }),
            ],
          }),
        ),
    },
  });
  const router = createMemoryRouter(
    [{ element: <DeploymentRequestStatsPage />, path: "/models/:modelDeploymentId/requests" }],
    { initialEntries: ["/models/dep-a/requests"] },
  );

  renderWithClients(
    <ResourceWatchProvider client={watch.client()}>
      <RouterProvider router={router} />
    </ResourceWatchProvider>,
    {
      metricsClient: metricsClientWith(
        staticWatch(() => queryResult({ series: [], stepCount: 15, stepSeconds: 60 })),
        recent.watch(),
      ),
    },
  );
}

function cellsOf(row: HTMLElement): HTMLTableCellElement[] {
  return [...(row as HTMLTableRowElement).cells];
}
