import { create } from "@bufbuild/protobuf";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import type { UserEvent } from "@testing-library/user-event";
import { type ComponentProps } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  type ExecutionTargetsRead,
  ExecutionTargetsWatch,
  executionTargetsWatch,
} from "@/features/deployments/execution-targets-watch-test-support";
import {
  dedicatedPreview,
  devicePool,
  gib,
  other,
  placementPreview,
  previewed,
} from "@/features/models/deploy/memory/model-deploy-memory-test-support";
import {
  compatibilityResponse,
  driverTooOld,
  targetCompatibility,
} from "@/features/models/profiles/profile-compatibility-test-support";
import type { SizingScenario } from "@/features/models/profiles/sizing-scenario";
import {
  modelWithStrata,
  runtimeSchemaModel,
  runtimeSchemaReleases,
  strataRelease,
  unsignedValue,
} from "@/features/models/runtime/runtime-schema-test-support";
import type { ParameterValue } from "@/gen/dotcore/catalog/v1/parameter_pb";
import { MemoryFit } from "@/gen/dotcore/deployment/v1/memory_fit_pb";
import { ExactPlacementSchema } from "@/gen/dotcore/deployment/v1/placement_pb";
import {
  ContextBoundReason,
  LaunchRejectionReason,
  ListModelProfileCompatibilityResponseSchema,
  ModelProfileSizingSchema,
} from "@/gen/dotcore/model/v1/service_pb";
import { AcceleratorMemoryArchitecture } from "@/gen/dotcore/observation/v1/observation_pb";
import {
  ConfiguredExecutionTargetSchema,
  ExecutionTargetWorkloadKind,
  NodeObservationState,
} from "@/gen/dotcore/site/v1/service_pb";
import { productionTiming, setTiming } from "@/lib/timing";
import { singleReleaseLines } from "@/test/engine-catalog";
import { useFakeTimersWithWaits } from "@/test/fake-timers";
import { fieldError } from "@/test/field-message";
import { setupUser } from "@/test/user";

import { ModelDeployDialog } from "./model-deploy-dialog";
import { compatibilityFitEstimates, sharedContextEstimate } from "./resource-estimate-test-support";
import { type ResourceEstimateLoader } from "./use-resource-estimate";

const modelId = runtimeSchemaModel.modelId;
const scenario: SizingScenario = { contextTokensPerRequest: 65536, totalContextTokens: 524288 };
const poolPlacement = { executionTargetId: "pool", siteNodeId: "node" };
const workerPlacement = { executionTargetId: "worker-gpu", siteNodeId: "worker" };

// The engine parameter values the compatibility read returns per profile for the scenario above:
// the profile's defaults with the scenario applied, hidden parameters included.
const scenarioValues = {
  "q4-xl": [
    ["prompt-cache-memory-mib", 8192n],
    ["total-context", 524288n],
    ["parallel-requests", 8n],
    ["context-per-request", 65536n],
  ],
  "nvfp4-text": [
    ["maximum-batched-tokens", 4096n],
    ["maximum-cudagraph-capture-size", 32n],
    ["kv-offloading-size-gib", 0n],
    ["total-context", 524288n],
    ["parallel-requests", 8n],
    ["context-per-request", 65536n],
  ],
  "ninfer-nvfp4": [
    ["parallel-requests", 8n],
    ["host-context-mib", 20480n],
    ["total-context", 524288n],
    ["context-per-request", 65536n],
  ],
} as const satisfies Record<string, readonly (readonly [string, bigint])[]>;

