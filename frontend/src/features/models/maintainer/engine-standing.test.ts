import { clone, create } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";

import type { EngineCatalog } from "@/domain/engine-catalog";
import { syntheticCatalog } from "@/features/models/catalog/catalog-table-test-support";
import type { ModelRow, ProfileRow } from "@/features/models/profiles/model-row";
import type { SizingStatusView } from "@/features/models/profiles/sizing-status";
import { EngineLineSchema } from "@/gen/dotcore/catalog/v1/engine_line_pb";
import { ModelSchema } from "@/gen/dotcore/catalog/v1/model_pb";

import { engineStanding } from "./engine-standing";

const { engines: single, models } = syntheticCatalog();

// The llama line has its default, a candidate and a pinned release; vllm has only a default.
const engines: EngineCatalog = {
  releases: single.releases,
  lines: [
    create(EngineLineSchema, {
      candidate: "llama-2",
      default: "llama-1",
      engineLineId: "llama-1",
      pinned: ["llama-0"],
    }),
    create(EngineLineSchema, { default: "vllm-1", engineLineId: "vllm-1" }),
  ],
};

const fitted: SizingStatusView = { carriedOver: false, level: "fitted" };
const carried: SizingStatusView = { carriedOver: true, level: "rough" };
const notSized: SizingStatusView = { carriedOver: false, level: "not-sized" };

function profile(
  modelId: string,
  profileId: string,
  engineReleaseId: string,
  status?: SizingStatusView,
): ProfileRow {
  return {
    engineReleaseId,
    modelId,
    profileId,
    sizing: status && { classes: [], status },
  } as ProfileRow;
}

describe("engineStanding", () => {
  it("counts each live release's profiles by sizing, with its models and pins", () => {
    const rows = [
      {
        modelId: "alpha-7b",
        profiles: [
          profile("alpha-7b", "fast", "llama-1", fitted),
          profile("alpha-7b", "quality", "llama-1", carried),
          profile("alpha-7b", "cpu", "llama-1", notSized),
          profile("alpha-7b", "sized", "vllm-1", fitted),
        ],
      },
      { modelId: "bare", profiles: [profile("bare", "plain", "vllm-1")] },
    ] as ModelRow[];
    // The configuration of the fast and quality profiles pins llama-1 explicitly.
    const pinned = models.map((model) => clone(ModelSchema, model));
    pinned[0].configurations.find(
      ({ configurationId }) => configurationId === "cuda-llama",
    )!.pinnedEngineReleaseId = "llama-1";

    expect(engineStanding(engines, pinned, rows)).toEqual([
      {
        carriedOver: 1,
        engineLineId: "llama-1",
        models: 1,
        notSized: 1,
        pinned: 2,
        releaseId: "llama-1",
        role: "default",
        sized: 1,
      },
      {
        carriedOver: 0,
        engineLineId: "llama-1",
        models: 0,
        notSized: 0,
        pinned: 0,
        releaseId: "llama-2",
        role: "candidate",
        sized: 0,
      },
      {
        carriedOver: 0,
        engineLineId: "llama-1",
        models: 0,
        notSized: 0,
        pinned: 0,
        releaseId: "llama-0",
        role: "pinned",
        sized: 0,
      },
      // A profile still without a sizing status counts toward models only.
      {
        carriedOver: 0,
        engineLineId: "vllm-1",
        models: 2,
        notSized: 0,
        pinned: 0,
        releaseId: "vllm-1",
        role: "default",
        sized: 1,
      },
    ]);
  });
});
