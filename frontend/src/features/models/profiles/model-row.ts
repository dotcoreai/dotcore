import { type ValueRange, valueRange } from "@/components/data-table/data-table-model";
import { type EngineCatalog, engineReleaseById } from "@/domain/engine-catalog";
import { localModelSnapshot, projectCatalogModelStatus } from "@/domain/model-projection";
import { profileConfiguration, profileConfigurations } from "@/domain/profile-configuration";
import { mergeRequestKinds } from "@/domain/request-kinds";
import {
  type ContextSliderEnds,
  profileContextSliderEnds,
} from "@/features/models/runtime/context-slider-ends";
import { maximumContext as configurationMaximumContext } from "@/features/models/runtime/engine-parameter-values";
import type { HardwareClass } from "@/gen/dotcore/catalog/v1/hardware_class_pb";
import {
  type InferenceRequestKind,
  ModelInputModality,
} from "@/gen/dotcore/catalog/v1/model_capabilities_pb";
import type {
  Model,
  ModelEngineConfiguration,
  ModelOption,
  ModelOptionValues,
  ModelProfile,
} from "@/gen/dotcore/catalog/v1/model_pb";
import type { Selector } from "@/gen/dotcore/catalog/v1/selector_pb";
import { EngineKind } from "@/gen/dotcore/engine/v1/engine_pb";
import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";
import type { SizingScenarioUnsupportedReason } from "@/gen/dotcore/model/v1/service_pb";
import type { StatusProjection } from "@/lib/status-projection";

import type { MemoryBasis, MemoryFit, ProfileTotalContext } from "./profile-compatibility";
import { sizingUnsupportedText } from "./sizing-scenario";
import { type ClassSizingLevel, type SizingLevelKey, weakestSizing } from "./sizing-status";

/** Where a profile's accelerator memory value comes from. */
export type AcceleratorMemoryKind = "estimate" | "minimum" | "system-ram";

/** A model catalog entry flattened for the Catalog table, with one row per profile. */
export interface ModelRow {
  colorKey: string;
  /** Whether the live catalog model is deprecated: hidden from default listings and badged. */
  deprecated: boolean;
  displayName: string;
  /** The model's upstream licence identifier. */
  licenseId?: string;
  modelId: string;
  profileCount: number;
  profiles: ProfileRow[];
  /** The model's overall intelligence score, 0–100. */
  referenceScore?: number;
  /** The request kinds any of the model's configurations serves. */
  requestKinds: InferenceRequestKind[];
  runningCount: number;
  runningStatus: StatusProjection | undefined;
  /** How many of the model's profiles the catalog sizes at any level, when a sizing read landed. */
  sizedProfileCount?: number;
  /** Display names of the speculative decoding methods the model offers, in declaration order. */
  speculativeMethods: string[];
  supportsVision: boolean;
}

