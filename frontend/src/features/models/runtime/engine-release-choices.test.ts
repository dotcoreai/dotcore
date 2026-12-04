import { create } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";

import { SizingLevel } from "@/gen/dotcore/model/v1/deployment_pb";
import { HardwareClassResourceEstimateSchema } from "@/gen/dotcore/model/v1/service_pb";

import {
  type EngineReleaseChoice,
  engineReleaseChoiceLabel,
  engineReleaseChoices,
  engineReleaseOptionLabel,
} from "./engine-release-choices";

describe("engineReleaseChoices", () => {
  it("reads each choice's version, date and whether it is unsized in the server's order, and the release the class resolves to", () => {
    const estimate = create(HardwareClassResourceEstimateSchema, {
      engineReleaseChoices: [
        {
          engineReleaseId: "llama-cpp-2026-11-26",
          engineVersion: "b7210",
          releasedOn: "2026-11-26",
          sizingStatus: {
            carriedOver: true,
            establishedOnEngineReleaseId: "llama-cpp-2026-11-13",
            level: SizingLevel.FITTED,
          },
        },
        {
          engineReleaseId: "llama-cpp-2026-11-13",
          engineVersion: "b7100",
          releasedOn: "2026-11-13",
          sizingStatus: {
            establishedOnEngineReleaseId: "llama-cpp-2026-11-13",
            level: SizingLevel.FITTED,
          },
        },
      ],
      hardwareClassId: "nvidia",
      resolvedEngineReleaseId: "llama-cpp-2026-11-13",
    });

    expect(engineReleaseChoices(estimate)).toEqual({
      choices: [
        {
          engineReleaseId: "llama-cpp-2026-11-26",
          releasedOn: "2026-11-26",
          unsized: true,
          version: "b7210",
        },
        {
          engineReleaseId: "llama-cpp-2026-11-13",
          releasedOn: "2026-11-13",
          unsized: false,
          version: "b7100",
        },
      ],
      resolvedId: "llama-cpp-2026-11-13",
    });
  });

  it("reads none from an estimate that resolves no release, such as the compatibility read's", () => {
    expect(
      engineReleaseChoices(create(HardwareClassResourceEstimateSchema, { hardwareClassId: "x" })),
    ).toBeUndefined();
    expect(engineReleaseChoices(undefined)).toBeUndefined();
  });

  it("labels a picked release by its version, marked unsized where the configuration has no sizing of its own", () => {
    expect(engineReleaseChoiceLabel(sized)).toBe("b7100");
    expect(engineReleaseChoiceLabel(carriedOver)).toBe("b7210 · unsized");
  });

  it("labels a release in the picker by its version and date, marked unsized where it applies", () => {
    expect(engineReleaseOptionLabel(sized)).toBe("b7100 · 2026-11-13");
    expect(engineReleaseOptionLabel(carriedOver)).toBe("b7210 · 2026-11-26 · unsized");
  });
});

const sized: EngineReleaseChoice = {
  engineReleaseId: "a",
  releasedOn: "2026-11-13",
  unsized: false,
  version: "b7100",
};

const carriedOver: EngineReleaseChoice = {
  engineReleaseId: "b",
  releasedOn: "2026-11-26",
  unsized: true,
  version: "b7210",
};
