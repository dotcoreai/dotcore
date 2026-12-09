import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { DurationSchema } from "@bufbuild/protobuf/wkt";
import { Code, ConnectError } from "@connectrpc/connect";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import { createMemoryRouter, RouterProvider } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";

import { ClientsProvider } from "@/api/clients-provider";
import type { SchedulingClient } from "@/api/scheduling-client";
import { PanelNavigationProvider } from "@/components/ui/panel-navigation-provider";
import {
  FallbackGroupSchema,
  InferenceRouteSchema,
  InferenceRouteViewSchema,
  ListRoutesResponseSchema,
} from "@/gen/dotcore/inference/v1/routes_pb";
import {
  ModelDeploymentDesiredState,
  ModelDeploymentSchema,
  ModelDeploymentSnapshotSchema,
} from "@/gen/dotcore/model/v1/deployment_pb";
import { ListModelDeploymentsResponseSchema } from "@/gen/dotcore/model/v1/service_pb";
import { ModelDeploymentStatus } from "@/gen/dotcore/model/v1/state_pb";
import {
  CreateSchedulingRuleResponseSchema,
  DeleteSchedulingRuleResponseSchema,
  GetSchedulingRuleResponseSchema,
  ListSchedulingRulesResponseSchema,
  ReplaceSchedulingRuleResponseSchema,
  SchedulingRuleMemberStatusSchema,
  SchedulingRuleSchema,
  type SchedulingRuleView,
  SchedulingRuleViewSchema,
} from "@/gen/dotcore/scheduling/v1/rules_pb";
import { ListMachinesResponseSchema, MachineSchema } from "@/gen/dotcore/site/v1/service_pb";
import { ResourceWatchProvider } from "@/resource-watch/resource-watch-provider";
import { FakeResourceWatch } from "@/test/fake-resource-watch";
import { waitForInspectorFocus } from "@/test/inspector-actions";
import { testClients } from "@/test/render-with-clients";
import { setupUser } from "@/test/user";

import { SchedulingPage } from "./scheduling-page";

type RuleService = SchedulingClient["rule"];

/**
 * A scheduling rule service holding its rules in memory, like the management API: it creates rules
 * at generation one, and replaces and deletes them only at their current generation.
 */
class FakeSchedulingService {
  readonly client: SchedulingClient;
  private views: SchedulingRuleView[];
  private nextId = 1;

  constructor(views: SchedulingRuleView[]) {
    this.views = views;
    this.client = {
      rule: {
        createSchedulingRule: vi.fn<RuleService["createSchedulingRule"]>((request) => {
          const view = create(SchedulingRuleViewSchema, {
            rule: {
              displayName: request.displayName,
              generation: 1n,
              kind: request.kind,
              modelDeploymentIds: request.modelDeploymentIds,
              schedulingRuleId: `created-${this.nextId++}`,
            },
          });
          this.views.push(view);
          return Promise.resolve(create(CreateSchedulingRuleResponseSchema, { rule: view }));
        }),
        deleteSchedulingRule: vi.fn<RuleService["deleteSchedulingRule"]>((request) => {
          this.current(request.schedulingRuleId ?? "", request.expectedGeneration ?? 0n);
          this.views = this.views.filter(
            (view) => view.rule?.schedulingRuleId !== request.schedulingRuleId,
          );
          return Promise.resolve(create(DeleteSchedulingRuleResponseSchema));
        }),
        getSchedulingRule: vi.fn<RuleService["getSchedulingRule"]>((request) =>
          Promise.resolve(
            create(GetSchedulingRuleResponseSchema, {
              rule: this.views.find(
                (view) => view.rule?.schedulingRuleId === request.schedulingRuleId,
              ),
            }),
          ),
        ),
        listSchedulingRules: vi.fn<RuleService["listSchedulingRules"]>(() =>
          Promise.resolve(create(ListSchedulingRulesResponseSchema, { rules: [...this.views] })),
        ),
        replaceSchedulingRule: vi.fn<RuleService["replaceSchedulingRule"]>((request) => {
          const current = this.current(
            request.schedulingRuleId ?? "",
            request.expectedGeneration ?? 0n,
          );
          const replaced = create(SchedulingRuleViewSchema, {
            members: current.members,
            rule: {
              displayName: request.displayName,
              generation: current.rule!.generation + 1n,
              kind: request.kind,
              modelDeploymentIds: request.modelDeploymentIds,
              schedulingRuleId: request.schedulingRuleId,
            },
          });
          this.views = this.views.map((view) => (view === current ? replaced : view));
          return Promise.resolve(create(ReplaceSchedulingRuleResponseSchema, { rule: replaced }));
        }),
      },
    };
  }

