import { clone } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";

import { engineReleaseById } from "@/domain/engine-catalog";
import {
  type EngineRelease,
  EngineReleaseSchema,
} from "@/gen/dotcore/catalog/v1/engine_release_pb";
import { ModelSchema } from "@/gen/dotcore/catalog/v1/model_pb";
import { singleReleaseLines, syntheticReleaseId } from "@/test/engine-catalog";

import {
  profileContextSliderEnds,
  requestCount,
  widestContextSliderEnds,
} from "./context-slider-ends";
import {
  ninferRelease,
  runtimeSchemaModel,
  runtimeSchemaReleases,
} from "./runtime-schema-test-support";

describe("profileContextSliderEnds", () => {
  it("ends context per request at the model maximum below the engine's, and the total there without answers", () => {
    // llama.cpp accepts up to 2147483647 tokens; the model stops at 262144.
    expect(ends(runtimeSchemaModel, "q4-xl")).toEqual({
      minimum: 512,
      perRequest: 262144,
      total: 262144,
    });
  });

  it("ends the total context at the answered bound, else at the answered derived total above the context per request", () => {
    expect(ends(runtimeSchemaModel, "q4-xl", { derivedTotal: 131072, totalBound: 131072 })).toEqual(
      { minimum: 512, perRequest: 262144, total: 131072 },
    );
    expect(ends(runtimeSchemaModel, "q4-xl", { derivedTotal: 1048576 })).toEqual({
      minimum: 512,
      perRequest: 262144,
      total: 1048576,
    });
  });

  it("ends context per request at the engine maximum below the model's", () => {
    const model = clone(ModelSchema, runtimeSchemaModel);
    model.maximumContextTokens = 4_294_967_295;

    expect(ends(model, "q4-xl")).toEqual({
      minimum: 512,
      perRequest: 2_147_483_647,
      total: 2_147_483_647,
    });
  });

  it("ends context per request at the model maximum when the engine declares none", () => {
    const model = clone(ModelSchema, runtimeSchemaModel);
    model.maximumContextTokens = 4_294_967_295;

    // vLLM declares no maximum on either context, so only the model bounds them.
    expect(ends(model, "nvfp4-text")).toEqual({
      minimum: 512,
      perRequest: 4_294_967_295,
      total: 4_294_967_295,
    });
  });
});

describe("widestContextSliderEnds", () => {
  it("covers every profile: the lowest minimum and the largest ends", () => {
    const ninfer = clone(EngineReleaseSchema, ninferRelease);
    // ninfer starts at a 1024-token minimum; llama.cpp and vLLM at 512.
    for (const parameter of ninfer.parameterSchema!.parameters)
      if (
        parameter.parameterType.case === "unsignedInteger" &&
        ["context-per-request", "total-context"].includes(parameter.parameterId)
      )
        parameter.parameterType.value.minimum = 1024n;
    const releases = runtimeSchemaReleases.map((release) =>
      release.engineReleaseId === ninfer.engineReleaseId ? ninfer : release,
    );
    const answers = (profileId: string) =>
      profileId === "ninfer-nvfp4" ? { derivedTotal: 2_097_152, totalBound: 2_097_152 } : {};

    expect(
      widestContextSliderEnds(
        runtimeSchemaModel.profiles.flatMap(
          (profile) =>
            profileContextSliderEnds(
              runtimeSchemaModel,
              profile,
              releaseOf(runtimeSchemaModel, profile.profileId, releases),
              answers(profile.profileId),
            ) ?? [],
        ),
      ),
    ).toEqual({ minimum: 512, perRequest: 262144, total: 2_097_152 });
    expect(widestContextSliderEnds([])).toBeUndefined();
  });
});

describe("requestCount", () => {
  it("reads a count, and one while the input holds none", () => {
    expect(requestCount("8")).toBe(8);
    expect(requestCount(" 2 ")).toBe(2);
    expect(requestCount("")).toBe(1);
    expect(requestCount("0")).toBe(1);
    expect(requestCount("2x")).toBe(1);
    expect(requestCount(undefined)).toBe(1);
  });
});

function ends(
  model: typeof runtimeSchemaModel,
  profileId: string,
  answers?: { derivedTotal?: number; totalBound?: number },
) {
  const profile = model.profiles.find((candidate) => candidate.profileId === profileId)!;
  return profileContextSliderEnds(
    model,
    profile,
    releaseOf(model, profileId, runtimeSchemaReleases),
    answers,
  );
}

// The release the server answers for the profile, looked up among `releases`.
function releaseOf(
  model: typeof runtimeSchemaModel,
  profileId: string,
  releases: readonly EngineRelease[],
) {
  return engineReleaseById(singleReleaseLines(releases), syntheticReleaseId(model, profileId));
}