describe("ModelDeployDialog scenario prefill", () => {
  it.each(Object.entries(scenarioValues))(
    "launches %s with the scenario's values, hidden ones included, and no option overrides",
    async (profileId, expected) => {
      const user = setupUser();
      const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
      const onEstimate = vi.fn().mockResolvedValue({});
      const listProfileCompatibility = scenarioLoader({}, [
        targetCompatibility(poolPlacement, { [profileId]: {} }),
      ]);
      renderDialog({
        initialProfileId: profileId,
        listProfileCompatibility,
        onEstimate,
        onSubmit,
        scenario,
      });

      await waitFor(() => expect(onEstimate).toHaveBeenCalled());
      expect(listProfileCompatibility).toHaveBeenCalledWith(modelId, scenario);
      const first = onEstimate.mock.calls[0][0] as EstimateCall;
      expect(first.profileId).toBe(profileId);
      expect(first.placement).toEqual(create(ExactPlacementSchema, poolPlacement));
      expect(pairs(first.configuration.engineParameterValues.values)).toEqual(expected);

      await user.click(await screen.findByRole("button", { name: "Next" }));
      await user.click(screen.getByRole("button", { name: "Next" }));
      await user.click(screen.getByRole("button", { name: "Deploy" }));
      await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
      const { configuration } = onSubmit.mock.calls[0][0];
      expect(pairs(configuration.engineParameterValues.values)).toEqual(expected);
      expect(configuration.optionOverrides).toEqual([]);
    },
  );

  it("shows why a deploy would be rejected on the field that fixes it, keeps the estimate and blocks until fixed", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    const placementPreview = dedicatedPreview({ accelerator: 8n * gib });
    // The rejection names the total context, though the context per request changed.
    const onEstimate = vi.fn<ResourceEstimateLoader>(({ configuration }) => {
      const values = configuration.engineParameterValues?.values ?? [];
      const total = values.find(({ parameterId }) => parameterId === "total-context")?.value;
      const rejected = values.some(
        ({ parameterId, value }) => parameterId === "context-per-request" && value.value === 32768n,
      );
      return Promise.resolve({
        placementPreview,
        launchRejection:
          rejected && total?.case === "unsignedInteger"
            ? {
                limit: 98304,
                parameterId: "total-context",
                reason: LaunchRejectionReason.ABOVE_DERIVED_TOTAL,
                value: Number(total.value),
              }
            : undefined,
      });
    });
    renderDialog({
      initialProfileId: "ninfer-nvfp4",
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, { "ninfer-nvfp4": {} }),
      ]),
      onEstimate,
      onSubmit,
      scenario,
    });

    await screen.findByRole("radio", { name: /NVFP4 ninfer/ });
    await user.click(screen.getByRole("button", { name: "Next" }));
    const perRequest = screen.getByRole("textbox", { name: /Context per request/ });
    await user.clear(perRequest);
    await user.type(perRequest, "32768");
    const message =
      /^Total context \(.+\) is above 96k, the most the engine accepts with these values\. Lower it to 96k or less\.$/;
    const totalField = screen
      .getByRole("textbox", { name: /Total context/ })
      .closest("[data-slot=field]");
    await waitFor(() =>
      expect(within(totalField as HTMLElement).getByRole("alert")).toHaveTextContent(message),
    );
    expect(
      within(totalField as HTMLElement).getByRole("button", { name: /^Too large: / }),
    ).toBeVisible();
    expect(screen.queryByText(/Estimate unavailable/)).not.toBeInTheDocument();

    // Next stays enabled, stays on the step and focuses the field the rejection names.
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(screen.getByText("Step 2 of 3 — Context")).toBeVisible();
    await waitFor(() =>
      expect(screen.getByRole("textbox", { name: /Total context/ })).toHaveFocus(),
    );
    expect(await screen.findByRole("dialog", { name: /^Too large: / })).toHaveTextContent(message);

    await user.clear(perRequest);
    await user.type(perRequest, "65536");
    await waitFor(() => expect(screen.queryByRole("alert")).not.toBeInTheDocument());
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(await screen.findByRole("button", { name: "Deploy" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
  });

  it("shows a rejection no shown field fixes at the top of the review step, and blocks Deploy", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    renderDialog({
      initialProfileId: "ninfer-nvfp4",
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, { "ninfer-nvfp4": {} }),
      ]),
      onEstimate: () =>
        Promise.resolve({
          launchRejection: {
            limit: 128,
            parameterId: "hidden-step",
            reason: LaunchRejectionReason.NOT_STEP_MULTIPLE,
            value: 1000,
          },
        }),
      onSubmit,
      scenario,
    });

    await screen.findByRole("radio", { name: /NVFP4 ninfer/ });
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(screen.getByText("Step 3 of 3 — Review & deploy")).toBeVisible();
    expect(screen.getByRole("alert")).toHaveTextContent(
      "hidden-step (1,000) must be a multiple of 128 at this size. Use 896 or 1,024.",
    );
    await user.click(screen.getByRole("button", { name: "Deploy" }));
    expect(screen.getByText("Step 3 of 3 — Review & deploy")).toBeVisible();
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it("starts the Runs on chip at the catalog's machine", async () => {
    renderDialog({
      initialProfileId: "ninfer-nvfp4",
      catalogChips: [{ field: "runsOn", values: ["node:worker"] }],
      listConfiguredExecutionTargets: () =>
        Promise.resolve({ executionTargets: [poolTarget(), workerTarget()] }),
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, { "ninfer-nvfp4": {} }),
        targetCompatibility(workerPlacement, { "ninfer-nvfp4": {} }),
      ]),
      scenario,
    });

    expect(await screen.findByRole("button", { name: /^Runs on filter: .*worker/i })).toBeVisible();
  });

  it("starts the Runs on chip at every machine the catalog selects", async () => {
    renderDialog({
      initialProfileId: "ninfer-nvfp4",
      catalogChips: [{ field: "runsOn", values: ["node:node", "node:worker"] }],
      listConfiguredExecutionTargets: () =>
        Promise.resolve({ executionTargets: [poolTarget(), workerTarget()] }),
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, { "ninfer-nvfp4": {} }),
        targetCompatibility(workerPlacement, { "ninfer-nvfp4": {} }),
      ]),
      scenario,
    });

    expect(
      await screen.findByRole("button", { name: `Runs on filter: node, Worker` }),
    ).toBeVisible();
  });

  it("hides a profile that exceeds memory behind Runs on, and keeps its advisory once picked", async () => {
    const user = setupUser();
    const onEstimate = vi.fn().mockResolvedValue({});
    renderDialog({
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "ninfer-nvfp4": { memoryFit: MemoryFit.EXCEEDS },
          "nvfp4-text": {},
        }),
      ]),
      onEstimate,
      scenario,
    });

    expect(await screen.findByRole("button", { name: `Runs on filter: this site` })).toBeVisible();
    await waitFor(() => expect(profilesFooter()).toBe("1 of 4 profiles · 1 hidden"));
    expect(profileRows()).toEqual(["NVFP4 text"]);
    await waitFor(() => expect(screen.getByRole("radio", { name: "NVFP4 text" })).toBeChecked());

    await user.click(screen.getByRole("button", { name: "Remove Runs on filter" }));
    const exceeding = screen.getByRole("row", { name: "NVFP4 ninfer" });
    expect(within(exceeding).getByText("Exceeds free memory on node")).toBeVisible();
    await user.click(within(exceeding).getByRole("radio"));
    expect(within(exceeding).getByRole("radio")).toBeChecked();
    await waitFor(() =>
      expect((onEstimate.mock.lastCall![0] as EstimateCall).profileId).toBe("ninfer-nvfp4"),
    );
    expect(screen.getAllByText(/^Exceeds free memory on /)).toHaveLength(1);
  });

  it("says no profile runs when every running one exceeds", async () => {
    renderDialog({
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "ninfer-nvfp4": { memoryFit: MemoryFit.EXCEEDS },
          "nvfp4-text": { memoryFit: MemoryFit.EXCEEDS },
        }),
      ]),
      scenario,
    });

    expect(await screen.findByText("No profile runs here")).toBeVisible();
    expect(profilesFooter()).toBe("0 of 4 profiles · 2 hidden");
  });

  it("keeps a requested profile that exceeds memory visible and selected, without the Runs on chip", async () => {
    renderDialog({
      initialProfileId: "ninfer-nvfp4",
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "ninfer-nvfp4": { memoryFit: MemoryFit.EXCEEDS },
          "nvfp4-text": {},
        }),
      ]),
      scenario,
    });

    const exceeding = await screen.findByRole("row", { name: "NVFP4 ninfer" });
    await waitFor(() =>
      expect(within(exceeding).getByText("Exceeds free memory on node")).toBeVisible(),
    );
    expect(within(exceeding).getByRole("radio")).toBeChecked();
    expect(screen.queryByRole("button", { name: /^Runs on filter/ })).not.toBeInTheDocument();
  });

  it("drops the catalog's chips that would hide a requested profile", async () => {
    renderDialog({
      catalogChips: [
        { field: "runsOn", values: ["site"] },
        { field: "engine", values: ["vllm"] },
      ],
      initialProfileId: "ninfer-nvfp4",
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, { "ninfer-nvfp4": {}, "nvfp4-text": {} }),
      ]),
      scenario,
    });

    expect(await screen.findByRole("button", { name: `Runs on filter: this site` })).toBeVisible();
    expect(screen.queryByRole("button", { name: /^Engine filter/ })).not.toBeInTheDocument();
    expect(screen.getByRole("radio", { name: "NVFP4 ninfer" })).toBeChecked();
  });

  it("starts without the Runs on chip when the catalog has none, listing every profile", async () => {
    const onEstimate = vi.fn().mockResolvedValue({});
    renderDialog({
      catalogChips: [],
      listConfiguredExecutionTargets: () =>
        Promise.resolve({ executionTargets: [poolTarget(), workerTarget()] }),
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, { "ninfer-nvfp4": {} }),
        targetCompatibility(workerPlacement, {
          "ninfer-nvfp4": { reason: driverTooOld },
          "nvfp4-text": {},
        }),
      ]),
      onEstimate,
      scenario,
    });

    await waitFor(() => expect(onEstimate).toHaveBeenCalled());
    expect(screen.queryByRole("button", { name: /^Runs on filter/ })).not.toBeInTheDocument();
    expect(profileRows()).toEqual(["NVFP4 ninfer", "NVFP4 text", "Q4_K_XL", "Q4_K_XL without MTP"]);
  });

  it("picks the initial profile from the profiles the catalog's chips show when the read fails", async () => {
    const onEstimate = vi.fn().mockResolvedValue({});
    renderDialog({
      catalogChips: [{ field: "engine", values: ["vllm"] }],
      listProfileCompatibility: vi.fn(() => Promise.reject(new Error("read failed"))),
      onEstimate,
      scenario,
    });

    expect(
      await screen.findByRole("button", {
        name: /^Not checked: Couldn't check which profiles can run on this site\./,
      }),
    ).toBeVisible();
    expect(profileRows()).toEqual(["NVFP4 text"]);
    expect(screen.getByRole("radio", { name: "NVFP4 text" })).toBeChecked();
    await waitFor(() => expect(onEstimate).toHaveBeenCalled());
    expect((onEstimate.mock.lastCall![0] as EstimateCall).profileId).toBe("nvfp4-text");
  });

  it("moves a profile picked before the read when the arriving Runs on chip hides it", async () => {
    const user = setupUser();
    let release = () => undefined as void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    const fitRead = scenarioLoader({}, [
      targetCompatibility(poolPlacement, {
        "ninfer-nvfp4": {},
        "nvfp4-text": { memoryFit: MemoryFit.EXCEEDS },
      }),
    ]);
    const listProfileCompatibility = vi.fn(async (id: string, requested?: SizingScenario) => {
      await held;
      return fitRead(id, requested);
    });
    renderDialog({ listProfileCompatibility, scenario });

    // NVFP4 ninfer starts selected; the operator picks NVFP4 text instead.
    await user.click(await screen.findByRole("radio", { name: "NVFP4 text" }));
    expect(screen.getByRole("radio", { name: "NVFP4 text" })).toBeChecked();

    await act(async () => {
      release();
      await held;
    });
    expect(await screen.findByRole("button", { name: `Runs on filter: this site` })).toBeVisible();
    expect(profileRows()).toEqual(["NVFP4 ninfer"]);
    await waitFor(() => expect(screen.getByRole("radio", { name: "NVFP4 ninfer" })).toBeChecked());
  });

  it("opens on the second running target when the first exceeds memory and the second fits", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    const onEstimate = vi.fn().mockResolvedValue({});
    renderDialog({
      initialProfileId: "ninfer-nvfp4",
      listConfiguredExecutionTargets: () =>
        Promise.resolve({ executionTargets: [poolTarget(), workerTarget()] }),
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "ninfer-nvfp4": { memoryFit: MemoryFit.EXCEEDS },
        }),
        targetCompatibility(workerPlacement, {
          "ninfer-nvfp4": { memoryFit: MemoryFit.FITS },
        }),
      ]),
      onEstimate,
      onSubmit,
      scenario,
    });

    await waitFor(() => expect(onEstimate).toHaveBeenCalled());
    expect((onEstimate.mock.calls[0][0] as EstimateCall).placement).toEqual(
      create(ExactPlacementSchema, workerPlacement),
    );

    await user.click(await screen.findByRole("button", { name: "Next" }));
    await user.click(await screen.findByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Deploy" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(onSubmit.mock.calls[0][0].placement).toEqual(
      create(ExactPlacementSchema, workerPlacement),
    );
  });

  it("hides a profile that fits the total but not free memory on free now, and shows it on Total", async () => {
    const user = setupUser();
    renderDialog({
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "ninfer-nvfp4": { freeMemoryFit: MemoryFit.EXCEEDS, memoryFit: MemoryFit.FITS },
          "nvfp4-text": {},
        }),
      ]),
      scenario,
    });

    await waitFor(() => expect(profilesFooter()).toBe("1 of 4 profiles · 1 hidden"));
    expect(profileRows()).toEqual(["NVFP4 text"]);
    const memory = screen.getByRole("radiogroup", { name: "Memory" });
    expect(within(memory).getByRole("radio", { name: "Free now" })).toBeChecked();
    // The switch sits in the profile table's toolbar.
    expect(
      within(screen.getByRole("region", { name: "Profile" })).getByRole("radiogroup", {
        name: "Memory",
      }),
    ).toBe(memory);

    await user.click(within(memory).getByRole("radio", { name: "Total" }));
    await waitFor(() => expect(profilesFooter()).toBe("2 of 4 profiles"));

    await user.click(within(memory).getByRole("radio", { name: "Free now" }));
    await waitFor(() => expect(profilesFooter()).toBe("1 of 4 profiles · 1 hidden"));
  });

  it("starts on the opener's Total, preferring a target that fits the total", async () => {
    const onEstimate = vi.fn().mockResolvedValue({});
    renderDialog({
      initialProfileId: "ninfer-nvfp4",
      listConfiguredExecutionTargets: () =>
        Promise.resolve({ executionTargets: [poolTarget(), workerTarget()] }),
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "ninfer-nvfp4": { freeMemoryFit: MemoryFit.EXCEEDS, memoryFit: MemoryFit.FITS },
        }),
        targetCompatibility(workerPlacement, {
          "ninfer-nvfp4": { freeMemoryFit: MemoryFit.FITS, memoryFit: MemoryFit.EXCEEDS },
        }),
      ]),
      memoryBasis: "total",
      onEstimate,
      scenario,
    });

    expect(
      await screen.findByRole("button", {
        name: `Runs on filter: this site`,
      }),
    ).toBeVisible();
    await waitFor(() => expect(onEstimate).toHaveBeenCalled());
    expect((onEstimate.mock.calls[0][0] as EstimateCall).placement).toEqual(
      create(ExactPlacementSchema, poolPlacement),
    );
  });

  it("prefers a target with enough free memory on free now", async () => {
    const onEstimate = vi.fn().mockResolvedValue({});
    renderDialog({
      initialProfileId: "ninfer-nvfp4",
      listConfiguredExecutionTargets: () =>
        Promise.resolve({ executionTargets: [poolTarget(), workerTarget()] }),
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "ninfer-nvfp4": { freeMemoryFit: MemoryFit.EXCEEDS, memoryFit: MemoryFit.FITS },
        }),
        targetCompatibility(workerPlacement, {
          "ninfer-nvfp4": { freeMemoryFit: MemoryFit.FITS, memoryFit: MemoryFit.FITS },
        }),
      ]),
      onEstimate,
      scenario,
    });

    await waitFor(() => expect(onEstimate).toHaveBeenCalled());
    expect((onEstimate.mock.calls[0][0] as EstimateCall).placement).toEqual(
      create(ExactPlacementSchema, workerPlacement),
    );
  });

  it("opens a profile with an engine-owned total context at the read's value and submits it", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    const listProfileCompatibility = vi.fn(() =>
      Promise.resolve(
        scenarioResponse([targetCompatibility(poolPlacement, { "q4-xl": {} })], {
          "q4-xl": [
            ["prompt-cache-memory-mib", 8192n],
            ["total-context", 16384n],
            ["parallel-requests", 1n],
          ],
        }),
      ),
    );
    renderDialog({ initialProfileId: "q4-xl", listProfileCompatibility, onSubmit });

    await user.click(await screen.findByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Deploy" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(listProfileCompatibility).toHaveBeenCalledWith(modelId);
    expect(pairs(onSubmit.mock.calls[0][0].configuration.engineParameterValues.values)).toEqual([
      ["prompt-cache-memory-mib", 8192n],
      ["total-context", 16384n],
      ["parallel-requests", 1n],
    ]);
  });

  it("starts the other values from the read without a scenario when the scenario's read has none for the profile", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    const targets = [targetCompatibility(poolPlacement, { "q4-xl": {} })];
    const listProfileCompatibility = vi.fn((_id: string, requested?: SizingScenario) =>
      Promise.resolve(
        scenarioResponse(
          targets,
          requested
            ? {}
            : {
                "q4-xl": [
                  ["prompt-cache-memory-mib", 8192n],
                  ["total-context", 16384n],
                  ["parallel-requests", 1n],
                ],
              },
        ),
      ),
    );
    renderDialog({ initialProfileId: "q4-xl", listProfileCompatibility, onSubmit, scenario });

    await user.click(await screen.findByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Deploy" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(listProfileCompatibility).toHaveBeenCalledWith(modelId, scenario);
    expect(listProfileCompatibility).toHaveBeenCalledWith(modelId);
    expect(pairs(onSubmit.mock.calls[0][0].configuration.engineParameterValues.values)).toEqual([
      ["prompt-cache-memory-mib", 8192n],
      ["total-context", 524288n],
      ["parallel-requests", 1n],
      ["context-per-request", 65536n],
    ]);
  });

  it("starts a profile whose read carries no values at the engine default per request times its parallel requests", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    renderDialog({
      initialProfileId: "q4-xl",
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, { "q4-xl": {} }),
      ]),
      onSubmit,
    });

    await user.click(await screen.findByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Deploy" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const submitted = pairs(onSubmit.mock.calls[0][0].configuration.engineParameterValues.values);
    expect(submitted.find(([id]) => id === "context-per-request")).toEqual([
      "context-per-request",
      32768n,
    ]);
    expect(submitted.find(([id]) => id === "total-context")).toEqual(["total-context", 131072n]);
  });

  it("launches the profile defaults without a scenario", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    const listProfileCompatibility = scenarioLoader({}, [
      targetCompatibility(poolPlacement, { "ninfer-nvfp4": {} }),
    ]);
    renderDialog({ initialProfileId: "ninfer-nvfp4", listProfileCompatibility, onSubmit });

    await user.click(await screen.findByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Deploy" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(listProfileCompatibility).toHaveBeenCalledWith(modelId);
    // By context, the server's pick where the profile is sized, with its total context.
    const { configuration } = onSubmit.mock.calls[0][0];
    expect(configuration.memoryMode?.mode.case).toBe("byContext");
    expect(pairs(configuration.engineParameterValues.values)).toEqual([
      ["parallel-requests", 4n],
      ["host-context-mib", 20480n],
      ["context-per-request", 32768n],
      ["total-context", 131072n],
    ]);
  });

  it("starts a parameter the read leaves out, as another class excludes it, at its release default", async () => {
    const onEstimate = vi.fn().mockResolvedValue({});
    // The profile's shared values, without the expert host memory another class's variant excludes.
    const read = scenarioResponse([targetCompatibility(poolPlacement, { strata: {} })], {
      strata: [
        ["parallel-requests", 2n],
        ["expert-vram-mib", 4096n],
        ["context-per-request", 32768n],
      ],
    });
    renderDialog({
      engines: singleReleaseLines([...runtimeSchemaReleases, strataRelease]),
      initialProfileId: "strata",
      listProfileCompatibility: vi.fn().mockResolvedValue(read),
      model: modelWithStrata(),
      onEstimate,
    });

    await waitFor(() => expect(onEstimate).toHaveBeenCalled());
    const first = onEstimate.mock.calls[0][0] as EstimateCall;
    expect(pairs(first.configuration.engineParameterValues.values)).toEqual([
      ["parallel-requests", 2n],
      ["expert-vram-mib", 4096n],
      ["context-per-request", 32768n],
      ["expert-host-memory-mib", 16384n],
    ]);
  });
});