/** One model profile with the values the table, filters, and inspector read. A missing value is absent. */
export interface ProfileRow {
  acceleratorRequirements: ProfileAcceleratorRequirement[];
  configurationId: string;
  /** Where a sizing scenario's context sliders start and end for the profile; absent when unknown. */
  contextSliderEnds?: ContextSliderEnds;
  /**
   * The total context the server derives for the profile from the sizing scenario's context per
   * request and parallel requests, before any machine; absent when unknown.
   */
  derivedTotalContext?: number;
  /** Whether the model is deprecated, carried by each profile because the table filters on profiles. */
  deprecated: boolean;
  description?: string;
  displayName: string;
  /** Engine kind keys such as "vllm" (see `engineKindLabel`). */
  engineKinds: string[];
  /** The engine release the profile runs when a launch names none, as the server answers it. */
  engineReleaseId?: string;
  /** The profile's advisory memory fit at the catalog's location, when a target there runs it. */
  fit?: ProfileFit;
  /**
   * The catalog estimate of the profile's untouched configuration on each supported hardware
   * class, in configuration order; empty when estimates are unavailable.
   */
  hardwareClassEstimates: ProfileHardwareClassEstimate[];
  imageInput: boolean;
  /** The largest context one request may use on the profile's configuration, in tokens. */
  maximumContext?: number;
  /**
   * The accelerator memory of the profile at the catalog's location: the estimate of the hardware
   * classes its targets there select, or their declared minimum when they have none, else a range
   * across every supported class when no target there runs it. Absent when the profile can't serve
   * the scenario.
   */
  memory?: ProfileMemory;
  /** The catalog model the profile belongs to, which compatibility entries are keyed by. */
  modelId: string;
  platforms: ProfilePlatform[];
  profileId: string;
  /**
   * The largest context one request can use where the profile would launch, with the parallel
   * requests that value assumes; absent when unknown.
   */
  fitsPerRequest?: ProfileFitsPerRequest;
  /** The default binding's weight quantization label. */
  quantization?: string;
  /**
   * How well the catalog sizes the profile on the hardware classes at the catalog's location: the
   * weakest status among them, and each class's own. Absent until a sizing read lands.
   */
  sizing?: ProfileSizing;
  /** The model's reference score, carried by each profile because the table sorts on profiles. */
  referenceScore?: number;
  /** Why the profile can't serve the sizing scenario on any hardware class. */
  scenarioUnsupported?: string;
  /** The supported hardware classes the profile can't serve the sizing scenario on. */
  scenarioUnsupportedClasses: { displayName: string; hardwareClassId: string }[];
  /** The profile's speculative options with the count range and the profile's effective default. */
  speculativeOptions: SpeculativeOption[];
  /**
   * The total context the profile is shown at: the sizing scenario's, or the one its launch starts
   * from on the location's machines that run it. Absent when unknown.
   */
  totalContext?: number;
}

/** A profile's sizing over the hardware classes in view, as the server answered it. */
interface ProfileSizing {
  classes: ClassSizingLevel[];
  /** The least established level among the classes. */
  level: SizingLevelKey;
}

/** The largest context per request a profile fits on a target, at a number of parallel requests. */
export interface ProfileFitsPerRequest {
  contextTokens: number;
  parallelRequests?: number;
}

/**
 * A profile's advisory memory fit at a location on a memory basis, with why when it can't serve the
 * scenario.
 */
export interface ProfileFit {
  basis: MemoryBasis;
  fit: MemoryFit;
  /** The location within a sentence, such as "this site". */
  location: string;
  reason?: string;
}

/**
 * One speculative decoding option as a configuration declares it: the count range in tokens, where
 * 0 is off, and the default count the configuration or profile resolves to. A switch, such as
 * DSpark, has no count to choose: it ranges over 1 token, which stands for on.
 */
export interface SpeculativeOption {
  defaultCount: number;
  /** The option's display name, which names its draft method, such as "MTP". */
  displayName: string;
  /** The largest count; absent when the option has none. */
  maximum?: number;
  minimum: number;
  optionId: string;
  /** Whether the option only turns on or off, with no count to choose. */
  switch: boolean;
}

/** A profile's accelerator memory in bytes, one value or a range, with where it comes from. */
export interface ProfileMemory extends ValueRange {
  kind: AcceleratorMemoryKind;
}

/** One supported hardware class's estimate of a profile, with the class's display name. */
interface ProfileHardwareClassEstimate extends HardwareClassEstimate {
  /** Display name of the hardware class, or its id when the class is unknown. */
  displayName: string;
}

interface ProfilePlatform {
  architecture: string;
  operatingSystem: string;
}

export interface ProfileAcceleratorRequirement {
  /** Display name of the supported hardware class, or its id when the class is unknown. */
  displayName: string;
  hardwareClassId: string;
  minimumMemoryBytesPerDevice: number;
  /** Accelerator vendors the class selects, any one of them, such as "nvidia". */
  vendors: string[];
}

