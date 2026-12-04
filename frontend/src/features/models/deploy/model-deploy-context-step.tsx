import type { RefObject } from "react";

import { Field } from "@/components/ui/field";
import { LinkToggle } from "@/components/ui/link-toggle";
import { SegmentedControl } from "@/components/ui/segmented-control";
import {
  DeploymentForm,
  DeploymentStepHeading,
} from "@/features/deployments/deployment-form-layout";
import { answeredContextSliderEnds } from "@/features/models/runtime/context-slider-ends";
import {
  maximumContext,
  runtimeParameterGroups,
} from "@/features/models/runtime/engine-parameter-values";
import { EngineParametersForm } from "@/features/models/runtime/engine-parameters";
import {
  engineDecidesText,
  type MemoryModeKind,
  memoryModeLabels,
  type MemoryModeOffers,
  offersMemoryMode,
} from "@/features/models/runtime/memory-mode";
import type { MemoryParameterSizes } from "@/features/models/runtime/memory-parameter-sizes";
import { SizeField } from "@/features/models/runtime/size-field";
import type { SizeRange } from "@/features/models/runtime/size-input";
import type { Model, ModelEngineConfiguration } from "@/gen/dotcore/catalog/v1/model_pb";
import type { ParameterDefinition, ParameterGroup } from "@/gen/dotcore/catalog/v1/parameter_pb";
import { MemoryModeUnavailableReason } from "@/gen/dotcore/model/v1/service_pb";
import type { FieldMessage } from "@/lib/field-message";
import type { FieldErrors } from "@/lib/form-validation";
import { parseSafeInteger } from "@/lib/safe-integer";
import { cn } from "@/lib/utils";

import type { ContextFieldView } from "./use-model-deploy-context";

interface ModelDeployContextStepProps {
  /** The configuration the selected profile launches with on the chosen target. */
  configuration?: ModelEngineConfiguration;
  /** What capacity answers on each context field: its bound, error and message. */
  contextFields: { perRequest: ContextFieldView; total: ContextFieldView };
  /** The total context capacity derives from the dialog's values. */
  derivedTotalContext?: number;
  disabled: boolean;
  /** The parameters the launch's memory mode leaves to the engine. */
  engineDecided: ReadonlySet<string>;
  engineParameterRefs: RefObject<Map<string, HTMLElement | null>>;
  /** The context parameters the profile exposes. */
  exposedParameters: readonly ParameterDefinition[];
  fieldErrors: FieldErrors;
  /** The context per request the backend fills while the input is empty, from the latest estimate. */
  filledContextPerRequest?: number;
  inputs: ReadonlyMap<string, string>;
  /** The launch's memory mode, the modes the latest estimate offers, and the operator's choice. */
  memoryMode: MemoryModeChoice;
  /** The latest estimate's memory parameter sizes, for the memory parameters' sliders. */
  memoryParameterSizes?: MemoryParameterSizes;
  model: Model;
  /** Makes the shown total context the operator's own. */
  onCustomizeTotal: () => void;
  /** Makes the total context follow the context per request and parallel requests again. */
  onFollowTotal: () => void;
  onParameterBlur: (parameter: ParameterDefinition) => void;
  /** Receives each change, and whether it is settled, as a slider or preset is, or typed. */
  onParameterChange: (parameter: ParameterDefinition, input: string, settled?: boolean) => void;
  /** The basic engine parameters outside the context, which follow the context fields. */
  parameters: {
    /** The engine's parameter groups the configuration keeps. */
    groups: readonly ParameterGroup[];
    onBlur: (parameter: ParameterDefinition) => void;
    onChange: (parameter: ParameterDefinition, input: string) => void;
    shown: readonly ParameterDefinition[];
  };
  /** Whether the total context follows the context per request and parallel requests. */
  totalFollows: boolean;
}

/**
 * The Context step of the model deploy dialog: the memory mode, then the total context the requests
 * share, which follows the other two until set, the requests served at once, and the context one
 * request may use, then the profile's other basic engine parameters. Each context field shows only
 * when the selected profile exposes its engine parameter, and draws the bound and messages capacity
 * answers for it. In full GPU the engine decides the total context and the parameters the server
 * names, so their fields hold none, and an empty context per request leaves that to the engine too.
 */
