import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { TimestampSchema } from "@bufbuild/protobuf/wkt";
import { Code, ConnectError } from "@connectrpc/connect";
import { act, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { MetricsClient } from "@/api/metrics-client";
import type { ModelClient } from "@/api/model-client";
import type { ModelShareClient } from "@/api/model-share-client";
import { projectModelSnapshot } from "@/domain/model-projection";
import { workstationSnapshot } from "@/features/memory/machine-test-support";
import {
  counterPoint,
  distributionPoint,
  gaugePoint,
  metricsClientWith,
  metricSeries,
  queryResult,
  staticWatch,
} from "@/features/metrics/metric-test-support";
import {
  CreateModelShareResponseSchema,
  ModelShareSchema,
  ModelShareViewSchema,
} from "@/gen/dotcore/access/v1/model_shares_pb";
import { ModelArtifactSchema, ModelSchema } from "@/gen/dotcore/catalog/v1/model_pb";
import { ListModelsResponseSchema } from "@/gen/dotcore/catalog/v1/service_pb";
import { AcceleratorMemoryObservationSchema } from "@/gen/dotcore/deployment/v1/accelerator_memory_pb";
import {
  InferenceRouteAvailabilitySchema,
  InferenceRouteSchema,
  InferenceRouteViewSchema,
  ListRoutesResponseSchema,
} from "@/gen/dotcore/inference/v1/routes_pb";
import {
  type ModelDeployment,
  ModelDeploymentDesiredState,
  ModelDeploymentIntentSchema,
  ModelDeploymentSchema,
  ModelDeploymentSnapshotSchema,
  UpstreamModelDeploymentSnapshotSchema,
  UpstreamModelDesiredConfigurationSchema,
} from "@/gen/dotcore/model/v1/deployment_pb";
import { RemoveModelDeploymentResponseSchema } from "@/gen/dotcore/model/v1/service_pb";
import {
  ModelDeploymentProgressUnit,
  ModelDeploymentStateSchema,
  ModelDeploymentStatus,
  ModelDeploymentStep,
} from "@/gen/dotcore/model/v1/state_pb";
import {
  SchedulingRuleMemberStatusSchema,
  type SchedulingRuleView,
  SchedulingRuleViewSchema,
} from "@/gen/dotcore/scheduling/v1/rules_pb";
import { productionTiming, setTiming } from "@/lib/timing";
import { expectHeadingOutline } from "@/test/heading-outline";
import { chooseMoreAction } from "@/test/inspector-actions";
import { setupUser } from "@/test/user";

import {
  catalogModel,
  currentLocation,
  localDeployment,
  modelTarget,
  readableMachine,
  renderModelsSection,
  unifiedSnapshot,
  upstreamDeployment,
  upstreamTemplate,
} from "./models-section-test-support";

vi.mock("uplot", () => ({
  default: class {
    setData = vi.fn();
    redraw = vi.fn();
    setSize = vi.fn();
    destroy = vi.fn();
  },
}));

afterEach(() => {
  vi.useRealTimers();
});
describe("ModelsPage data contract", () => {
  it("keeps the catalog model independent from local deployment state", () => {
    const model = create(ModelSchema, {
      modelId: "model-1",
      displayName: "Model",
    });
    const snapshot = projectModelSnapshot([model], []);
    expect(snapshot.availableModels).toEqual([model]);
    expect(snapshot.runningModels).toEqual([]);
  });
});

describe("ModelsPage table", () => {
  it("reads h1 page, then h2 sections with no skipped level", async () => {
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    renderModelsSection({
      models: [gemma],
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
    });
    await waitFor(() => {
      // Inference holds its place while metrics are read, so it heads the page from the start.
      expect(screen.getAllByRole("heading", { level: 2 }).map((h) => h.textContent)).toEqual([
        "Inference",
        "Running",
      ]);
      expectHeadingOutline(document.body, [1, 2, 2]);
    });
    const deploy = screen.getByRole("link", { name: "Deploy" });
    expect(deploy).toHaveAttribute("href", "/models/catalog");
    expect(deploy.querySelector("svg")).toHaveClass("lucide-rocket");
  });

  it("states a failed read in a notice where the running models go", async () => {
    const failed = Promise.reject(new ConnectError("backend down", Code.Unavailable));
    failed.catch(() => undefined);
    renderModelsSection({ modelsResponse: failed });

    const notice = await screen.findByRole("alert");
    expect(notice).toHaveAttribute("data-slot", "notice");
    expect(notice).toHaveTextContent(
      "The catalog or model service is unavailable. Check that the backend is running and try again.",
    );
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    expect(screen.queryByText("No models running")).not.toBeInTheDocument();
  });

  it("shows no Catalog section; the Catalog has its own page", async () => {
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    renderModelsSection({ models: [gemma], templates: [upstreamTemplate()] });

    expect(await screen.findByText("No models running")).toBeVisible();
    expect(screen.queryByRole("heading", { name: "Catalog" })).not.toBeInTheDocument();
    expect(screen.queryByRole("list", { name: "Catalog models" })).not.toBeInTheDocument();
    expect(screen.queryByRole("article", { name: "Gemma" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Upstream model/ })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Connect upstream" })).not.toBeInTheDocument();
  });

  it("delays initial feedback and holds completed Models content for the minimum", async () => {
    setTiming(productionTiming);
    vi.useFakeTimers();
    let resolveModels!: (
      response: Awaited<ReturnType<ModelClient["catalog"]["listModels"]>>,
    ) => void;
    const modelsResponse = new Promise<Awaited<ReturnType<ModelClient["catalog"]["listModels"]>>>(
      (resolve) => {
        resolveModels = resolve;
      },
    );
    const { client } = renderModelsSection({ modelsResponse });

    expect(screen.queryByText("Loading models…")).not.toBeInTheDocument();
    expect(client.catalog.listModels).toHaveBeenCalledTimes(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(productionTiming.loadingRevealMs);
    });
    expect(client.model.listModelDeployments).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("status")).toHaveTextContent("Loading models…");

    await act(async () => {
      resolveModels(create(ListModelsResponseSchema));
      await Promise.resolve();
    });
    expect(screen.getByRole("status")).toHaveTextContent("Loading models…");
    expect(screen.queryByText("No models running")).not.toBeInTheDocument();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(productionTiming.loadingMinimumVisibleMs);
    });
    expect(screen.queryByText("Loading models…")).not.toBeInTheDocument();
    expect(screen.getByText("No models running")).toBeVisible();
  });
  it("shows each deployment's name, status, machine, requests and VRAM", async () => {
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const qwen = catalogModel("qwen", "Qwen", ["default"]);
    const template = upstreamTemplate();
    const provider = upstreamDeployment(template, ModelDeploymentStatus.READY);
    provider.upstreamDesiredConfiguration = create(UpstreamModelDesiredConfigurationSchema, {
      boundary: { trustDomain: "provider.example" },
    });
    const friend = upstreamDeployment(template, ModelDeploymentStatus.READY);
    friend.modelDeploymentId = "upstream-friend";
    friend.modelDeploymentName = "Friend gemma";
    friend.upstreamDesiredConfiguration = create(UpstreamModelDesiredConfigurationSchema, {
      boundary: { trustDomain: "friend.example" },
      endpoint: { tailcatAddress: "tcp-address-credential" },
    });
    renderModelsSection({
      deployments: [
        placedDeployment(
          localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
          "gpu1",
          [["GPU-0", 4n * GiB]],
        ),
        placedDeployment(
          localDeployment("deployment-b", qwen, { status: ModelDeploymentStatus.READY }),
          "gpu1",
          [
            ["GPU-0", 2n * GiB],
            ["GPU-1", 1n * GiB],
          ],
        ),
        placedDeployment(
          localDeployment("deployment-c", gemma, {
            status: ModelDeploymentStatus.FAILED,
            failure: { message: "Engine exited" },
          }),
        ),
        provider,
        friend,
      ],
      machines: [readableMachine("gpu1", "Workstation")],
      metricsClient: trafficWatch().client,
      models: [gemma, qwen],
      templates: [template],
    });

    const table = await screen.findByRole("table", { name: "Running models" });
    await waitFor(() =>
      expect(rowTexts(table)).toEqual([
        "Friend gemma / Friend's model | Ready | Friend | 0 | — | ",
        "Gemma / Gemma · Q8_0 | Ready | Workstation | 3 | 4 GiB | ",
        "Gemma / Gemma · Q8_0 | Failed | — | 0 | — | ",
        "Private model / External · provider.example | Ready | Upstream | 1 | — | ",
        "Qwen / Qwen · Q8_0 | Ready | Workstation | 0 | 3 GiB | ",
      ]),
    );
    expect(headerTexts(table)).toEqual([
      "Deployment",
      "Status",
      "Machine",
      "Requests",
      "VRAM",
      "Actions",
    ]);
    // Same-named deployments and upstream ones name their id, so each row reads apart.
    expect(screen.getByRole("row", { name: "Gemma (deployment-a)" })).toBeVisible();
    expect(screen.getByRole("row", { name: "Private model (upstream-new)" })).toBeVisible();
    // The failure message rides the status badge's tooltip, not the row.
    const failed = screen.getByRole("row", { name: "Gemma (deployment-c)" });
    expect(failed.querySelector('[data-slot="badge"]')).toHaveAttribute("title", "Engine exited");
    expect(within(failed).queryByText("Engine exited")).not.toBeInTheDocument();
  });

  it("offers generated tokens, token generation and time to first token in the View menu", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    renderModelsSection({
      deployments: [
        placedDeployment(
          localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
        ),
      ],
      metricsClient: trafficWatch().client,
      models: [gemma],
    });

    const table = await screen.findByRole("table", { name: "Running models" });
    await user.click(screen.getByRole("button", { name: "View" }));
    const menu = await screen.findByRole("menu");
    const hidden = ["Generated tokens", "Token generation", "Time to first token"];
    for (const label of hidden) {
      expect(within(menu).getByRole("menuitemcheckbox", { name: label })).not.toBeChecked();
    }

    for (const label of hidden) {
      await user.click(
        within(screen.getByRole("menu")).getByRole("menuitemcheckbox", { name: label }),
      );
    }
    await user.keyboard("{Escape}");

    expect(headerTexts(table).slice(-4, -1)).toEqual(hidden);
    await waitFor(() =>
      expect(rowTexts(table)).toEqual([
        "Gemma / Gemma · Q8_0 | Ready | — | 3 | — | 30 | 50 tokens/s | 250 ms | ",
      ]),
    );
  });

  it("opens a row's panel on click, Enter or Space, marks it selected, and returns focus on close", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const { router } = renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      models: [gemma],
    });

    for (const open of ["click", "{Enter}", " "]) {
      const row = await screen.findByRole("row", { name: "Gemma" });
      if (open === "click") {
        await user.click(row);
      } else {
        row.focus();
        await user.keyboard(open);
      }

      const panel = await screen.findByRole("complementary", { name: "Gemma" });
      expect(currentLocation(router)).toBe("/models?panel=models%2Fdeployment%3Adeployment-a");
      expect(row).toHaveAttribute("data-state", "selected");
      expect(row).toHaveAttribute("aria-controls", panel.id);

      await user.click(within(panel).getByRole("button", { name: /^Close/ }));
      await waitFor(() => expect(panel).not.toBeInTheDocument());
      expect(row).toHaveFocus();
      expect(row).not.toHaveAttribute("data-state");
    }
  });

  it("names a transitioning state the same way in the row and in its inspector", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    renderModelsSection({
      models: [gemma],
      deployments: [
        localDeployment("deployment-a", gemma, {
          status: ModelDeploymentStatus.DOWNLOADING,
          statusMessage: "Downloading model artifacts",
          progress: {
            percent: 40,
            completed: 40n,
            total: 100n,
            unit: ModelDeploymentProgressUnit.BYTES,
          },
          steps: {
            current: 1,
            steps: [
              ModelDeploymentStep.CHECKING_ARTIFACTS,
              ModelDeploymentStep.DOWNLOADING_ARTIFACTS,
            ],
          },
        }),
      ],
    });

    const row = await screen.findByRole("row", { name: "Gemma" });
    expect(row).toHaveTextContent("Downloading");
    expect(within(row).getByText("Downloading")).toHaveAttribute("data-in-progress", "true");
    expect(row).not.toHaveTextContent("Downloading model artifacts");

    await user.click(row);
    const panel = await screen.findByRole("complementary", { name: "Gemma" });
    expect(panel).toHaveTextContent("Downloading");

    const status = within(panel).getByRole("region", { name: "Status" });
    expect(status).toHaveTextContent("Downloading model artifacts");
    expect(status).toHaveTextContent("40 bytes / 100 bytes downloaded · 40%");
    expect(
      within(status).getByRole("progressbar", { name: "Downloading artifacts" }),
    ).toBeVisible();
  });

  it("keeps generic teardown failures in the retryable dialog", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const deployment = localDeployment("deployment-a", gemma, {
      status: ModelDeploymentStatus.READY,
    });
    const { client } = renderModelsSection({ models: [gemma], deployments: [deployment] });
    vi.mocked(client.model.removeModelDeployment).mockRejectedValueOnce(
      new ConnectError("transport interrupted", Code.Unavailable),
    );

    await user.click(await screen.findByRole("row", { name: "Gemma" }));
    const inspector = await screen.findByRole("complementary", { name: "Gemma" });
    await chooseMoreAction(user, "Teardown…", inspector);
    const confirmation = screen.getByRole("dialog", { name: "Teardown Gemma?" });

    await user.click(within(confirmation).getByRole("button", { name: "Teardown" }));

    expect(await within(confirmation).findByRole("alert")).toHaveTextContent(
      "Teardown may not have completed: transport interrupted. Check the Running section and service logs before retrying.",
    );
    expect(within(confirmation).getByRole("button", { name: "Teardown" })).toBeEnabled();
  });

  it("passes blocked teardown feedback to the upstream dialog", async () => {
    const user = setupUser();
    const template = upstreamTemplate();
    const deployment = create(ModelDeploymentSchema, {
      modelDeploymentId: "upstream-deployment",
      modelDeploymentName: "Private model",
      desiredState: ModelDeploymentDesiredState.PRESENT,
      snapshot: create(ModelDeploymentSnapshotSchema, {
        source: {
          case: "upstream",
          value: create(UpstreamModelDeploymentSnapshotSchema, {
            upstreamModelTemplate: template,
          }),
        },
      }),
      state: create(ModelDeploymentStateSchema, { status: ModelDeploymentStatus.READY }),
    });
    const dependencyError =
      "cannot remove model deployment while inference routes shared with other deployments reference it: chat, coding";
    const { client } = renderModelsSection({ deployments: [deployment], templates: [template] });
    vi.mocked(client.model.removeModelDeployment).mockRejectedValueOnce(
      new ConnectError(dependencyError, Code.FailedPrecondition),
    );

    await user.click(
      await screen.findByRole("row", { name: "Private model (upstream-deployment)" }),
    );
    const inspector = await screen.findByRole("complementary", { name: "Private model" });
    await chooseMoreAction(user, "Teardown…", inspector);
    const confirmation = screen.getByRole("dialog", { name: "Teardown Private model?" });

    await user.click(within(confirmation).getByRole("button", { name: "Teardown" }));

    expect(await within(confirmation).findByRole("alert")).toHaveTextContent(dependencyError);
    expect(screen.getAllByText(dependencyError)).toHaveLength(1);
    expect(within(confirmation).getByRole("button", { name: "Teardown" })).toBeEnabled();
  });

  it("keeps a blocked teardown actionable until retry is accepted", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const deployment = localDeployment("deployment-a", gemma, {
      status: ModelDeploymentStatus.READY,
    });
    const dependencyError =
      'Cannot teardown the model deployment because application deployment "Open WebUI" (application-one) uses inference route "Gemma route" (route-one), which would be removed with the model deployment. Teardown the application and wait for it to be removed, then try again.';
    let resolveRetry!: (
      response: Awaited<ReturnType<ModelClient["model"]["removeModelDeployment"]>>,
    ) => void;
    const retryResponse = new Promise<
      Awaited<ReturnType<ModelClient["model"]["removeModelDeployment"]>>
    >((resolve) => {
      resolveRetry = resolve;
    });
    const { client } = renderModelsSection({ models: [gemma], deployments: [deployment] });
    vi.mocked(client.model.pauseModel).mockRejectedValueOnce(
      new ConnectError("Pause is blocked", Code.FailedPrecondition),
    );
    vi.mocked(client.model.removeModelDeployment)
      .mockRejectedValueOnce(new ConnectError(dependencyError, Code.FailedPrecondition))
      .mockImplementationOnce(() => retryResponse);

    await user.click(await screen.findByRole("row", { name: "Gemma" }));
    const inspector = await screen.findByRole("complementary", { name: "Gemma" });

    await chooseMoreAction(user, "Pause", inspector);
    expect(await within(inspector).findByRole("alert")).toHaveTextContent("Pause was rejected");

    await chooseMoreAction(user, "Teardown…", inspector);
    const confirmation = screen.getByRole("dialog", { name: "Teardown Gemma?" });
    expect(within(confirmation).queryByText(/Pause was rejected/)).not.toBeInTheDocument();
    await user.click(within(confirmation).getByRole("button", { name: "Teardown" }));

    const dependencyNotice = await within(confirmation).findByRole("alert");
    expect(dependencyNotice).toHaveTextContent(dependencyError);
    expect(dependencyNotice).not.toHaveTextContent("was rejected");
    expect(screen.getAllByText(dependencyError)).toHaveLength(1);
    expect(within(confirmation).getByRole("button", { name: "Teardown" })).toBeEnabled();

    await user.click(within(confirmation).getByRole("button", { name: "Teardown" }));
    await waitFor(() => expect(within(confirmation).queryByRole("alert")).not.toBeInTheDocument());
    expect(within(confirmation).getByRole("button", { name: "Tearing down…" })).toBeDisabled();
    expect(within(confirmation).getByRole("button", { name: "Cancel" })).toBeDisabled();

    const accepted = create(ModelDeploymentSchema, {
      ...deployment,
      desiredState: ModelDeploymentDesiredState.TEARDOWN,
      state: create(ModelDeploymentStateSchema, {
        status: ModelDeploymentStatus.UNLOADING,
      }),
    });
    await act(async () => {
      resolveRetry(create(RemoveModelDeploymentResponseSchema, { deployment: accepted }));
      await retryResponse;
    });

    await waitFor(() =>
      expect(screen.queryByRole("dialog", { name: "Teardown Gemma?" })).not.toBeInTheDocument(),
    );
    expect(client.model.removeModelDeployment).toHaveBeenCalledTimes(2);
  });
});