/** The memory estimates of one configuration on one supported hardware class, in bytes. */
export interface HardwareClassEstimate {
  acceleratorMemoryBytes: bigint;
  hardwareClassId: string;
  /** Pinned host memory beside the accelerator memory, such as an offloaded prompt cache. */
  hostMemoryBytes?: bigint;
}

/** Per-class memory estimates of each profile, keyed by `profileEstimateKey`. */
export type ProfileEstimates = ReadonlyMap<string, readonly HardwareClassEstimate[]>;

export interface ModelRowInput extends ProfileRowInput {
  deployments: readonly ModelDeployment[];
  models: readonly Model[];
}

export interface ProfileRowInput {
  /**
   * The engine release each profile runs when a launch names none, from the compatibility read and
   * keyed like estimates; without it, no profile shows its release.
   */
  engineReleaseIds?: ReadonlyMap<string, string>;
  engines: EngineCatalog;
  hardwareClasses: readonly HardwareClass[];
  estimates: ProfileEstimates;
  /** The sizing read at the catalog's location; without it, memory spans every supported class. */
  sizing?: ProfileSizingView;
}

/** What a sizing read says about each profile at one location: the site or one machine. */
export interface ProfileSizingView {
  /** The memory basis fits are judged on. */
  basis: MemoryBasis;
  /** The hardware classes the location's targets select for a profile, empty when none runs it. */
  classIds: (modelId: string, profileId: string) => readonly string[];
  /** A profile's memory fit at the location, absent when no target there runs it. */
  fit: (
    modelId: string,
    profileId: string,
  ) => { fit: MemoryFit; unsupportedReason?: SizingScenarioUnsupportedReason } | undefined;
  /** The location within a sentence, such as "this site". */
  location: string;
  /** The sizing status of a profile on each hardware class at the location, absent when unknown. */
  sizingStatuses: (
    modelId: string,
    profileId: string,
  ) => ReadonlyMap<string, SizingLevelKey> | undefined;
  /** The total context a profile is shown at, absent when unknown. */
  totalContext: (modelId: string, profileId: string) => number | undefined;
  /** A profile's total context answers for the scenario before any machine, absent when unknown. */
  totalContextAnswers: (modelId: string, profileId: string) => ProfileTotalContext | undefined;
  /** The supported hardware classes a profile can't serve the scenario on. */
  unsupportedClassIds: (modelId: string, profileId: string) => readonly string[];
  /** Why a profile can't serve the scenario on any hardware class. */
  unsupportedReason: (
    modelId: string,
    profileId: string,
  ) => SizingScenarioUnsupportedReason | undefined;
}

/** The parameter id the catalog fixes for the count of a counted speculative decoding option. */
export const speculativeTokenCountId = "token-count";

/** The parameter id the catalog fixes for the switch of a speculative option with no count. */
export const speculativeEnabledId = "enabled";

export function projectModelRows(input: ModelRowInput): ModelRow[] {
  return input.models.map((model) => projectModelRow(model, input));
}

/** The local model deployments made from the catalog model, in any profile. */
export function catalogModelDeployments(
  modelId: string,
  deployments: readonly ModelDeployment[],
): ModelDeployment[] {
  return deployments.filter(
    (deployment) => localModelSnapshot(deployment.snapshot)?.modelId === modelId,
  );
}

/** The profiles of one model, in catalog order. */
export function projectProfileRows(model: Model, input: ProfileRowInput): ProfileRow[] {
  return model.profiles.map((profile) => projectProfileRow(model, profile, input));
}

/** The speculative decoding options a model declares. */
function modelSpeculativeOptions(model: Model): ModelOption[] {
  return model.options.filter((option) => option.kind.case === "speculativeDecoding");
}

/**
 * The speculative options a configuration declares, in model declaration order, with the count
 * range or switch and the configuration's default. A profile's option defaults replace the default.
 */