describe("ModelDeployDialog largest fitting total context", () => {
  it("shows the selected target's largest fitting total context and follows a target change", async () => {
    const user = setupUser();
    renderDialog({
      initialProfileId: "ninfer-nvfp4",
      listConfiguredExecutionTargets: () =>
        Promise.resolve({ executionTargets: [poolTarget(), workerTarget()] }),
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "ninfer-nvfp4": { largestTotalContextTokens: 126976, startingTotalContextTokens: 126976 },
        }),
        targetCompatibility(workerPlacement, {
          "ninfer-nvfp4": { largestTotalContextTokens: 409600, startingTotalContextTokens: 409600 },
        }),
      ]),
    });

    await screen.findByRole("radio", { name: /NVFP4 ninfer/ });
    await user.click(screen.getByRole("checkbox", { name: "Advanced" }));
    await pickTarget(user, /^node \/ NVIDIA GeForce RTX 5090/);
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(screen.getByText("Step 2 of 5 — Context")).toBeVisible();
    expect(limitChip("Total context")).toBe("124k");

    await user.click(screen.getByRole("button", { name: /Model & machine/ }));
    await pickTarget(user, /^Worker \/ NVIDIA GB10/);
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(limitChip("Total context")).toBe("400k");
  });
});

describe("ModelDeployDialog largest fit under a new scenario", () => {
  it("reads an edited context for the Context step's hints, while the table keeps the opening read", async () => {
    const user = setupUser();
    const listProfileCompatibility = vi.fn((_modelId: string, requested?: SizingScenario) =>
      Promise.resolve(
        scenarioResponse(
          [
            targetCompatibility(poolPlacement, {
              "ninfer-nvfp4":
                requested?.contextTokensPerRequest === 16384
                  ? { largestTotalContextTokens: 98304, startingTotalContextTokens: 98304 }
                  : {
                      allAtOnceContextTokensPerRequest: 32768,
                      largestTotalContextTokens: 126976,
                      startingTotalContextTokens: 126976,
                    },
            }),
          ],
          requested ? scenarioValues : undefined,
        ),
      ),
    );
    renderDialog({ initialProfileId: "ninfer-nvfp4", listProfileCompatibility, scenario });

    await screen.findByRole("button", { name: "Runs on filter: this site" });
    // The opening scenario's read fits 32k per request at its 8 parallel requests.
    await waitFor(() => expect(fitsCell("NVFP4 ninfer")).toBe("32k8 parallel requests"));
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(limitChip("Total context")).toBe("124k");

    const perRequest = screen.getByRole("textbox", { name: "Context per request" });
    await user.clear(perRequest);
    await user.type(perRequest, "16384");
    await user.tab();
    await waitFor(() =>
      expect(listProfileCompatibility).toHaveBeenCalledWith(modelId, {
        contextTokensPerRequest: 16384,
        totalContextTokens: 524288,
      }),
    );
    await waitFor(() => expect(limitChip("Total context")).toBe("96k"));

    // The table answers the opening scenario, so the edit leaves its column alone.
    await user.click(screen.getByRole("button", { name: "Back" }));
    expect(fitsCell("NVFP4 ninfer")).toBe("32k8 parallel requests");
  });
});