describe("ModelsPage scheduling", () => {
  it("shows each deployment's next scheduling event, a wake in progress, and a dash without a rule", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const deployments = ["a", "b", "c", "d", "e"].map((id) =>
      localDeployment(`deployment-${id}`, gemma, { status: ModelDeploymentStatus.READY }),
    );
    renderModelsSection({
      deployments,
      models: [gemma],
      schedulingRules: [
        ruleView("rule-1", "Night owls", true, [
          {
            modelDeploymentId: "deployment-a",
            pausesAt: create(TimestampSchema, {
              seconds: BigInt(Math.floor(Date.now() / 1000) + 18 * 60 + 20),
            }),
          },
          { modelDeploymentId: "deployment-b", sleeping: true },
          { modelDeploymentId: "deployment-c", waitingRequests: 2, waking: true },
          { modelDeploymentId: "deployment-d" },
        ]),
      ],
    });

    const table = await screen.findByRole("table", { name: "Running models" });
    expect(headerTexts(table)).not.toContain("Scheduling");
    await user.click(screen.getByRole("button", { name: "View" }));
    await user.click(
      within(await screen.findByRole("menu")).getByRole("menuitemcheckbox", { name: "Scheduling" }),
    );
    await user.keyboard("{Escape}");

    await waitFor(() =>
      expect(rowTexts(table)).toEqual([
        "Gemma / Gemma | Ready | Pauses in 18 minutes | — | — | — | ",
        "Gemma / Gemma | Ready | Sleeping | — | — | — | ",
        "Gemma / Gemma | Waking · 2 waiting | Night owls | — | — | — | ",
        "Gemma / Gemma | Ready | Night owls | — | — | — | ",
        "Gemma / Gemma | Ready | — | — | — | — | ",
      ]),
    );
  });
});

