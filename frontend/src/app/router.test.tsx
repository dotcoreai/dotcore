import { create } from "@bufbuild/protobuf";
import { EmptySchema } from "@bufbuild/protobuf/wkt";
import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { createMemoryRouter, matchRoutes, RouterProvider } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";

import type { ApplicationClient } from "@/api/application-client";
import type { MetricsClient } from "@/api/metrics-client";
import type { ModelClient } from "@/api/model-client";
import type { RouteClient } from "@/api/route-client";
import type { SiteClient } from "@/api/site-client";
import { routes } from "@/app/routes";
import { nodeMemoryPayload } from "@/features/memory/node-memory-test-support";
import {
  metricsClientWith,
  queryResult,
  staticWatch,
} from "@/features/metrics/metric-test-support";
import { RecentRequestsTable } from "@/features/metrics/recent-requests/recent-requests-table";
import {
  FakeRecentRequestsWatch,
  recentEpochMs,
  recentRequest,
  timestamp,
} from "@/features/metrics/recent-requests/recent-requests-test-support";
import {
  catalogModel,
  localDeployment,
  modelTarget,
  readableMachine,
} from "@/features/models/deployed/models-section-test-support";
import { ApplicationDeploymentSchema } from "@/gen/dotcore/application/v1/deployment_pb";
import {
  CreateApplicationDeploymentResponseSchema,
  GetApplicationDeploymentResponseSchema,
  ListApplicationDeploymentsResponseSchema,
  RemoveApplicationDeploymentResponseSchema,
} from "@/gen/dotcore/application/v1/service_pb";
import {
  ListEngineLinesResponseSchema,
  ListEngineReleasesResponseSchema,
  ListHardwareClassesResponseSchema,
  ListModelsResponseSchema,
  ListUpstreamModelTemplatesResponseSchema,
} from "@/gen/dotcore/catalog/v1/service_pb";
import { ListApplicationsResponseSchema } from "@/gen/dotcore/catalog/v1/service_pb";
import {
  FallbackGroupSchema,
  FallbackGroupSelection,
  InferenceRouteSchema,
  InferenceRouteViewSchema,
  ListRoutesResponseSchema,
} from "@/gen/dotcore/inference/v1/routes_pb";
import { RecentInferenceRequestState } from "@/gen/dotcore/metrics/v1/inference_request_pb";
import { ModelDeploymentIntentSchema } from "@/gen/dotcore/model/v1/deployment_pb";
import { ListModelDeploymentsResponseSchema } from "@/gen/dotcore/model/v1/service_pb";
import { ModelDeploymentStatus } from "@/gen/dotcore/model/v1/state_pb";
import {
  HardwareSnapshotSchema,
  HostFactsSchema,
  HostObservationSchema,
  ObservationUnavailableSchema,
} from "@/gen/dotcore/observation/v1/observation_pb";
import {
  CurrentHardwareSnapshotAvailabilitySchema,
  GetConsoleSettingsResponseSchema,
  GetHuggingFaceTokenStatusResponseSchema,
  ListConfiguredExecutionTargetsResponseSchema,
  ListHardwareSnapshotsResponseSchema,
  ListMachinesResponseSchema,
  MachineHardwareSnapshotSchema,
  MachineSchema,
} from "@/gen/dotcore/site/v1/service_pb";
import type { ResourcePayload } from "@/resource-watch/resource-watch";
import {
  FakeResourceWatch,
  hardwareSnapshotsPayload,
  type ResourceSources,
} from "@/test/fake-resource-watch";
import { fakeSiteClient } from "@/test/fake-site-client";
import { renderWithClients } from "@/test/render-with-clients";
import { setupUser } from "@/test/user";
import { ThemeProvider } from "@/theme/theme-provider";

const deterministicModelClient: ModelClient = {
  catalog: {
    listEngineLines: () => Promise.resolve(create(ListEngineLinesResponseSchema)),
    listEngineReleases: () => Promise.resolve(create(ListEngineReleasesResponseSchema)),
    listHardwareClasses: () => Promise.resolve(create(ListHardwareClassesResponseSchema)),
    listModels: () => Promise.resolve(create(ListModelsResponseSchema)),
    listUpstreamModelTemplates: () =>
      Promise.resolve(create(ListUpstreamModelTemplatesResponseSchema)),
  },
  model: {
    checkSharedModel: () => Promise.reject(new Error("check not configured")),
    listModelDeployments: () => Promise.resolve(create(ListModelDeploymentsResponseSchema)),
    listCatalogSupport: vi.fn(),
    listModelRecommendations: () => Promise.reject(new Error("not faked")),
    createModelDeployment: () => Promise.reject(new Error("load not configured")),
    removeModelDeployment: () => Promise.reject(new Error("unload not configured")),
    updateModelDeployment: () => Promise.reject(new Error("update not configured")),
    updateModelDeploymentMetadata: () => Promise.reject(new Error("metadata not configured")),
    pauseModel: () => Promise.reject(new Error("pause not configured")),
    resumeModel: () => Promise.reject(new Error("resume not configured")),
    revealModelDeploymentSecret: () => Promise.reject(new Error("reveal not configured")),
  },
};

