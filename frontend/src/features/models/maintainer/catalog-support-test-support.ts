import { create, type MessageInitShape } from "@bufbuild/protobuf";

import type { EngineCatalog } from "@/domain/engine-catalog";
import { EngineLineSchema } from "@/gen/dotcore/catalog/v1/engine_line_pb";
import { EngineReleaseSchema } from "@/gen/dotcore/catalog/v1/engine_release_pb";
import {
  type HardwareClass,
  HardwareClassSchema,
} from "@/gen/dotcore/catalog/v1/hardware_class_pb";
import { type Model, ModelSchema } from "@/gen/dotcore/catalog/v1/model_pb";
import { UseCase } from "@/gen/dotcore/catalog/v1/recommendation_pb";
import { SizingLevel } from "@/gen/dotcore/model/v1/deployment_pb";
import {
  CatalogRecommendationListSchema,
  type CatalogReleaseSetupSchema,
  CatalogSupportRowSchema,
  EngineReleaseRole,
  type ListCatalogSupportResponse,
  ListCatalogSupportResponseSchema,
  SizingEstablishment,
  SizingWorkStep,
} from "@/gen/dotcore/model/v1/service_pb";

import { type CatalogSupport, projectCatalogSupport } from "./catalog-support";

/**
 * A synthetic catalog and its support answer for the maintainer tests. Six nested hardware classes,
 * two engine lines (llama.cpp with an older and a newer pinned release, vLLM), three models (one
 * unscored), and four rows in work order: a not-sized row, a re-check on a row declared on the
 * wider `nvidia` class, a rough row whose bindings differ, and a fitted row that needs no work.
 * The live releases come newest first, each with the setups it lists and their status on it.
 */
