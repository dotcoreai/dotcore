import { create } from "@bufbuild/protobuf";
import { screen, within } from "@testing-library/react";
import { createMemoryRouter, RouterProvider } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";

import type { ModelClient } from "@/api/model-client";
import { ModelProfileSchema } from "@/gen/dotcore/catalog/v1/model_pb";
import {
  ListEngineLinesResponseSchema,
  ListEngineReleasesResponseSchema,
  ListHardwareClassesResponseSchema,
  ListModelsResponseSchema,
} from "@/gen/dotcore/catalog/v1/service_pb";
import { DEFAULT_DEVELOPER_SETTINGS, writeDeveloperSettings } from "@/lib/console-preferences";
import { renderWithClients } from "@/test/render-with-clients";
import { settleReact } from "@/test/settle-react";
import { setupUser } from "@/test/user";

import { syntheticSupport } from "./catalog-support-test-support";
import { CoverageView } from "./maintainer-grid";
import { MaintainerPage } from "./maintainer-page";
import { EnginesView, RecommendationsView, SizingWorkView } from "./maintainer-views";

describe("Maintainer page", () => {
  it.each([
    "/models/maintainer",
    "/models/maintainer/engines",
    "/models/maintainer/recommendations",
    "/models/maintainer/coverage",
  ])(
    "shows a notice linking Preferences, and reads nothing, on %s while the view is off",
    async (path) => {
      const { client } = renderMaintainer(path, { enabled: false });

      expect(await screen.findByRole("heading", { name: "Maintainer" })).toBeVisible();
      expect(screen.getByRole("status")).toHaveTextContent(
        "The maintainer view is off. Turn on Show maintainer view in Preferences.",
      );
      expect(screen.getByRole("link", { name: "Preferences" })).toHaveAttribute(
        "href",
        "/preferences",
      );
      expect(screen.queryByRole("navigation", { name: "Maintainer views" })).toBeNull();
      expect(screen.queryByRole("table")).toBeNull();
      expect(client.model.listCatalogSupport).not.toHaveBeenCalled();
    },
  );

  it("opens on the sizing work grouped as not sized then rough, filtering out fitted rows", async () => {
    renderMaintainer("/models/maintainer");

    const table = await screen.findByRole("table", { name: "Sizing" });

    expect(screen.getByRole("link", { name: "Sizing" })).toHaveAttribute("aria-current", "page");
    expect(
      screen.getByRole("button", { name: "Sizing filter: Not sized, Rough" }),
    ).toBeInTheDocument();
    // Each band holds its title and count only.
    expect(cells(table)).toEqual([
      ["Rank", "Model · profile", "Hardware class", "Engine", "Sizing", "Recommended"],
      ["Not sized1"],
      ["1", "Gamma 4B · default", "Apple Silicon", "llama.cpp", "Not sized", "Chat #1"],
      ["Rough1"],
      ["2", "Alpha 7B · default", "NVIDIA · dedicated memory", "llama.cpp", "Rough", "Coding #2"],
    ]);
    expect(within(table).queryByRole("row", { name: "Beta 30B · Fast" })).toBeNull();
    expect(screen.getByText("2 of 5 profiles")).toBeVisible();
  });

  it("counts every level in the sizing filter and shows fitted rows last once the filter is removed", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer");
    const table = await screen.findByRole("table", { name: "Sizing" });

    await user.click(screen.getByRole("button", { name: "Sizing filter: Not sized, Rough" }));
    expect(
      await screen.findByRole("menuitemcheckbox", { name: /^Not sized\s*1 profile$/ }),
    ).toBeVisible();
    expect(screen.getByRole("menuitemcheckbox", { name: /^Rough\s*1 profile$/ })).toBeVisible();
    expect(screen.getByRole("menuitemcheckbox", { name: /^Fitted\s*3 profiles$/ })).toBeVisible();
    await user.keyboard("{Escape}");

    await user.click(screen.getByRole("button", { name: "Remove Sizing filter" }));

    expect(router.state.location.search).toBe("?f=deprecated&deprecated=no");
    // Fitted rows need no work, so they have no rank.
    expect(cells(table).slice(1)).toEqual([
      ["Not sized1"],
      ["1", "Gamma 4B · default", "Apple Silicon", "llama.cpp", "Not sized", "Chat #1"],
      ["Rough1"],
      ["2", "Alpha 7B · default", "NVIDIA · dedicated memory", "llama.cpp", "Rough", "Coding #2"],
      ["Fitted3"],
      ["—", "Beta 30B · Fast", "NVIDIA", "vLLM", "Fitted", "Coding #1"],
      ["—", "Beta 30B · Fast", "NVIDIA · dedicated memory", "llama.cpp", "Fitted", "Coding #1"],
      ["—", "Beta 30B · Long", "NVIDIA · dedicated memory", "llama.cpp", "Fitted", "Coding #3"],
    ]);

    await user.click(screen.getByRole("button", { name: "Reset" }));

    expect(router.state.location.search).toBe("");
    expect(firstColumn(table)).toEqual(["Not sized1", "1", "Rough1", "2"]);
  });

  it.each([
    ["the fitted level", "?f=sizing&sizing=fitted", ["Fitted3", "—", "—", "—"]],
    [
      "the sized only preset",
      "?f=sizing&sizing=rough&sizing=fitted",
      ["Rough1", "2", "Fitted3", "—", "—", "—"],
    ],
    ["a link from before the default filter", "?sort=rank", ["Not sized1", "1", "Rough1", "2"]],
  ])("reads %s from the URL", async (_, search, shown) => {
    renderMaintainer(`/models/maintainer${search}`);

    const table = await screen.findByRole("table", { name: "Sizing" });

    expect(firstColumn(table)).toEqual(shown);
  });

  it("hides a deprecated model's rows by default, in the Sizing and Engines views, until the Deprecated chip is removed", async () => {
    const user = setupUser();
    const edit = ({ models }: ReturnType<typeof syntheticSupport>) => {
      models.find(({ modelId }) => modelId === "gamma")!.deprecated = true;
    };
    const { router } = renderMaintainer("/models/maintainer", { edit });
    const table = await screen.findByRole("table", { name: "Sizing" });

    expect(screen.getByRole("button", { name: "Deprecated filter: No" })).toBeVisible();
    expect(firstColumn(table)).toEqual(["Rough1", "2"]);
    expect(screen.getByText("1 of 5 profiles")).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Remove Deprecated filter" }));

    expect(router.state.location.search).toBe("?f=sizing&sizing=not-sized&sizing=rough");
    expect(firstColumn(table)).toEqual(["Not sized1", "1", "Rough1", "2"]);
  });

  it("hides a deprecated model's setups in the Engines view by default", async () => {
    renderMaintainer("/models/maintainer/engines", {
      edit: ({ models }) => {
        models.find(({ modelId }) => modelId === "gamma")!.deprecated = true;
      },
    });
    const table = await screen.findByRole("table", { name: "Engine releases" });

    expect(screen.getByRole("button", { name: "Deprecated filter: No" })).toBeVisible();
    expect(within(table).queryByText("Gamma 4B · default")).toBeNull();
  });

  it("lists each profile on a class as its own row, even when profiles share a configuration", async () => {
    renderMaintainer("/models/maintainer", {
      edit: ({ models, support }) => {
        const gamma = models.find(({ modelId }) => modelId === "gamma")!;
        gamma.profiles = [
          create(ModelProfileSchema, { displayName: "Default", profileId: "default" }),
          create(ModelProfileSchema, { displayName: "Long context", profileId: "long" }),
        ];
        const [first, ...rest] = support.rows;
        support.rows = [first, { ...first, profileId: "long", workRank: 2 }, ...rest];
      },
    });

    const table = await screen.findByRole("table", { name: "Sizing" });

    expect(cells(table).slice(1, 4)).toEqual([
      ["Not sized2"],
      ["1", "Gamma 4B · Default", "Apple Silicon", "llama.cpp", "Not sized", "Chat #1"],
      ["2", "Gamma 4B · Long context", "Apple Silicon", "llama.cpp", "Not sized", "Chat #1"],
    ]);
    expect(rowLabels(table).slice(0, 3)).toEqual([
      "Not sized",
      "Gamma 4B · Default",
      "Gamma 4B · Long context",
    ]);
  });

  it.each([
    ["the engine version", "Gamma 4B · default", "llama.cpp", "llama.cpp b2"],
    [
      "the engine version of a pinned release",
      "Alpha 7B · default",
      "llama.cpp",
      "llama.cpp b1 · pinned",
    ],
    ["where and when a row was sized", "Alpha 7B · default", "Rough", "Sized on b1 · 2026-11-12"],
  ])("gives %s in a tooltip the keyboard reaches", async (_, rowName, trigger, text) => {
    const user = setupUser();
    renderMaintainer("/models/maintainer");
    const table = await screen.findByRole("table", { name: "Sizing" });
    const button = within(within(table).getByRole("row", { name: rowName })).getByRole("button", {
      name: trigger,
    });

    // Tabs through the page until focus reaches it, bounded by the page's focus stops.
    for (let stop = 0; stop < 40 && document.activeElement !== button; stop += 1) {
      await user.tab();
    }

    expect(button).toHaveFocus();
    expect(await screen.findByText(text)).toBeVisible();
  });

  it("has no tooltip on a row that was never sized", async () => {
    renderMaintainer("/models/maintainer");
    const table = await screen.findByRole("table", { name: "Sizing" });
    const row = within(table).getByRole("row", { name: "Gamma 4B · default" });

    expect(within(row).queryByRole("button", { name: "Not sized" })).toBeNull();
    expect(within(row).getByText("Not sized")).toBeVisible();
  });

  it("sorts by a column and records the sort in the URL", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer");
    const table = await screen.findByRole("table", { name: "Sizing" });

    await user.click(within(table).getByRole("button", { name: "Sizing column options" }));
    await user.click(await screen.findByRole("menuitem", { name: "High → low" }));

    expect(router.state.location.search).toBe("?sort=-sizing");
    expect(firstColumn(table)).toEqual(["Rough1", "2", "Not sized1", "1"]);
  });

  it("hides a column and records the visible columns in the URL", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer");
    const table = await screen.findByRole("table", { name: "Sizing" });

    await user.click(within(table).getByRole("button", { name: "Recommended column options" }));
    await user.click(await screen.findByRole("menuitem", { name: "Hide column" }));

    expect(router.state.location.search).toBe("?cols=rank%2Cmodel%2Cclass%2Cengine%2Csizing");
    expect(cells(table)[0]).toEqual([
      "Rank",
      "Model · profile",
      "Hardware class",
      "Engine",
      "Sizing",
    ]);
  });

  it("lists the classes under their wider class, counting the profiles each shows", async () => {
    const user = setupUser();
    renderMaintainer("/models/maintainer");
    await screen.findByRole("table", { name: "Sizing" });

    await addFilter(user, "Hardware class");
    const values = within(await screen.findByRole("menu")).getAllByRole("menuitemcheckbox");

    // Depth first, each indented by its depth and named by what it adds to NVIDIA.
    expect(
      values.map((value) => {
        const shown = value.querySelector<HTMLElement>("[aria-hidden='true'][style]")!;
        return [shown.textContent, shown.style.paddingLeft];
      }),
    ).toEqual([
      ["Apple Silicon", "0rem"],
      ["NVIDIA", "0rem"],
      ["Dedicated memory", "0.875rem"],
      ["RTX 5090", "1.75rem"],
      ["Unified memory", "0.875rem"],
      ["GB10", "1.75rem"],
    ]);
    expect(
      screen.getByRole("menuitemcheckbox", { name: /^Apple Silicon\s*1 profile$/ }),
    ).toBeVisible();
    expect(
      screen.getByRole("menuitemcheckbox", { name: /^NVIDIA RTX 5090\s*1 profile$/ }),
    ).toBeVisible();
  });

  it("filters by a class, matching rows declared on a wider class", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer");
    const table = await screen.findByRole("table", { name: "Sizing" });

    await addFilter(user, "Hardware class");
    await user.click(
      await screen.findByRole("menuitemcheckbox", { name: /^NVIDIA · dedicated memory/ }),
    );
    await user.keyboard("{Escape}");

    // The default sizing chip stays beside the new one.
    expect(router.state.location.search).toBe(
      "?f=sizing%2Cdeprecated%2Cclass&sizing=not-sized&sizing=rough&deprecated=no&class=nvidia-dedicated",
    );
    expect(
      screen.getByRole("button", { name: "Hardware class filter: NVIDIA · dedicated memory" }),
    ).toBeInTheDocument();
    expect(firstColumn(table)).toEqual(["Rough1", "2"]);
  });

  it("filters by a leaf class, keeping the rows a wider class covers", async () => {
    renderMaintainer("/models/maintainer?f=class&class=nvidia-gb202");

    const table = await screen.findByRole("table", { name: "Sizing" });

    expect(
      screen.getByRole("button", { name: "Hardware class filter: NVIDIA RTX 5090" }),
    ).toBeInTheDocument();
    // A link naming its chips replaces the default sizing chip, so fitted rows show too.
    expect(firstColumn(table)).toEqual(["Rough1", "2", "Fitted3", "—", "—", "—"]);
  });

  it("shows each model's profiles against every class, in the class tree's order", async () => {
    renderMaintainer("/models/maintainer/coverage");

    const table = await screen.findByRole("table", { name: "Coverage" });

    // The spare-width filler column is hidden from assistive technology, and left out here.
    expect(gridCells(table, true)[0]).toEqual([
      "Model · profile",
      "Intelligence",
      "Apple Silicon",
      "NVIDIA",
      "NVIDIA · dedicated memory",
      "NVIDIA RTX 5090",
      "NVIDIA · unified memory",
      "NVIDIA GB10",
    ]);
    // Each model's band and summary, then each profile's cells by name; blank where it doesn't run.
    expect(gridCells(table).slice(1)).toEqual([
      ["Beta 30B", "60", "3 of 3 sized"],
      [
        "Fast",
        "",
        "",
        "NVIDIA: Fitted",
        "NVIDIA · dedicated memory: Fitted, recommended",
        "NVIDIA RTX 5090: Fitted, from NVIDIA · dedicated memory, recommended",
        "NVIDIA · unified memory: Fitted, from NVIDIA",
        "NVIDIA GB10: Fitted, from NVIDIA",
      ],
      [
        "Long",
        "",
        "",
        "",
        "NVIDIA · dedicated memory: Fitted, recommended",
        "NVIDIA RTX 5090: Fitted, from NVIDIA · dedicated memory, recommended",
        "",
        "",
      ],
      ["Alpha 7B", "40", "1 of 1 sized"],
      [
        "default",
        "",
        "",
        "",
        "NVIDIA · dedicated memory: Rough, recommended",
        "NVIDIA RTX 5090: Rough, from NVIDIA · dedicated memory, recommended",
        "",
        "",
      ],
      ["Gamma 4B", "", "0 of 1 sized"],
      ["default", "", "Apple Silicon: Not sized, recommended", "", "", "", "", ""],
    ]);
    // A letter per level, also where the sizing names a retired release.
    expect(
      within(within(table).getByRole("row", { name: "Beta 30B · Fast" }))
        .getAllByRole("button")
        .map((cell) => cell.textContent),
    ).toEqual(["F", "F", "F", "F", "F"]);
    expect(
      within(within(table).getByRole("row", { name: "Beta 30B · Long" }))
        .getAllByRole("button")
        .map((cell) => cell.textContent),
    ).toEqual(["F", "F"]);
    expect(
      within(within(table).getByRole("row", { name: "Alpha 7B · default" }))
        .getAllByRole("button")
        .map((cell) => cell.textContent),
    ).toEqual(["R", "R"]);
    expect(screen.getByText("3 of 3 models · 4 of 4 profiles")).toBeVisible();
  });

  it.each([
    [
      "the retired release a cell was sized on, by its name",
      "NVIDIA: Fitted",
      ["NVIDIA · Fitted", "Sized on vllm-0 · 2026-11-10"],
    ],
    [
      "the wider class an inherited cell comes from",
      "NVIDIA RTX 5090: Fitted, from NVIDIA · dedicated memory, recommended",
      [
        "NVIDIA RTX 5090 · Fitted",
        "From NVIDIA · dedicated memory",
        "Sized on b2 · 2026-11-30",
        "Recommended: Coding #1",
      ],
    ],
    [
      "a cell that was never sized",
      "Apple Silicon: Not sized, recommended",
      ["Apple Silicon · Not sized", "Recommended: Chat #1"],
    ],
  ])("gives %s in a tooltip the keyboard reaches", async (_, name, lines) => {
    const user = setupUser();
    renderMaintainer("/models/maintainer/coverage");
    const table = await screen.findByRole("table", { name: "Coverage" });
    // Beta's Long profile shares its configuration, so its cells read the same; Fast comes first.
    const cell = within(table).getAllByRole("button", { name })[0];

    // Tabs through the page until focus reaches it, bounded by the page's focus stops.
    for (let stop = 0; stop < 40 && document.activeElement !== cell; stop += 1) {
      await user.tab();
    }

    expect(cell).toHaveFocus();
    const tooltip = (await screen.findByText(lines[0])).parentElement!;
    // The popup's last child is its arrow, which holds no text.
    expect(
      [...tooltip.children].map((line) => line.textContent).filter((line) => line !== ""),
    ).toEqual(lines);
  });

  it("filters profiles by sizing level, records it in the URL and keeps the matching models", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer/coverage");
    const table = await screen.findByRole("table", { name: "Coverage" });

    await addFilter(user, "Sizing");
    await user.click(await screen.findByRole("menuitemcheckbox", { name: /^Rough/ }));
    await user.keyboard("{Escape}");

    expect(router.state.location.search).toBe("?f=sizing&sizing=rough");
    expect(firstColumn(table)).toEqual(["Alpha 7B", "default"]);
    expect(screen.getByText("1 of 3 models · 1 of 4 profiles")).toBeVisible();
  });

  it("searches profiles by engine release and reads the engine filter from the URL", async () => {
    renderMaintainer("/models/maintainer/coverage?q=vllm-1&f=engine&engine=vllm");

    const table = await screen.findByRole("table", { name: "Coverage" });

    expect(screen.getByRole("button", { name: "Engine filter: vLLM" })).toBeInTheDocument();
    expect(firstColumn(table)).toEqual(["Beta 30B", "Fast"]);
  });

  it("opens the coverage grid from the Coverage tab at its own path", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer");
    const nav = await screen.findByRole("navigation", { name: "Maintainer views" });

    await user.click(within(nav).getByRole("link", { name: "Coverage" }));

    expect(router.state.location.pathname).toBe("/models/maintainer/coverage");
    expect(await screen.findByRole("table", { name: "Coverage" })).toBeVisible();
    expect(within(nav).getByRole("link", { name: "Coverage" })).toHaveAttribute(
      "aria-current",
      "page",
    );
  });

  it("orders models by intelligence, highest first and unscored last, from the header", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer/coverage");
    const table = await screen.findByRole("table", { name: "Coverage" });
    const headers = () => within(table).getAllByRole("columnheader");

    expect(modelBands(table)).toEqual(["Beta 30B", "Alpha 7B", "Gamma 4B"]);
    expect(headers()[1]).toHaveAttribute("aria-sort", "descending");
    expect(headers()[0]).not.toHaveAttribute("aria-sort");

    await user.click(screen.getByRole("button", { name: "Intelligence column options" }));
    await user.click(await screen.findByRole("menuitem", { name: "Low → high" }));

    // Unscored models stay last in both directions; profiles keep their order.
    expect(modelBands(table)).toEqual(["Alpha 7B", "Beta 30B", "Gamma 4B"]);
    expect(headers()[1]).toHaveAttribute("aria-sort", "ascending");
    expect(router.state.location.search).toBe("?sort=intelligence");
    expect(rowLabels(table).filter((label) => label?.startsWith("Beta 30B ·"))).toEqual([
      "Beta 30B · Fast",
      "Beta 30B · Long",
    ]);
  });

  it("orders models by name from the Model · profile header, with the sort in the URL", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer/coverage");
    const table = await screen.findByRole("table", { name: "Coverage" });

    await user.click(screen.getByRole("button", { name: "Model · profile column options" }));
    await user.click(await screen.findByRole("menuitem", { name: "Z → A" }));

    expect(modelBands(table)).toEqual(["Gamma 4B", "Beta 30B", "Alpha 7B"]);
    expect(within(table).getAllByRole("columnheader")[0]).toHaveAttribute(
      "aria-sort",
      "descending",
    );
    expect(router.state.location.search).toBe("?sort=-name");

    await user.click(screen.getByRole("button", { name: "Model · profile column options" }));
    await user.click(await screen.findByRole("menuitem", { name: "A → Z" }));

    expect(modelBands(table)).toEqual(["Alpha 7B", "Beta 30B", "Gamma 4B"]);
    expect(router.state.location.search).toBe("?sort=name");
  });

  it("reads the sort from the URL", async () => {
    renderMaintainer("/models/maintainer/coverage?sort=-name");
    const table = await screen.findByRole("table", { name: "Coverage" });

    expect(modelBands(table)).toEqual(["Gamma 4B", "Beta 30B", "Alpha 7B"]);
  });

  it("opens an old link with no sort on the default order", async () => {
    renderMaintainer("/models/maintainer/coverage?q=default");
    const table = await screen.findByRole("table", { name: "Coverage" });

    expect(modelBands(table)).toEqual(["Alpha 7B", "Gamma 4B"]);
    expect(within(table).getAllByRole("columnheader")[1]).toHaveAttribute(
      "aria-sort",
      "descending",
    );
  });

  it("closes a model on its profiles from its chevron", async () => {
    const user = setupUser();
    renderMaintainer("/models/maintainer/coverage");
    const table = await screen.findByRole("table", { name: "Coverage" });

    await user.click(within(table).getByRole("button", { name: "Hide profiles for Beta 30B" }));

    expect(rowLabels(table)).toEqual([
      "Beta 30B",
      "Alpha 7B",
      "Alpha 7B · default",
      "Gamma 4B",
      "Gamma 4B · default",
    ]);
  });

  it("shows the lists in declared order, open on their entries in order", async () => {
    renderMaintainer("/models/maintainer/recommendations");

    const table = await screen.findByRole("table", { name: "Recommendation lists" });

    expect(
      within(screen.getByRole("navigation", { name: "Maintainer views" }))
        .getAllByRole("link")
        .map((link) => link.textContent),
    ).toEqual(["Sizing", "Engines", "Recommendations", "Coverage"]);
    expect(cells(table)).toEqual([
      ["List", "#", "Profile", "Engine", "Needs", "Context per request", "Sizing"],
      ["NVIDIA · dedicated memoryCoding3 entries", "", "", "", "", "", ""],
      [
        "Beta 30B",
        "1",
        "Fastfast",
        "llama-2llama.cppvllm-1vLLM",
        "24 GiB per GPU",
        "32,768",
        "Fitted",
      ],
      ["Alpha 7B", "2", "defaultdefault", "llama-1llama.cpppinned", "None", "—", "Rough"],
      // Two profiles on one configuration are two entries.
      ["Beta 30B", "3", "Longlong", "llama-2llama.cpp", "None", "—", "Fitted"],
      ["Apple SiliconChat1 entry", "", "", "", "", "", ""],
      ["Gamma 4B", "1", "defaultdefault", "llama-2llama.cpp", "None", "—", "Not sized"],
    ]);
  });

  it("toggles a list from a click anywhere on its row", async () => {
    const user = setupUser();
    renderMaintainer("/models/maintainer/recommendations");
    const table = await screen.findByRole("table", { name: "Recommendation lists" });

    await user.click(within(table).getByText("Apple Silicon"));
    expect(firstColumn(table)).toEqual([
      "NVIDIA · dedicated memoryCoding3 entries",
      "Beta 30B",
      "Alpha 7B",
      "Beta 30B",
      "Apple SiliconChat1 entry",
    ]);

    await user.click(within(table).getByText("Apple Silicon"));
    expect(firstColumn(table).at(-1)).toBe("Gamma 4B");
  });

  it("filters entries by class, matching rows on a related class, and records it in the URL", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer/recommendations");
    const table = await screen.findByRole("table", { name: "Recommendation lists" });

    await user.click(screen.getByRole("button", { name: "Filter" }));
    expect(await screen.findByRole("menuitem", { name: "Hardware class" })).toBeVisible();
    expect(screen.queryByRole("menuitem", { name: "Recommended" })).toBeNull();
    await user.click(screen.getByRole("menuitem", { name: "Hardware class" }));
    await user.click(await screen.findByRole("menuitemcheckbox", { name: /^Apple Silicon/ }));
    await user.keyboard("{Escape}");

    expect(router.state.location.search).toBe("?f=class&class=apple");
    expect(firstColumn(table)).toEqual(["Apple SiliconChat1 entry", "Gamma 4B"]);
  });

  it("opens on the not sized and rough profiles, like the Sizing view, and shows every level once the filter is removed", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer/engines");
    const table = await screen.findByRole("table", { name: "Engine releases" });

    expect(
      screen.getByRole("button", { name: "Sizing filter: Not sized, Rough" }),
    ).toBeInTheDocument();
    // Counts stay those of every profile; releases with no matching profile drop, but the
    // candidate no profile runs stays.
    expect(firstColumn(table)).toEqual([
      "llama.cpp1 not sized · 1 rough · 2 fitted",
      "b3Candidate2026-12-04No profiles",
      "b2Default2026-11-261 not sized · 0 rough · 2 fitted",
      "Gamma 4B · default",
      "b1Pinned2026-11-130 not sized · 1 rough · 0 fitted",
    ]);
    expect(screen.getByText("3 of 4 engine releases")).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Remove Sizing filter" }));

    expect(router.state.location.search).toBe("?f=deprecated&deprecated=no");
    expect(screen.getByText("4 of 4 engine releases")).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Reset" }));

    expect(router.state.location.search).toBe("");
    expect(screen.getByText("3 of 4 engine releases")).toBeVisible();
  });

  it("groups releases under their engine line, newest first, open on each default release", async () => {
    renderMaintainer("/models/maintainer/engines?f=");

    const table = await screen.findByRole("table", { name: "Engine releases" });

    // A line counts its releases' profiles by level; a candidate lists no profiles.
    expect(cells(table)).toEqual([
      ["Model · profile", "Hardware class", "Sizing"],
      ["llama.cpp1 not sized · 1 rough · 2 fitted"],
      ["b3Candidate2026-12-04No profiles", "", ""],
      ["b2Default2026-11-261 not sized · 0 rough · 2 fitted", "", ""],
      ["Gamma 4B · default", "Apple Silicon", "Not sized"],
      ["Beta 30B · Fast", "NVIDIA · dedicated memory", "Fitted"],
      ["Beta 30B · Long", "NVIDIA · dedicated memory", "Fitted"],
      ["b1Pinned2026-11-130 not sized · 1 rough · 0 fitted", "", ""],
      ["vLLM0 not sized · 0 rough · 1 fitted"],
      ["0.1Default2026-11-200 not sized · 0 rough · 1 fitted", "", ""],
      ["Beta 30B · Fast", "NVIDIA", "Fitted"],
    ]);
    expect(screen.getByText("4 of 4 engine releases")).toBeVisible();
  });

  it("lists two profiles on one configuration as two setups, each searchable by its profile", async () => {
    renderMaintainer("/models/maintainer/engines?f=&q=long");
    const table = await screen.findByRole("table", { name: "Engine releases" });

    expect(cells(table).filter((row) => row[0].startsWith("Beta 30B"))).toEqual([
      ["Beta 30B · Long", "NVIDIA · dedicated memory", "Fitted"],
    ]);
  });

  it("names the models that pin a release in its tooltip, not on their rows", async () => {
    const user = setupUser();
    renderMaintainer("/models/maintainer/engines?f=");
    const table = await screen.findByRole("table", { name: "Engine releases" });
    await settleReact();

    await user.hover(within(table).getByText("b1"));

    expect(await screen.findByText("Pinned by Alpha 7B")).toBeVisible();

    await user.click(within(table).getByText("b1"));

    // The release's role already says its profiles pin it.
    expect(cells(table).find(([name]) => name === "Alpha 7B · default")).toEqual([
      "Alpha 7B · default",
      "NVIDIA · dedicated memory",
      "Rough",
    ]);
  });

  it.each([
    [
      "a live release by its version",
      "llama.cpp b1 · Alpha 7B · default",
      "Rough",
      "Sized on b1 · 2026-11-12",
    ],
    [
      "a retired release by its name",
      "vLLM 0.1 · Beta 30B · Fast",
      "Fitted",
      "Sized on vllm-0 · 2026-11-12",
    ],
  ])(
    "says in the level tooltip where and when a setup was sized, %s",
    async (_, setup, level, text) => {
      const user = setupUser();
      renderMaintainer("/models/maintainer/engines?f=");
      const table = await screen.findByRole("table", { name: "Engine releases" });
      await user.click(screen.getByRole("button", { name: "Expand all" }));

      await user.hover(
        within(within(table).getByRole("row", { name: new RegExp(`^${setup} on`) })).getByText(
          level,
        ),
      );

      expect(await screen.findByText(text)).toBeVisible();
    },
  );

  it("opens and closes every line and release at once from the toolbar", async () => {
    const user = setupUser();
    renderMaintainer("/models/maintainer/engines?f=");
    const table = await screen.findByRole("table", { name: "Engine releases" });
    const expandAll = screen.getByRole("button", { name: "Expand all" });

    // It sits in the toolbar row, beside the View menu.
    expect(expandAll.parentElement).toBe(
      screen.getByRole("button", { name: "View" }).parentElement,
    );

    await user.click(expandAll);

    expect(rowLabels(table)).toEqual([
      "llama.cpp",
      "llama.cpp b3",
      "llama.cpp b2",
      "llama.cpp b2 · Gamma 4B · default on Apple Silicon",
      "llama.cpp b2 · Beta 30B · Fast on NVIDIA · dedicated memory",
      "llama.cpp b2 · Beta 30B · Long on NVIDIA · dedicated memory",
      "llama.cpp b1",
      "llama.cpp b1 · Alpha 7B · default on NVIDIA · dedicated memory",
      "vLLM",
      "vLLM 0.1",
      "vLLM 0.1 · Beta 30B · Fast on NVIDIA",
    ]);

    await user.click(screen.getByRole("button", { name: "Collapse all" }));

    expect(rowLabels(table)).toEqual(["llama.cpp", "vLLM"]);
    await user.click(within(table).getByRole("button", { name: "Show engine releases for vLLM" }));
    expect(rowLabels(table)).toEqual(["llama.cpp", "vLLM", "vLLM 0.1"]);
  });

  it("toggles a line or a release from a click anywhere on its row", async () => {
    const user = setupUser();
    renderMaintainer("/models/maintainer/engines?f=");
    const table = await screen.findByRole("table", { name: "Engine releases" });

    await user.click(within(table).getByText("b1"));
    expect(rowLabels(table)).toContain(
      "llama.cpp b1 · Alpha 7B · default on NVIDIA · dedicated memory",
    );

    await user.click(within(table).getByRole("row", { name: "vLLM" }));
    expect(rowLabels(table).slice(-1)).toEqual(["vLLM"]);

    await user.click(within(table).getByRole("row", { name: "llama.cpp" }));
    expect(rowLabels(table)).toEqual(["llama.cpp", "vLLM"]);
  });

  it("filters profiles by sizing level, keeping their releases, counting releases, and keeps it in the URL", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer/engines?f=");
    const table = await screen.findByRole("table", { name: "Engine releases" });

    await addFilter(user, "Sizing");
    // Each value counts the releases it would show.
    expect(
      await screen.findByRole("menuitemcheckbox", { name: /^Not sized\s*1 engine release$/ }),
    ).toBeVisible();
    expect(
      screen.getByRole("menuitemcheckbox", { name: /^Rough\s*1 engine release$/ }),
    ).toBeVisible();
    expect(
      screen.getByRole("menuitemcheckbox", { name: /^Fitted\s*2 engine releases$/ }),
    ).toBeVisible();

    await user.click(screen.getByRole("menuitemcheckbox", { name: /^Fitted/ }));
    await user.keyboard("{Escape}");

    expect(router.state.location.search).toBe("?f=sizing&sizing=fitted");
    // Line and release counts stay those of every profile.
    expect(cells(table).slice(1)).toEqual([
      ["llama.cpp1 not sized · 1 rough · 2 fitted"],
      ["b3Candidate2026-12-04No profiles", "", ""],
      ["b2Default2026-11-261 not sized · 0 rough · 2 fitted", "", ""],
      ["Beta 30B · Fast", "NVIDIA · dedicated memory", "Fitted"],
      ["Beta 30B · Long", "NVIDIA · dedicated memory", "Fitted"],
      ["vLLM0 not sized · 0 rough · 1 fitted"],
      ["0.1Default2026-11-200 not sized · 0 rough · 1 fitted", "", ""],
      ["Beta 30B · Fast", "NVIDIA", "Fitted"],
    ]);
    expect(screen.getByText("3 of 4 engine releases")).toBeVisible();
  });

  it("reads the filters and sort of the Engines view from the URL", async () => {
    renderMaintainer(
      "/models/maintainer/engines?f=engine%2Csizing&engine=llama-cpp&sizing=not-sized&sizing=fitted&sort=-model",
    );

    const table = await screen.findByRole("table", { name: "Engine releases" });

    expect(screen.getByRole("button", { name: "Engine filter: llama.cpp" })).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Sizing filter: Not sized, Fitted" }),
    ).toBeInTheDocument();
    expect(firstColumn(table)).toEqual([
      "llama.cpp1 not sized · 1 rough · 2 fitted",
      "b3Candidate2026-12-04No profiles",
      "b2Default2026-11-261 not sized · 0 rough · 2 fitted",
      "Gamma 4B · default",
      "Beta 30B · Long",
      "Beta 30B · Fast",
    ]);
  });

  it("shows the candidate no profile runs in the default view, and filters it by its role and engine", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer/engines");
    const table = await screen.findByRole("table", { name: "Engine releases" });

    expect(firstColumn(table)).toContain("b3Candidate2026-12-04No profiles");

    await addFilter(user, "Role");
    expect(
      await screen.findByRole("menuitemcheckbox", { name: /^Candidate\s*1 engine release$/ }),
    ).toBeVisible();

    await user.click(screen.getByRole("menuitemcheckbox", { name: /^Candidate/ }));
    await user.keyboard("{Escape}");

    expect(router.state.location.search).toBe(
      "?f=sizing%2Cdeprecated%2Crole&sizing=not-sized&sizing=rough&deprecated=no&role=candidate",
    );
    expect(firstColumn(table)).toEqual([
      "llama.cpp1 not sized · 1 rough · 2 fitted",
      "b3Candidate2026-12-04No profiles",
    ]);

    await addFilter(user, "Engine");
    await user.click(await screen.findByRole("menuitemcheckbox", { name: /^vLLM/ }));
    await user.keyboard("{Escape}");

    expect(within(table).queryByText("b3")).toBeNull();
    expect(screen.getByText("0 of 4 engine releases")).toBeVisible();
  });

  it("loads a link naming a filter the Engines view no longer has, filtering nothing", async () => {
    renderMaintainer("/models/maintainer/engines?f=left&left=yes");

    await screen.findByRole("table", { name: "Engine releases" });

    expect(screen.getByText("4 of 4 engine releases")).toBeVisible();
  });
});