  /** Changes a rule as another client would, bumping its generation. */
  renameElsewhere(id: string, displayName: string) {
    this.views = this.views.map((view) =>
      view.rule?.schedulingRuleId === id
        ? create(SchedulingRuleViewSchema, {
            members: view.members,
            rule: { ...view.rule, displayName, generation: view.rule.generation + 1n },
          })
        : view,
    );
  }

  private current(id: string, expectedGeneration: bigint): SchedulingRuleView {
    const view = this.views.find((candidate) => candidate.rule?.schedulingRuleId === id);
    if (!view) throw new ConnectError(`scheduling rule "${id}" was not found`, Code.NotFound);
    if (view.rule!.generation !== expectedGeneration) {
      throw new ConnectError(
        `scheduling rule "${id}" is at generation ${view.rule!.generation}, not ${expectedGeneration}; read it again and retry`,
        Code.FailedPrecondition,
      );
    }
    return view;
  }
}

function deployment(id: string, name: string, siteNodeId: string) {
  return create(ModelDeploymentSchema, {
    desiredState: ModelDeploymentDesiredState.PRESENT,
    intent: { placement: { siteNodeId } },
    modelDeploymentId: id,
    snapshot: create(ModelDeploymentSnapshotSchema, {
      source: {
        case: "local",
        value: { modelDisplayName: name, modelId: name, modelVersion: "" } as never,
      },
    }),
    state: { status: ModelDeploymentStatus.READY },
  });
}

function idleRule({
  id,
  members,
  memberStatus = [],
  name,
  pauseSeconds,
  wake = true,
}: {
  id: string;
  members: string[];
  memberStatus?: MessageInitShape<typeof SchedulingRuleMemberStatusSchema>[];
  name: string;
  pauseSeconds?: bigint;
  wake?: boolean;
}) {
  return create(SchedulingRuleViewSchema, {
    members: memberStatus,
    rule: create(SchedulingRuleSchema, {
      displayName: name,
      generation: 4n,
      kind: {
        case: "idle",
        value: {
          pauseAfterIdle:
            pauseSeconds === undefined
              ? undefined
              : create(DurationSchema, { seconds: pauseSeconds }),
          wakeOnRequest: wake,
        },
      },
      modelDeploymentIds: members,
      schedulingRuleId: id,
    }),
  });
}

function swapGroup({
  id,
  members,
  memberStatus = [],
  name,
}: {
  id: string;
  members: string[];
  memberStatus?: MessageInitShape<typeof SchedulingRuleMemberStatusSchema>[];
  name: string;
}) {
  return create(SchedulingRuleViewSchema, {
    members: memberStatus,
    rule: create(SchedulingRuleSchema, {
      displayName: name,
      generation: 2n,
      kind: { case: "swapGroup", value: {} },
      modelDeploymentIds: members,
      schedulingRuleId: id,
    }),
  });
}

/** Gemma and Qwen run on gpu1, Flux on gpu2. */
const deployments = [
  deployment("deployment-a", "Gemma", "node-1"),
  deployment("deployment-b", "Qwen", "node-1"),
  deployment("deployment-c", "Flux", "node-2"),
];

const machines = [
  create(MachineSchema, { displayName: "gpu1", machineId: "node-1" }),
  create(MachineSchema, { displayName: "gpu2", machineId: "node-2" }),
];

/** One route, `chat`, serving Gemma and Qwen; Flux is in no route. */
const routes = [
  create(InferenceRouteViewSchema, {
    route: create(InferenceRouteSchema, {
      fallbackGroups: [
        create(FallbackGroupSchema, { modelDeploymentIds: ["deployment-a", "deployment-b"] }),
      ],
      generation: 1n,
      inferenceRouteId: "route-chat",
      name: "chat",
    }),
  }),
];

/**
 * The Scheduling page at `entry`, under a resource watch answering rules, model deployments,
 * machines and routes from the fake service and fixed lists, read again on each `tick`.
 */