export function syntheticSupport(): {
  engines: EngineCatalog;
  hardwareClasses: HardwareClass[];
  models: Model[];
  parentHardwareClassIds: Record<string, string>;
  support: ListCatalogSupportResponse;
} {
  return {
    engines: {
      lines: [
        create(EngineLineSchema, {
          default: "llama-2",
          engineLineId: "llama-cpp",
          pinned: ["llama-1", "llama-3"],
        }),
        create(EngineLineSchema, { default: "vllm-1", engineLineId: "vllm" }),
      ],
      releases: [
        create(EngineReleaseSchema, {
          engineReleaseId: "llama-3",
          releasedOn: "2026-12-04",
          version: "b3",
        }),
        create(EngineReleaseSchema, {
          engineReleaseId: "llama-2",
          releasedOn: "2026-11-26",
          version: "b2",
        }),
        create(EngineReleaseSchema, {
          engineReleaseId: "llama-1",
          releasedOn: "2026-11-13",
          version: "b1",
        }),
        create(EngineReleaseSchema, {
          engineReleaseId: "vllm-1",
          releasedOn: "2026-11-20",
          version: "0.1",
        }),
      ],
    },
    hardwareClasses: [
      hardwareClass("apple", "Apple Silicon"),
      hardwareClass("nvidia", "NVIDIA"),
      hardwareClass("nvidia-dedicated", "NVIDIA · dedicated memory"),
      hardwareClass("nvidia-gb10", "NVIDIA GB10"),
      hardwareClass("nvidia-gb202", "NVIDIA RTX 5090"),
      hardwareClass("nvidia-unified", "NVIDIA · unified memory"),
    ],
    parentHardwareClassIds: {
      "nvidia-dedicated": "nvidia",
      "nvidia-gb10": "nvidia-unified",
      "nvidia-gb202": "nvidia-dedicated",
      "nvidia-unified": "nvidia",
    },
    models: [
      model("alpha", "Alpha 7B", 40),
      model("beta", "Beta 30B", 60, { profileId: "fast", displayName: "Fast" }),
      model("gamma", "Gamma 4B"),
    ],
    support: create(ListCatalogSupportResponseSchema, {
      engineReleases: [
        {
          engineLineId: "llama-cpp",
          engineReleaseId: "llama-3",
          engineVersion: "b3",
          releasedOn: "2026-12-04",
          role: EngineReleaseRole.PINNED,
          setups: [
            setup("gamma", "llama", "apple", SizingLevel.NOT_SIZED),
            setup("alpha", "llama-pin", "nvidia-dedicated", SizingLevel.ROUGH, "llama-1"),
            setup("beta", "llama", "nvidia-dedicated", SizingLevel.FITTED, "llama-2"),
          ],
        },
        {
          engineLineId: "llama-cpp",
          engineReleaseId: "llama-2",
          engineVersion: "b2",
          releasedOn: "2026-11-26",
          role: EngineReleaseRole.DEFAULT,
          setups: [
            setup("gamma", "llama", "apple", SizingLevel.NOT_SIZED),
            setup("beta", "llama", "nvidia-dedicated", SizingLevel.FITTED),
          ],
        },
        {
          engineLineId: "vllm",
          engineReleaseId: "vllm-1",
          engineVersion: "0.1",
          releasedOn: "2026-11-20",
          role: EngineReleaseRole.DEFAULT,
          setups: [setup("beta", "vllm", "nvidia", SizingLevel.FITTED, "vllm-0")],
        },
        {
          engineLineId: "llama-cpp",
          engineReleaseId: "llama-1",
          engineVersion: "b1",
          releasedOn: "2026-11-13",
          role: EngineReleaseRole.PINNED,
          setups: [
            {
              ...setup("alpha", "llama-pin", "nvidia-dedicated", SizingLevel.ROUGH),
              pinnedHere: true,
            },
          ],
        },
      ],
      recommendationLists: [
        create(CatalogRecommendationListSchema, {
          entries: [
            {
              contextTokensPerRequest: 32768n,
              hardwareRequirements: { minimumMemoryBytesPerDevice: 24n * 1024n ** 3n },
              modelId: "beta",
              profileId: "fast",
              rows: [
                {
                  comparedRequirements: { minimumMemoryBytesPerDevice: 24n * 1024n ** 3n },
                  configurationId: "llama",
                  hardwareClassId: "nvidia-dedicated",
                },
                { configurationId: "vllm", hardwareClassId: "nvidia" },
              ],
            },
            {
              modelId: "alpha",
              profileId: "default",
              rows: [{ configurationId: "llama-pin", hardwareClassId: "nvidia-dedicated" }],
            },
          ],
          hardwareClassId: "nvidia-dedicated",
          useCase: UseCase.CODING,
        }),
        create(CatalogRecommendationListSchema, {
          entries: [
            {
              modelId: "gamma",
              profileId: "default",
              rows: [{ configurationId: "llama", hardwareClassId: "apple" }],
            },
          ],
          hardwareClassId: "apple",
          useCase: UseCase.CHAT_ASSISTANT,
        }),
      ],
      rows: [
        row({
          configurationId: "llama",
          engineLineId: "llama-cpp",
          engineReleaseId: "llama-2",
          hardwareClassId: "apple",
          modelId: "gamma",
          nextStep: SizingWorkStep.SIZE,
          relatedHardwareClassIds: ["apple"],
          sizingStatus: { level: SizingLevel.NOT_SIZED },
          workRank: 1,
        }),
        row({
          configurationId: "vllm",
          engineLineId: "vllm",
          engineReleaseId: "vllm-1",
          hardwareClassId: "nvidia",
          modelId: "beta",
          nextStep: SizingWorkStep.RECHECK,
          recommendedIn: [
            { hardwareClassId: "nvidia", position: 1, useCase: UseCase.CHAT_ASSISTANT },
          ],
          relatedHardwareClassIds: [
            "nvidia",
            "nvidia-dedicated",
            "nvidia-gb10",
            "nvidia-gb202",
            "nvidia-unified",
          ],
          sizingEstablishment: SizingEstablishment.ON_OTHER_RELEASE,
          establishedOnEngineReleaseId: "vllm-0",
          sizingDate: "2026-11-10",
          sizingStatus: { level: SizingLevel.FITTED },
          workRank: 2,
        }),
        row({
          bindings: [
            {
              bindingId: "q4",
              nextStep: SizingWorkStep.FIT,
              sizingEstablishment: SizingEstablishment.ON_RELEASE,
              establishedOnEngineReleaseId: "llama-1",
              sizingStatus: { level: SizingLevel.ROUGH },
            },
            {
              bindingId: "q8",
              nextStep: SizingWorkStep.NONE,
              sizingEstablishment: SizingEstablishment.ON_RELEASE,
              establishedOnEngineReleaseId: "llama-1",
              sizingStatus: { level: SizingLevel.FITTED },
            },
          ],
          configurationId: "llama-pin",
          engineLineId: "llama-cpp",
          engineReleaseId: "llama-1",
          hardwareClassId: "nvidia-dedicated",
          modelId: "alpha",
          nextStep: SizingWorkStep.FIT,
          pinned: true,
          relatedHardwareClassIds: ["nvidia", "nvidia-dedicated", "nvidia-gb202"],
          sizingEstablishment: SizingEstablishment.ON_RELEASE,
          establishedOnEngineReleaseId: "llama-1",
          sizingDate: "2026-11-12",
          sizingStatus: { level: SizingLevel.ROUGH },
          workRank: 3,
        }),
        row({
          configurationId: "llama",
          engineLineId: "llama-cpp",
          engineReleaseId: "llama-2",
          hardwareClassId: "nvidia-dedicated",
          modelId: "beta",
          nextStep: SizingWorkStep.NONE,
          recommendedIn: [
            { hardwareClassId: "nvidia-dedicated", position: 2, useCase: UseCase.CODING },
          ],
          relatedHardwareClassIds: ["nvidia", "nvidia-dedicated", "nvidia-gb202"],
          sizingEstablishment: SizingEstablishment.ON_RELEASE,
          establishedOnEngineReleaseId: "llama-2",
          sizingDate: "2026-11-30",
          sizingStatus: { level: SizingLevel.FITTED },
        }),
      ],
    }),
  };
}