export function configurationSpeculativeOptions(
  model: Model,
  configuration: ModelEngineConfiguration | undefined,
  profile?: ModelProfile,
): SpeculativeOption[] {
  return modelSpeculativeOptions(model).flatMap((option): SpeculativeOption[] => {
    const declared = configuration?.options.find(
      (candidate) => candidate.optionId === option.optionId,
    );
    if (!declared) return [];

    const profileDefaults = profile?.optionDefaults.find(
      (candidate) => candidate.optionId === option.optionId,
    );
    const switched = declared.parameters.find(
      (parameter) => parameter.parameterId === speculativeEnabledId,
    )?.parameterType;
    if (switched?.case === "boolean") {
      const on = enabled(profileDefaults) ?? enabled(declared.defaultValues) ?? false;
      return [
        {
          defaultCount: on ? 1 : 0,
          displayName: option.displayName,
          maximum: 1,
          minimum: 1,
          optionId: option.optionId,
          switch: true,
        },
      ];
    }

    const range = declared.parameters.find(
      (parameter) => parameter.parameterId === speculativeTokenCountId,
    )?.parameterType;
    if (range?.case !== "unsignedInteger") return [];

    return [
      {
        defaultCount: Number(
          tokenCount(profileDefaults) ?? tokenCount(declared.defaultValues) ?? 0n,
        ),
        displayName: option.displayName,
        maximum: range.value.maximum === undefined ? undefined : Number(range.value.maximum),
        minimum: Number(range.value.minimum),
        optionId: option.optionId,
        switch: false,
      },
    ];
  });
}

/**
 * The default speculative state of a profile: the first option defaulting on as "MTP, 3 tokens",
 * or as its name alone for a switch, "Off" when every option defaults off, and undefined without
 * a speculative option.
 */
export function formatSpeculativeDefault(
  options: readonly SpeculativeOption[],
): string | undefined {
  if (!options.length) return undefined;

  const active = options.find((option) => option.defaultCount > 0);
  if (!active) return "Off";
  return active.switch
    ? active.displayName
    : `${active.displayName}, ${formatTokens(active.defaultCount)}`;
}

/** The method a profile defaults to, such as `["MTP"]` or `["Off"]`; empty without a speculative option. */
export function speculativeDefaultMethod(options: readonly SpeculativeOption[]): string[] {
  if (!options.length) return [];

  return [options.find((option) => option.defaultCount > 0)?.displayName ?? "Off"];
}

/**
 * The count range of a speculative option, such as "0–8 tokens" or "0 or more tokens", or "on or
 * off" for a switch.
 */
export function formatSpeculativeRange(option: SpeculativeOption): string {
  if (option.switch) return "on or off";
  return option.maximum === undefined
    ? `${option.minimum} or more tokens`
    : `${option.minimum}–${formatTokens(option.maximum)}`;
}

export function profileEstimateKey(modelId: string, profileId: string): string {
  return `${modelId}\0${profileId}`;
}

/** The lowercase key of an engine kind, such as "llama-cpp". */
export function engineKindKey(kind: EngineKind): string | undefined {
  if (kind === EngineKind.UNSPECIFIED) return undefined;
  return EngineKind[kind]?.toLowerCase().replaceAll("_", "-");
}

/** The product name of an engine kind key; unknown keys read as themselves. */
export function engineKindLabel(key: string): string {
  return engineKindLabels[key] ?? key;
}

const engineKindLabels: Record<string, string> = {
  basalt: "Basalt",
  "llama-cpp": "llama.cpp",
  ninfer: "ninfer",
  omlx: "oMLX",
  strata: "Strata",
  vllm: "vLLM",
};

