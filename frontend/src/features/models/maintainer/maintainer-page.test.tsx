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
import { setupUser } from "@/test/user";

import { syntheticSupport } from "./catalog-support-test-support";
import { ModelsView } from "./maintainer-grid";
import { MaintainerPage } from "./maintainer-page";
import { EnginesView, RecommendationsView, SizingWorkView } from "./maintainer-views";

describe("Maintainer page", () => {
  it.each([
    "/models/maintainer",
    "/models/maintainer/engines",
    "/models/maintainer/recommendations",
    "/models/maintainer/models",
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

  it("opens on the sizing work grouped by reason in work order, leaving out rows without work", async () => {
    renderMaintainer("/models/maintainer");

    const table = await screen.findByRole("table", { name: "Sizing" });

    expect(screen.getByRole("link", { name: "Sizing" })).toHaveAttribute("aria-current", "page");
    // Each band holds its title and count only.
    expect(cells(table)).toEqual([
      ["Rank", "Model · profile", "Hardware class", "Engine", "Sizing", "Recommended"],
      ["Never sized1"],
      ["1", "Gamma 4B · default", "Apple Silicon", "llama.cpp", "Not sized", "Chat #1"],
      ["Engine changed1"],
      ["2", "Beta 30B · Fast", "NVIDIA", "vLLM", "Fitted", "Coding #1"],
      ["Rough only1"],
      ["3", "Alpha 7B · default", "NVIDIA · dedicated memory", "llama.cpp", "Rough", "Coding #2"],
    ]);
    expect(screen.getByText("3 of 3 profiles")).toBeVisible();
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
      ["Never sized2"],
      ["1", "Gamma 4B · Default", "Apple Silicon", "llama.cpp", "Not sized", "Chat #1"],
      ["2", "Gamma 4B · Long context", "Apple Silicon", "llama.cpp", "Not sized", "Chat #1"],
    ]);
    expect(rowLabels(table).slice(0, 3)).toEqual([
      "Never sized",
      "Gamma 4B · Default",
      "Gamma 4B · Long context",
    ]);
  });

  it.each([
    ["the engine version", "Beta 30B · Fast", "vLLM", "vLLM 0.1"],
    [
      "the engine version of a pinned release",
      "Alpha 7B · default",
      "llama.cpp",
      "llama.cpp b1 · pinned",
    ],
    ["where and when a row was sized", "Alpha 7B · default", "Rough", "Sized on b1 · 2026-11-12"],
    [
      "a retired release it was sized on by its name",
      "Beta 30B · Fast",
      "Fitted",
      "Sized on vllm-0 · 2026-11-10",
    ],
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
    expect(firstColumn(table)).toEqual([
      "Engine changed1",
      "2",
      "Rough only1",
      "3",
      "Never sized1",
      "1",
    ]);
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
      screen.getByRole("menuitemcheckbox", { name: /^NVIDIA GB10\s*1 profile$/ }),
    ).toBeVisible();
    expect(
      screen.getByRole("menuitemcheckbox", { name: /^NVIDIA RTX 5090\s*2 profiles$/ }),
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

    expect(router.state.location.search).toBe("?f=class&class=nvidia-dedicated");
    expect(
      screen.getByRole("button", { name: "Hardware class filter: NVIDIA · dedicated memory" }),
    ).toBeInTheDocument();
    expect(firstColumn(table)).toEqual(["Engine changed1", "2", "Rough only1", "3"]);
  });

  it("filters by a leaf class, keeping the rows a wider class covers", async () => {
    renderMaintainer("/models/maintainer?f=class&class=nvidia-gb10");

    const table = await screen.findByRole("table", { name: "Sizing" });

    expect(
      screen.getByRole("button", { name: "Hardware class filter: NVIDIA GB10" }),
    ).toBeInTheDocument();
    expect(firstColumn(table)).toEqual(["Engine changed1", "2"]);
  });

  it("shows each model's profiles against every class, in the class tree's order", async () => {
    renderMaintainer("/models/maintainer/models");

    const table = await screen.findByRole("table", { name: "Models" });

    // The spare-width filler column is hidden from assistive technology, and left out here.
    expect(gridCells(table, true)[0]).toEqual([
      "Model · profile",
      "Apple Silicon",
      "NVIDIA",
      "NVIDIA · dedicated memory",
      "NVIDIA RTX 5090",
      "NVIDIA · unified memory",
      "NVIDIA GB10",
    ]);
    // Each model's band and summary, then each profile's cells by name; blank where it doesn't run.
    expect(gridCells(table).slice(1)).toEqual([
      ["Gamma 4B0 of 1 sized"],
      ["default", "Apple Silicon: Not sized, recommended", "", "", "", "", ""],
      ["Beta 30B3 of 3 sized"],
      [
        "Fast",
        "",
        "NVIDIA: Fitted, engine changed",
        "NVIDIA · dedicated memory: Fitted, recommended",
        "NVIDIA RTX 5090: Fitted, from NVIDIA · dedicated memory, recommended",
        "NVIDIA · unified memory: Fitted, engine changed, from NVIDIA",
        "NVIDIA GB10: Fitted, engine changed, from NVIDIA",
      ],
      [
        "Long",
        "",
        "",
        "NVIDIA · dedicated memory: Fitted, recommended",
        "NVIDIA RTX 5090: Fitted, from NVIDIA · dedicated memory, recommended",
        "",
        "",
      ],
      ["Alpha 7B1 of 1 sized"],
      [
        "default",
        "",
        "",
        "NVIDIA · dedicated memory: Rough, recommended",
        "NVIDIA RTX 5090: Rough, from NVIDIA · dedicated memory, recommended",
        "",
        "",
      ],
    ]);
    // Letters for levels; the engine changed cell shows an icon instead.
    expect(
      within(within(table).getByRole("row", { name: "Beta 30B · Fast" }))
        .getAllByRole("button")
        .map((cell) => cell.textContent),
    ).toEqual(["", "F", "F", "", ""]);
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
      "an engine changed cell's level, releases and places",
      "NVIDIA: Fitted, engine changed",
      ["NVIDIA · Fitted · engine changed", "Sized on vllm-0, runs vLLM 0.1 · 2026-11-10"],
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
    renderMaintainer("/models/maintainer/models");
    const table = await screen.findByRole("table", { name: "Models" });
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
    const { router } = renderMaintainer("/models/maintainer/models");
    const table = await screen.findByRole("table", { name: "Models" });

    await addFilter(user, "Sizing");
    await user.click(await screen.findByRole("menuitemcheckbox", { name: /^Rough/ }));
    await user.keyboard("{Escape}");

    expect(router.state.location.search).toBe("?f=sizing&sizing=rough");
    expect(firstColumn(table)).toEqual(["Alpha 7B1 of 1 sized", "default"]);
    expect(screen.getByText("1 of 3 models · 1 of 4 profiles")).toBeVisible();
  });

  it("searches profiles by engine release and reads the engine filter from the URL", async () => {
    renderMaintainer("/models/maintainer/models?q=vllm-1&f=engine&engine=vllm");

    const table = await screen.findByRole("table", { name: "Models" });

    expect(screen.getByRole("button", { name: "Engine filter: vLLM" })).toBeInTheDocument();
    expect(firstColumn(table)).toEqual(["Beta 30B3 of 3 sized", "Fast"]);
  });

  it("closes a model on its profiles from its chevron", async () => {
    const user = setupUser();
    renderMaintainer("/models/maintainer/models");
    const table = await screen.findByRole("table", { name: "Models" });

    await user.click(within(table).getByRole("button", { name: "Hide profiles for Beta 30B" }));

    expect(rowLabels(table)).toEqual([
      "Gamma 4B",
      "Gamma 4B · default",
      "Beta 30B",
      "Alpha 7B",
      "Alpha 7B · default",
    ]);
  });

  it("shows the lists in declared order, open on their entries in order", async () => {
    renderMaintainer("/models/maintainer/recommendations");

    const table = await screen.findByRole("table", { name: "Recommendation lists" });

    expect(
      within(screen.getByRole("navigation", { name: "Maintainer views" }))
        .getAllByRole("link")
        .map((link) => link.textContent),
    ).toEqual(["Sizing", "Engines", "Recommendations", "Models"]);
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
        "Fitted" + "Fittedre-check",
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

  it("groups releases under their engine line, newest first, open on the newest release", async () => {
    renderMaintainer("/models/maintainer/engines");

    const table = await screen.findByRole("table", { name: "Engine releases" });

    expect(cells(table)).toEqual([
      ["Model · profile", "Hardware class", "Status"],
      ["llama.cppb3 · 0 of 3 sized"],
      ["b3Next2026-12-040 of 3 sized", "", ""],
      ["Gamma 4B · default", "Apple Silicon", "Not sized"],
      ["Alpha 7B · default", "NVIDIA · dedicated memory", "Re-checkrough"],
      ["Beta 30B · Fast", "NVIDIA · dedicated memory", "Re-checkfitted"],
      ["b2Default2026-11-262 of 3 sized", "", ""],
      ["b1Pinned2026-11-131 of 1 sized", "", ""],
      ["vLLM0.1 · 0 of 1 sized"],
      ["0.1Default2026-11-200 of 1 sized", "", ""],
    ]);
    expect(screen.getByText("4 of 4 engine releases")).toBeVisible();
  });

  it("lists two profiles on one configuration as two setups, each searchable by its profile", async () => {
    const user = setupUser();
    renderMaintainer("/models/maintainer/engines?q=long");
    const table = await screen.findByRole("table", { name: "Engine releases" });

    await user.click(screen.getByRole("button", { name: "Expand all" }));

    expect(cells(table).filter((row) => row[0].startsWith("Beta 30B"))).toEqual([
      ["Beta 30B · Long", "NVIDIA · dedicated memory", "Sized" + "fitted"],
    ]);
  });

  it("names the models that pin a release in its tooltip", async () => {
    const user = setupUser();
    renderMaintainer("/models/maintainer/engines");
    const table = await screen.findByRole("table", { name: "Engine releases" });

    await user.hover(within(table).getByText("b1"));

    expect(await screen.findByText("Pinned by Alpha 7B")).toBeVisible();
    expect(screen.getByText("1 sized")).toBeVisible();
    expect(screen.getByText("0 to re-check")).toBeVisible();
  });

  it.each([
    [
      "a live release by its version",
      "llama.cpp b3 · Alpha 7B · default",
      "Sized on b1 · 2026-11-12",
    ],
    ["a retired release by its name", "vLLM 0.1 · Beta 30B · Fast", "Sized on vllm-0 · 2026-11-12"],
  ])("says in the status tooltip where and when a setup was sized, %s", async (_, setup, text) => {
    const user = setupUser();
    renderMaintainer("/models/maintainer/engines");
    const table = await screen.findByRole("table", { name: "Engine releases" });
    await user.click(screen.getByRole("button", { name: "Expand all" }));

    await user.hover(
      within(within(table).getByRole("row", { name: new RegExp(`^${setup} on`) })).getByText(
        "Re-check",
      ),
    );

    expect(await screen.findByText(text)).toBeVisible();
  });

  it("opens and closes every line and release at once from the toolbar", async () => {
    const user = setupUser();
    renderMaintainer("/models/maintainer/engines");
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
      "llama.cpp b3 · Gamma 4B · default on Apple Silicon",
      "llama.cpp b3 · Alpha 7B · default on NVIDIA · dedicated memory",
      "llama.cpp b3 · Beta 30B · Fast on NVIDIA · dedicated memory",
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
    renderMaintainer("/models/maintainer/engines");
    const table = await screen.findByRole("table", { name: "Engine releases" });

    await user.click(within(table).getByText("b2"));
    expect(rowLabels(table)).toContain("llama.cpp b2 · Gamma 4B · default on Apple Silicon");

    await user.click(within(table).getByRole("row", { name: "vLLM" }));
    expect(rowLabels(table).slice(-1)).toEqual(["vLLM"]);

    await user.click(within(table).getByRole("row", { name: "llama.cpp" }));
    expect(rowLabels(table)).toEqual(["llama.cpp", "vLLM"]);
  });

  it("filters releases with setups left to size, counting releases, and keeps it in the URL", async () => {
    const user = setupUser();
    const { router } = renderMaintainer("/models/maintainer/engines");
    const table = await screen.findByRole("table", { name: "Engine releases" });

    await addFilter(user, "To size");
    // Each value counts the releases it would show.
    expect(
      await screen.findByRole("menuitemcheckbox", { name: /^Yes\s*3 engine releases$/ }),
    ).toBeVisible();
    expect(screen.getByRole("menuitemcheckbox", { name: /^No\s*1 engine release$/ })).toBeVisible();

    await user.click(screen.getByRole("menuitemcheckbox", { name: /^Yes/ }));
    await user.keyboard("{Escape}");

    expect(router.state.location.search).toBe("?f=left&left=yes");
    expect(rowLabels(table)).toEqual([
      "llama.cpp",
      "llama.cpp b3",
      "llama.cpp b3 · Gamma 4B · default on Apple Silicon",
      "llama.cpp b3 · Alpha 7B · default on NVIDIA · dedicated memory",
      "llama.cpp b3 · Beta 30B · Fast on NVIDIA · dedicated memory",
      "llama.cpp b2",
      "vLLM",
      "vLLM 0.1",
    ]);
    expect(screen.getByText("3 of 4 engine releases")).toBeVisible();
  });

  it("reads the filters and sort of the Engines view from the URL", async () => {
    renderMaintainer(
      "/models/maintainer/engines?f=engine%2Cleft&engine=llama-cpp&left=yes&sort=-model",
    );

    const table = await screen.findByRole("table", { name: "Engine releases" });

    expect(screen.getByRole("button", { name: "Engine filter: llama.cpp" })).toBeInTheDocument();
    expect(firstColumn(table)).toEqual([
      "llama.cppb3 · 0 of 3 sized",
      "b3Next2026-12-040 of 3 sized",
      "Gamma 4B · default",
      "Beta 30B · Fast",
      "Alpha 7B · default",
      "b2Default2026-11-262 of 3 sized",
    ]);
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
          { path: "models", element: <ModelsView /> },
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
            : (cell.querySelector("button")?.getAttribute("aria-label") ?? ""),
        ),
      ];
    });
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
