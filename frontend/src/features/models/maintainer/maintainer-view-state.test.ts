import { describe, expect, it } from "vitest";

import { buildDataTable } from "@/components/data-table/data-table-model";

import { syntheticCatalogSupport } from "./catalog-support-test-support";
import {
  enginesDefinition,
  enginesFields,
  enginesViewCodec,
  modelsDefinition,
  modelsFields,
  modelsViewCodec,
  sizingWorkViewCodec,
} from "./maintainer-view-state";

const support = syntheticCatalogSupport();

function engines(search = "") {
  return buildDataTable(
    { ...enginesDefinition, fields: enginesFields(support) },
    support.engineReleases,
    enginesViewCodec.parse(search),
  );
}

function models(search = "") {
  return buildDataTable(
    { ...modelsDefinition, fields: modelsFields(support) },
    support.models,
    modelsViewCodec.parse(search),
  );
}

describe("maintainer view codecs", () => {
  it("writes nothing for each view's default", () => {
    expect(sizingWorkViewCodec.serialize(sizingWorkViewCodec.defaultView)).toBe("");
    expect(enginesViewCodec.serialize(enginesViewCodec.defaultView)).toBe("");
    expect(modelsViewCodec.serialize(modelsViewCodec.defaultView)).toBe("");
    expect(sizingWorkViewCodec.defaultView.sort).toEqual({ column: "rank", direction: "asc" });
    expect(enginesViewCodec.defaultView.sort).toEqual({ column: "sizing", direction: "asc" });
    expect(modelsViewCodec.defaultView.sort).toEqual({
      column: "intelligence",
      direction: "desc",
    });
  });

  it("starts the Sizing and Engines views on the work levels without deprecated models, and records their removal", () => {
    const defaults = [
      { field: "sizing", values: ["not-sized", "rough"] },
      { field: "deprecated", values: ["no"] },
    ];

    expect(sizingWorkViewCodec.defaultView.predicates).toEqual(defaults);
    expect(enginesViewCodec.defaultView.predicates).toEqual(defaults);
    expect(modelsViewCodec.defaultView.predicates).toEqual([]);
    expect(
      sizingWorkViewCodec.serialize({
        ...sizingWorkViewCodec.defaultView,
        predicates: [{ field: "sizing", values: ["not-sized", "rough"] }],
      }),
    ).toBe("?f=sizing&sizing=not-sized&sizing=rough");
    expect(sizingWorkViewCodec.parse("?f=deprecated&deprecated=yes").predicates).toEqual([
      { field: "deprecated", values: ["yes"] },
    ]);
  });

  it("round-trips filters, search, sort and columns under their URL keys", () => {
    const view = sizingWorkViewCodec.parse(
      "?q=qwen&class=nvidia-dedicated&engine=vllm&sizing=rough&sizing=bogus&rec=no&sort=-sizing&cols=model,rank,sizing",
    );

    expect(view).toEqual({
      columns: ["rank", "model", "sizing"],
      predicates: [
        { field: "hardwareClass", values: ["nvidia-dedicated"] },
        { field: "engine", values: ["vllm"] },
        { field: "sizing", values: ["rough"] },
        { field: "recommended", values: ["no"] },
      ],
      search: "qwen",
      sort: { column: "sizing", direction: "desc" },
    });
    expect(sizingWorkViewCodec.serialize(view)).toBe(
      "?q=qwen&f=class%2Cengine%2Csizing%2Crec&class=nvidia-dedicated&engine=vllm&sizing=rough&rec=no&sort=-sizing&cols=rank%2Cmodel%2Csizing",
    );
  });

  it("reads the Sizing view's columns by their URL values, dropping values it doesn't have", () => {
    const view = sizingWorkViewCodec.parse("?cols=rank,next,model,class,engine,sizing-date,sizing");

    expect(view.columns).toEqual(["rank", "model", "hardwareClass", "engine", "sizing"]);
    expect(sizingWorkViewCodec.serialize(view)).toBe(
      "?cols=rank%2Cmodel%2Cclass%2Cengine%2Csizing",
    );
  });

  it("falls back to the pinned column's sort while the sorted column is hidden", () => {
    const view = sizingWorkViewCodec.parse("?cols=model,sizing");

    expect(view.sort).toEqual({ column: "model", direction: "asc" });
    expect(sizingWorkViewCodec.serialize(view)).toBe("?cols=model%2Csizing");
  });
});