const deterministicRouteClient: RouteClient = {
  route: {
    listRoutes: () => Promise.resolve(create(ListRoutesResponseSchema)),
    getRoute: vi.fn(),
    createRoute: vi.fn(),
    replaceRoute: vi.fn(),
    deleteRoute: vi.fn(),
  },
};

const deterministicSiteClient: SiteClient = {
  ...fakeSiteClient(),
  getHuggingFaceTokenStatus: () => Promise.resolve(create(GetHuggingFaceTokenStatusResponseSchema)),
  listConfiguredExecutionTargets: () =>
    Promise.resolve(create(ListConfiguredExecutionTargetsResponseSchema)),
};

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((resolvePromise) => {
    resolve = resolvePromise;
  });

  return { promise, resolve };
}

function availableMachine(machineId: string, displayName: string) {
  return create(MachineSchema, {
    currentHardwareSnapshotAvailability: create(CurrentHardwareSnapshotAvailabilitySchema, {
      availability: { case: "available", value: create(EmptySchema) },
    }),
    displayName,
    machineId,
  });
}

const deterministicApplicationClient: ApplicationClient = {
  catalog: {
    listApplications: () => Promise.resolve(create(ListApplicationsResponseSchema)),
  },
  application: {
    listApplicationTargets: () => Promise.reject(new Error("not faked")),
    getApplicationDeploymentDefaults: () => Promise.reject(new Error("not faked")),
    listApplicationDeployments: () =>
      Promise.resolve(create(ListApplicationDeploymentsResponseSchema)),
    getApplicationDeployment: () => Promise.resolve(create(GetApplicationDeploymentResponseSchema)),
    createApplicationDeployment: () =>
      Promise.resolve(create(CreateApplicationDeploymentResponseSchema)),
    removeApplicationDeployment: () =>
      Promise.resolve(create(RemoveApplicationDeploymentResponseSchema)),
    updateApplicationDeploymentMetadata: () => Promise.reject(new Error("metadata not configured")),
    pauseDeployment: () => Promise.reject(new Error("pause not configured")),
    resumeDeployment: () => Promise.reject(new Error("resume not configured")),
    revealApplicationDeploymentSecret: () => Promise.reject(new Error("reveal not configured")),
  },
  site: {
    listConfiguredExecutionTargets: () =>
      Promise.resolve(create(ListConfiguredExecutionTargetsResponseSchema)),
  },
};