export function ModelDeployContextStep({
  configuration,
  contextFields,
  derivedTotalContext,
  disabled,
  engineDecided,
  engineParameterRefs,
  exposedParameters,
  fieldErrors,
  filledContextPerRequest,
  inputs,
  memoryMode,
  memoryParameterSizes,
  model,
  onCustomizeTotal,
  onFollowTotal,
  onParameterBlur,
  onParameterChange,
  parameters,
  totalFollows,
}: ModelDeployContextStepProps) {
  const { contextPerRequest, parallelRequests, totalContext } =
    runtimeParameterGroups(exposedParameters).context;
  const ends = answeredContextSliderEnds({
    contextPerRequest,
    derivedTotal: derivedTotalContext,
    maximumContext: maximumContext(model, configuration),
    perRequestBound: contextFields.perRequest.end,
    total: totalContext
      ? parseSafeInteger(inputs.get(totalContext.parameterId)?.trim() ?? "")
      : undefined,
    totalBound: contextFields.total.end,
    totalContext,
  });
  // Total context and context per request follow each other, so their sliders share one scale.
  const sliderRange = ends && {
    maximum: Math.max(ends.perRequest, ends.total),
    minimum: ends.minimum,
  };
  const fullGpu = memoryMode.mode === "fullGpu";
  // The operator's own total context caps the context per request; a following total never does,
  // since it starts from that value times the parallel requests, and neither does the engine's in
  // full GPU.
  const ownTotal =
    totalContext && !totalFollows && !fullGpu
      ? parseSafeInteger(inputs.get(totalContext.parameterId)?.trim() ?? "")
      : undefined;
  const perRequestMinimum =
    contextPerRequest?.parameterType.case === "unsignedInteger"
      ? Number(contextPerRequest.parameterType.value.minimum)
      : 0;
  const perRequestEnd =
    ends && ownTotal !== undefined && ownTotal < ends.perRequest
      ? Math.max(perRequestMinimum, ownTotal)
      : ends?.perRequest;
  const contextField = (
    parameter: ParameterDefinition,
    end: number | undefined,
    view: ContextFieldView,
    field: {
      emptyValue?: number;
      engineDecides?: boolean;
      equals?: { label: string; value: number };
      following?: boolean;
      linked?: boolean;
    } = {},
  ) => (
    <SizeField
      // A range cut at the total offers the total as the pill, not as a second chip.
      bounded={view.end !== undefined && !(end !== undefined && view.end > end)}
      disabled={disabled || (field.engineDecides ?? false)}
      emptyText={fullGpu ? engineDecidesText : undefined}
      emptyValue={field.emptyValue}
      equals={field.equals}
      error={view.error}
      following={field.following}
      help={parameter.description}
      input={inputs.get(parameter.parameterId) ?? ""}
      inputRefs={engineParameterRefs}
      labelAddons={
        field.linked ? (
          // Where the engine decides, nothing follows, but the toggle keeps its room so the label
          // row keeps its height.
          <span
            aria-hidden={field.engineDecides || undefined}
            className={cn("inline-flex", field.engineDecides && "invisible")}
          >
            <LinkToggle
              disabled={disabled || (field.engineDecides ?? false)}
              following={totalFollows}
              onCustomize={onCustomizeTotal}
              onFollow={onFollowTotal}
              source="the other context fields"
            />
          </span>
        ) : undefined
      }
      message={view.message}
      onBlur={onParameterBlur}
      onChange={onParameterChange}
      parameter={parameter}
      range={fieldRange(parameter, end)}
      sliderRange={sliderRange}
      summary={parameter.summary}
      tone={view.tone}
    />
  );

  return (
    <DeploymentForm className="gap-5">
      <DeploymentStepHeading>Context</DeploymentStepHeading>
      <MemoryModeField disabled={disabled} {...memoryMode} />
      {totalContext || contextPerRequest ? null : (
        <p className="text-xs text-muted-foreground">This profile sets its context itself.</p>
      )}
      {totalContext
        ? contextField(totalContext, ends?.total, contextFields.total, {
            engineDecides: fullGpu,
            following: totalFollows && !fullGpu,
            linked: true,
          })
        : null}
      {parallelRequests ? (
        <EngineParametersForm
          errors={fieldErrors}
          groups={[]}
          inputRefs={engineParameterRefs}
          inputs={inputs}
          onBlur={onParameterBlur}
          onChange={onParameterChange}
          parameters={[parallelRequests]}
        />
      ) : null}
      {contextPerRequest
        ? contextField(contextPerRequest, perRequestEnd, contextFields.perRequest, {
            emptyValue: filledContextPerRequest,
            equals:
              ownTotal !== undefined &&
              ends &&
              ownTotal >= perRequestMinimum &&
              ownTotal <= ends.perRequest
                ? { label: "Max", value: ownTotal }
                : undefined,
          })
        : null}
      {parameters.shown.length ? (
        <EngineParametersForm
          engineDecides={engineDecided}
          errors={fieldErrors}
          groups={parameters.groups}
          inputRefs={engineParameterRefs}
          inputs={inputs}
          memoryParameterSizes={memoryParameterSizes}
          onBlur={parameters.onBlur}
          onChange={parameters.onChange}
          parameters={parameters.shown}
        />
      ) : null}
    </DeploymentForm>
  );
}

