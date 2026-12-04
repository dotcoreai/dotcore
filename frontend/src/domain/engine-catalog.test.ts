import { create } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";

import { EngineReleaseSchema } from "@/gen/dotcore/catalog/v1/engine_release_pb";

import { type EngineCatalog, engineReleaseById } from "./engine-catalog";

const engines: EngineCatalog = {
  releases: ["llama-new", "llama-old"].map((engineReleaseId) =>
    create(EngineReleaseSchema, { engineReleaseId }),
  ),
  lines: [],
};

describe("engineReleaseById", () => {
  it("finds the release with the ID, and none for an unknown or empty ID", () => {
    expect(engineReleaseById(engines, "llama-old")?.engineReleaseId).toBe("llama-old");
    expect(engineReleaseById(engines, "missing")).toBeUndefined();
    expect(engineReleaseById(engines, "")).toBeUndefined();
    expect(engineReleaseById(engines, undefined)).toBeUndefined();
  });
});
