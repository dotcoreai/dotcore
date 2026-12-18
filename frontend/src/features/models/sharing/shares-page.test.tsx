import { create } from "@bufbuild/protobuf";
import { timestampFromDate } from "@bufbuild/protobuf/wkt";
import { Code, ConnectError } from "@connectrpc/connect";
import { render, screen, waitFor, within } from "@testing-library/react";
import { createMemoryRouter, RouterProvider } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";

import { ClientsProvider } from "@/api/clients-provider";
import type { ModelShareClient } from "@/api/model-share-client";
import { PanelNavigationProvider } from "@/components/ui/panel-navigation-provider";
import {
  CreateModelShareResponseSchema,
  ListModelSharesResponseSchema,
  ModelShareSchema,
  ModelShareUsageSchema,
  type ModelShareView,
  ModelShareViewSchema,
  RevokeModelShareResponseSchema,
} from "@/gen/dotcore/access/v1/model_shares_pb";
import {
  FallbackGroupSchema,
  InferenceRouteSchema,
  InferenceRouteViewSchema,
  ListRoutesResponseSchema,
} from "@/gen/dotcore/inference/v1/routes_pb";
import {
  ModelDeploymentSchema,
  ModelDeploymentSnapshotSchema,
} from "@/gen/dotcore/model/v1/deployment_pb";
import { ListModelDeploymentsResponseSchema } from "@/gen/dotcore/model/v1/service_pb";
import { ResourceWatchProvider } from "@/resource-watch/resource-watch-provider";
import { FakeResourceWatch } from "@/test/fake-resource-watch";
import { testClients } from "@/test/render-with-clients";
import { setupUser } from "@/test/user";

import { SharesPage } from "./shares-page";

const hoursAgo = (hours: number) => timestampFromDate(new Date(Date.now() - hours * 3_600_000));

function share(
  id: string,
  sharedWith: string,
  extra: {
    added?: boolean;
    requests?: bigint;
    revoked?: boolean;
    route?: string;
    used?: number;
  } = {},
): ModelShareView {
  const used = extra.used === undefined ? undefined : hoursAgo(extra.used);
  return create(ModelShareViewSchema, {
    share: create(ModelShareSchema, {
      acceptedAt: extra.added ? hoursAgo(5) : undefined,
      createdAt: hoursAgo(6),
      firstUsedAt: used,
      inferenceRouteId: extra.route ?? "route-1",
      modelShareId: id,
      revokedAt: extra.revoked ? hoursAgo(1) : undefined,
      sharedName: "gemma",
      sharedWith,
    }),
    usage: create(ModelShareUsageSchema, {
      lastUsedAt: used,
      requestCount: extra.requests ?? 0n,
    }),
  });
}

function route(id: string, name: string, members: string[]) {
  return create(InferenceRouteViewSchema, {
    route: create(InferenceRouteSchema, {
      fallbackGroups: [create(FallbackGroupSchema, { modelDeploymentIds: members })],
      inferenceRouteId: id,
      name,
    }),
  });
}

function deployment(id: string, name: string) {
  return create(ModelDeploymentSchema, {
    modelDeploymentId: id,
    snapshot: create(ModelDeploymentSnapshotSchema, {
      source: {
        case: "local",
        value: { modelDisplayName: name, modelId: name, modelVersion: "" } as never,
      },
    }),
  });
}

/** Gemma behind `gemma-chat`, Qwen behind `qwen-chat`. */
const routes = [
  route("route-1", "gemma-chat", ["deployment-1"]),
  route("route-2", "qwen-chat", ["deployment-2"]),
];
const deployments = [deployment("deployment-1", "Gemma"), deployment("deployment-2", "Qwen")];