describe("ModelsPage deployment inspector scheduling", () => {
  it("lists the rules targeting the deployment, read-only, each linking to its rule panel", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const { router } = renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
        localDeployment("deployment-b", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      models: [gemma],
      schedulingRules: [
        ruleView("rule-1", "Night owls", true, [
          {
            modelDeploymentId: "deployment-a",
            pausesAt: create(TimestampSchema, {
              seconds: BigInt(Math.floor(Date.now() / 1000) + 18 * 60 + 20),
            }),
          },
        ]),
        ruleView("rule-2", "Weekend pause", false, [{ modelDeploymentId: "deployment-a" }]),
      ],
    });

    await user.click(await screen.findByRole("row", { name: "Gemma (deployment-a)" }));
    const inspector = await screen.findByRole("complementary", { name: "Gemma" });
    const section = await within(inspector).findByRole("region", { name: "Scheduling" });
    expect(Array.from(section.querySelectorAll("dl")).map((list) => list.textContent)).toEqual([
      "RuleNight owlsBehaviorPauses after 30 min idleWakes on requestNextPauses in 18 minutes",
      "RuleWeekend pauseBehaviorPauses after 30 min idleStays paused until resumed",
    ]);
    expect(within(section).queryByRole("button")).not.toBeInTheDocument();
    expect(within(section).queryByRole("textbox")).not.toBeInTheDocument();

    await user.click(within(section).getByRole("link", { name: "Weekend pause" }));
    expect(currentLocation(router)).toBe(
      "/models/scheduling?panel=models%2Fdeployment%3Adeployment-a&panel=scheduling%2Frule%3Arule-2",
    );
  });

  it("shows a sleeping deployment as Sleeping, its rule still waking it on request", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.PAUSED }),
      ],
      models: [gemma],
      schedulingRules: [
        ruleView("rule-1", "Night owls", true, [
          { modelDeploymentId: "deployment-a", sleeping: true },
        ]),
      ],
    });

    await user.click(await screen.findByRole("row", { name: "Gemma" }));
    const inspector = await screen.findByRole("complementary", { name: "Gemma" });
    const section = await within(inspector).findByRole("region", { name: "Scheduling" });
    expect(Array.from(section.querySelectorAll("dl")).map((list) => list.textContent)).toEqual([
      "RuleNight owlsBehaviorPauses after 30 min idleWakes on requestNextSleeping",
    ]);
  });

  it("hides the Scheduling section when no rule targets the deployment", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      models: [gemma],
      schedulingRules: [
        ruleView("rule-1", "Night owls", true, [{ modelDeploymentId: "deployment-b" }]),
      ],
    });

    await user.click(await screen.findByRole("row", { name: "Gemma" }));
    const inspector = await screen.findByRole("complementary", { name: "Gemma" });
    expect(await within(inspector).findByRole("region", { name: "Status" })).toBeVisible();
    expect(within(inspector).queryByRole("region", { name: "Scheduling" })).not.toBeInTheDocument();
  });
});