describe("ModelDeployDialog shared context", () => {
  it("starts total context at the read's starting value", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    renderDialog({
      initialProfileId: "q4-xl",
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "q4-xl": { largestTotalContextTokens: 910336, startingTotalContextTokens: 910336 },
        }),
      ]),
      onSubmit,
    });

    await screen.findByRole("button", { name: "Runs on filter: this site" });
    await user.click(screen.getByRole("button", { name: "Next" }));
    await waitFor(() =>
      expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue("889k"),
    );
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(summaryContext()).toBe("32k per request · 4 parallel · 889k total");
    await user.click(screen.getByRole("button", { name: "Deploy" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(pairs(onSubmit.mock.calls[0][0].configuration.engineParameterValues.values)).toEqual([
      ["prompt-cache-memory-mib", 8192n],
      ["context-per-request", 32768n],
      ["parallel-requests", 4n],
      ["total-context", 910336n],
    ]);
  });

  it.each([
    {
      case: "a fit above parallel requests × the maximum",
      chips: ["8k", "32k", "64k", "128k", "256k", "1M", "1.9M"],
      largest: 1_999_872,
      starting: 1_999_872,
      total: 1999872n,
    },
    {
      case: "no fit",
      chips: ["8k", "32k", "64k", "128k", "256k"],
      largest: undefined,
      starting: 131072,
      total: 131072n,
    },
  ])("starts total context at $total with $case", async ({ chips, largest, starting, total }) => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    renderDialog({
      initialProfileId: "q4-xl",
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "q4-xl": {
            largestTotalContextTokens: largest,
            startingTotalContextTokens: starting,
          },
        }),
      ]),
      onSubmit,
    });

    await screen.findByRole("button", { name: "Runs on filter: this site" });
    await user.click(screen.getByRole("button", { name: "Next" }));
    // Only a largest fit bounds the total.
    expect(chipLabels("Total context")).toEqual(chips);
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Deploy" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const submitted = pairs(onSubmit.mock.calls[0][0].configuration.engineParameterValues.values);
    expect(submitted.find(([id]) => id === "total-context")).toEqual(["total-context", total]);
  });

  it("starts total context at the engine default per request times the parallel requests when the read fails", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    renderDialog({
      initialProfileId: "q4-xl",
      listProfileCompatibility: vi.fn(() => Promise.reject(new Error("read failed"))),
      onSubmit,
    });

    await screen.findByRole("button", {
      name: /^Not checked: Couldn't check which profiles can run on this site\./,
    });
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue("128k");
  });

  it("starts a context per request one request can't use at the target's lowered value", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    const longContext: SizingScenario = { contextTokensPerRequest: 262144 };
    renderDialog({
      initialProfileId: "q4-xl",
      listProfileCompatibility: vi.fn(() =>
        Promise.resolve(
          scenarioResponse(
            [
              targetCompatibility(poolPlacement, {
                "q4-xl": {
                  allAtOnceContextTokensPerRequest: 24576,
                  largestTotalContextTokens: 98304,
                  startingContextTokensPerRequest: 98304,
                  startingTotalContextTokens: 98304,
                },
              }),
            ],
            {
              "q4-xl": [
                ["prompt-cache-memory-mib", 8192n],
                ["context-per-request", 262144n],
                ["parallel-requests", 4n],
                ["total-context", 1048576n],
              ],
            },
          ),
        ),
      ),
      onSubmit,
      scenario: longContext,
    });

    await screen.findByRole("radio", { name: /Q4_K_XL/ });
    await user.click(screen.getByRole("button", { name: "Next" }));
    // One request at 256k doesn't fit, so it starts at the largest that does, with the total
    // capped at the largest fit.
    await waitFor(() =>
      expect(screen.getByRole("textbox", { name: "Context per request" })).toHaveValue("96k"),
    );
    expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue("96k");
    expect(limitChip("Total context")).toBe("96k");
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Deploy" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(pairs(onSubmit.mock.calls[0][0].configuration.engineParameterValues.values)).toEqual([
      ["prompt-cache-memory-mib", 8192n],
      ["context-per-request", 98304n],
      ["parallel-requests", 4n],
      ["total-context", 98304n],
    ]);
  });

  it.each([
    { case: "above the last largest fit", largest: 196608, shown: "192k" },
    { case: "below the last largest fit", largest: 1048576, shown: "256k" },
  ])(
    "keeps a following total at the same value while its read is pending and after, $case",
    async ({ largest, shown }) => {
      const user = setupUser();
      const rule = ruleLoader(largest);
      const release: (() => void)[] = [];
      // The read of the 64k context per request waits until released.
      const listProfileCompatibility = vi.fn((modelId: string, requested?: SizingScenario) => {
        const response = rule(modelId, requested);
        return requested?.contextTokensPerRequest === 65536
          ? response.then(
              (value) => new Promise<typeof value>((resolve) => release.push(() => resolve(value))),
            )
          : response;
      });
      renderDialog({ initialProfileId: "q4-xl", listProfileCompatibility });

      await screen.findByRole("button", { name: "Runs on filter: this site" });
      await user.click(screen.getByRole("button", { name: "Next" }));
      const total = screen.getByRole("textbox", { name: "Total context" });
      await waitFor(() => expect(total).toHaveValue("128k"));

      await user.click(
        within(screen.getByRole("group", { name: "Context per request presets" })).getByRole(
          "button",
          { name: "64k" },
        ),
      );
      await waitFor(() => expect(release).toHaveLength(1));
      expect(total).toHaveValue(shown);

      await act(() => {
        release[0]();
        return Promise.resolve();
      });
      expect(total).toHaveValue(shown);
    },
  );

  it("follows the context per request and parallel requests with the read's starting total until edited, and relinks it", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    const listProfileCompatibility = ruleLoader(196608);
    renderDialog({ initialProfileId: "q4-xl", listProfileCompatibility, onSubmit });

    await screen.findByRole("button", { name: "Runs on filter: this site" });
    await user.click(screen.getByRole("button", { name: "Next" }));
    const total = screen.getByRole("textbox", { name: "Total context" });
    const perRequest = screen.getByRole("textbox", { name: "Context per request" });
    const parallel = screen.getByRole("textbox", { name: "Parallel requests" });
    await waitFor(() => expect(total).toHaveValue("128k"));
    expect(perRequest).toHaveValue("32k");
    expect(parallel).toHaveValue("4");

    // A settled change sizes the launch again, and the total starts where the read says: the
    // product while it fits, else the largest fit.
    await user.click(
      within(screen.getByRole("group", { name: "Context per request presets" })).getByRole(
        "button",
        { name: "64k" },
      ),
    );
    await waitFor(() =>
      expect(listProfileCompatibility).toHaveBeenLastCalledWith(modelId, {
        contextTokensPerRequest: 65536,
      }),
    );
    await waitFor(() => expect(total).toHaveValue("192k"));
    await user.clear(parallel);
    await user.type(parallel, "2");
    await user.tab();
    await waitFor(() =>
      expect(listProfileCompatibility).toHaveBeenLastCalledWith(modelId, {
        contextTokensPerRequest: 65536,
        parallelRequests: 2,
      }),
    );
    await waitFor(() => expect(total).toHaveValue("128k"));
    expect(followToggle()).toHaveAttribute("aria-pressed", "true");

    // An edited total stays put while the others change, until the link relinks it.
    await user.click(
      within(screen.getByRole("group", { name: "Total context presets" })).getByRole("button", {
        name: "64k",
      }),
    );
    await user.clear(parallel);
    await user.type(parallel, "1");
    await user.tab();
    await waitFor(() =>
      expect(listProfileCompatibility).toHaveBeenLastCalledWith(modelId, {
        contextTokensPerRequest: 65536,
        parallelRequests: 1,
        totalContextTokens: 65536,
      }),
    );
    expect(total).toHaveValue("64k");
    expect(followToggle()).toHaveAttribute("aria-pressed", "false");
    await user.click(followToggle());
    await waitFor(() =>
      expect(listProfileCompatibility).toHaveBeenLastCalledWith(modelId, {
        contextTokensPerRequest: 65536,
        parallelRequests: 1,
      }),
    );
    await waitFor(() => expect(total).toHaveValue("64k"));
    expect(followToggle()).toHaveAttribute("aria-pressed", "true");

    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(summaryContext()).toBe("64k per request · 1 parallel · 64k total");
    await user.click(screen.getByRole("button", { name: "Deploy" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(pairs(onSubmit.mock.calls[0][0].configuration.engineParameterValues.values)).toEqual([
      ["prompt-cache-memory-mib", 8192n],
      ["context-per-request", 65536n],
      ["parallel-requests", 1n],
      ["total-context", 65536n],
    ]);
  });

  it("redraws each context field's bound from the estimate for the dialog's parallel requests", async () => {
    const user = setupUser();
    // The backend's fits grow once fewer parallel requests leave more memory to each request.
    const estimateFit = sharedContextEstimate(runtimeSchemaModel);
    const onEstimate = vi.fn<ResourceEstimateLoader>(async (values) => {
      const parallel = values.configuration.engineParameterValues.values.find(
        (value) => value.parameterId === "parallel-requests",
      )?.value.value;
      const fit = (tokens: number) => ({ reason: ContextBoundReason.LARGEST_FIT, tokens });
      return {
        ...(await estimateFit(values)),
        contextPerRequestBound: fit(parallel === 1n ? 196_608 : 229_376),
        totalContextBound: fit(parallel === 1n ? 1_048_576 : 910_336),
      };
    });
    renderDialog({
      initialProfileId: "q4-xl",
      listProfileCompatibility: ruleLoader(910336),
      onEstimate,
    });

    await screen.findByRole("button", { name: "Runs on filter: this site" });
    await user.click(screen.getByRole("button", { name: "Next" }));
    await waitFor(() => expect(limitChip("Total context")).toBe("889k"));
    expect(limitChip("Context per request")).toBe("224k");

    const parallel = screen.getByRole("textbox", { name: "Parallel requests" });
    await user.clear(parallel);
    await user.type(parallel, "1");
    await user.tab();

    await waitFor(() => expect(limitChip("Total context")).toBe("1M"));
    expect(limitChip("Context per request")).toBe("192k");
  });

  it("sizes the context at once when parallel requests is stepped with a button", async () => {
    const user = setupUser();
    const estimateFit = sharedContextEstimate(runtimeSchemaModel);
    const onEstimate = vi.fn<ResourceEstimateLoader>(async (values) => {
      const parallel = values.configuration.engineParameterValues.values.find(
        (value) => value.parameterId === "parallel-requests",
      )?.value.value;
      return {
        ...(await estimateFit(values)),
        contextPerRequestBound: {
          reason: ContextBoundReason.LARGEST_FIT,
          tokens: parallel === 3n ? 196_608 : 229_376,
        },
      };
    });
    renderDialog({
      initialProfileId: "q4-xl",
      listProfileCompatibility: ruleLoader(910336),
      onEstimate,
    });

    await screen.findByRole("button", { name: "Runs on filter: this site" });
    await user.click(screen.getByRole("button", { name: "Next" }));
    await waitFor(() => expect(limitChip("Context per request")).toBe("224k"));

    // The step settles without the box being left.
    await user.click(screen.getByRole("button", { name: "Decrease Parallel requests" }));

    expect(screen.getByRole("textbox", { name: "Parallel requests" })).toHaveValue("3");
    await waitFor(() => expect(limitChip("Context per request")).toBe("192k"));
  });

  it("offers no largest fit once the estimate on the target has none", async () => {
    const user = setupUser();
    const onEstimate = vi.fn(sharedContextEstimate(runtimeSchemaModel));
    renderDialog({
      initialProfileId: "q4-xl",
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "q4-xl": { largestTotalContextTokens: 910336, startingTotalContextTokens: 910336 },
        }),
      ]),
      onEstimate,
    });

    await screen.findByRole("button", { name: "Runs on filter: this site" });
    await user.click(screen.getByRole("button", { name: "Next" }));
    await waitFor(() => expect(onEstimate).toHaveBeenCalled());
    // The total still starts from the compatibility read's fit.
    await waitFor(() =>
      expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue("889k"),
    );
    // Round sizes only: without an answered bound, no chip offers the slider's end.
    expect(chipLabels("Total context")).toEqual(["8k", "32k", "64k", "128k", "256k"]);
  });

  it("ends the total's slider at the largest fit, with round sizes below it, and returns an edited total to it", async () => {
    const user = setupUser();
    renderDialog({
      initialProfileId: "q4-xl",
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "q4-xl": { largestTotalContextTokens: 910336, startingTotalContextTokens: 910336 },
        }),
      ]),
    });

    await screen.findByRole("button", { name: "Runs on filter: this site" });
    await user.click(screen.getByRole("button", { name: "Next" }));
    const total = screen.getByRole("textbox", { name: "Total context" });
    const presets = within(screen.getByRole("group", { name: "Total context presets" }));
    await waitFor(() => expect(total).toHaveValue("889k"));
    expect(chipLabels("Total context")).toEqual(["8k", "32k", "64k", "128k", "256k", "889k"]);

    await user.click(presets.getByRole("button", { name: "64k" }));
    expect(total).toHaveValue("64k");
    await user.click(presets.getByRole("button", { name: "889k" }));
    expect(total).toHaveValue("889k");
    expect(presets.getByRole("button", { name: "889k" })).toHaveAttribute("aria-pressed", "true");

    await user.click(presets.getByRole("button", { name: "64k" }));
    slideToEnd("Total context");
    expect(total).toHaveValue("889k");
  });

  it.each([
    {
      box: "256k",
      case: "a fit equal to a size",
      chips: ["8k", "32k", "64k", "128k", "256k"],
      fit: 262144,
    },
    { box: "12k", case: "a fit below most sizes", chips: ["8k", "12k"], fit: 12288 },
    { box: "4k", case: "a fit below every size", chips: ["4k"], fit: 4096 },
    {
      box: "1953k",
      case: "a fit above the largest size",
      chips: ["8k", "32k", "64k", "128k", "256k", "1M", "1.9M"],
      fit: 1_999_872,
    },
  ])(
    "offers round sizes below the largest fit, then the fit, with $case",
    async ({ box, chips, fit }) => {
      const user = setupUser();
      renderDialog({
        initialProfileId: "q4-xl",
        listProfileCompatibility: scenarioLoader({}, [
          targetCompatibility(poolPlacement, {
            "q4-xl": { largestTotalContextTokens: fit, startingTotalContextTokens: fit },
          }),
        ]),
      });

      await screen.findByRole("button", { name: "Runs on filter: this site" });
      await user.click(screen.getByRole("button", { name: "Next" }));
      await waitFor(() => expect(chipLabels("Total context")).toEqual(chips));
      expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue(box);
    },
  );

  it("ends the slider at a largest fit above every round size", async () => {
    const user = setupUser();
    renderDialog({
      initialProfileId: "q4-xl",
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "q4-xl": { largestTotalContextTokens: 1_999_872, startingTotalContextTokens: 1_999_872 },
        }),
      ]),
    });

    await screen.findByRole("button", { name: "Runs on filter: this site" });
    await user.click(screen.getByRole("button", { name: "Next" }));
    await waitFor(() => expect(limitChip("Total context")).toBe("1.9M"));

    // The slider ends at the fit, so the starting value sits at its end.
    expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue("1953k");
    const slider = screen.getByRole("slider", { name: "Total context" });
    expect(slider).toHaveValue("1000");
    expect(slider).toHaveAttribute("aria-valuetext", "1,999,872 tokens");
    expect(screen.getByRole("textbox", { name: "Total context" })).not.toHaveAttribute(
      "aria-invalid",
    );
  });

  it("keeps the operator's parallel requests and their error when sliding to the largest fit", async () => {
    const user = setupUser();
    renderDialog({ initialProfileId: "q4-xl", listProfileCompatibility: ruleLoader(910336) });

    await screen.findByRole("button", { name: "Runs on filter: this site" });
    await user.click(screen.getByRole("button", { name: "Next" }));
    const parallel = screen.getByRole("textbox", { name: "Parallel requests" });
    await user.clear(parallel);
    await user.type(parallel, "0");
    await user.tab();
    const parallelError = "Parallel requests must be an integer from 1 to 256 requests.";
    await waitFor(() => expect(fieldError(parallelError)).toBeInTheDocument());

    await waitFor(() => expect(limitChip("Total context")).toBe("889k"));
    slideToEnd("Total context");
    expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue("889k");
    expect(parallel).toHaveValue("0");
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(fieldError(parallelError)).toBeInTheDocument();
    expect(screen.getByText("Step 2 of 3 — Context")).toBeVisible();
  });

  it("keeps an edited total context across profile and target changes", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    renderDialog({
      initialProfileId: "q4-xl",
      listConfiguredExecutionTargets: () =>
        Promise.resolve({ executionTargets: [poolTarget(), workerTarget()] }),
      listProfileCompatibility: scenarioLoader({}, [
        targetCompatibility(poolPlacement, {
          "q4-xl": { largestTotalContextTokens: 910336, startingTotalContextTokens: 910336 },
          "nvfp4-text": { largestTotalContextTokens: 910336, startingTotalContextTokens: 910336 },
        }),
        targetCompatibility(workerPlacement, {
          "q4-xl": { largestTotalContextTokens: 409600, startingTotalContextTokens: 409600 },
          "nvfp4-text": { largestTotalContextTokens: 409600, startingTotalContextTokens: 409600 },
        }),
      ]),
      onSubmit,
    });

    await screen.findByText("Step 1 of 3 — Model & machine");
    await waitFor(() => expect(screen.getByRole("radio", { name: "Q4_K_XL" })).toBeChecked());
    await pickTarget(user, /^node/);
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(screen.getByText("Step 2 of 3 — Context")).toBeVisible();
    expect(limitChip("Total context")).toBe("889k");
    const total = screen.getByRole("textbox", { name: "Total context" });
    await user.clear(total);
    await user.type(total, "65536");
    await user.tab();

    await user.click(screen.getByRole("button", { name: "Back" }));
    await pickTarget(user, /^Worker/);
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(limitChip("Total context")).toBe("400k");
    expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue("64k");

    await user.click(screen.getByRole("button", { name: /Model & machine/ }));
    await user.click(screen.getByRole("radio", { name: "NVFP4 text" }));
    while (!screen.queryByRole("button", { name: "Deploy" }))
      await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Deploy" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const { configuration, placement, profileId } = onSubmit.mock.calls[0][0];
    expect(profileId).toBe("nvfp4-text");
    expect(placement).toEqual(create(ExactPlacementSchema, workerPlacement));
    expect(
      pairs(configuration.engineParameterValues.values).find(([id]) => id === "total-context"),
    ).toEqual(["total-context", 65536n]);
  });

  it("opens a catalog scenario with a total on the Settings step and submits it", async () => {
    const user = setupUser();
    const onSubmit = vi.fn<ComponentProps<typeof ModelDeployDialog>["onSubmit"]>();
    const catalogScenario: SizingScenario = {
      contextTokensPerRequest: 16384,
      totalContextTokens: 131072,
    };
    renderDialog({
      initialProfileId: "q4-xl",
      listProfileCompatibility: ruleLoader(910336),
      onSubmit,
      scenario: catalogScenario,
    });

    await screen.findByRole("button", {
      name: "Runs on filter: this site",
    });
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(screen.getByRole("textbox", { name: "Context per request" })).toHaveValue("16k");
    expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue("128k");
    // The scenario's total stays put, unlinked from the other two.
    expect(followToggle()).toHaveAttribute("aria-pressed", "false");
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Deploy" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(pairs(onSubmit.mock.calls[0][0].configuration.engineParameterValues.values)).toEqual([
      ["prompt-cache-memory-mib", 8192n],
      ["context-per-request", 16384n],
      ["parallel-requests", 4n],
      ["total-context", 131072n],
    ]);
  });
});