function renderPage(
  shares: ModelShareView[],
  client: Partial<ModelShareClient> = {},
  entry = "/models/shares",
) {
  const watch = new FakeResourceWatch({
    sources: {
      modelDeployments: () =>
        Promise.resolve(create(ListModelDeploymentsResponseSchema, { deployments })),
      modelShares: () => Promise.resolve(create(ListModelSharesResponseSchema, { shares })),
      routes: () => Promise.resolve(create(ListRoutesResponseSchema, { routes })),
    },
  });
  const router = createMemoryRouter(
    [
      {
        path: "*",
        element: (
          <PanelNavigationProvider>
            <SharesPage />
          </PanelNavigationProvider>
        ),
      },
    ],
    { initialEntries: [entry] },
  );
  render(
    <ClientsProvider clients={testClients({ modelShareClient: client as ModelShareClient })}>
      <ResourceWatchProvider client={watch.client()}>
        <RouterProvider router={router} />
      </ResourceWatchProvider>
    </ClientsProvider>,
  );

  return { router };
}

/** The texts of each share row's cells, in display order, without the header row. */
function shareRowCells() {
  return screen
    .getAllByRole("row")
    .filter((row) => row.hasAttribute("aria-controls"))
    .map((row) =>
      within(row)
        .getAllByRole("cell")
        .map((cell) => cell.textContent),
    );
}

const someShares = () => [
  share("share-1", "Robin", { revoked: true }),
  share("share-2", "Alex", { added: true, requests: 12n, used: 2 }),
  share("share-3", "Sam", { route: "route-2" }),
];

