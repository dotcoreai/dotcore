import { create } from "@bufbuild/protobuf";
import { timestampFromDate } from "@bufbuild/protobuf/wkt";
import { Code, ConnectError } from "@connectrpc/connect";
import { render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";

import { ClientsProvider } from "@/api/clients-provider";
import type { ModelShareClient } from "@/api/model-share-client";
import {
  ListModelSharesResponseSchema,
  ModelShareSchema,
  ModelShareUsageSchema,
  type ModelShareView,
  ModelShareViewSchema,
  RevokeModelShareResponseSchema,
} from "@/gen/dotcore/access/v1/model_shares_pb";
import {
  InferenceRouteSchema,
  InferenceRouteViewSchema,
  ListRoutesResponseSchema,
} from "@/gen/dotcore/inference/v1/routes_pb";
import { ResourceWatchProvider } from "@/resource-watch/resource-watch-provider";
import { FakeResourceWatch } from "@/test/fake-resource-watch";
import { testClients } from "@/test/render-with-clients";
import { setupUser } from "@/test/user";

import { SharesPage } from "./shares-page";

function share(
  id: string,
  sharedWith: string,
  extra: { requests?: bigint; revoked?: boolean; used?: Date } = {},
): ModelShareView {
  const used = extra.used && timestampFromDate(extra.used);
  return create(ModelShareViewSchema, {
    share: create(ModelShareSchema, {
      firstUsedAt: used,
      inferenceRouteId: "route-1",
      modelShareId: id,
      revokedAt: extra.revoked ? timestampFromDate(new Date("2026-12-01T00:00:00Z")) : undefined,
      sharedName: "gemma",
      sharedWith,
    }),
    usage: create(ModelShareUsageSchema, {
      lastUsedAt: used,
      requestCount: extra.requests ?? 0n,
    }),
  });
}

function renderPage(shares: ModelShareView[], client: Partial<ModelShareClient> = {}) {
  const watch = new FakeResourceWatch({
    sources: {
      modelShares: () => Promise.resolve(create(ListModelSharesResponseSchema, { shares })),
      routes: () =>
        Promise.resolve(
          create(ListRoutesResponseSchema, {
            routes: [
              create(InferenceRouteViewSchema, {
                route: create(InferenceRouteSchema, {
                  inferenceRouteId: "route-1",
                  name: "gemma-chat",
                }),
              }),
            ],
          }),
        ),
    },
  });
  render(
    <ClientsProvider clients={testClients({ modelShareClient: client as ModelShareClient })}>
      <ResourceWatchProvider client={watch.client()}>
        <MemoryRouter>
          <SharesPage />
        </MemoryRouter>
      </ResourceWatchProvider>
    </ClientsProvider>,
  );
}

/** The texts of a share's row cells: who it is for with its narrow-screen summary, then the rest. */
function rowCells(sharedWith: string) {
  const row = screen.getByText(sharedWith).closest("tr")!;
  return within(row)
    .getAllByRole("cell")
    .map((cell) => cell.textContent);
}

describe("SharesPage", () => {
  it("lists each share with its route's current name, first and last use and request count", async () => {
    const used = new Date(Date.now() - 2 * 3_600_000);
    renderPage([share("share-2", "Sam"), share("share-1", "Alex", { requests: 12n, used })]);

    await screen.findByText("Alex");
    expect(rowCells("Alex")).toEqual([
      "Alexgemma-chat · 12 requests · used 2 hours ago",
      "gemma-chat",
      "2 hours ago",
      "2 hours ago",
      "12 requests",
      "Revoke",
    ]);
    expect(rowCells("Sam")).toEqual([
      "Samgemma-chat · 0 requests · not used since start",
      "gemma-chat",
      "Never",
      "Not used since start",
      "0 requests",
      "Revoke",
    ]);
  });

  it("marks a revoked share and offers no revoke for it", async () => {
    renderPage([share("share-1", "Alex", { revoked: true })]);

    const cell = (await screen.findByText("Alex")).closest("td")!;
    expect(within(cell).getByText("Revoked")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Revoke share for/ })).not.toBeInTheDocument();
  });

  it("asks before revoking, then shows the share revoked", async () => {
    const user = setupUser();
    const revokeModelShare = vi.fn<ModelShareClient["revokeModelShare"]>((request) =>
      Promise.resolve(
        create(RevokeModelShareResponseSchema, {
          share: share(request.modelShareId ?? "", "Alex", { revoked: true }),
        }),
      ),
    );
    renderPage([share("share-1", "Alex")], { revokeModelShare });

    await user.click(await screen.findByRole("button", { name: "Revoke share for Alex" }));
    expect(revokeModelShare).not.toHaveBeenCalled();
    const dialog = await screen.findByRole("dialog", { name: "Revoke share for Alex?" });
    await user.click(within(dialog).getByRole("button", { name: "Revoke" }));

    expect(revokeModelShare).toHaveBeenCalledOnce();
    expect(revokeModelShare.mock.calls[0][0].modelShareId).toBe("share-1");
    expect(await screen.findByText("Revoked")).toBeInTheDocument();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("keeps the dialog open and shows a failed revoke on its button", async () => {
    const user = setupUser();
    const revokeModelShare = vi.fn<ModelShareClient["revokeModelShare"]>(() =>
      Promise.reject(new ConnectError('model share "share-1" was not found', Code.NotFound)),
    );
    renderPage([share("share-1", "Alex")], { revokeModelShare });

    await user.click(await screen.findByRole("button", { name: "Revoke share for Alex" }));
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "Revoke" }));

    expect(await within(dialog).findByRole("alert")).toHaveTextContent(
      'Revoke was rejected: model share "share-1" was not found.',
    );
  });

  it("shows an empty state pointing at the Models page", async () => {
    renderPage([]);

    expect(await screen.findByText("No shares yet")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Go to models" })).toHaveAttribute("href", "/models");
  });
});