describe("ModelsPage deployment inspector", () => {
  it("asks before pausing a deployment a rule wakes on request, and pauses at once otherwise", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const qwen = catalogModel("qwen", "Qwen", ["default"]);
    const ready = { status: ModelDeploymentStatus.READY };
    const { client } = renderModelsSection({
      models: [gemma, qwen],
      deployments: [
        localDeployment("deployment-a", gemma, ready),
        localDeployment("deployment-b", qwen, ready),
      ],
      schedulingRules: [
        create(SchedulingRuleViewSchema, {
          rule: {
            displayName: "Night owls",
            generation: 1n,
            kind: { case: "idle", value: { wakeOnRequest: true } },
            modelDeploymentIds: ["deployment-a"],
            schedulingRuleId: "rule-a",
          },
        }),
      ],
    });

    await user.click(await screen.findByRole("row", { name: "Gemma" }));
    let inspector = await screen.findByRole("complementary", { name: "Gemma" });
    await chooseMoreAction(user, "Pause", inspector);
    const confirmation = await screen.findByRole("dialog", { name: "Pause Gemma?" });
    expect(confirmation).toHaveAccessibleDescription(
      "A scheduling rule wakes it on the next request to one of its routes.",
    );
    expect(client.model.pauseModel).not.toHaveBeenCalled();

    await user.click(within(confirmation).getByRole("button", { name: "Pause" }));
    await waitFor(() =>
      expect(client.model.pauseModel).toHaveBeenCalledWith({ modelDeploymentId: "deployment-a" }),
    );
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();

    await user.click(screen.getByRole("row", { name: "Qwen" }));
    inspector = await screen.findByRole("complementary", { name: "Qwen" });
    await chooseMoreAction(user, "Pause", inspector);
    await waitFor(() =>
      expect(client.model.pauseModel).toHaveBeenLastCalledWith({
        modelDeploymentId: "deployment-b",
      }),
    );
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("enables Chat once the launching deployment comes online and its route becomes available", async () => {
    setTiming(productionTiming);
    vi.useFakeTimers();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const deployments = [
      localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.LOADING }),
    ];
    let available = false;
    const listRoutes = vi.fn(() =>
      Promise.resolve(
        create(ListRoutesResponseSchema, {
          routes: [
            create(InferenceRouteViewSchema, {
              availability: create(InferenceRouteAvailabilitySchema, { available }),
              route: create(InferenceRouteSchema, {
                enabled: true,
                fallbackGroups: [{ modelDeploymentIds: ["deployment-a"] }],
                inferenceRouteId: "id-chat",
                name: "chat",
              }),
            }),
          ],
        }),
      ),
    );
    const { watch } = renderModelsSection({
      chatOpener: vi.fn(),
      deployments,
      initialEntry: "/models?panel=models%2Fdeployment%3Adeployment-a",
      listRoutes,
      models: [gemma],
    });

    await act(() => vi.advanceTimersByTimeAsync(productionTiming.loadingRevealMs));
    expect(screen.getByRole("button", { name: "Chat" })).toHaveAttribute("aria-disabled", "true");

    // The routes arrive with the same tick that brings the deployment online.
    available = true;
    deployments[0] = localDeployment("deployment-a", gemma, {
      status: ModelDeploymentStatus.READY,
    });
    await act(() => watch.tick());
    await act(() => vi.advanceTimersByTimeAsync(0));
    expect(screen.getByRole("button", { name: "Chat" })).not.toHaveAttribute("aria-disabled");
  });
});

