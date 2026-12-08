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
    expect(enginesViewCodec.defaultView.sort).toEqual({ column: "status", direction: "asc" });
    expect(modelsViewCodec.defaultView.sort).toEqual({ column: "model", direction: "asc" });
  });

  it("round-trips filters, search, sort and columns under their URL keys", () => {
    const view = sizingWorkViewCodec.parse(
      "?q=qwen&class=nvidia-dedicated&engine=vllm&sizing=rough&sizing=bogus&recheck=yes&rec=no&sort=-sizing&cols=model,rank,sizing",
    );

    expect(view).toEqual({
      columns: ["rank", "model", "sizing"],
      predicates: [
        { field: "hardwareClass", values: ["nvidia-dedicated"] },
        { field: "engine", values: ["vllm"] },
        { field: "sizing", values: ["rough"] },
        { field: "recheck", values: ["yes"] },
        { field: "recommended", values: ["no"] },
      ],
      search: "qwen",
      sort: { column: "sizing", direction: "desc" },
    });
    expect(sizingWorkViewCodec.serialize(view)).toBe(
      "?q=qwen&f=class%2Cengine%2Csizing%2Crecheck%2Crec&class=nvidia-dedicated&engine=vllm&sizing=rough&recheck=yes&rec=no&sort=-sizing&cols=rank%2Cmodel%2Csizing",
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
  it("orders releases newest first, reads a pinned release newer than the default as next, and orders setups least sized first", () => {
    const table = engines();

    expect(
      table.rows.map(({ children, row }) => [
        row.engineReleaseId,
        row.role,
        row.pinnedBy,
        children.map(({ id, status }) => `${id} ${status}`),
      ]),
    ).toEqual([
      [
        "llama-3",
        "next",
        [],
        [
          "gamma/default/apple not-sized",
          "alpha/default/nvidia-dedicated other-release",
          "beta/fast/nvidia-dedicated other-release",
        ],
      ],
      [
        "llama-2",
        "default",
        [],
        [
          "gamma/default/apple not-sized",
          "beta/fast/nvidia-dedicated on-release",
          "beta/long/nvidia-dedicated on-release",
        ],
      ],
      ["vllm-1", "default", [], ["beta/fast/nvidia other-release"]],
      ["llama-1", "pinned", ["Alpha 7B"], ["alpha/default/nvidia-dedicated on-release"]],
    ]);
  });

  it("keeps the release order when a column sorts their setups", () => {
    const table = engines("?sort=-model");

    expect(
      table.rows.map(({ children, row }) => [row.engineReleaseId, children.map(({ id }) => id)]),
    ).toEqual([
      [
        "llama-3",
        ["gamma/default/apple", "beta/fast/nvidia-dedicated", "alpha/default/nvidia-dedicated"],
      ],
      [
        "llama-2",
        ["gamma/default/apple", "beta/long/nvidia-dedicated", "beta/fast/nvidia-dedicated"],
      ],
      ["vllm-1", ["beta/fast/nvidia"]],
      ["llama-1", ["alpha/default/nvidia-dedicated"]],
    ]);
  });

  it("counts releases in each facet, and hides a fully sized release under setups left to size", () => {
    const table = engines("?left=yes");

    expect(table.facets.left).toEqual([
      { count: 3, label: "Yes", value: "yes" },
      { count: 1, label: "No", value: "no" },
    ]);
    expect(table.facets.role.map(({ count, value }) => [value, count])).toEqual([
      ["next", 1],
      ["default", 2],
      ["pinned", 0],
    ]);
    expect(table.facets.engine.map(({ count, value }) => [value, count])).toEqual([
      ["llama-cpp", 2],
      ["vllm", 1],
    ]);
    expect(table.rows.map(({ row }) => row.engineReleaseId)).toEqual([
      "llama-3",
      "llama-2",
      "vllm-1",
    ]);
    expect(table.rows[0].children).toHaveLength(3);
  });

  it("searches the setups under a release by model name", () => {
    const table = engines("?q=alpha");

    expect(
      table.rows.map(({ children, row }) => [row.engineReleaseId, children.map(({ id }) => id)]),
    ).toEqual([
      ["llama-3", ["alpha/default/nvidia-dedicated"]],
      ["llama-1", ["alpha/default/nvidia-dedicated"]],
    ]);
  });

  it("orders models by intelligence with an unscored model first", () => {
    expect(models().rows.map(({ row }) => row.modelId)).toEqual(["gamma", "beta", "alpha"]);
  });

  it("opens each model on its profiles, each with its rows on every class it is declared on", () => {
    expect(
      models().rows.map(({ children }) =>
        children.map(({ id, rows }) => [id, rows.map(({ hardwareClassId }) => hardwareClassId)]),
      ),
    ).toEqual([
      [["gamma/default", ["apple"]]],
      [
        ["beta/fast", ["nvidia", "nvidia-dedicated"]],
        ["beta/long", ["nvidia-dedicated"]],
      ],
      [["alpha/default", ["nvidia-dedicated"]]],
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