describe("SharesPage", () => {
  it("lists shares waiting for the friend first and revoked ones last", async () => {
    renderPage(someShares());

    await screen.findByRole("row", { name: "Alex" });
    expect(shareRowCells()).toEqual([
      ["Sam", "qwen-chat", "Waiting", "—", "0"],
      ["Alex", "gemma-chat", "Added", "2 hours ago", "12"],
      ["Robin", "gemma-chat", "Revoked", "—", "0"],
    ]);
  });

  it("searches on who the share is for and the model, and filters on the state", async () => {
    const user = setupUser();
    const { router } = renderPage(someShares());
    await screen.findByRole("row", { name: "Alex" });

    await user.type(screen.getByRole("searchbox", { name: "Filter shares" }), "qwen");
    expect(shareRowCells().map(([name]) => name)).toEqual(["Sam"]);
    await user.clear(screen.getByRole("searchbox", { name: "Filter shares" }));
    await user.type(screen.getByRole("searchbox", { name: "Filter shares" }), "rob");
    expect(shareRowCells().map(([name]) => name)).toEqual(["Robin"]);
    await user.clear(screen.getByRole("searchbox", { name: "Filter shares" }));

    await user.click(screen.getByRole("button", { name: "Filter" }));
    await user.click(await screen.findByRole("menuitem", { name: "State" }));
    const menu = await screen.findByRole("menu");
    await user.click(within(menu).getByRole("menuitemcheckbox", { name: /Revoked/ }));
    await user.click(within(menu).getByRole("menuitemcheckbox", { name: /Added/ }));

    expect(shareRowCells().map(([name]) => name)).toEqual(["Alex", "Robin"]);
    expect(router.state.location.search).toBe("?f=state&state=revoked&state=added");
  });

  it("opens a share's sidebar from its row with its state, route, dates and use", async () => {
    const user = setupUser();
    const { router } = renderPage(someShares());

    await user.click(await screen.findByRole("row", { name: "Alex" }));

    const panel = await screen.findByRole("complementary", { name: "Alex" });
    expect(router.state.location.search).toBe("?panel=shares%2Fshare%3Ashare-2");
    const details = within(panel).getByTestId("share-inspector");
    expect(
      [...details.querySelectorAll("dt")].map(
        (term) => `${term.textContent}: ${term.nextElementSibling?.textContent}`,
      ),
    ).toEqual([
      "State: Added",
      "Route: gemma-chat",
      "Created: 6 hours ago",
      "Added: 5 hours ago",
      "First used: 2 hours ago",
      "Last used: 2 hours ago",
      "Requests: 12",
    ]);
    expect(within(panel).getByRole("link", { name: "gemma-chat" })).toHaveAttribute(
      "href",
      "/routes?panel=shares%2Fshare%3Ashare-2&panel=routes%2Froute%3Aroute-1",
    );
  });

  it("goes back from a share opened from a route to that route", async () => {
    const user = setupUser();
    const { router } = renderPage(
      someShares(),
      {},
      "/models/shares?panel=routes%2Froute%3Aroute-1&panel=shares%2Fshare%3Ashare-2",
    );

    await user.click(await screen.findByRole("button", { name: /^Back to/ }));

    await waitFor(() =>
      expect(router.state.location.search).toBe("?panel=routes%2Froute%3Aroute-1"),
    );
  });

  it("revokes from the sidebar after asking, then shows the share revoked", async () => {
    const user = setupUser();
    const revokeModelShare = vi.fn<ModelShareClient["revokeModelShare"]>((request) =>
      Promise.resolve(
        create(RevokeModelShareResponseSchema, {
          share: share(request.modelShareId ?? "", "Alex", { added: true, revoked: true }),
        }),
      ),
    );
    renderPage(someShares(), { revokeModelShare }, "/models/shares?panel=shares%2Fshare%3Ashare-2");

    const panel = await screen.findByRole("complementary", { name: "Alex" });
    await user.click(within(panel).getByRole("button", { name: "Revoke…" }));
    expect(revokeModelShare).not.toHaveBeenCalled();
    const dialog = await screen.findByRole("dialog", { name: "Revoke share for Alex?" });
    await user.click(within(dialog).getByRole("button", { name: "Revoke" }));

    expect(revokeModelShare).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ modelShareId: "share-2" }),
    );
    await waitFor(() =>
      expect(screen.getByRole("row", { name: "Alex" })).toHaveTextContent("Revoked"),
    );
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(within(panel).queryByRole("button", { name: "Revoke…" })).not.toBeInTheDocument();
  });

  it("keeps the confirmation open and shows a failed revoke on its button", async () => {
    const user = setupUser();
    const revokeModelShare = vi.fn<ModelShareClient["revokeModelShare"]>(() =>
      Promise.reject(new ConnectError('model share "share-2" was not found', Code.NotFound)),
    );
    renderPage(someShares(), { revokeModelShare }, "/models/shares?panel=shares%2Fshare%3Ashare-2");

    const panel = await screen.findByRole("complementary", { name: "Alex" });
    await user.click(within(panel).getByRole("button", { name: "Revoke…" }));
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "Revoke" }));

    expect(await within(dialog).findByRole("alert")).toHaveTextContent(
      'Revoke was rejected: model share "share-2" was not found.',
    );
  });

  it("shares a model picked from the models a route reaches", async () => {
    const user = setupUser();
    const createModelShare = vi.fn<ModelShareClient["createModelShare"]>(() =>
      Promise.resolve(
        create(CreateModelShareResponseSchema, {
          share: share("share-4", "Jo", { route: "route-2" }),
          shareString: "dcshare1.secret",
        }),
      ),
    );
    renderPage(someShares(), { createModelShare });

    await user.click(await screen.findByRole("button", { name: "Share a model" }));
    const dialog = await screen.findByRole("dialog", { name: "Share a model" });
    await user.selectOptions(within(dialog).getByRole("combobox", { name: "Model" }), "Qwen");
    await user.type(within(dialog).getByRole("textbox", { name: "Who is it for" }), "Jo");
    await user.click(within(dialog).getByRole("button", { name: "Create and copy" }));

    expect(createModelShare).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ inferenceRouteId: "route-2", sharedWith: "Jo" }),
    );
    expect(await screen.findByRole("dialog", { name: "Share Qwen" })).toHaveTextContent(
      "dcshare1.secret",
    );
  });

  it("shows an empty state pointing at the Models page", async () => {
    renderPage([]);

    expect(await screen.findByText("No shares yet")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Go to models" })).toHaveAttribute("href", "/models");
  });
});