describe("ModelsPage sharing", () => {
  function chatRoute() {
    return () =>
      Promise.resolve(
        create(ListRoutesResponseSchema, {
          routes: [
            create(InferenceRouteViewSchema, {
              route: create(InferenceRouteSchema, {
                enabled: true,
                fallbackGroups: [{ modelDeploymentIds: ["deployment-a"] }],
                inferenceRouteId: "id-chat",
                name: "chat",
              }),
            }),
          ],
        }),
      );
  }

  it("shares the model's route from its inspector and shows the share string once", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const createModelShare = vi.fn<ModelShareClient["createModelShare"]>(() =>
      Promise.resolve(
        create(CreateModelShareResponseSchema, {
          share: create(ModelShareViewSchema, {
            share: create(ModelShareSchema, { modelShareId: "share-1" }),
          }),
          shareString: "dcshare1.secret",
        }),
      ),
    );
    renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      initialEntry: "/models?panel=models%2Fdeployment%3Adeployment-a",
      listRoutes: chatRoute(),
      modelShareClient: { createModelShare, revokeModelShare: vi.fn() },
      models: [gemma],
    });

    const inspector = await screen.findByRole("complementary", { name: "Gemma" });
    await chooseMoreAction(user, "Share", inspector);
    const dialog = await screen.findByRole("dialog", { name: "Share Gemma" });
    await user.type(within(dialog).getByRole("textbox", { name: "Who is it for" }), "Alex");
    await user.click(within(dialog).getByRole("button", { name: "Create and copy" }));

    expect(createModelShare).toHaveBeenCalledOnce();
    expect(createModelShare.mock.calls[0][0]).toMatchObject({
      inferenceRouteId: "id-chat",
      sharedWith: "Alex",
    });
    expect(await screen.findByLabelText("message")).toHaveTextContent("dcshare1.secret");
    await user.click(screen.getByRole("button", { name: "Done" }));
    expect(screen.queryByLabelText("message")).not.toBeInTheDocument();
  });

  it("shares a model from its row's menu without opening its inspector", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const createModelShare = vi.fn<ModelShareClient["createModelShare"]>(() =>
      Promise.resolve(
        create(CreateModelShareResponseSchema, {
          share: create(ModelShareViewSchema, {
            share: create(ModelShareSchema, { modelShareId: "share-1" }),
          }),
          shareString: "dcshare1.secret",
        }),
      ),
    );
    renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      listRoutes: chatRoute(),
      modelShareClient: { createModelShare, revokeModelShare: vi.fn() },
      models: [gemma],
    });

    await user.click(await screen.findByRole("button", { name: "Actions for Gemma" }));
    expect(
      within(await screen.findByRole("menu"))
        .getAllByRole("menuitem")
        .map((item) => item.getAttribute("aria-label")),
    ).toEqual(["Connect", "Share"]);
    await user.click(screen.getByRole("menuitem", { name: "Share" }));
    const dialog = await screen.findByRole("dialog", { name: "Share Gemma" });
    expect(screen.queryByRole("complementary", { name: "Gemma" })).not.toBeInTheDocument();
    await user.click(within(dialog).getByRole("button", { name: "Create and copy" }));

    expect(createModelShare.mock.calls[0][0]).toMatchObject({ inferenceRouteId: "id-chat" });
    expect(await screen.findByLabelText("message")).toHaveTextContent("dcshare1.secret");
  });

  it("opens the connect screen over a model's panel from its row's menu", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const { router } = renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      listRoutes: () =>
        Promise.resolve(
          create(ListRoutesResponseSchema, {
            routes: [
              create(InferenceRouteViewSchema, {
                availability: { available: true },
                route: create(InferenceRouteSchema, {
                  enabled: true,
                  fallbackGroups: [{ modelDeploymentIds: ["deployment-a"] }],
                  inferenceRouteId: "id-chat",
                  name: "chat",
                }),
              }),
            ],
          }),
        ),
      models: [gemma],
    });

    await user.click(await screen.findByRole("button", { name: "Actions for Gemma" }));
    await user.click(await screen.findByRole("menuitem", { name: "Connect" }));

    await waitFor(() =>
      expect(currentLocation(router)).toBe(
        "/routes?panel=models%2Fdeployment%3Adeployment-a&panel=routes%2Fconnect%3Aid-chat",
      ),
    );
  });

  it("keeps the share string on screen when the selection goes away", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const createModelShare = vi.fn<ModelShareClient["createModelShare"]>(() =>
      Promise.resolve(
        create(CreateModelShareResponseSchema, {
          share: create(ModelShareViewSchema, {
            share: create(ModelShareSchema, { modelShareId: "share-1" }),
          }),
          shareString: "dcshare1.secret",
        }),
      ),
    );
    const { router } = renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      initialEntry: "/models?panel=models%2Fdeployment%3Adeployment-a",
      listRoutes: chatRoute(),
      modelShareClient: { createModelShare, revokeModelShare: vi.fn() },
      models: [gemma],
    });

    const inspector = await screen.findByRole("complementary", { name: "Gemma" });
    await chooseMoreAction(user, "Share", inspector);
    const dialog = await screen.findByRole("dialog", { name: "Share Gemma" });
    await user.type(within(dialog).getByRole("textbox", { name: "Who is it for" }), "Alex");
    await user.click(within(dialog).getByRole("button", { name: "Create and copy" }));
    expect(await screen.findByLabelText("message")).toHaveTextContent("dcshare1.secret");

    await act(() => router.navigate("/models"));

    expect(screen.getByLabelText("message")).toHaveTextContent("dcshare1.secret");
    await user.click(screen.getByRole("button", { name: "Done" }));
    expect(screen.queryByLabelText("message")).not.toBeInTheDocument();
  });

  it("closes an unfinished share dialog when another model is selected", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const { router } = renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      initialEntry: "/models?panel=models%2Fdeployment%3Adeployment-a",
      listRoutes: chatRoute(),
      modelShareClient: { createModelShare: vi.fn(), revokeModelShare: vi.fn() },
      models: [gemma],
    });

    const inspector = await screen.findByRole("complementary", { name: "Gemma" });
    await chooseMoreAction(user, "Share", inspector);
    await screen.findByRole("dialog", { name: "Share Gemma" });

    await act(() => router.navigate("/models"));

    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
  });

  it("disables Share for a model no route serves", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      initialEntry: "/models?panel=models%2Fdeployment%3Adeployment-a",
      models: [gemma],
    });

    await screen.findByRole("complementary", { name: "Gemma" });
    await user.click(await screen.findByRole("button", { name: "More actions" }));
    expect(await screen.findByRole("menuitem", { name: "Share" })).toHaveAttribute(
      "aria-disabled",
      "true",
    );
  });
});

