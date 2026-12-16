import { create } from "@bufbuild/protobuf";
import { timestampFromDate } from "@bufbuild/protobuf/wkt";
import { render, screen, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import {
  ModelShareSchema,
  ModelShareUsageSchema,
  type ModelShareView,
  ModelShareViewSchema,
} from "@/gen/dotcore/access/v1/model_shares_pb";
import { setupUser } from "@/test/user";

import { activeShareSummaries } from "./active-shares";
import { SharesSection } from "./shares-section";

const hoursAgo = (hours: number) => timestampFromDate(new Date(Date.now() - hours * 3_600_000));

function share(
  id: string,
  sharedWith: string,
  route: string,
  state: "added" | "revoked" | "waiting",
  usedHoursAgo?: number,
): ModelShareView {
  return create(ModelShareViewSchema, {
    share: create(ModelShareSchema, {
      acceptedAt: state === "added" ? hoursAgo(5) : undefined,
      inferenceRouteId: route,
      modelShareId: id,
      revokedAt: state === "revoked" ? hoursAgo(1) : undefined,
      sharedWith,
    }),
    usage: create(ModelShareUsageSchema, {
      lastUsedAt: usedHoursAgo === undefined ? undefined : hoursAgo(usedHoursAgo),
    }),
  });
}

const hrefFor = (id: string) => `/models?panel=shares%2Fshare%3A${id}`;

describe("activeShareSummaries", () => {
  it("lists the waiting and added shares of every given route, waiting first, without revoked ones", () => {
    const views = [
      share("s-added", "Ana", "route-a", "added", 2),
      share("s-revoked", "Bo", "route-a", "revoked"),
      share("s-waiting", "Cy", "route-b", "waiting"),
      share("s-other", "Di", "route-c", "waiting"),
    ];

    expect(
      activeShareSummaries(views, new Set(["route-a", "route-b"]), hrefFor).map(
        ({ href, name, shareId, state }) => ({ href, name, shareId, state }),
      ),
    ).toEqual([
      { href: hrefFor("s-waiting"), name: "Cy", shareId: "s-waiting", state: "waiting" },
      { href: hrefFor("s-added"), name: "Ana", shareId: "s-added", state: "added" },
    ]);
  });

  it("is empty before the shares are read", () => {
    expect(activeShareSummaries(undefined, new Set(["route-a"]), hrefFor)).toEqual([]);
  });
});

describe("SharesSection", () => {
  it("shows each share's name linking to its sidebar, its state and its last use", () => {
    const summaries = activeShareSummaries(
      [share("s-1", "Ana", "route-a", "added", 3), share("s-2", "Cy", "route-a", "waiting")],
      new Set(["route-a"]),
      hrefFor,
    );
    render(<SharesSection shares={summaries} />);

    const rows = within(screen.getByRole("list", { name: "Shares" })).getAllByRole("listitem");
    expect(rows.map((row) => row.textContent)).toEqual(["CyWaiting", "Ana3 hours agoAdded"]);
    expect(screen.getByRole("link", { name: "Ana" })).toHaveAttribute("href", hrefFor("s-1"));
    expect(screen.getByRole("link", { name: "Cy" })).toHaveAttribute("href", hrefFor("s-2"));
  });

  it("shows a one-line empty state and opens the share dialog from the header", async () => {
    const user = setupUser();
    const onShare = vi.fn();
    render(<SharesSection onShare={onShare} shares={[]} />);

    expect(screen.getByText("Not shared")).toBeInTheDocument();
    expect(screen.queryByRole("list")).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Share" }));
    expect(onShare).toHaveBeenCalledTimes(1);
  });
});