describe("ModelDeployDialog scenario polling", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("keeps the first scenario values across polls and refreshes only the placement preview", async () => {
    setTiming(productionTiming);
    vi.useFakeTimers();
    let estimates = 0;
    const onEstimate = vi.fn<ResourceEstimateLoader>(() =>
      Promise.resolve({
        // Another model takes 4 GiB of the GPU after the first read.
        placementPreview: placementPreview([
          devicePool(32n * gib, [other((estimates++ ? 16n : 12n) * gib), previewed(8n * gib)]),
        ]),
      }),
    );
    const onPreviewMemory = vi.fn().mockResolvedValue({
      acceleratorMemoryArchitecture: AcceleratorMemoryArchitecture.UNSPECIFIED,
      advisories: [],
    });
    const changed = {
      "ninfer-nvfp4": [
        ["parallel-requests", 2n],
        ["host-context-mib", 20480n],
        ["total-context", 131072n],
        ["context-per-request", 65536n],
      ],
    } as const;
    const targets = [targetCompatibility(poolPlacement, { "ninfer-nvfp4": {} })];
    let reads = 0;
    const listProfileCompatibility = vi.fn(() =>
      Promise.resolve(scenarioResponse(targets, reads++ ? changed : scenarioValues)),
    );
    renderDialog({
      deployments: [],
      initialProfileId: "ninfer-nvfp4",
      listProfileCompatibility,
      onEstimate,
      onPreviewMemory,
      scenario,
    });

    await advance();
    expect(onEstimate).toHaveBeenCalledOnce();
    expect(onPreviewMemory).toHaveBeenCalledOnce();
    const bar = () =>
      within(screen.getByRole("region", { name: "Predicted memory" })).getByRole("img");
    expect(bar()).toHaveAttribute(
      "aria-label",
      "VRAM on node: 20 GiB used of 32 GiB; deployments: Qwen3.8 27B 8 GiB",
    );

    await advance(productionTiming.profileCompatibilityRefreshMs);
    await advance(productionTiming.profileCompatibilityRefreshMs);
    expect(listProfileCompatibility).toHaveBeenCalledTimes(3);
    expect(onEstimate).toHaveBeenCalledTimes(3);
    expect(onPreviewMemory).toHaveBeenCalledOnce();
    expect(bar()).toHaveAttribute(
      "aria-label",
      "VRAM on node: 24 GiB used of 32 GiB; deployments: Qwen3.8 27B 8 GiB",
    );
    for (const [call] of onEstimate.mock.calls) {
      expect(pairs(call.configuration.engineParameterValues.values)).toEqual(
        scenarioValues["ninfer-nvfp4"],
      );
    }
  });

  it("keeps the first fitting target when a later read ranks targets differently", async () => {
    setTiming(productionTiming);
    vi.useFakeTimers();
    const onEstimate = vi.fn().mockResolvedValue({});
    let reads = 0;
    const listProfileCompatibility = vi.fn(() => {
      const flipped = reads++ > 0;
      return Promise.resolve(
        scenarioResponse(
          [
            targetCompatibility(poolPlacement, {
              "ninfer-nvfp4": { memoryFit: flipped ? MemoryFit.FITS : MemoryFit.EXCEEDS },
            }),
            targetCompatibility(workerPlacement, {
              "ninfer-nvfp4": { memoryFit: flipped ? MemoryFit.EXCEEDS : MemoryFit.FITS },
            }),
          ],
          scenarioValues,
        ),
      );
    });
    renderDialog({
      initialProfileId: "ninfer-nvfp4",
      listConfiguredExecutionTargets: () =>
        Promise.resolve({ executionTargets: [poolTarget(), workerTarget()] }),
      listProfileCompatibility,
      onEstimate,
      scenario,
    });

    await advance();
    expect(onEstimate).toHaveBeenCalledOnce();
    await advance(productionTiming.profileCompatibilityRefreshMs);
    expect(listProfileCompatibility).toHaveBeenCalledTimes(2);
    // The poll refreshes the estimate on the same target.
    expect(onEstimate.mock.calls.map(([call]) => (call as EstimateCall).placement)).toEqual([
      create(ExactPlacementSchema, workerPlacement),
      create(ExactPlacementSchema, workerPlacement),
    ]);
  });

  it("keeps the first read's starting total context, while the largest fit follows later reads", async () => {
    setTiming(productionTiming);
    useFakeTimersWithWaits();
    let reads = 0;
    const listProfileCompatibility = vi.fn(() => {
      const startingTotalContextTokens = reads++ > 0 ? 98304 : 126976;
      return Promise.resolve(
        scenarioResponse([
          targetCompatibility(poolPlacement, {
            "ninfer-nvfp4": {
              largestTotalContextTokens: startingTotalContextTokens,
              startingTotalContextTokens,
            },
          }),
        ]),
      );
    });
    renderDialog({ initialProfileId: "ninfer-nvfp4", listProfileCompatibility });
    await advance();
    fireEvent.click(screen.getByRole("button", { name: "Next" }));
    const expectFit = (fit: string) => {
      expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue("124k");
      expect(limitChip("Total context")).toBe(fit);
    };
    expectFit("124k");

    await advance(productionTiming.profileCompatibilityRefreshMs);

    expect(listProfileCompatibility).toHaveBeenCalledTimes(2);
    expectFit("96k");
  });

  it("slides the total context to the live largest fit, whose bound keeps following reads", async () => {
    setTiming(productionTiming);
    useFakeTimersWithWaits();
    // What every read reports from now on, as free memory changes.
    let live = 126976;
    const listProfileCompatibility = vi.fn(() =>
      Promise.resolve(
        scenarioResponse([
          targetCompatibility(poolPlacement, {
            "ninfer-nvfp4": { largestTotalContextTokens: live, startingTotalContextTokens: live },
          }),
        ]),
      ),
    );
    renderDialog({ initialProfileId: "ninfer-nvfp4", listProfileCompatibility });
    await advance();
    fireEvent.click(screen.getByRole("button", { name: "Next" }));
    const total = () => screen.getByRole("textbox", { name: "Total context" });
    expect(total()).toHaveValue("124k");

    // A later read lowers the fit; the unedited default stays frozen, and the bound follows.
    live = 98304;
    const reads = listProfileCompatibility.mock.calls.length;
    await advance(productionTiming.profileCompatibilityRefreshMs);
    expect(listProfileCompatibility.mock.calls.length).toBeGreaterThan(reads);
    expect(total()).toHaveValue("124k");
    expect(limitChip("Total context")).toBe("96k");

    slideToEnd("Total context");
    await advance();
    expect(total()).toHaveValue("96k");

    // The chosen total stays; the bound moves on with the next read.
    live = 65536;
    await advance(productionTiming.profileCompatibilityRefreshMs);
    expect(total()).toHaveValue("96k");
    expect(limitChip("Total context")).toBe("64k");
  });

  it("keeps the first read's starting total when it has no fit, and offers a later read's fit", async () => {
    setTiming(productionTiming);
    useFakeTimersWithWaits();
    let reads = 0;
    const listProfileCompatibility = vi.fn(() => {
      const fit = reads++ > 0 ? 126976 : undefined;
      return Promise.resolve(
        scenarioResponse([
          targetCompatibility(poolPlacement, {
            "ninfer-nvfp4": {
              // Without a fit, the starting value is the context per request times the parallel
              // requests.
              largestTotalContextTokens: fit,
              startingTotalContextTokens: fit ?? 131072,
            },
          }),
        ]),
      );
    });
    renderDialog({ initialProfileId: "ninfer-nvfp4", listProfileCompatibility });
    await advance();
    fireEvent.click(screen.getByRole("button", { name: "Next" }));
    expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue("128k");

    await advance(productionTiming.profileCompatibilityRefreshMs);

    expect(listProfileCompatibility).toHaveBeenCalledTimes(2);
    expect(screen.getByRole("textbox", { name: "Total context" })).toHaveValue("128k");
    expect(limitChip("Total context")).toBe("124k");
  });

  it("keeps the operator's Runs on chip, place and selection across a refresh", async () => {
    setTiming(productionTiming);
    vi.useFakeTimers();
    const listProfileCompatibility = scenarioLoader({}, twoTargetContexts);
    renderDialog({
      catalogChips: [{ field: "runsOn", values: ["node:worker"] }],
      initialProfileId: "ninfer-nvfp4",
      listConfiguredExecutionTargets: () =>
        Promise.resolve({ executionTargets: [poolTarget(), workerTarget()] }),
      listProfileCompatibility,
    });
    await advance();
    expect(screen.getByRole("button", { name: "Runs on filter: Worker" })).toBeVisible();
    expect(ninferFits()).toBe("16k");

    // Across the site, the most any machine fits.
    fireEvent.click(screen.getByRole("button", { name: "Remove Runs on filter" }));
    expect(ninferFits()).toBe("24k");

    await advance(productionTiming.profileCompatibilityRefreshMs);
    expect(listProfileCompatibility).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole("button", { name: /^Runs on filter/ })).not.toBeInTheDocument();
    expect(ninferFits()).toBe("24k");
    expect(screen.getByRole("radio", { name: "NVFP4 ninfer" })).toBeChecked();
  });

  it("follows the starting chip again when a read without targets drops it", async () => {
    setTiming(productionTiming);
    vi.useFakeTimers();
    let reads = 0;
    const listProfileCompatibility = vi.fn(() =>
      Promise.resolve(reads++ === 1 ? scenarioResponse([]) : scenarioResponse(twoTargetContexts)),
    );
    renderDialog({
      catalogChips: [{ field: "runsOn", values: ["node:worker"] }],
      initialProfileId: "ninfer-nvfp4",
      listConfiguredExecutionTargets: () =>
        Promise.resolve({ executionTargets: [poolTarget(), workerTarget()] }),
      listProfileCompatibility,
    });
    await advance();
    fireEvent.click(screen.getByRole("button", { name: "Remove Runs on filter" }));
    expect(ninferFits()).toBe("24k");

    await advance(productionTiming.profileCompatibilityRefreshMs);
    await advance(productionTiming.profileCompatibilityRefreshMs);
    expect(listProfileCompatibility).toHaveBeenCalledTimes(3);
    // The table puts its starting chip back, and the dialog's place follows it.
    expect(screen.getByRole("button", { name: "Runs on filter: Worker" })).toBeVisible();
    expect(ninferFits()).toBe("16k");
  });

  it("says the context couldn't be sized when its read fails, and starts the other values from the defaults", async () => {
    const onEstimate = vi.fn(sharedContextEstimate(runtimeSchemaModel));
    renderDialog({
      initialProfileId: "ninfer-nvfp4",
      listProfileCompatibility: vi.fn(() => Promise.reject(new Error("read failed"))),
      onEstimate,
      scenario,
    });

    expect(
      await screen.findByRole("button", {
        name: "Not checked: Couldn't check which profiles can run on this site. Couldn't size this context, so other settings start from the profile defaults.",
      }),
    ).toHaveTextContent("Not checked");
    // Without the read, the first estimate names the release, whose defaults the launch then takes.
    await waitFor(() => expect(onEstimate).toHaveBeenCalledTimes(2));
    expect(
      pairs(
        (onEstimate.mock.calls[1][0] as EstimateCall).configuration.engineParameterValues.values,
      ),
    ).toEqual([
      ["parallel-requests", 4n],
      ["host-context-mib", 20480n],
      ["context-per-request", 65536n],
      ["total-context", 524288n],
    ]);
  });
});