describe("ModelsPage deployment connect", () => {
  function chatRouteList(available: boolean) {
    return () =>
      Promise.resolve(
        create(ListRoutesResponseSchema, {
          routes: [
            create(InferenceRouteViewSchema, {
              availability: create(InferenceRouteAvailabilitySchema, { available }),
              route: create(InferenceRouteSchema, {
                enabled: true,
                fallbackGroups: [{ modelDeploymentIds: ["deployment-a"] }],
                inferenceRouteId: "id-chat",
                name: "chat",
              }),
            }),
          ],
        }),
      );
  }

  it("opens the connect page of the route Chat would use, above the deployment", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const { router, watch } = renderModelsSection({
      chatOpener: vi.fn(),
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      initialEntry: "/models?panel=models%2Fdeployment%3Adeployment-a",
      listRoutes: chatRouteList(true),
      models: [gemma],
    });

    await screen.findByRole("button", { name: "Connect" });
    await act(() => watch.tick());
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Connect" })).not.toHaveAttribute("aria-disabled"),
    );
    await user.click(screen.getByRole("button", { name: "Connect" }));

    expect(currentLocation(router)).toBe(
      "/routes?panel=models%2Fdeployment%3Adeployment-a&panel=routes%2Fconnect%3Aid-chat",
    );
  });

  it("disables Connect with the reason no route can be used", async () => {
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    renderModelsSection({
      chatOpener: vi.fn(),
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      initialEntry: "/models?panel=models%2Fdeployment%3Adeployment-a",
      listRoutes: chatRouteList(false),
      models: [gemma],
    });

    const connect = await screen.findByRole("button", { name: "Connect" });
    await waitFor(() => expect(connect).toHaveAttribute("aria-disabled", "true"));
  });
});