function projectModelRow(model: Model, input: ModelRowInput): ModelRow {
  const runningCount = catalogModelDeployments(model.modelId, input.deployments).length;
  const profiles = projectProfileRows(model, input);

  return {
    colorKey: model.modelId,
    deprecated: model.deprecated,
    displayName: model.displayName,
    licenseId: model.license?.id,
    modelId: model.modelId,
    profileCount: profiles.length,
    profiles,
    referenceScore: model.intelligence?.overall,
    requestKinds: mergeRequestKinds(model.configurations.map((c) => c.requestKinds)),
    runningCount,
    runningStatus: projectCatalogModelStatus(runningCount),
    sizedProfileCount: profiles.some(({ sizing }) => sizing)
      ? profiles.filter(({ sizing }) => sizing && sizing.level !== "not-sized").length
      : undefined,
    speculativeMethods: modelSpeculativeOptions(model).map((option) => option.displayName),
    supportsVision:
      model.options.some((option) => option.kind.case === "vision") ||
      model.configurations.some((configuration) => supportsImageInput(model, configuration)),
  };
}

function projectProfileRow(
  model: Model,
  profile: ModelProfile,
  input: ProfileRowInput,
): ProfileRow {
  // The first variant describes the profile until a machine picks one; the engines and hardware
  // the row shows are the union of its variants'.
  const variants = profileConfigurations(model, profile);
  const configuration = profileConfiguration(model, profile);
  // A release artifact's platform counts where one of the variant's classes can run it; without a
  // known class, every artifact's does.
  const variantClassSelectors = (variant: ModelEngineConfiguration) =>
    variant.hardwareSupport.flatMap(
      (support) =>
        input.hardwareClasses.find(
          (candidate) => candidate.hardwareClassId === support.hardwareClassId,
        )?.selector ?? [],
    );
  // The profile's variants share one engine line and pin, so they run the same release.
  const engineReleaseId = input.engineReleaseIds?.get(
    profileEstimateKey(model.modelId, profile.profileId),
  );
  const release = engineReleaseById(input.engines, engineReleaseId);
  const releases = release ? variants.map((variant) => ({ release, variant })) : [];
  const binding = configuration?.artifactBindings.find(
    (candidate) => candidate.bindingId === profile.defaultModelArtifactBindingId,
  );
  const artifact = model.artifacts.find(
    (candidate) => candidate.artifactId === binding?.modelArtifactId,
  );
  const acceleratorRequirements = uniqueBy(
    variants.flatMap((variant) => variant.hardwareSupport),
    (support) => support.hardwareClassId,
  ).flatMap((support) => {
    const hardwareClass = input.hardwareClasses.find(
      (candidate) => candidate.hardwareClassId === support.hardwareClassId,
    );
    const vendors = hardwareClass?.selector?.accelerators ?? [];
    return hardwareClass && vendors.length
      ? [
          {
            displayName: hardwareClass.displayName || support.hardwareClassId,
            hardwareClassId: support.hardwareClassId,
            minimumMemoryBytesPerDevice: Number(
              support.hardwareRequirements?.minimumMemoryBytesPerDevice ?? 0n,
            ),
            vendors: [...vendors],
          },
        ]
      : [];
  });

  const classDisplayName = (hardwareClassId: string) =>
    input.hardwareClasses.find((candidate) => candidate.hardwareClassId === hardwareClassId)
      ?.displayName || hardwareClassId;
  const hardwareClassEstimates = (
    input.estimates.get(profileEstimateKey(model.modelId, profile.profileId)) ?? []
  ).map((estimate) => ({ ...estimate, displayName: classDisplayName(estimate.hardwareClassId) }));

  const engineKinds = unique([
    ...variants.flatMap((variant) => engineKindKeys(variant.engineConfiguration?.engineKind)),
    ...releases.flatMap(({ release }) => engineKindKeys(release.engineKind)),
  ]);
  const { sizing } = input;
  const maximumContext = configurationMaximumContext(model, configuration);
  const unsupportedText = (reason: SizingScenarioUnsupportedReason) =>
    sizingUnsupportedText(reason, {
      engine: engineKinds.map(engineKindLabel).join(", "),
      maximumContextTokens: maximumContext,
    });
  const unsupportedReason = sizing?.unsupportedReason(model.modelId, profile.profileId);
  const fit = sizing?.fit(model.modelId, profile.profileId);
  // The classes the location's targets select; without any, every supported class applies.
  const locationClasses = sizing?.classIds(model.modelId, profile.profileId) ?? [];
  const totalContextAnswers = sizing?.totalContextAnswers(model.modelId, profile.profileId);
  const atLocation = <T extends { hardwareClassId: string }>(entries: readonly T[]) =>
    locationClasses.length
      ? entries.filter(({ hardwareClassId }) => locationClasses.includes(hardwareClassId))
      : [...entries];

  return {
    acceleratorRequirements,
    configurationId: configuration?.configurationId ?? "",
    engineReleaseId: release?.engineReleaseId,
    contextSliderEnds: profileContextSliderEnds(model, profile, release, {
      derivedTotal: totalContextAnswers?.derived,
      totalBound: totalContextAnswers?.bound,
    }),
    derivedTotalContext: totalContextAnswers?.derived,
    deprecated: model.deprecated,
    description: profile.description || undefined,
    displayName: profile.displayName || profile.profileId,
    engineKinds,
    fit: fit && {
      basis: sizing!.basis,
      fit: fit.fit,
      location: sizing!.location,
      reason:
        fit.unsupportedReason === undefined ? undefined : unsupportedText(fit.unsupportedReason),
    },
    hardwareClassEstimates,
    imageInput: configuration ? supportsImageInput(model, configuration) : false,
    maximumContext,
    memory:
      unsupportedReason === undefined
        ? profileMemory(
            atLocation(hardwareClassEstimates),
            atLocation(acceleratorRequirements),
            acceleratorRequirements.length === 0,
            variants,
          )
        : undefined,
    modelId: model.modelId,
    platforms: uniquePlatforms(
      releases.flatMap(({ release, variant }) =>
        release.artifacts
          .flatMap((candidate) => candidate.selectors)
          .filter((selector) => runsOnAClass(selector, variantClassSelectors(variant)))
          .flatMap((selector) => selector.platform ?? [])
          .map((platform) => ({
            architecture: platform.architecture,
            operatingSystem: platform.operatingSystem,
          })),
      ),
    ),
    profileId: profile.profileId,
    quantization: artifact?.weightQuantization || undefined,
    referenceScore: model.intelligence?.overall,
    scenarioUnsupported:
      unsupportedReason === undefined ? undefined : unsupportedText(unsupportedReason),
    scenarioUnsupportedClasses: (
      sizing?.unsupportedClassIds(model.modelId, profile.profileId) ?? []
    ).map((hardwareClassId) => ({
      displayName: classDisplayName(hardwareClassId),
      hardwareClassId,
    })),
    sizing: profileSizing(
      sizing?.sizingStatuses(model.modelId, profile.profileId),
      locationClasses,
      classDisplayName,
    ),
    speculativeOptions: configurationSpeculativeOptions(model, configuration, profile),
    totalContext: sizing?.totalContext(model.modelId, profile.profileId),
  };
}