// NVFP4 ninfer fits up to 96k total context, 24k per request, on the pool and 64k, 16k per
// request, on the worker.
const twoTargetContexts = [
  targetCompatibility(poolPlacement, {
    "ninfer-nvfp4": {
      allAtOnceContextTokensPerRequest: 24576,
      largestTotalContextTokens: 98304,
      startingTotalContextTokens: 98304,
    },
  }),
  targetCompatibility(workerPlacement, {
    "ninfer-nvfp4": {
      allAtOnceContextTokensPerRequest: 16384,
      largestTotalContextTokens: 65536,
      startingTotalContextTokens: 65536,
    },
  }),
];

// The context per request the ninfer profile fits in the Runs on scope, without its parallel
// requests.
function ninferFits(): string | null | undefined {
  return within(screen.getByRole("row", { name: "NVFP4 ninfer" }))
    .getAllByRole("cell")
    .at(-1)!
    .querySelector("span")?.textContent;
}

// A profile row's Fits up to cell: the context per request, then its parallel requests.
function fitsCell(profile: string): string | null {
  return within(screen.getByRole("row", { name: profile }))
    .getAllByRole("cell")
    .at(-1)!.textContent;
}

// The Deploy summary's context row.
function summaryContext(): string | null | undefined {
  const label = within(screen.getByRole("region", { name: "Summary" })).getByText("Context");
  return label.nextElementSibling?.textContent;
}