describe("ModelsPage deployment panel", () => {
  it("names the inspected deployment's placement by its machine and target display names", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const deployment = localDeployment("deployment-a", gemma, {
      observedPlacements: [{ acceleratorDeviceIds: ["GB10"], managedNodeId: "spark-01" }],
      status: ModelDeploymentStatus.READY,
    });
    deployment.intent = create(ModelDeploymentIntentSchema, {
      placement: { executionTargetId: "spark-gpu", siteNodeId: "spark-01" },
    });
    renderModelsSection({
      deployments: [deployment],
      executionTargets: [modelTarget("spark-01", "spark-gpu", "NVIDIA GB10", "Spark one")],
      machines: [readableMachine("spark-01", "Spark one")],
      models: [gemma],
      snapshots: { "spark-01": unifiedSnapshot() },
    });

    await user.click(await screen.findByRole("row", { name: "Gemma" }));
    const section = await screen.findByRole("region", { name: "Deployment" });
    await waitFor(() =>
      expect(within(section).getByText("Placement").nextElementSibling).toHaveTextContent(
        /^Spark one \/ NVIDIA GB10$/,
      ),
    );
    expect(within(section).getByText("Devices").nextElementSibling).toHaveTextContent(/^GB10$/);
    expect(within(section).getByRole("link", { name: "Spark one / NVIDIA GB10" })).toHaveAttribute(
      "href",
      "/machines?panel=models%2Fdeployment%3Adeployment-a&panel=machines%2Fmachine%3Aspark-01",
    );
  });

  it("labels a deployment's Back with the machine it was opened from", async () => {
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      initialEntry:
        "/models?panel=machines%2Fmachine%3Aspark-01&panel=models%2Fdeployment%3Adeployment-a",
      machines: [readableMachine("spark-01", "Spark one")],
      models: [gemma],
      snapshots: { "spark-01": unifiedSnapshot() },
    });

    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Back to Spark one" })).toBeVisible(),
    );
  });

  it("labels a deployment's Back with the catalog model it was opened from", async () => {
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      initialEntry:
        "/models?panel=model-catalog%2Fcatalog%3Agemma&panel=models%2Fdeployment%3Adeployment-a",
      models: [gemma],
    });

    // The URL's placeholder panel gives way to the deployment inspector once it is read.
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Back to model" })).toBeVisible(),
    );
  });

  it("shows the site's inference and opens a deployment on the page's range", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const streams = countedWatch();
    renderModelsSection({
      deployments: [
        localDeployment("deployment-a", gemma, { status: ModelDeploymentStatus.READY }),
      ],
      metricsClient: streams.client,
      models: [gemma],
    });

    const inference = await screen.findByRole("region", { name: "Inference" });
    await waitFor(() =>
      expect(within(inference).getByRole("button", { name: /^Requests/ })).toHaveTextContent(
        "Requests3",
      ),
    );
    // Scoped to deployments, the cards count the attempts that reached them.
    expect(streams.queries(0)[0]).toEqual(["router.attempts", []]);

    const range = screen.getByRole("radiogroup", { name: "Models range" });
    await user.click(within(range).getByRole("radio", { name: "6h" }));
    await waitFor(() => expect(streams.watch).toHaveBeenCalledTimes(2));

    await user.click(screen.getByRole("row", { name: "Gemma" }));
    const panel = await screen.findByRole("complementary", { name: "Gemma" });
    expect(await within(panel).findByRole("radio", { name: "6h" })).toBeChecked();
  });

  it("holds one metric stream for the page and one for the deployment inspector", async () => {
    const user = setupUser();
    const gemma = catalogModel("gemma", "Gemma", ["default"]);
    const streams = countedWatch();
    renderModelsSection({
      deployments: [
        placedDeployment(
          localDeployment("deployment-a", gemma, {
            observedPlacements: [{ managedNodeId: "gpu1" }],
            status: ModelDeploymentStatus.READY,
          }),
          "gpu1",
          [["gpu-0", 20n * GiB]],
        ),
      ],
      machines: [readableMachine("gpu1", "gpu1")],
      metricsClient: streams.client,
      models: [gemma],
      snapshots: { gpu1: workstationSnapshot() },
    });

    // The inference cards only; the rows read no GPU use.
    await waitFor(() => expect(streams.open()).toBe(1));
    expect(streams.watch).toHaveBeenCalledTimes(1);
    await user.click(screen.getByRole("row", { name: "Gemma" }));
    await screen.findByRole("region", { name: "Deployment" });

    await waitFor(() => expect(streams.open()).toBe(2));
  });
});

/**
 * A metrics client answering gpu1's memory, one deployment's VRAM and three attempts,
 * counting the watch streams it holds open.
 */