// The levels of the classes at the location, or of every class without one, weakest among them.
function profileSizing(
  statuses: ReadonlyMap<string, SizingLevelKey> | undefined,
  locationClasses: readonly string[],
  displayName: (hardwareClassId: string) => string,
): ProfileSizing | undefined {
  const classes = [...(statuses ?? [])]
    .filter(
      ([hardwareClassId]) => !locationClasses.length || locationClasses.includes(hardwareClassId),
    )
    .map(([hardwareClassId, level]) => ({
      displayName: displayName(hardwareClassId),
      hardwareClassId,
      level,
    }));
  const level = weakestSizing(classes.map((entry) => entry.level));
  return level && { classes, level };
}

function formatTokens(count: number): string {
  return `${count} ${count === 1 ? "token" : "tokens"}`;
}

function enabled(values: ModelOptionValues | undefined): boolean | undefined {
  const value = values?.values.find(
    (candidate) => candidate.parameterId === speculativeEnabledId,
  )?.value;
  return value?.case === "boolean" ? value.value : undefined;
}

function tokenCount(values: ModelOptionValues | undefined): bigint | undefined {
  const value = values?.values.find(
    (candidate) => candidate.parameterId === speculativeTokenCountId,
  )?.value;
  return value?.case === "unsignedInteger" ? value.value : undefined;
}