interface EstimateCall {
  configuration: { engineParameterValues: { values: ParameterValue[] } };
  placement: unknown;
  profileId: string;
}

function pairs(values: readonly ParameterValue[]) {
  return values.map((value) => [value.parameterId, value.value.value]);
}

/**
 * A compatibility loader whose read carries each profile's scenario values when asked for a
 * scenario, and none otherwise.
 */
function scenarioLoader(_options: object, targets: ReturnType<typeof targetCompatibility>[]) {
  return vi.fn((_modelId: string, requested?: SizingScenario) =>
    Promise.resolve(scenarioResponse(targets, requested ? scenarioValues : undefined)),
  );
}

/** A compatibility read over the targets, with each given profile's engine values. */
function scenarioResponse(
  targets: ReturnType<typeof targetCompatibility>[],
  values: Record<string, readonly (readonly [string, bigint])[]> = {},
) {
  return create(ListModelProfileCompatibilityResponseSchema, {
    ...compatibilityResponse(modelId, ...targets),
    profiles: Object.entries(values).map(([profileId, entries]) =>
      create(ModelProfileSizingSchema, {
        engineParameterValues: {
          values: entries.map(([parameterId, value]) => unsignedValue(parameterId, value)),
        },
        modelId,
        profileId,
      }),
    ),
  });
}