function countedWatch() {
  const gib = 1024 ** 3;
  const byMetric: Record<string, ReturnType<typeof metricSeries>[]> = {
    "deployment.accelerator.memory.used": [
      metricSeries({ deployment: "deployment-a", device: "gpu-0", node: "gpu1" }, [
        gaugePoint(9, 20 * gib),
      ]),
    ],
    "node.accelerator.memory.total": [
      metricSeries({ device: "gpu-0", node: "gpu1" }, [gaugePoint(9, 32 * gib)]),
    ],
    "node.accelerator.memory.used": [
      metricSeries({ device: "gpu-0", node: "gpu1" }, [gaugePoint(9, 24 * gib)]),
    ],
    "node.host.memory.available": [metricSeries({ node: "gpu1" }, [gaugePoint(9, 47 * gib)])],
    "node.host.memory.total": [metricSeries({ node: "gpu1" }, [gaugePoint(9, 62 * gib)])],
    "router.attempts": [metricSeries({}, [counterPoint(9, 0, false, 3)])],
  };
  const answer = staticWatch((query) =>
    queryResult({ series: byMetric[query?.metric ?? ""] ?? [], stepCount: 10 }),
  );
  let open = 0;
  const watch = vi.fn<MetricsClient["metrics"]["watchMetrics"]>((request, options) => {
    open += 1;
    options?.signal?.addEventListener("abort", () => (open -= 1));
    return answer(request, options);
  });

  return {
    client: metricsClientWith(watch),
    open: () => open,
    queries: (call: number) =>
      (watch.mock.calls[call][0].queries ?? []).map(({ query }) => [query?.metric, query?.groupBy]),
    watch,
  };
}

/**
 * A metrics client answering per-deployment traffic over the range, three attempts reaching
 * deployment-a and one the upstream deployment.
 */
function trafficWatch() {
  const watch = vi.fn<MetricsClient["metrics"]["watchMetrics"]>(
    staticWatch((query) => {
      const byDeployment = query?.groupBy?.includes("deployment") ?? false;
      const counter = (count: number, labels: Record<string, string> = {}) =>
        metricSeries(labels, [counterPoint(9, 0, false, count)]);
      const mean = (sum: number, count: number, labels: Record<string, string> = {}) =>
        metricSeries(labels, [distributionPoint(9, { 0.95: sum }, false, { count, sum })]);
      const series = (() => {
        switch (query?.metric) {
          case "router.attempts":
            return byDeployment
              ? [
                  counter(3, { deployment: "deployment-a" }),
                  counter(1, { deployment: "upstream-new" }),
                ]
              : [counter(4)];
          case "router.tokens.completion":
            return byDeployment ? [counter(30, { deployment: "deployment-a" })] : [counter(30)];
          case "router.attempt.decode_tokens":
            return byDeployment ? [counter(200, { deployment: "deployment-a" })] : [counter(200)];
          case "router.attempt.decode_time":
            return byDeployment ? [counter(4, { deployment: "deployment-a" })] : [counter(4)];
          case "router.attempt.ttft":
            return byDeployment ? [mean(0.5, 2, { deployment: "deployment-a" })] : [mean(0.5, 2)];
          default:
            return [];
        }
      })();

      return queryResult({ series, stepCount: 10 });
    }),
  );

  return { client: metricsClientWith(watch), watch };
}

/**
 * A local deployment declaring Q8_0 weights, placed on `node` when given, with its accelerator
 * memory measured on the given devices.
 */
function placedDeployment(
  deployment: ModelDeployment,
  node?: string,
  devices: [deviceId: string, bytes: bigint][] = [],
): ModelDeployment {
  if (deployment.snapshot?.source.case === "local") {
    deployment.snapshot.source.value.modelArtifact = create(ModelArtifactSchema, {
      weightQuantization: "Q8_0",
    });
  }
  if (node) {
    deployment.intent = create(ModelDeploymentIntentSchema, {
      placement: { executionTargetId: "gpu", siteNodeId: node },
    });
    deployment.acceleratorMemory = create(AcceleratorMemoryObservationSchema, {
      result: {
        case: "available",
        value: {
          devices: devices.map(([deviceId, usedMemoryBytes]) => ({
            deviceId,
            managedNodeId: node,
            usedMemoryBytes,
          })),
        },
      },
    });
  }

  return deployment;
}

/** The text of each body row: a cell's lines joined by " / ", cells by " | ". */
function rowTexts(table: HTMLElement): string[] {
  return within(table)
    .getAllByRole("row")
    .slice(1)
    .map((row) =>
      Array.from(row.querySelectorAll("td"))
        .map((cell) => {
          const lines = Array.from(cell.querySelectorAll("div")).filter(
            (line) => !line.querySelector("div"),
          );
          return lines.length
            ? lines.map((line) => line.textContent).join(" / ")
            : cell.textContent;
        })
        .join(" | "),
    );
}

function headerTexts(table: HTMLElement): string[] {
  return within(table)
    .getAllByRole("columnheader")
    .map((header) => header.textContent ?? "");
}

const GiB = 1024n ** 3n;

/** An idle rule pausing after 30 minutes, targeting the deployments its members name. */
function ruleView(
  ruleId: string,
  displayName: string,
  wakeOnRequest: boolean,
  members: MessageInitShape<typeof SchedulingRuleMemberStatusSchema>[],
): SchedulingRuleView {
  return create(SchedulingRuleViewSchema, {
    members,
    rule: {
      displayName,
      generation: 1n,
      kind: { case: "idle", value: { pauseAfterIdle: { seconds: 1800n }, wakeOnRequest } },
      modelDeploymentIds: members.map((member) => member.modelDeploymentId ?? ""),
      schedulingRuleId: ruleId,
    },
  });
}