function renderMaintainer(
  path: string,
  {
    edit,
    enabled = true,
  }: {
    /** Changes the synthetic catalog and support answer before the page reads them. */
    edit?: (synthetic: ReturnType<typeof syntheticSupport>) => void;
    enabled?: boolean;
  } = {},
) {
  writeDeveloperSettings(window.localStorage, {
    ...DEFAULT_DEVELOPER_SETTINGS,
    maintainerViewEnabled: enabled,
  });
  const synthetic = syntheticSupport();
  edit?.(synthetic);
  const { engines, hardwareClasses, models, parentHardwareClassIds, support } = synthetic;
  const client = {
    catalog: {
      listEngineLines: vi.fn(() =>
        Promise.resolve(create(ListEngineLinesResponseSchema, { engineLines: [...engines.lines] })),
      ),
      listEngineReleases: vi.fn(() =>
        Promise.resolve(
          create(ListEngineReleasesResponseSchema, { engineReleases: [...engines.releases] }),
        ),
      ),
      listHardwareClasses: vi.fn(() =>
        Promise.resolve(
          create(ListHardwareClassesResponseSchema, { hardwareClasses, parentHardwareClassIds }),
        ),
      ),
      listModels: vi.fn(() => Promise.resolve(create(ListModelsResponseSchema, { models }))),
    },
    model: { listCatalogSupport: vi.fn(() => Promise.resolve(support)) },
  } as unknown as ModelClient;
  const router = createMemoryRouter(
    [
      {
        path: "/models/maintainer",
        element: <MaintainerPage />,
        children: [
          { index: true, element: <SizingWorkView /> },
          { path: "engines", element: <EnginesView /> },
          { path: "recommendations", element: <RecommendationsView /> },
          { path: "coverage", element: <CoverageView /> },
        ],
      },
    ],
    { initialEntries: [path] },
  );
  renderWithClients(<RouterProvider router={router} />, { modelClient: client });
  return { client, router };
}

