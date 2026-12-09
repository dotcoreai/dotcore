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
  it("reads each choice's version, date and whether it is not sized in the server's order, and the release the class resolves to", () => {
    const estimate = create(HardwareClassResourceEstimateSchema, {
      engineReleaseChoices: [
        {
          engineReleaseId: "llama-cpp-2026-11-26",
          engineVersion: "b7210",
          releasedOn: "2026-11-26",
          sizingStatus: { level: SizingLevel.NOT_SIZED },
        },
        {
          engineReleaseId: "llama-cpp-2026-11-13",
          engineVersion: "b7100",
          releasedOn: "2026-11-13",
          sizingStatus: { level: SizingLevel.ROUGH },
        },
      ],
      hardwareClassId: "nvidia",
      resolvedEngineReleaseId: "llama-cpp-2026-11-13",
    });

    expect(engineReleaseChoices(estimate)).toEqual({
      choices: [
        {
          engineReleaseId: "llama-cpp-2026-11-26",
          notSized: true,
          releasedOn: "2026-11-26",
          version: "b7210",
        },
        {
          engineReleaseId: "llama-cpp-2026-11-13",
          notSized: false,
          releasedOn: "2026-11-13",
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

  it("labels a picked release by its version, marked where the configuration is not sized on it", () => {
    expect(engineReleaseChoiceLabel(sized)).toBe("b7100");
    expect(engineReleaseChoiceLabel(notSized)).toBe("b7210 · not sized");
  });

  it("labels a release in the picker by its version and date, marked not sized where it applies", () => {
    expect(engineReleaseOptionLabel(sized)).toBe("b7100 · 2026-11-13");
    expect(engineReleaseOptionLabel(notSized)).toBe("b7210 · 2026-11-26 · not sized");
  });
});

const sized: EngineReleaseChoice = {
  engineReleaseId: "a",
  notSized: false,
  releasedOn: "2026-11-13",
  version: "b7100",
};

const notSized: EngineReleaseChoice = {
  engineReleaseId: "b",
  notSized: true,
  releasedOn: "2026-11-26",
  version: "b7210",
};