/** The synthetic support answer projected as the Maintainer page draws it. */
export function syntheticCatalogSupport(): CatalogSupport {
  return projectCatalogSupport(syntheticSupport());
}

function row(init: MessageInitShape<typeof CatalogSupportRowSchema>) {
  return create(CatalogSupportRowSchema, init);
}

// A setup a release lists: not sized, sized on the release, or sized on the release named.
function setup(
  modelId: string,
  configurationId: string,
  hardwareClassId: string,
  sizingLevel: SizingLevel,
  establishedOnEngineReleaseId?: string,
): MessageInitShape<typeof CatalogReleaseSetupSchema> {
  return {
    configurationId,
    establishedOnEngineReleaseId,
    hardwareClassId,
    modelId,
    sizingEstablishment:
      sizingLevel === SizingLevel.NOT_SIZED
        ? SizingEstablishment.UNSPECIFIED
        : establishedOnEngineReleaseId
          ? SizingEstablishment.ON_OTHER_RELEASE
          : SizingEstablishment.ON_RELEASE,
    sizingDate: sizingLevel === SizingLevel.NOT_SIZED ? undefined : "2026-11-12",
    sizingLevel,
  };
}

function hardwareClass(hardwareClassId: string, displayName: string): HardwareClass {
  return create(HardwareClassSchema, { displayName, hardwareClassId });
}

function model(
  modelId: string,
  displayName: string,
  overall?: number,
  profile?: { displayName: string; profileId: string },
): Model {
  return create(ModelSchema, {
    displayName,
    profiles: profile ? [profile] : [],
    intelligence: overall === undefined ? undefined : { overall },
    modelId,
  });
}