// Adds a filter chip from the Filter menu, which opens its values.
async function addFilter(user: ReturnType<typeof setupUser>, name: string) {
  await user.click(screen.getByRole("button", { name: "Filter" }));
  await user.click(await screen.findByRole("menuitem", { name }));
}

function cells(table: HTMLElement): string[][] {
  return within(table)
    .getAllByRole("row")
    .map((row) => [...row.querySelectorAll("th, td")].map((cell) => cell.textContent ?? ""));
}

// Each grid row, header first: its first cell's text, then each class cell by its square's name,
// or empty, or by its text with `text`. The hidden filler column is left out.
function gridCells(table: HTMLElement, text = false): string[][] {
  return within(table)
    .getAllByRole("row")
    .map((row) => {
      const [first, ...classCells] = [
        ...row.querySelectorAll("th:not([aria-hidden]), td:not([aria-hidden])"),
      ];
      return [
        first.textContent ?? "",
        ...classCells.map((cell) =>
          text
            ? (cell.textContent ?? "")
            : (cell.querySelector("button")?.getAttribute("aria-label") ?? cell.textContent ?? ""),
        ),
      ];
    });
}

// The names on the model bands, in order: a band's first cell, which profile rows don't label.
function modelBands(table: HTMLElement): string[] {
  return rowLabels(table).filter((label): label is string => !label?.includes(" · "));
}

function rowLabels(table: HTMLElement): (string | null)[] {
  return within(table)
    .getAllByRole("row")
    .slice(1)
    .map((row) => row.getAttribute("aria-label"));
}

function firstColumn(table: HTMLElement): string[] {
  return cells(table)
    .slice(1)
    .map(([first]) => first);
}