function renderPage(views: SchedulingRuleView[], entry = "/models/scheduling") {
  const service = new FakeSchedulingService(views);
  const watch = new FakeResourceWatch({
    sources: {
      machines: () => Promise.resolve(create(ListMachinesResponseSchema, { machines })),
      modelDeployments: () =>
        Promise.resolve(create(ListModelDeploymentsResponseSchema, { deployments })),
      routes: () => Promise.resolve(create(ListRoutesResponseSchema, { routes })),
      schedulingRules: () => service.client.rule.listSchedulingRules({}),
    },
  });
  const router = createMemoryRouter(
    [
      {
        path: "*",
        element: (
          <PanelNavigationProvider>
            <SchedulingPage />
          </PanelNavigationProvider>
        ),
      },
    ],
    { initialEntries: [entry] },
  );
  render(
    <ClientsProvider clients={testClients({ schedulingClient: service.client })}>
      <ResourceWatchProvider client={watch.client()}>
        <RouterProvider router={router} />
      </ResourceWatchProvider>
    </ClientsProvider>,
  );

  return {
    client: service.client,
    router,
    service,
    tick: () => act(() => watch.tick()),
  };
}

/** The texts of each rule row's cells, without the header row. */
function ruleRowCells() {
  return screen
    .getAllByRole("row")
    .filter((row) => row.hasAttribute("aria-controls"))
    .map((row) =>
      within(row)
        .getAllByRole("cell")
        .map((cell) => cell.textContent),
    );
}