/** Picks the target the pattern names on the Model & machine step. */
async function pickTarget(user: UserEvent, name: RegExp) {
  await user.click(screen.getByRole("combobox", { name: "Machine" }));
  await user.click(screen.getByRole("option", { name }));
}

/** Lets pending reads and the effects they trigger finish under fake timers. */
async function advance(ms = 0) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

/** A size field's chip labels, in order; empty without chips. */
function chipLabels(label: string): string[] {
  const group = screen.queryByRole("group", { name: `${label} presets` });
  return group
    ? within(group)
        .getAllByRole("button")
        .map((chip) => chip.textContent ?? "")
    : [];
}

/** A bounded size field's last chip, its bound; undefined while nothing bounds the field. */
function limitChip(label: string): string | undefined {
  return chipLabels(label).at(-1);
}

function followToggle() {
  return screen.getByRole("button", { name: "Follow the other context fields" });
}

/** Sets a context field to the end of its slider, its bound. */
function slideToEnd(label: string) {
  fireEvent.change(screen.getByRole("slider", { name: label }), { target: { value: "1000" } });
}

function renderDialog(props: Partial<ComponentProps<typeof ModelDeployDialog>> = {}) {
  return render(dialog(props));
}

function dialog(props: Partial<ComponentProps<typeof ModelDeployDialog>> = {}) {
  const listConfiguredExecutionTargets = props.listConfiguredExecutionTargets ?? poolTargets;
  const fits = compatibilityFitEstimates(
    props.model ?? runtimeSchemaModel,
    props.listProfileCompatibility,
  );
  return (
    <ExecutionTargetsWatch watch={executionTargetsWatch(listConfiguredExecutionTargets)}>
      <ModelDeployDialog
        engines={singleReleaseLines(runtimeSchemaReleases)}
        hardwareClasses={[]}
        listConfiguredExecutionTargets={listConfiguredExecutionTargets}
        model={runtimeSchemaModel}
        onEstimate={fits.onEstimate}
        onOpenChange={vi.fn()}
        onPreview={vi.fn()}
        onSubmit={vi.fn()}
        open
        pending={false}
        {...props}
        listProfileCompatibility={fits.listProfileCompatibility}
      />
    </ExecutionTargetsWatch>
  );
}

// Profile rows by name, plus the text of any other body row.
function profileRows(): string[] {
  return within(screen.getByRole("table", { name: "Model profiles" }))
    .getAllByRole("row")
    .slice(1)
    .map((row) => row.getAttribute("aria-label") ?? row.textContent);
}

function profilesFooter(): string | null {
  return screen.getByText(/^\d+ of \d+ profiles?/).textContent;
}

/** The pool target, as the dialog's own execution targets read answers it. */
const poolTargets: ExecutionTargetsRead = () =>
  Promise.resolve({ executionTargets: [poolTarget()] });

function poolTarget() {
  return create(ConfiguredExecutionTargetSchema, {
    displayName: "NVIDIA GeForce RTX 5090",
    executionTargetId: "pool",
    siteNodeId: "node",
    workloadKind: ExecutionTargetWorkloadKind.MODEL,
    siteManager: true,
    availability: {
      connectionState: NodeObservationState.CONNECTED,
      runtimeAvailability: { availability: { case: "available", value: {} } },
    },
  });
}

function workerTarget() {
  return create(ConfiguredExecutionTargetSchema, {
    ...poolTarget(),
    displayName: "NVIDIA GB10",
    executionTargetId: "worker-gpu",
    siteManager: false,
    siteNodeDisplayName: "Worker",
    siteNodeId: "worker",
  });
}

/**
 * A compatibility loader answering like the backend for "q4-xl" on the pool target, whose largest
 * total context that fits is `largest`: the read's values take the scenario's context per request
 * and parallel requests, else the defaults, and its total context, else their product; the target
 * starts the total there, capped at the largest fit.
 */
function ruleLoader(largest: number) {
  return vi.fn((_modelId: string, requested?: SizingScenario) => {
    const perRequest = requested?.contextTokensPerRequest ?? 32768;
    const parallel = requested?.parallelRequests ?? 4;
    const total = requested?.totalContextTokens ?? perRequest * parallel;
    return Promise.resolve(
      scenarioResponse(
        [
          targetCompatibility(poolPlacement, {
            "q4-xl": {
              largestTotalContextTokens: largest,
              startingTotalContextTokens: Math.min(total, largest),
            },
          }),
        ],
        {
          "q4-xl": [
            ["prompt-cache-memory-mib", 8192n],
            ["context-per-request", BigInt(perRequest)],
            ["parallel-requests", BigInt(parallel)],
            ["total-context", BigInt(total)],
          ],
        },
      ),
    );
  });
}
