import { create } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";

import { EngineLineSchema } from "@/gen/dotcore/catalog/v1/engine_line_pb";
import { EngineReleaseSchema } from "@/gen/dotcore/catalog/v1/engine_release_pb";
import { ModelEngineConfigurationSchema } from "@/gen/dotcore/catalog/v1/model_pb";

import { configurationEngineRelease, type EngineCatalog } from "./engine-catalog";

const engines: EngineCatalog = {
  releases: ["llama-new", "llama-old"].map((engineReleaseId) =>
    create(EngineReleaseSchema, { engineReleaseId }),
  ),
  lines: [
    create(EngineLineSchema, {
      default: "llama-new",
      engineLineId: "llama",
      pinned: ["llama-old"],
    }),
  ],
};

describe("configurationEngineRelease", () => {
  it("reads the line's default, else the configuration's pin", () => {
    const release = (init: { engineLineId: string; pinnedEngineReleaseId?: string }) =>
      configurationEngineRelease(engines, create(ModelEngineConfigurationSchema, init))
        ?.engineReleaseId;

    expect(release({ engineLineId: "llama" })).toBe("llama-new");
    expect(release({ engineLineId: "llama", pinnedEngineReleaseId: "llama-old" })).toBe(
      "llama-old",
    );
    expect(release({ engineLineId: "missing" })).toBeUndefined();
    expect(configurationEngineRelease(engines, undefined)).toBeUndefined();
  });
});