/** The launch's memory mode as the Context step offers it. */
export interface MemoryModeChoice {
  /** The launch's mode; undefined until an estimate names one. */
  mode?: MemoryModeKind;
  /** The modes the latest estimate offers for the profile on the target. */
  offers?: MemoryModeOffers;
  onChange: (mode: MemoryModeKind) => void;
}

/**
 * The memory mode choice: by context or full GPU, each pickable where the estimate offers it, with
 * the reason in the label row when one isn't. It waits, disabled, for the first estimate.
 */
function MemoryModeField({
  disabled,
  mode,
  offers,
  onChange,
}: MemoryModeChoice & { disabled: boolean }) {
  return (
    <Field
      controlId="model-deploy-memory-mode"
      help="By context, you set the context and the engine gets exact settings. In full GPU, the engine sizes itself to the memory free on the machine, which the deployment claims while it runs."
      label="Memory mode"
      summary="How the engine's memory is decided."
      message={offers && unavailableModesMessage(offers)}
    >
      {(control) => (
        <SegmentedControl
          aria-describedby={control["aria-describedby"]}
          aria-label="Memory mode"
          className="justify-self-start"
          disabled={disabled || !offers}
          id={control.id}
          onValueChange={onChange}
          options={memoryModeKinds.map((kind) => ({
            disabled: offers !== undefined && !offersMemoryMode(offers, kind),
            label: memoryModeLabels[kind],
            value: kind,
          }))}
          value={mode}
        />
      )}
    </Field>
  );
}

const memoryModeKinds: readonly MemoryModeKind[] = ["byContext", "fullGpu"];

/**
 * Why the modes the estimate doesn't offer can't be picked, as the server answers it; undefined
 * when both are offered.
 */
function unavailableModesMessage(offers: MemoryModeOffers): FieldMessage | undefined {
  const reasons = memoryModeKinds.flatMap((kind) => {
    const reason = offers.unavailable?.[kind];
    const words = !offersMemoryMode(offers, kind) && reason !== undefined && reasonWords(reason);
    return words ? [words] : [];
  });
  if (reasons.length > 1)
    return {
      tag: "No mode available",
      text: reasons.map(({ text }) => text).join(" "),
      tone: "warning",
    };

  return reasons[0] && { ...reasons[0], tone: "note" };
}

/** A reason the server gives for a mode it doesn't offer, as the field's tag and sentence. */
function reasonWords(
  reason: MemoryModeUnavailableReason,
): { tag: string; text: string } | undefined {
  switch (reason) {
    case MemoryModeUnavailableReason.NEEDS_SIZING:
      return {
        tag: "Needs sizing",
        text: "By context needs sizing this profile doesn't have on this machine.",
      };
    case MemoryModeUnavailableReason.NO_FREE_MEMORY:
      return {
        tag: "No free memory",
        text: "Full GPU needs free memory to claim, and this machine has none free.",
      };
    case MemoryModeUnavailableReason.FREE_MEMORY_UNKNOWN:
      return {
        tag: "Free memory unknown",
        text: "Full GPU claims the memory free on this machine, which is unknown.",
      };
    case MemoryModeUnavailableReason.UNSPECIFIED:
      return undefined;
  }
}

/** The values a context field's slider spans: from its own minimum up to its derived end. */
function fieldRange(
  parameter: ParameterDefinition,
  end: number | undefined,
): SizeRange | undefined {
  if (end === undefined || parameter.parameterType.case !== "unsignedInteger") return undefined;

  return { maximum: end, minimum: Number(parameter.parameterType.value.minimum) };
}
