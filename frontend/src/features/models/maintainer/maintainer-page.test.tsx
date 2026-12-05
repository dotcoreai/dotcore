import { create } from "@bufbuild/protobuf";
import { screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { syntheticCatalog } from "@/features/models/catalog/catalog-table-test-support";
import { renderModelsSection } from "@/features/models/deployed/models-section-test-support";
import { profileSizing } from "@/features/models/profiles/profile-compatibility-test-support";
import { SizingLevel } from "@/gen/dotcore/model/v1/deployment_pb";
import { ListModelProfileCompatibilityResponseSchema } from "@/gen/dotcore/model/v1/service_pb";
import { DEFAULT_DEVELOPER_SETTINGS, writeDeveloperSettings } from "@/lib/console-preferences";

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

function renderMaintainer() {
  const { engines, hardwareClasses, models } = syntheticCatalog();
  return renderModelsSection({
    compatibility: vi.fn(() => Promise.resolve(siteRead())),
    engineReleases: [...engines.releases],
    estimate: vi.fn(),
    hardwareClasses,
    initialEntry: "/models/maintainer",
    models,
  });
}

describe("Maintainer page", () => {
  afterEach(() => {
    window.localStorage.clear();
  });

  it("shows where each engine release stands when the maintainer view is on", async () => {
    writeDeveloperSettings(window.localStorage, {
      ...DEFAULT_DEVELOPER_SETTINGS,
      maintainerViewEnabled: true,
    });
    renderMaintainer();

    const standing = await screen.findByRole("region", { name: "Engine releases" });
    await waitFor(() =>
      expect(within(standing).getByRole("row", { name: /llama-1/ })).toHaveTextContent("2"),
    );
    const rows = within(standing)
      .getAllByRole("row")
      .map((row) => [...row.querySelectorAll("th, td")].map((cell) => cell.textContent));

    expect(screen.getByRole("heading", { name: "Maintainer" })).toBeVisible();
    expect(rows).toEqual([
      ["Release", "Role", "Models", "Sized", "Carried over", "Not sized", "Pinned"],
      ["llama-1", "Default", "1", "2", "0", "1", "0"],
      ["vllm-1", "Default", "2", "0", "1", "1", "0"],
    ]);
  });

  it("shows a notice linking Preferences, and no table, when the maintainer view is off", async () => {
    renderMaintainer();

    expect(await screen.findByRole("heading", { name: "Maintainer" })).toBeVisible();
    expect(screen.getByRole("link", { name: "Preferences" })).toHaveAttribute(
      "href",
      "/preferences",
    );
    expect(screen.getByRole("status")).toHaveTextContent(
      "The maintainer view is off. Turn on Show maintainer view in Preferences.",
    );
    expect(screen.queryByRole("region", { name: "Engine releases" })).not.toBeInTheDocument();
  });
});