describe("SchedulingPage", () => {
  it("offers New rule from the empty state and opens the create form", async () => {
    const user = setupUser();
    renderPage([]);

    const empty = await screen.findByRole("status", { name: "" });
    expect(empty).toHaveTextContent("No rules yet");
    await user.click(within(empty).getByRole("button", { name: "New rule" }));
    await user.click(await screen.findByRole("button", { name: "Idle rule" }));

    const form = await screen.findByRole("form", { name: "New rule" });
    const name = within(form).getByRole("textbox", { name: "Rule name" });
    expect(name).toHaveValue("idle");
    // Models come first and the name last.
    expect(
      within(form).getByRole("combobox", { name: "Models" }).compareDocumentPosition(name) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(within(form).getByRole("textbox", { name: "Idle time" })).toHaveValue("30m");
    expect(within(form).getByRole("switch", { name: "Pause when idle" })).toBeChecked();
    expect(within(form).getByRole("switch", { name: "Wake on request" })).toBeChecked();
  });

  it("lists each rule with its kind, models and behavior", async () => {
    renderPage([
      idleRule({
        id: "rule-a",
        members: ["deployment-a", "deployment-b"],
        name: "Night owls",
        pauseSeconds: 1800n,
      }),
      idleRule({ id: "rule-b", members: ["deployment-c"], name: "Parked", wake: true }),
    ]);

    await screen.findByRole("row", { name: "Night owls" });
    expect(ruleRowCells()).toEqual([
      ["Night owls", "Idle", "GemmaQwen", "Pauses after 30 min idleWakes on request"],
      ["Parked", "Idle", "Flux", "Never pauses on its ownWakes on request"],
    ]);
  });

  it("creates a rule with the exact declaration and opens it", async () => {
    const user = setupUser();
    const { client, router } = renderPage([]);

    await user.click(await screen.findByRole("button", { name: "New rule" }));
    await user.click(await screen.findByRole("button", { name: "Idle rule" }));
    await waitForInspectorFocus(await screen.findByTestId("inspector-content"));
    await user.clear(screen.getByRole("textbox", { name: "Rule name" }));
    await user.type(screen.getByRole("textbox", { name: "Rule name" }), "Night owls");
    const idleTime = screen.getByRole("textbox", { name: "Idle time" });
    await user.clear(idleTime);
    await user.type(idleTime, "1h30m");
    await user.click(screen.getByRole("button", { name: "Show Models options" }));
    await user.click(await screen.findByRole("option", { name: "Gemma Ready" }));
    await user.click(screen.getByRole("button", { name: "Save rule" }));

    await waitFor(() => expect(client.rule.createSchedulingRule).toHaveBeenCalledOnce());
    const request = vi.mocked(client.rule.createSchedulingRule).mock.calls[0][0];
    expect(request.displayName).toBe("Night owls");
    expect(request.modelDeploymentIds).toEqual(["deployment-a"]);
    expect(request.kind?.case).toBe("idle");
    const idle = request.kind?.case === "idle" ? request.kind.value : undefined;
    expect(idle?.pauseAfterIdle?.seconds).toBe(5400n);
    expect(idle?.wakeOnRequest).toBe(true);
    const panel = await screen.findByRole("complementary", { name: "Night owls" });
    expect(within(panel).getByTestId("rule-inspector")).toHaveTextContent("After 1 h 30 min");
    expect(router.state.location.search).toBe("?panel=scheduling%2Frule%3Acreated-1");
    expect(screen.getByRole("row", { name: "Night owls" })).toBeInTheDocument();
  });

  it("saves a new rule under the name that follows its models until the operator types one", async () => {
    const user = setupUser();
    const { client } = renderPage([]);

    await user.click(await screen.findByRole("button", { name: "New rule" }));
    await user.click(await screen.findByRole("button", { name: "Idle rule" }));
    await waitForInspectorFocus(await screen.findByTestId("inspector-content"));
    const name = screen.getByRole("textbox", { name: "Rule name" });
    expect(screen.getByRole("button", { name: "Follow the models" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );

    await user.click(screen.getByRole("button", { name: "Show Models options" }));
    await user.click(await screen.findByRole("option", { name: "Gemma Ready" }));
    expect(name).toHaveValue("idle-gemma");

    await user.type(name, "x");
    expect(name).toHaveValue("idle-gemmax");
    expect(screen.getByRole("button", { name: "Follow the models" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );

    await user.click(screen.getByRole("button", { name: "Follow the models" }));
    expect(name).toHaveValue("idle-gemma");

    await user.click(screen.getByRole("button", { name: "Save rule" }));
    await waitFor(() => expect(client.rule.createSchedulingRule).toHaveBeenCalledOnce());
    expect(vi.mocked(client.rule.createSchedulingRule).mock.calls[0][0].displayName).toBe(
      "idle-gemma",
    );
  });

  it("checks the form before saving and focuses the first invalid field", async () => {
    const user = setupUser();
    const { client } = renderPage([]);

    await user.click(await screen.findByRole("button", { name: "New rule" }));
    await user.click(await screen.findByRole("button", { name: "Idle rule" }));
    await waitForInspectorFocus(await screen.findByTestId("inspector-content"));
    await user.click(screen.getByRole("switch", { name: "Pause when idle" }));
    await user.click(screen.getByRole("switch", { name: "Wake on request" }));
    await user.clear(screen.getByRole("textbox", { name: "Rule name" }));
    await user.click(screen.getByRole("button", { name: "Save rule" }));

    expect(screen.getByRole("switch", { name: "Wake on request" })).toHaveFocus();
    expect(screen.getByRole("textbox", { name: "Rule name" })).toHaveAccessibleDescription(
      "Rule name is required.",
    );
    expect(screen.getByRole("switch", { name: "Wake on request" })).toHaveAccessibleDescription(
      "A request to one of its routes resumes the model and waits until it's ready. Turn on pausing, waking, or both.",
    );
    expect(screen.getByRole("textbox", { name: "Idle time" })).toBeDisabled();
    expect(client.rule.createSchedulingRule).not.toHaveBeenCalled();
  });

  it("edits a rule at its generation and returns to its details", async () => {
    const user = setupUser();
    const { client } = renderPage(
      [
        idleRule({
          id: "rule-a",
          members: ["deployment-a"],
          name: "Night owls",
          pauseSeconds: 1800n,
        }),
      ],
      "/models/scheduling?panel=scheduling%2Frule%3Arule-a",
    );

    const panel = await screen.findByRole("complementary", { name: "Night owls" });
    await user.click(within(panel).getByRole("button", { name: "Edit" }));
    const idleTime = await screen.findByRole("textbox", { name: "Idle time" });
    expect(idleTime).toHaveValue("30m");
    await user.clear(idleTime);
    await user.type(idleTime, "45m");
    await user.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(client.rule.replaceSchedulingRule).toHaveBeenCalledOnce());
    expect(client.rule.replaceSchedulingRule).toHaveBeenCalledWith(
      expect.objectContaining({
        displayName: "Night owls",
        expectedGeneration: 4n,
        modelDeploymentIds: ["deployment-a"],
        schedulingRuleId: "rule-a",
      }),
    );
    const replaced = vi.mocked(client.rule.replaceSchedulingRule).mock.calls[0][0].kind;
    expect(replaced?.case === "idle" ? replaced.value.pauseAfterIdle?.seconds : undefined).toBe(
      2700n,
    );
    expect(await screen.findByTestId("rule-inspector")).toHaveTextContent("After 45 min");
    expect(screen.getByRole("row", { name: "Night owls" })).toHaveTextContent(
      "Pauses after 45 min idle",
    );
  });

  it("reloads the rule with a message when it changed elsewhere since the form opened", async () => {
    const user = setupUser();
    const { client, service } = renderPage(
      [
        idleRule({
          id: "rule-a",
          members: ["deployment-a"],
          name: "Night owls",
          pauseSeconds: 1800n,
        }),
      ],
      "/models/scheduling?panel=scheduling%2Frule%3Arule-a&panel=scheduling%2Fedit%3Arule-a",
    );

    const name = await screen.findByRole("textbox", { name: "Rule name" });
    await waitForInspectorFocus(await screen.findByTestId("inspector-content"));
    service.renameElsewhere("rule-a", "Early birds");
    await user.clear(name);
    await user.type(name, "Late owls");
    await user.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Save" })).toHaveAccessibleDescription(
        "This rule changed since you opened it. The form now shows the current rule: make your changes again and save.",
      ),
    );
    expect(client.rule.getSchedulingRule).toHaveBeenCalledWith({ schedulingRuleId: "rule-a" });
    expect(screen.getByRole("textbox", { name: "Rule name" })).toHaveValue("Early birds");
    expect(screen.getByRole("complementary", { name: "Early birds · Edit" })).toBeInTheDocument();

    // Saving again replaces the rule at the generation the form reloaded.
    await user.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(client.rule.replaceSchedulingRule).toHaveBeenCalledTimes(2));
    expect(vi.mocked(client.rule.replaceSchedulingRule).mock.calls[1][0].expectedGeneration).toBe(
      5n,
    );
    expect(await screen.findByTestId("rule-inspector")).toBeInTheDocument();
  });

  it("lists the sleeping models a member removal leaves paused before saving", async () => {
    const user = setupUser();
    const { client } = renderPage(
      [
        idleRule({
          id: "rule-a",
          members: ["deployment-a", "deployment-b"],
          memberStatus: [
            { modelDeploymentId: "deployment-a", sleeping: true },
            { modelDeploymentId: "deployment-b" },
          ],
          name: "Night owls",
          pauseSeconds: 1800n,
        }),
      ],
      "/models/scheduling?panel=scheduling%2Frule%3Arule-a&panel=scheduling%2Fedit%3Arule-a",
    );

    await waitForInspectorFocus(await screen.findByTestId("inspector-content"));
    await user.click(screen.getByRole("button", { name: "Remove Gemma" }));
    await user.click(screen.getByRole("button", { name: "Save" }));

    const confirmation = await screen.findByRole("dialog", { name: "Save rule?" });
    expect(confirmation).toHaveAccessibleDescription(
      "Saving leaves these models paused: they no longer wake on request.",
    );
    expect(
      within(within(confirmation).getByRole("list", { name: "Sleeping models" }))
        .getAllByRole("listitem")
        .map((item) => item.textContent),
    ).toEqual(["Gemma"]);
    expect(client.rule.replaceSchedulingRule).not.toHaveBeenCalled();

    await user.click(within(confirmation).getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(client.rule.replaceSchedulingRule).toHaveBeenCalledWith(
        expect.objectContaining({ modelDeploymentIds: ["deployment-b"] }),
      ),
    );
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
  });

  it("saves a member removal at once when the removed member is awake", async () => {
    const user = setupUser();
    const { client } = renderPage(
      [
        idleRule({
          id: "rule-a",
          members: ["deployment-a", "deployment-b"],
          memberStatus: [
            { modelDeploymentId: "deployment-a", sleeping: true },
            { modelDeploymentId: "deployment-b" },
          ],
          name: "Night owls",
        }),
      ],
      "/models/scheduling?panel=scheduling%2Frule%3Arule-a&panel=scheduling%2Fedit%3Arule-a",
    );

    await waitForInspectorFocus(await screen.findByTestId("inspector-content"));
    await user.click(screen.getByRole("button", { name: "Remove Qwen" }));
    await user.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(client.rule.replaceSchedulingRule).toHaveBeenCalledOnce());
    expect(screen.queryByRole("dialog", { name: "Save rule?" })).not.toBeInTheDocument();
  });

  it("deletes a rule after listing its sleeping models, at its generation", async () => {
    const user = setupUser();
    const { client, tick } = renderPage([
      idleRule({
        id: "rule-a",
        members: ["deployment-a", "deployment-b", "deployment-c"],
        memberStatus: [
          { modelDeploymentId: "deployment-a", sleeping: true },
          { modelDeploymentId: "deployment-b" },
          { modelDeploymentId: "deployment-c", sleeping: true },
        ],
        name: "Night owls",
      }),
    ]);

    await user.click(await screen.findByRole("row", { name: "Night owls" }));
    const panel = await screen.findByRole("complementary", { name: "Night owls" });
    await user.click(within(panel).getByRole("button", { name: "Delete…" }));

    const confirmation = await screen.findByRole("dialog", { name: "Delete rule?" });
    expect(confirmation).toHaveAccessibleDescription(
      "Delete rule Night owls? This cannot be undone. These models stay paused and no longer wake on request:",
    );
    expect(
      within(within(confirmation).getByRole("list", { name: "Sleeping models" }))
        .getAllByRole("listitem")
        .map((item) => item.textContent),
    ).toEqual(["Gemma", "Flux"]);
    expect(client.rule.deleteSchedulingRule).not.toHaveBeenCalled();

    await user.click(within(confirmation).getByRole("button", { name: "Delete" }));
    expect(client.rule.deleteSchedulingRule).toHaveBeenCalledWith({
      expectedGeneration: 4n,
      schedulingRuleId: "rule-a",
    });
    await waitFor(() => expect(screen.queryByTestId("rule-inspector")).not.toBeInTheDocument());
    await tick();
    expect(await screen.findByText("No rules yet")).toBeInTheDocument();
  });

  it("deletes a rule with no sleeping model without listing any", async () => {
    const user = setupUser();
    renderPage(
      [idleRule({ id: "rule-a", members: ["deployment-a"], name: "Night owls" })],
      "/models/scheduling?panel=scheduling%2Frule%3Arule-a",
    );

    const panel = await screen.findByRole("complementary", { name: "Night owls" });
    await user.click(within(panel).getByRole("button", { name: "Delete…" }));

    const confirmation = await screen.findByRole("dialog", { name: "Delete rule?" });
    expect(confirmation).toHaveAccessibleDescription(
      "Delete rule Night owls? This cannot be undone.",
    );
    expect(within(confirmation).queryByRole("list")).not.toBeInTheDocument();
  });

  it("shows each model's state from the server and hints that a model in no route never wakes", async () => {
    renderPage(
      [
        idleRule({
          id: "rule-a",
          members: ["deployment-a", "deployment-b", "deployment-c"],
          memberStatus: [
            { modelDeploymentId: "deployment-a", waitingRequests: 2, waking: true },
            { modelDeploymentId: "deployment-b", sleeping: true },
          ],
          name: "Night owls",
          pauseSeconds: 1800n,
        }),
      ],
      "/models/scheduling?panel=scheduling%2Frule%3Arule-a",
    );

    const models = await screen.findByRole("list", { name: "Rule models" });
    expect(
      within(models)
        .getAllByRole("listitem")
        .map((item) => item.textContent),
    ).toEqual([
      "GemmaWaking · 2 waiting",
      "QwenSleeping",
      "FluxIn no route, so it never wakesReady",
    ]);
    expect(within(models).getByRole("link", { name: "Flux" })).toHaveAttribute(
      "href",
      "/models?panel=scheduling%2Frule%3Arule-a&panel=models%2Fdeployment%3Adeployment-c",
    );
  });

  it("hints nothing about routes for a rule that never wakes its models", async () => {
    renderPage(
      [
        idleRule({
          id: "rule-a",
          members: ["deployment-c"],
          name: "Night owls",
          pauseSeconds: 1800n,
          wake: false,
        }),
      ],
      "/models/scheduling?panel=scheduling%2Frule%3Arule-a",
    );

    const models = await screen.findByRole("list", { name: "Rule models" });
    expect(
      within(models)
        .getAllByRole("listitem")
        .map((item) => item.textContent),
    ).toEqual(["FluxReady"]);
  });

  it("opens a rule linked from a model deployment's panel, with Back to the deployment", async () => {
    renderPage(
      [idleRule({ id: "rule-a", members: ["deployment-a"], name: "Night owls" })],
      "/models/scheduling?panel=models%2Fdeployment%3Adeployment-a&panel=scheduling%2Frule%3Arule-a",
    );

    const panel = await screen.findByRole("complementary", { name: "Night owls" });
    expect(within(panel).getByRole("button", { name: "Back to Gemma" })).toBeInTheDocument();
  });

  it("does not offer a model another rule already schedules", async () => {
    const user = setupUser();
    renderPage(
      [idleRule({ id: "rule-a", members: ["deployment-a"], name: "Night owls" })],
      "/models/scheduling?panel=scheduling%2Fcreate",
    );

    await user.click(await screen.findByRole("button", { name: "Idle rule" }));
    await waitForInspectorFocus(await screen.findByTestId("inspector-content"));
    await user.click(screen.getByRole("button", { name: "Show Models options" }));
    const gemma = await screen.findByRole("option", { name: /^Gemma/ });
    expect(gemma).toHaveAttribute("aria-disabled", "true");
    expect(gemma).toHaveTextContent("In another rule");
  });

  describe("swap groups", () => {
    it("asks for the kind first, then opens that kind's form and can go back", async () => {
      const user = setupUser();
      renderPage([], "/models/scheduling?panel=scheduling%2Fcreate");

      const kinds = await screen.findByRole("group", { name: "Rule kind" });
      expect(within(kinds).getAllByRole("button")).toEqual([
        within(kinds).getByRole("button", { name: "Idle rule" }),
        within(kinds).getByRole("button", { name: "Swap group" }),
      ]);
      expect(within(kinds).getByRole("button", { name: "Swap group" })).toHaveAccessibleDescription(
        "Models take turns in memory: waking one pauses others in the group to make room.",
      );
      expect(screen.queryByRole("form")).not.toBeInTheDocument();

      await user.click(within(kinds).getByRole("button", { name: "Swap group" }));
      const panel = await screen.findByRole("complementary", { name: "New swap group" });
      const form = within(panel).getByRole("form", { name: "New rule" });
      expect(within(form).queryByRole("switch")).not.toBeInTheDocument();
      expect(within(form).queryByRole("radio")).not.toBeInTheDocument();
      expect(within(form).getByRole("textbox", { name: "Rule name" })).toHaveValue("swap");

      await user.clear(within(form).getByRole("textbox", { name: "Rule name" }));
      await user.type(within(form).getByRole("textbox", { name: "Rule name" }), "GPU 1 swap");
      await user.click(within(form).getByRole("button", { name: "Change kind" }));
      await user.click(await screen.findByRole("button", { name: "Idle rule" }));
      expect(
        await screen.findByRole("complementary", { name: "New idle rule" }),
      ).toBeInTheDocument();
      expect(screen.getByRole("textbox", { name: "Rule name" })).toHaveValue("GPU 1 swap");
      expect(screen.getByRole("switch", { name: "Pause when idle" })).toBeChecked();
    });

    it("creates a swap group with the exact declaration and opens it", async () => {
      const user = setupUser();
      const { client } = renderPage([]);

      await user.click(await screen.findByRole("button", { name: "New rule" }));
      await user.click(await screen.findByRole("button", { name: "Swap group" }));
      await waitForInspectorFocus(await screen.findByTestId("inspector-content"));
      await user.click(screen.getByRole("button", { name: "Show Models options" }));
      await user.click(await screen.findByRole("option", { name: "Gemma gpu1 Ready" }));
      await user.click(screen.getByRole("button", { name: "Show Models options" }));
      await user.click(await screen.findByRole("option", { name: "Qwen gpu1 Ready" }));
      await user.click(screen.getByRole("button", { name: "Save rule" }));

      await waitFor(() => expect(client.rule.createSchedulingRule).toHaveBeenCalledOnce());
      const request = vi.mocked(client.rule.createSchedulingRule).mock.calls[0][0];
      expect(request.displayName).toBe("swap-gemma-qwen");
      expect(request.modelDeploymentIds).toEqual(["deployment-a", "deployment-b"]);
      expect(request.kind?.case).toBe("swapGroup");
      const panel = await screen.findByRole("complementary", { name: "swap-gemma-qwen" });
      expect(
        within(panel)
          .getAllByRole("term")
          .map((term) => [term.textContent, term.nextElementSibling?.textContent]),
      ).toEqual([
        ["Wake on request", "Yes"],
        ["Kind", "Swap group"],
        ["Rule ID", "created-1"],
      ]);
    });

    it("lists a swap group with its kind and behavior", async () => {
      renderPage([
        swapGroup({ id: "rule-s", members: ["deployment-a", "deployment-b"], name: "GPU 1 swap" }),
        swapGroup({ id: "rule-t", members: ["deployment-c"], name: "GPU 2 swap" }),
      ]);

      await screen.findByRole("row", { name: "GPU 1 swap" });
      expect(ruleRowCells()).toEqual([
        [
          "GPU 1 swap",
          "Swap group",
          "GemmaQwen",
          "Wakes on requestPauses other members to make room",
        ],
        ["GPU 2 swap", "Swap group", "Flux", "Wakes on requestPauses other members to make room"],
      ]);
    });

    it("edits a swap group at its generation, keeping its kind", async () => {
      const user = setupUser();
      const { client } = renderPage(
        [swapGroup({ id: "rule-s", members: ["deployment-a"], name: "GPU 1 swap" })],
        "/models/scheduling?panel=scheduling%2Frule%3Arule-s",
      );

      const panel = await screen.findByRole("complementary", { name: "GPU 1 swap" });
      await user.click(within(panel).getByRole("button", { name: "Edit" }));
      const form = await screen.findByRole("form", { name: "Edit rule" });
      expect(within(form).queryByRole("button", { name: "Change kind" })).not.toBeInTheDocument();
      await waitForInspectorFocus(await screen.findByTestId("inspector-content"));
      await user.click(within(form).getByRole("button", { name: "Show Models options" }));
      await user.click(await screen.findByRole("option", { name: "Qwen gpu1 Ready" }));
      await user.click(within(form).getByRole("button", { name: "Save" }));

      await waitFor(() => expect(client.rule.replaceSchedulingRule).toHaveBeenCalledOnce());
      const request = vi.mocked(client.rule.replaceSchedulingRule).mock.calls[0][0];
      expect(request).toMatchObject({
        displayName: "GPU 1 swap",
        expectedGeneration: 2n,
        modelDeploymentIds: ["deployment-a", "deployment-b"],
        schedulingRuleId: "rule-s",
      });
      expect(request.kind?.case).toBe("swapGroup");
      expect(await screen.findByTestId("rule-inspector")).toHaveTextContent("Qwen");
    });

    it("deletes a swap group after listing its sleeping models, at its generation", async () => {
      const user = setupUser();
      const { client } = renderPage(
        [
          swapGroup({
            id: "rule-s",
            members: ["deployment-a", "deployment-b"],
            memberStatus: [
              { modelDeploymentId: "deployment-a" },
              { modelDeploymentId: "deployment-b", sleeping: true },
            ],
            name: "GPU 1 swap",
          }),
        ],
        "/models/scheduling?panel=scheduling%2Frule%3Arule-s",
      );

      const panel = await screen.findByRole("complementary", { name: "GPU 1 swap" });
      await user.click(within(panel).getByRole("button", { name: "Delete…" }));
      const confirmation = await screen.findByRole("dialog", { name: "Delete rule?" });
      expect(
        within(within(confirmation).getByRole("list", { name: "Sleeping models" }))
          .getAllByRole("listitem")
          .map((item) => item.textContent),
      ).toEqual(["Qwen"]);

      await user.click(within(confirmation).getByRole("button", { name: "Delete" }));
      expect(client.rule.deleteSchedulingRule).toHaveBeenCalledWith({
        expectedGeneration: 2n,
        schedulingRuleId: "rule-s",
      });
      await waitFor(() => expect(screen.queryByTestId("rule-inspector")).not.toBeInTheDocument());
    });

    it("shows each member's machine and its draining, waking or sleeping state", async () => {
      renderPage(
        [
          swapGroup({
            id: "rule-s",
            members: ["deployment-a", "deployment-b", "deployment-c"],
            memberStatus: [
              { draining: true, modelDeploymentId: "deployment-a" },
              { modelDeploymentId: "deployment-b", waitingRequests: 3, waking: true },
              { modelDeploymentId: "deployment-c", sleeping: true },
            ],
            name: "GPU 1 swap",
          }),
        ],
        "/models/scheduling?panel=scheduling%2Frule%3Arule-s",
      );

      const models = await screen.findByRole("list", { name: "Rule models" });
      await waitFor(() =>
        expect(
          within(models)
            .getAllByRole("listitem")
            .map((item) => item.textContent),
        ).toEqual([
          "Gemmagpu1Draining",
          "Qwengpu1Waking · 3 waiting",
          "Fluxgpu2 · In no route, so it never wakesSleeping",
        ]),
      );
    });

    it("offers a model an idle rule schedules, but not one another swap group holds", async () => {
      const user = setupUser();
      renderPage(
        [
          idleRule({ id: "rule-a", members: ["deployment-a"], name: "Night owls" }),
          swapGroup({ id: "rule-s", members: ["deployment-b"], name: "GPU 1 swap" }),
        ],
        "/models/scheduling?panel=scheduling%2Fcreate",
      );

      await user.click(await screen.findByRole("button", { name: "Swap group" }));
      await waitForInspectorFocus(await screen.findByTestId("inspector-content"));
      await user.click(screen.getByRole("button", { name: "Show Models options" }));
      expect(await screen.findByRole("option", { name: "Gemma gpu1 Ready" })).not.toHaveAttribute(
        "aria-disabled",
      );
      const qwen = screen.getByRole("option", { name: /^Qwen/ });
      expect(qwen).toHaveAttribute("aria-disabled", "true");
      expect(qwen).toHaveTextContent("In another rule");
    });
  });
});