describe("maintainer tables", () => {
  it("orders releases newest first with the server's roles, each over the setups that run it, weakest first", () => {
    const table = engines("?f=");

    expect(
      table.rows.map(({ children, row }) => [
        row.engineReleaseId,
        row.role,
        row.pinnedBy,
        children.map(({ id, level }) => `${id} ${level}`),
      ]),
    ).toEqual([
      ["llama-3", "candidate", [], []],
      [
        "llama-2",
        "default",
        [],
        [
          "gamma/default/apple not-sized",
          "beta/fast/nvidia-dedicated fitted",
          "beta/long/nvidia-dedicated fitted",
        ],
      ],
      ["vllm-1", "default", [], ["beta/fast/nvidia fitted"]],
      ["llama-1", "pinned", ["Alpha 7B"], ["alpha/default/nvidia-dedicated rough"]],
    ]);
  });

  it("keeps the release order when a column sorts their setups", () => {
    const table = engines("?f=&sort=-model");

    expect(
      table.rows.map(({ children, row }) => [row.engineReleaseId, children.map(({ id }) => id)]),
    ).toEqual([
      ["llama-3", []],
      [
        "llama-2",
        ["gamma/default/apple", "beta/long/nvidia-dedicated", "beta/fast/nvidia-dedicated"],
      ],
      ["vllm-1", ["beta/fast/nvidia"]],
      ["llama-1", ["alpha/default/nvidia-dedicated"]],
    ]);
  });

  it("counts releases in each facet, and keeps releases with a setup at a filtered level, with those setups only", () => {
    // The candidate no setup runs counts on its engine and role, never on a sizing level, and the
    // sizing filter doesn't hide it.
    const table = engines("?sizing=rough&sizing=fitted");

    expect(table.facets.sizing.map(({ count, value }) => [value, count])).toEqual([
      ["not-sized", 1],
      ["rough", 1],
      ["fitted", 2],
    ]);
    expect(table.facets.role.map(({ count, value }) => [value, count])).toEqual([
      ["candidate", 1],
      ["default", 2],
      ["pinned", 1],
    ]);
    expect(table.facets.engine.map(({ count, value }) => [value, count])).toEqual([
      ["llama-cpp", 3],
      ["vllm", 1],
    ]);
    expect(
      table.rows.map(({ children, row }) => [row.engineReleaseId, children.map(({ id }) => id)]),
    ).toEqual([
      ["llama-3", []],
      ["llama-2", ["beta/fast/nvidia-dedicated", "beta/long/nvidia-dedicated"]],
      ["vllm-1", ["beta/fast/nvidia"]],
      ["llama-1", ["alpha/default/nvidia-dedicated"]],
    ]);
  });

  it("searches the setups under a release by model name", () => {
    const table = engines("?q=alpha");

    expect(
      table.rows.map(({ children, row }) => [row.engineReleaseId, children.map(({ id }) => id)]),
    ).toEqual([["llama-1", ["alpha/default/nvidia-dedicated"]]]);
  });

  it("orders models by intelligence, highest first, with the unscored model last either way", () => {
    expect(models().rows.map(({ row }) => row.modelId)).toEqual(["beta", "alpha", "gamma"]);
    expect(models("?sort=intelligence").rows.map(({ row }) => row.modelId)).toEqual([
      "alpha",
      "beta",
      "gamma",
    ]);
  });

  it("orders models by name when sorted on the name", () => {
    expect(models("?sort=-name").rows.map(({ row }) => row.modelId)).toEqual([
      "gamma",
      "beta",
      "alpha",
    ]);
  });

  it("opens each model on its profiles, each with its rows on every class it is declared on", () => {
    expect(
      models().rows.map(({ children }) =>
        children.map(({ id, rows }) => [id, rows.map(({ hardwareClassId }) => hardwareClassId)]),
      ),
    ).toEqual([
      [
        ["beta/fast", ["nvidia", "nvidia-dedicated"]],
        ["beta/long", ["nvidia-dedicated"]],
      ],
      [["alpha/default", ["nvidia-dedicated"]]],
      [["gamma/default", ["apple"]]],
    ]);
  });

  it("counts matching profiles, not models, in each facet", () => {
    const { facets } = models("?engine=llama-cpp");

    // The engine field drops its own selection, so it counts every line's profiles.
    expect(facets.engine).toEqual([
      { count: 4, label: "llama.cpp", value: "llama-cpp" },
      { count: 1, label: "vLLM", value: "vllm" },
    ]);
    // A profile counts under each level one of its rows has.
    expect(facets.sizing.map(({ count, value }) => [value, count])).toEqual([
      ["not-sized", 1],
      ["rough", 1],
      ["fitted", 2],
    ]);
  });

  it("keeps a profile when one of its rows matches, with all its rows", () => {
    const table = models("?engine=vllm");

    expect(
      table.rows.map(({ children, row }) => [
        row.modelId,
        children.map(({ rows }) => rows.map(({ id }) => id)),
      ]),
    ).toEqual([["beta", [["beta/fast/nvidia", "beta/fast/nvidia-dedicated"]]]]);
  });
});