function renderAt(
  initialEntry: string,
  applicationClient?: ApplicationClient,
  siteClient: SiteClient = deterministicSiteClient,
  routeClient: RouteClient = deterministicRouteClient,
  modelClient: ModelClient = deterministicModelClient,
  watched: Pick<ResourceSources, "hardwareSnapshots" | "machines"> = {},
  metricsClient?: MetricsClient,
) {
  const apps = applicationClient ?? deterministicApplicationClient;
  const watch = new FakeResourceWatch({
    sources: {
      applicationDeployments: () => apps.application.listApplicationDeployments({}),
      executionTargets: () => siteClient.listConfiguredExecutionTargets({}),
      hardwareSnapshots:
        watched.hardwareSnapshots ??
        (() => Promise.resolve(create(ListHardwareSnapshotsResponseSchema))),
      machines: watched.machines ?? (() => Promise.resolve(create(ListMachinesResponseSchema))),
      consoleSettings: () => Promise.resolve(create(GetConsoleSettingsResponseSchema)),
      modelDeployments: () => modelClient.model.listModelDeployments({}),
      nodeMemory: () => Promise.resolve(nodeMemoryPayload([])),
      routes: () => routeClient.route.listRoutes({}),
    },
  });
  const router = createMemoryRouter(routes, { initialEntries: [initialEntry] });

  renderWithClients(
    <ThemeProvider>
      <RouterProvider router={router} />
    </ThemeProvider>,
    {
      applicationClient,
      metricsClient,
      modelClient,
      resourceWatchClient: watch.client(),
      routeClient,
      siteClient,
    },
  );

  return { router, watch };
}
describe("application router", () => {
  it("renders the models route with the console shell, active navigation, and empty state", async () => {
    renderAt("/models");

    expect(screen.getByRole("banner")).toBeInTheDocument();
    expect(screen.getByRole("main")).toBeInTheDocument();

    const header = screen.getByRole("banner");
    expect(header).toHaveTextContent("dotcore");

    expect(screen.getByRole("link", { name: "Settings" })).toHaveAttribute("href", "/settings");
    expect(screen.getByRole("link", { name: "Overview" })).toHaveAttribute("href", "/overview");

    const machinesLink = screen.getByRole("link", { name: "Machines" });
    const modelsChildLink = screen.getByRole("link", { name: "Models" });
    expect(machinesLink).toHaveAttribute("href", "/machines");
    expect(modelsChildLink).toHaveAttribute("href", "/models");
    expect(modelsChildLink).toHaveAttribute("aria-current", "page");
    expect(machinesLink).not.toHaveAttribute("aria-current");

    expect(screen.getByRole("button", { name: "Open console menu" })).toBeVisible();

    const h1 = await screen.findByRole("heading", { level: 1, name: "Models" });
    expect(screen.getByRole("main")).toContainElement(h1);
    expectPageHeader(h1, modelsChildLink, "lucide-boxes");
    expect(await screen.findByText("No models running")).toBeVisible();
    expect(
      screen.getAllByRole("heading", { level: 2 }).map((heading) => heading.textContent),
    ).toEqual(["Inference", "Running"]);
    expect(screen.getByRole("heading", { level: 2, name: "Running" })).toHaveAttribute(
      "data-slot",
      "page-section-heading",
    );
    expect(screen.queryByRole("list", { name: "Catalog models" })).not.toBeInTheDocument();
  });

  it("renders the Catalog route in the Models section with its own navigation entry", async () => {
    renderAt("/models/catalog");

    const catalogLink = screen.getByRole("link", { name: "Catalog" });
    expect(catalogLink).toHaveAttribute("href", "/models/catalog");
    expect(catalogLink).toHaveAttribute("aria-current", "page");
    expect(screen.getByRole("link", { name: "Models" })).not.toHaveAttribute("aria-current");

    const h1 = await screen.findByRole("heading", { level: 1, name: "Catalog" });
    expect(screen.getByRole("main")).toContainElement(h1);
    expectPageHeader(h1, catalogLink, "lucide-library");
    expect(await screen.findByText("No models are available to deploy.")).toBeVisible();
    expect(screen.queryByRole("region", { name: "Memory" })).not.toBeInTheDocument();
    expect(screen.queryByRole("heading", { level: 2, name: "Running" })).not.toBeInTheDocument();
  });

  it("opens Settings from the footer and clears a draft when navigating back", async () => {
    const user = setupUser();
    const siteClient = {
      ...deterministicSiteClient,
      getHuggingFaceTokenStatus: vi.fn(() =>
        Promise.resolve(create(GetHuggingFaceTokenStatusResponseSchema, { configured: true })),
      ),
    };
    const { router } = renderAt("/preferences", undefined, siteClient);
    const settings = screen.getByRole("link", { name: "Settings" });

    await user.click(settings);
    expect(router.state.location.pathname).toBe("/settings");
    expect(settings).toHaveAttribute("aria-current", "page");
    expect(settings).toHaveAttribute("data-active");
    expect(await screen.findByText("Configured")).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Set" }));
    await user.type(screen.getByLabelText("Hugging Face token"), "hf_synthetic_unsubmitted");

    await act(() => router.navigate(-1));
    expect(await screen.findByRole("heading", { name: "Preferences", level: 1 })).toBeVisible();
    expect(settings).not.toHaveAttribute("aria-current");
    await act(() => router.navigate(1));
    expect(await screen.findByText("Configured")).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Set" }));
    expect(screen.getByLabelText("Hugging Face token")).toHaveValue("");
    expect(router.state.location.search).toBe("");
    expect(router.state.location.hash).toBe("");
    expect(siteClient.getHuggingFaceTokenStatus).toHaveBeenCalledTimes(2);
  });

  it("renders Settings at its own URL without opening Preferences or API keys", async () => {
    renderAt("/settings");
    expect(await screen.findByRole("heading", { name: "Settings", level: 1 })).toBeVisible();
    expect(screen.getByRole("heading", { name: "Model downloads", level: 2 })).toBeVisible();
    expect(screen.getByRole("link", { name: "Settings" })).toHaveAttribute("aria-current", "page");
    expect(screen.queryByRole("switch", { name: "Dark mode" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Create API key" })).not.toBeInTheDocument();
  });

  it.each([
    ["/models", "Models"],
    ["/models/catalog", "Catalog"],
    ["/routes", "Routes"],
    ["/routes/route-a/requests", "Routes"],
    ["/models/dep-1/requests", "Models"],
    ["/apps", "Apps"],
    ["/apps/catalog", "Catalog"],
  ])("marks exactly one navigation entry current on %s", (location, label) => {
    renderAt(location);

    expect(
      screen
        .getAllByRole("link")
        .filter((link) => link.getAttribute("aria-current") === "page")
        .map((link) => link.textContent),
    ).toEqual([label]);
  });

  it("renders Preferences with no current navigation entry and an Appearance dark mode switch", async () => {
    renderAt("/preferences");

    const h1 = await screen.findByRole("heading", { level: 1, name: "Preferences" });
    expect(screen.getByRole("main")).toContainElement(h1);
    expect(h1.querySelector("svg")).toHaveClass("lucide-sliders-horizontal");
    expect(screen.getByRole("heading", { level: 2, name: "Appearance" })).toBeVisible();
    expect(screen.getByRole("switch", { name: "Dark mode" })).toBeVisible();
    expect(
      screen.getAllByRole("link").filter((link) => link.getAttribute("aria-current") === "page"),
    ).toEqual([]);
  });

  it("shows the simulated latency indicator in the header while the developer setting is on", async () => {
    const user = setupUser();
    renderAt("/preferences");

    const latencySwitch = await screen.findByRole("switch", { name: "Simulate API latency" });
    expect(screen.queryByRole("link", { name: /Simulated latency/ })).not.toBeInTheDocument();

    await user.click(latencySwitch);
    expect(
      screen.getByRole("link", { name: "Simulated latency 500–2000 ms. Open preferences" }),
    ).toHaveAttribute("href", "/preferences");

    const maximum = screen.getByRole("spinbutton", { name: "Maximum delay (ms)" });
    await user.clear(maximum);
    await user.type(maximum, "3000");
    await user.tab();
    expect(
      screen.getByRole("link", { name: "Simulated latency 500–3000 ms. Open preferences" }),
    ).toBeVisible();

    await user.click(latencySwitch);
    expect(screen.queryByRole("link", { name: /Simulated latency/ })).not.toBeInTheDocument();
  });

  it("opens Preferences from the profile menu and keeps its dark mode switch in sync", async () => {
    const user = setupUser();
    const { router } = renderAt("/machines");

    await user.click(screen.getByRole("button", { name: "Open console menu" }));
    await user.click(screen.getByRole("menuitem", { name: "Preferences" }));

    await screen.findByRole("heading", { level: 1, name: "Preferences" });
    expect(router.state.location.pathname).toBe("/preferences");

    const darkModeSwitch = screen.getByRole("switch", { name: "Dark mode" });
    const before = darkModeSwitch.getAttribute("aria-checked");
    await user.click(darkModeSwitch);
    expect(darkModeSwitch).toHaveAttribute("aria-checked", before === "true" ? "false" : "true");

    await user.click(screen.getByRole("button", { name: "Open console menu" }));
    expect(screen.getByRole("menuitemcheckbox", { name: "Dark mode" })).toHaveAttribute(
      "aria-checked",
      before === "true" ? "false" : "true",
    );
  });

  it("does not register the unsupported route-management pathname", () => {
    expect(matchRoutes(routes, "/models/router")).toBeNull();
  });

  it("shows the console not-found screen for an address with no console page", () => {
    renderAt("/no-such-page");

    expect(screen.getByRole("heading", { level: 1, name: "Page not found" })).toBeVisible();
    expect(screen.getByText("There's no page at this address.")).toBeVisible();
    expect(screen.getByRole("link", { name: "Back to home" })).toHaveAttribute("href", "/");
    expect(screen.getByRole("banner")).toHaveTextContent("dotcore");
    expect(screen.queryByText("Error details")).not.toBeInTheDocument();
    expect(screen.queryByText(/Unexpected Application Error/)).not.toBeInTheDocument();
  });

  it("routes the Routes destination to route management", async () => {
    renderAt("/routes");

    expect(screen.getByRole("banner")).toBeInTheDocument();

    const routesLink = screen.getByRole("link", { name: "Routes" });
    expect(routesLink).toHaveAttribute("href", "/routes");
    expect(routesLink).toHaveAttribute("aria-current", "page");
    expect(routesLink).toHaveAttribute("data-active", "");
    const modelsGroup = screen.getByRole("button", { name: "Models" });
    expect(modelsGroup).toHaveAttribute("aria-expanded", "false");
    expect(modelsGroup).not.toHaveAttribute("data-active");

    const h1 = await screen.findByRole("heading", { level: 1, name: "Routes" });
    expect(screen.getByRole("main")).toContainElement(h1);
    expectPageHeader(h1, routesLink, "lucide-route");
    expect(screen.getByRole("heading", { level: 2, name: "Routes" })).toHaveAttribute(
      "data-slot",
      "page-section-heading",
    );
    expect(screen.queryByText("This page is not yet built.")).not.toBeInTheDocument();
    expect(await screen.findAllByRole("button", { name: "Create route" })).toHaveLength(2);
  });

  it("integrates Routes route management with the configured clients and inspector", async () => {
    const user = setupUser();
    const routeClient: RouteClient = {
      route: {
        ...deterministicRouteClient.route,
        listRoutes: vi.fn(() =>
          Promise.resolve(
            create(ListRoutesResponseSchema, {
              routes: [
                create(InferenceRouteViewSchema, {
                  route: create(InferenceRouteSchema, {
                    inferenceRouteId: "router-route",
                    name: "production",
                    enabled: true,
                    fallbackGroups: [
                      create(FallbackGroupSchema, {
                        selection: FallbackGroupSelection.SINGLE,
                        modelDeploymentIds: ["deployment-a"],
                      }),
                    ],
                    generation: 3n,
                  }),
                }),
              ],
            }),
          ),
        ),
      },
    };
    renderAt("/routes", undefined, deterministicSiteClient, routeClient);

    expect(await screen.findByRole("row", { name: "production" })).toBeVisible();
    expect(routeClient.route.listRoutes).toHaveBeenCalledWith({});
    await user.click(screen.getByRole("row", { name: "production" }));
    const inspector = screen.getByTestId("route-inspector");
    expect(screen.getByTestId("inspector-content")).toContainElement(inspector);
    expect(inspector).not.toHaveTextContent("production");
    expect(screen.getByRole("button", { name: "Connect" })).toBeVisible();
    expect(screen.getByRole("button", { name: "More actions" })).toBeVisible();
  });

  it("opens a route's request stats from its inspector and returns to it as a panel", async () => {
    const user = setupUser();
    const routeClient: RouteClient = {
      route: {
        ...deterministicRouteClient.route,
        listRoutes: () =>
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
    };
    const { router } = renderAt(
      "/routes?panel=routes%2Froute%3Aroute-a",
      undefined,
      deterministicSiteClient,
      routeClient,
      deterministicModelClient,
      {},
      requestStatsMetricsClient(),
    );

    await user.click(await screen.findByRole("link", { name: "Open request stats" }));

    expect(await screen.findByRole("heading", { level: 1, name: "Request stats" })).toBeVisible();
    expect(router.state.location.pathname + router.state.location.search).toBe(
      "/routes/route-a/requests?range=15m",
    );
    expect(await screen.findByText("desk-assistant")).toBeVisible();
    expect(screen.getByRole("link", { name: "Routes" })).toHaveAttribute("data-active", "");
    expect(screen.queryByTestId("route-inspector")).not.toBeInTheDocument();

    const plot = await screen.findByRole("group", { name: "Time to first token history plot" });
    act(() => plot.focus());
    await user.keyboard("{Home}{Enter}");
    expect(await screen.findByRole("button", { name: "Show every request again" })).toBeVisible();
    await user.click(screen.getByRole("radio", { name: "6h" }));
    expect(router.state.location.search).toBe("?range=6h");
    expect(
      screen.queryByRole("button", { name: "Show every request again" }),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole("radio", { name: "15m" }));
    expect(
      screen.queryByRole("button", { name: "Show every request again" }),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole("radio", { name: "6h" }));
    await user.click(screen.getByRole("button", { name: "Show as panel" }));

    await waitFor(() =>
      expect(router.state.location.pathname + router.state.location.search).toBe(
        "/routes?panel=routes%2Froute%3Aroute-a",
      ),
    );
    expect(await screen.findByTestId("route-inspector")).toBeVisible();

    // Forward and back again, as the browser buttons do.
    await act(() => router.navigate(1));
    expect(await screen.findByRole("heading", { level: 1, name: "Request stats" })).toBeVisible();
    await act(() => router.navigate(-1));
    expect(await screen.findByTestId("route-inspector")).toBeVisible();
  });

  it("returns to the deployment inspector after changing the request stats range", async () => {
    const user = setupUser();
    const modelClient: ModelClient = {
      ...deterministicModelClient,
      model: {
        ...deterministicModelClient.model,
        listModelDeployments: () =>
          Promise.resolve(
            create(ListModelDeploymentsResponseSchema, {
              deployments: [
                localDeployment("dep-1", catalogModel("qwen", "Qwen", []), {
                  status: ModelDeploymentStatus.READY,
                }),
              ],
            }),
          ),
      },
    };
    const { router } = renderAt(
      "/models?panel=models%2Fdeployment%3Adep-1",
      undefined,
      deterministicSiteClient,
      deterministicRouteClient,
      modelClient,
      {},
      requestStatsMetricsClient(),
    );

    await user.click(await screen.findByRole("link", { name: "Open request stats" }));
    await user.click(await screen.findByRole("radio", { name: "6h" }));
    expect(router.state.location.search).toBe("?range=6h");
    await user.click(screen.getByRole("button", { name: "Show as panel" }));
    await waitFor(() =>
      expect(router.state.location.search).toBe("?panel=models%2Fdeployment%3Adep-1"),
    );
    expect(router.state.historyAction).toBe("POP");
  });

  it("exposes local dates for request starts and both interval bounds", () => {
    const first = recentEpochMs;
    const second = first + 86_400_000;
    const format = (epochMs: number) =>
      new Date(epochMs).toLocaleString(undefined, {
        year: "numeric",
        month: "short",
        day: "numeric",
        hour: "2-digit",
        hourCycle: "h23",
        minute: "2-digit",
        second: "2-digit",
      });
    const rows = [0, 86_400].map((offset) =>
      recentRequest(String(offset), offset, {
        finishedAt: timestamp(first + offset * 1000 + 1000),
        state: RecentInferenceRequestState.SUCCEEDED,
      }),
    );
    renderWithClients(
      <RecentRequestsTable
        counterpart={() => "Deployment"}
        interval={{ startMs: first, endMs: second + 60_000 }}
        onClearInterval={() => {}}
        read={{ connection: "live", requests: { clockOffsetMs: 0, coverage: undefined, rows } }}
        scope={{ id: "route-a", kind: "route" }}
        serverNowMs={second}
      />,
    );

    expect(screen.getByRole("cell", { name: format(first) })).toBeInTheDocument();
    expect(screen.getByRole("cell", { name: format(second) })).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Show every request again" }),
    ).toHaveAccessibleDescription(`Finished ${format(first)}–${format(second + 60_000)}`);
  });

  it("loads a deployment's request stats directly and opens its inspector in place as a panel", async () => {
    const user = setupUser();
    const modelClient: ModelClient = {
      ...deterministicModelClient,
      model: {
        ...deterministicModelClient.model,
        listModelDeployments: () =>
          Promise.resolve(
            create(ListModelDeploymentsResponseSchema, {
              deployments: [
                localDeployment("dep-1", catalogModel("qwen", "Qwen", []), {
                  status: ModelDeploymentStatus.READY,
                }),
              ],
            }),
          ),
      },
    };
    const { router } = renderAt(
      "/models/dep-1/requests",
      undefined,
      deterministicSiteClient,
      deterministicRouteClient,
      modelClient,
      {},
      requestStatsMetricsClient(),
    );

    expect(await screen.findByRole("heading", { level: 1, name: "Request stats" })).toBeVisible();
    expect(await screen.findByText("Qwen")).toBeVisible();
    expect(screen.getByRole("link", { name: "Models" })).toHaveAttribute("data-active", "");

    await user.click(screen.getByRole("button", { name: "Show as panel" }));

    await waitFor(() =>
      expect(router.state.location.pathname + router.state.location.search).toBe(
        "/models?panel=models%2Fdeployment%3Adep-1",
      ),
    );
    expect(router.state.historyAction).toBe("REPLACE");
  });

  it("names a Routes panel's application deployment parent and returns to it", async () => {
    const user = setupUser();
    const deployment = create(ApplicationDeploymentSchema, {
      applicationDeploymentId: "app-deployment-1",
      applicationDeploymentName: "Team chat",
    });
    const getApplicationDeployment = vi.fn(() =>
      Promise.resolve(create(GetApplicationDeploymentResponseSchema, { deployment })),
    );
    const applicationClient: ApplicationClient = {
      ...deterministicApplicationClient,
      application: {
        ...deterministicApplicationClient.application,
        getApplicationDeployment,
        // The Apps page keeps a deployment panel only for a deployment it lists.
        listApplicationDeployments: () =>
          Promise.resolve(
            create(ListApplicationDeploymentsResponseSchema, { deployments: [deployment] }),
          ),
      },
    };
    const routeClient: RouteClient = {
      route: {
        ...deterministicRouteClient.route,
        listRoutes: () =>
          Promise.resolve(
            create(ListRoutesResponseSchema, {
              routes: [
                create(InferenceRouteViewSchema, {
                  route: create(InferenceRouteSchema, {
                    inferenceRouteId: "route-a",
                    name: "selected",
                    enabled: true,
                  }),
                }),
              ],
            }),
          ),
      },
    };
    const { router } = renderAt(
      "/routes?panel=apps%2Fdeployment%3Aapp-deployment-1&panel=routes%2Froute%3Aroute-a",
      applicationClient,
      deterministicSiteClient,
      routeClient,
    );

    await user.click(await screen.findByRole("button", { name: "Back to Team chat" }));

    await waitFor(() =>
      expect(router.state.location.pathname + router.state.location.search).toBe(
        "/apps?panel=apps%2Fdeployment%3Aapp-deployment-1",
      ),
    );
    expect(getApplicationDeployment).toHaveBeenCalledWith(
      { applicationDeploymentId: "app-deployment-1" },
      expect.anything(),
    );
  });

  it("renders the Apps route with active navigation and the installed empty state", async () => {
    renderAt("/apps", deterministicApplicationClient);

    expect(screen.getByRole("link", { name: "Apps" })).toHaveAttribute("aria-current", "page");
    const h1 = await screen.findByRole("heading", { level: 1, name: "Apps" });
    expectPageHeader(h1, screen.getByRole("link", { name: "Apps" }), "lucide-layout-grid");
    expect(screen.getByText("No applications deployed")).toBeVisible();
    expect(
      screen.queryByText("No applications are available in the catalog."),
    ).not.toBeInTheDocument();
  });

  it("renders the Apps Catalog route in the Apps section with its own navigation entry", async () => {
    renderAt("/apps/catalog", deterministicApplicationClient);

    const catalogLink = screen.getByRole("link", { name: "Catalog" });
    expect(catalogLink).toHaveAttribute("href", "/apps/catalog");
    expect(catalogLink).toHaveAttribute("aria-current", "page");
    expect(screen.getByRole("link", { name: "Apps" })).not.toHaveAttribute("aria-current");

    const h1 = await screen.findByRole("heading", { level: 1, name: "Catalog" });
    expect(screen.getByRole("main")).toContainElement(h1);
    expectPageHeader(h1, catalogLink, "lucide-library");
    expect(await screen.findByText("No applications are available in the catalog.")).toBeVisible();
    expect(screen.queryByText("No applications deployed")).not.toBeInTheDocument();
  });

  it("renders the Overview route with active navigation", async () => {
    renderAt("/overview");

    const h1 = await screen.findByRole("heading", { level: 1, name: "Overview" });
    const overviewLink = screen.getByRole("link", { name: "Overview" });
    expect(overviewLink).toHaveAttribute("aria-current", "page");
    expectPageHeader(h1, overviewLink, "lucide-layout-dashboard");
  });

  it("reads the overview's metrics through the client the routes were created with", async () => {
    const watchMetrics = vi.fn(staticWatch(() => queryResult({ series: [], stepCount: 1 })));
    renderAt(
      "/overview",
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
      metricsClientWith(watchMetrics),
    );

    // The page stream and the machines' "now" stream.
    await waitFor(() => expect(watchMetrics).toHaveBeenCalledTimes(2));
    expect(
      watchMetrics.mock.calls.flatMap(([request]) =>
        (request.queries ?? []).map((entry) => entry.query?.metric),
      ),
    ).toContain("router.requests");
  });

  it("renders the Machines route with active navigation and configured-machine empty state", async () => {
    const user = setupUser();
    renderAt("/machines");

    expect(screen.getByRole("link", { name: "Machines" })).toHaveAttribute("aria-current", "page");
    const h1 = await screen.findByRole("heading", { level: 1, name: "Machines" });
    expectPageHeader(h1, screen.getByRole("link", { name: "Machines" }), "lucide-server");
    expect(await screen.findByText("No machines are configured for this site.")).toBeVisible();

    const modelsGroup = screen.getByRole("button", { name: "Models" });
    expect(modelsGroup).toHaveAttribute("aria-expanded", "false");
    expect(modelsGroup).not.toHaveAttribute("data-active");
    await user.click(modelsGroup);
    await user.click(screen.getByRole("link", { name: "Models" }));

    expect(await screen.findByRole("heading", { level: 1, name: "Models" })).toBeVisible();
    expect(screen.getByRole("link", { name: "Models" })).toHaveAttribute("aria-current", "page");
    expect(screen.getByRole("link", { name: "Machines" })).not.toHaveAttribute("aria-current");
  });

  it("renders exact machine inventory before the selected snapshot resolves, then shows its detail", async () => {
    const pendingSnapshot = deferred<ResourcePayload<"hardwareSnapshots">>();
    const machines = [
      create(MachineSchema, {
        currentHardwareSnapshotAvailability: create(CurrentHardwareSnapshotAvailabilitySchema, {
          availability: {
            case: "unavailable",
            value: create(ObservationUnavailableSchema, {
              code: "CURRENT_HARDWARE_SNAPSHOT_UNAVAILABLE",
              message: "A current hardware snapshot is unavailable for this machine.",
            }),
          },
        }),
        displayName: "Remote machine",
        machineId: "remote",
      }),
      availableMachine("local", "Local machine"),
    ];
    const siteClient: SiteClient = {
      ...fakeSiteClient(),
      listConfiguredExecutionTargets: vi.fn(() =>
        Promise.resolve(create(ListConfiguredExecutionTargetsResponseSchema)),
      ),
    };

    renderAt(
      "/machines",
      deterministicApplicationClient,
      siteClient,
      deterministicRouteClient,
      deterministicModelClient,
      {
        hardwareSnapshots: () => pendingSnapshot.promise,
        machines: () => Promise.resolve(create(ListMachinesResponseSchema, { machines })),
      },
    );

    const inventory = await screen.findByRole("table", { name: "Machine inventory" });
    expect(within(inventory).getAllByRole("row")).toHaveLength(3);

    fireEvent.click(within(inventory).getByRole("row", { name: "Local machine" }));
    expect(
      await screen.findByRole("complementary", { name: "Local machine" }),
    ).not.toHaveTextContent("Loading current hardware snapshot…");

    await act(async () => {
      pendingSnapshot.resolve(
        hardwareSnapshotsPayload({
          local: create(MachineHardwareSnapshotSchema, {
            snapshot: create(HardwareSnapshotSchema, {
              host: create(HostObservationSchema, {
                result: {
                  case: "facts",
                  value: create(HostFactsSchema, {
                    availableMemoryBytes: 34359738368n,
                    cpuCount: 16,
                    hostName: "route-host",
                    operatingSystemOrKernel: "Linux 6.12",
                    filesystems: [{ fstype: "ext4", mountpoint: "/", sizeBytes: 1099511627776n }],
                    totalMemoryBytes: 68719476736n,
                  }),
                },
              }),
            }),
          }),
        }),
      );
      await Promise.resolve();
    });

    const inspector = screen.getByRole("complementary", { name: "Local machine" });
    await waitFor(() => expect(inspector).toHaveTextContent("route-host"));
    expect(inspector).toHaveTextContent("Linux 6.12");
    expect(inspector).not.toHaveTextContent("Loading current hardware snapshot…");
  });

  it("keeps a panel open as it moves between pages, named from the lists the pages share", async () => {
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const deployment = localDeployment("deployment-a", gemma, {
      status: ModelDeploymentStatus.READY,
    });
    deployment.intent = create(ModelDeploymentIntentSchema, {
      placement: { executionTargetId: "spark-gpu", siteNodeId: "spark-01" },
    });
    const siteClient: SiteClient = {
      ...deterministicSiteClient,
      listConfiguredExecutionTargets: () =>
        Promise.resolve(
          create(ListConfiguredExecutionTargetsResponseSchema, {
            executionTargets: [modelTarget("spark-01", "spark-gpu", "NVIDIA GB10", "Spark one")],
          }),
        ),
    };
    const modelClient: ModelClient = {
      ...deterministicModelClient,
      catalog: {
        ...deterministicModelClient.catalog,
        listModels: () => Promise.resolve(create(ListModelsResponseSchema, { models: [gemma] })),
      },
      model: {
        ...deterministicModelClient.model,
        listModelDeployments: () =>
          Promise.resolve(
            create(ListModelDeploymentsResponseSchema, { deployments: [deployment] }),
          ),
      },
    };
    const { router, watch } = renderAt(
      "/models?panel=models%2Fdeployment%3Adeployment-a",
      deterministicApplicationClient,
      siteClient,
      deterministicRouteClient,
      modelClient,
      {
        machines: () =>
          Promise.resolve(
            create(ListMachinesResponseSchema, {
              machines: [readableMachine("spark-01", "Spark one")],
            }),
          ),
      },
    );

    const placement = await screen.findByRole("link", { name: "Spark one / NVIDIA GB10" });
    fireEvent.click(placement);

    // The machine's page opens the panel from the URL, named from the machines the pages share.
    await waitFor(() => expect(router.state.location.pathname).toBe("/machines"));
    expect(screen.getByRole("complementary", { name: "Spark one" })).toBeVisible();
    expect(await screen.findByRole("region", { name: "Execution targets" })).toBeVisible();
    // The machines page watches the lists its panels and overview show, the node memory its
    // memory rows draw, plus the routes the console's marker colors are assigned from.
    await waitFor(() =>
      expect(watch.watchedKinds().sort()).toEqual([
        "applicationDeployments",
        "consoleSettings",
        "executionTargets",
        "hardwareSnapshots",
        "machines",
        "modelDeployments",
        "nodeMemory",
        "routes",
      ]),
    );

    await act(async () => {
      await router.navigate(-1);
    });

    // Back to the deployment keeps the panel, named and filled from the shared model deployments.
    expect(router.state.location.pathname).toBe("/models");
    expect(await screen.findByRole("region", { name: "Deployment" })).toBeVisible();
  });
});

/**
 * Asserts a visible page heading inside the shared page header, led by the same decorative icon as
 * its sidebar entry.
 */
function expectPageHeader(heading: HTMLElement, sidebarEntry: HTMLElement, iconClass: string) {
  expect(heading).toBeVisible();
  expect(heading).not.toHaveClass("sr-only");
  expect(heading.closest('[data-slot="page-header"]')).not.toBeNull();

  const icon = heading.querySelector("svg");
  const sidebarIcon = sidebarEntry.querySelector("svg");
  expect(icon).toHaveAttribute("aria-hidden", "true");
  expect(lucideClasses(icon)).toContain(iconClass);
  expect(lucideClasses(icon)).toEqual(lucideClasses(sidebarIcon));
}

function lucideClasses(element: Element | null): string[] {
  return Array.from(element?.classList ?? []).filter((name) => name.startsWith("lucide-"));
}

/** A metrics store with no samples whose recent requests watch never answers. */
function requestStatsMetricsClient(): MetricsClient {
  return metricsClientWith(
    staticWatch(() => queryResult({ series: [], stepCount: 15, stepSeconds: 60 })),
    new FakeRecentRequestsWatch().watch(),
  );
}
