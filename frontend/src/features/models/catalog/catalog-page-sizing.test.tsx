import { create } from "@bufbuild/protobuf";
import { screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import {
  currentLocation,
  renderModelsSection,
} from "@/features/models/deployed/models-section-test-support";
import { profileSizing } from "@/features/models/profiles/profile-compatibility-test-support";
import { SizingLevel } from "@/gen/dotcore/model/v1/deployment_pb";
import { ListModelProfileCompatibilityResponseSchema } from "@/gen/dotcore/model/v1/service_pb";
import { setupUser } from "@/test/user";

import { syntheticCatalog } from "./catalog-table-test-support";

// The site read gives the synthetic catalog's profiles each a sizing status: fast is fitted,
// quality is rough, sized is carried over from another release, and the rest are not sized.
function siteRead() {
  const sized = (level: SizingLevel, carriedOver = false) => ({
    acceleratorMemoryBytes: 8_000_000_000n,
    hardwareClassId: "nvidia",
    sizingStatus: { carriedOver, level },
  });
  const notSized = { hardwareClassId: "nvidia", sizingStatus: { level: SizingLevel.NOT_SIZED } };
  return create(ListModelProfileCompatibilityResponseSchema, {
    profiles: [
      profileSizing("alpha-7b", "fast", sized(SizingLevel.FITTED)),
      profileSizing("alpha-7b", "quality", sized(SizingLevel.ROUGH)),
      profileSizing("alpha-7b", "sized", sized(SizingLevel.VALIDATED, true)),
      profileSizing("alpha-7b", "cpu", notSized),
      profileSizing("alpha-7b", "orphan", notSized),
      profileSizing("bare", "plain", notSized),
    ],
  });
}

async function renderCatalog() {
  const user = setupUser();
  const { engines, hardwareClasses, models } = syntheticCatalog();
  const rendered = renderModelsSection({
    compatibility: vi.fn(() => Promise.resolve(siteRead())),
    engineReleases: [...engines.releases],
    estimate: vi.fn(),
    hardwareClasses,
    initialEntry: "/models/catalog",
    models,
  });
  await screen.findByRole("table", { name: "Model catalog" });
  await waitFor(() => expect(screen.queryByText("Loading estimate")).not.toBeInTheDocument());
  return { ...rendered, user };
}

const catalogTable = () => screen.getByRole("table", { name: "Model catalog" });

function rowCells(name: string): string[] {
  return within(screen.getByRole("row", { name }))
    .getAllByRole("cell")
    .map((cell) => cell.textContent);
}

describe("Catalog sizing status", () => {
  it("badges weak and carried-over profiles and rolls sizing up per model", async () => {
    const { user } = await renderCatalog();
    await user.click(screen.getByRole("button", { name: "Show profiles for Alpha 7B" }));

    expect(rowCells("Alpha 7B")[0]).toBe(
      "Alpha 7BVision · Chat, Decisions · 5 profiles · 3 of 5 sized",
    );
    expect(rowCells("Bare")[0]).toBe("BareChat · 1 profile · 0 of 1 sized");
    // Fitted shows no badge; the others show theirs under the memory value.
    expect(rowCells("Alpha 7B · Fast")[2]).toBe("7.5 GiB");
    expect(rowCells("Alpha 7B · Quality")[2]).toBe("7.5 GiBRough");
    expect(rowCells("Alpha 7B · Sized")[2]).toMatch(/Carried over$/);
    expect(rowCells("Alpha 7B · cpu")[2]).toMatch(/Not sized$/);
  });

  it("keeps the sized profiles with the Sized only preset and records the levels in the URL", async () => {
    const { router, user } = await renderCatalog();
    await user.click(screen.getByRole("button", { name: "Filter" }));
    await user.click(await screen.findByRole("menuitem", { name: "Sizing" }));
    expect(
      within(await screen.findByRole("menu"))
        .getAllByRole("menuitemcheckbox")
        .map((item) => item.textContent),
    ).toEqual(["Not sized2", "Rough1", "Fitted1", "Validated1"]);

    await user.click(screen.getByRole("menuitem", { name: "Sized only" }));

    expect(screen.getByRole("button", { name: "Sizing filter: Sized only" })).toBeVisible();
    expect(currentLocation(router)).toBe(
      "/models/catalog?f=sizing&sizing=rough&sizing=fitted&sizing=validated",
    );
    await user.click(screen.getByRole("button", { name: "Show profiles for Alpha 7B" }));
    expect(
      within(catalogTable())
        .getAllByRole("row")
        .slice(1)
        .map((row) => row.getAttribute("aria-label")),
    ).toEqual(["Alpha 7B", "Alpha 7B · Fast", "Alpha 7B · Quality", "Alpha 7B · Sized"]);
  });

  it("shows where each engine release stands under the table", async () => {
    await renderCatalog();

    const standing = screen.getByRole("region", { name: "Engine releases" });
    const rows = within(standing)
      .getAllByRole("row")
      .map((row) => [...row.querySelectorAll("th, td")].map((cell) => cell.textContent));

    expect(rows).toEqual([
      ["Release", "Role", "Models", "Sized", "Carried over", "Not sized", "Pinned"],
      ["llama-1", "Default", "1", "2", "0", "1", "0"],
      ["vllm-1", "Default", "2", "0", "1", "1", "0"],
    ]);
  });
});