// Estimates span the given classes; without any, their largest declared minimum stands in, and a
// profile without accelerators reads its largest system memory across its variants.
function profileMemory(
  estimates: readonly HardwareClassEstimate[],
  requirements: readonly ProfileAcceleratorRequirement[],
  cpuOnly: boolean,
  variants: readonly ModelEngineConfiguration[],
): ProfileMemory | undefined {
  const systemMemory = Math.max(
    0,
    ...variants
      .flatMap((variant) => variant.hardwareSupport)
      .map((support) => Number(support.hardwareRequirements?.minimumSystemMemoryBytes ?? 0n)),
  );
  if (cpuOnly && systemMemory > 0) {
    return { kind: "system-ram", max: systemMemory, min: systemMemory };
  }

  const estimated = valueRange(
    estimates.flatMap(({ acceleratorMemoryBytes }) =>
      acceleratorMemoryBytes > 0n ? [Number(acceleratorMemoryBytes)] : [],
    ),
  );
  if (estimated) return { ...estimated, kind: "estimate" };

  const minimum = Math.max(
    0,
    ...requirements.map((requirement) => requirement.minimumMemoryBytesPerDevice),
  );
  return minimum > 0 ? { kind: "minimum", max: minimum, min: minimum } : undefined;
}

// A configuration takes images when it declares the image modality or implements a vision option.
function supportsImageInput(model: Model, configuration: ModelEngineConfiguration): boolean {
  return (
    configuration.inputCapabilities?.supportedModalities.includes(ModelInputModality.IMAGE) ||
    configuration.options.some(
      (option) =>
        model.options.find((candidate) => candidate.optionId === option.optionId)?.kind.case ===
        "vision",
    )
  );
}

function engineKindKeys(kind: EngineKind | undefined): string[] {
  const key = kind === undefined ? undefined : engineKindKey(kind);
  return key ? [key] : [];
}

function unique<T>(values: readonly T[]): T[] {
  return [...new Set(values)];
}

// Keeps the first value of each key.
function uniqueBy<T>(values: readonly T[], key: (value: T) => string): T[] {
  const seen = new Set<string>();
  return values.filter((value) => {
    const valueKey = key(value);
    if (seen.has(valueKey)) return false;
    seen.add(valueKey);
    return true;
  });
}

/**
 * Whether an artifact selector and one of the class selectors can describe the same target: a
 * shared accelerator, and the same platform and memory architecture where both name one. Without
 * class selectors, any artifact can.
 */
function runsOnAClass(artifact: Selector, classes: readonly Selector[]): boolean {
  return (
    !classes.length ||
    classes.some(
      (hardwareClass) =>
        hardwareClass.accelerators.some((vendor) => artifact.accelerators.includes(vendor)) &&
        (!hardwareClass.platform ||
          !artifact.platform ||
          (hardwareClass.platform.operatingSystem === artifact.platform.operatingSystem &&
            hardwareClass.platform.architecture === artifact.platform.architecture)) &&
        (!hardwareClass.memoryArchitecture ||
          !artifact.memoryArchitecture ||
          hardwareClass.memoryArchitecture === artifact.memoryArchitecture),
    )
  );
}

function uniquePlatforms(platforms: readonly ProfilePlatform[]): ProfilePlatform[] {
  const seen = new Set<string>();
  return platforms.filter((platform) => {
    const key = `${platform.operatingSystem}/${platform.architecture}`;
    if (seen.has(key)) return false;
    seen.add(key);
    return true;
  });
}
