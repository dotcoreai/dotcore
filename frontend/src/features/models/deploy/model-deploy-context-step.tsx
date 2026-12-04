import type { RefObject } from "react";

import { LinkToggle } from "@/components/ui/link-toggle";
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
import type { MemoryParameterSizes } from "@/features/models/runtime/memory-parameter-sizes";
import { SizeField } from "@/features/models/runtime/size-field";
import type { SizeRange } from "@/features/models/runtime/size-input";
import type { Model, ModelEngineConfiguration } from "@/gen/dotcore/catalog/v1/model_pb";
import type { ParameterDefinition, ParameterGroup } from "@/gen/dotcore/catalog/v1/parameter_pb";
import type { FieldErrors } from "@/lib/form-validation";
import { parseSafeInteger } from "@/lib/safe-integer";

import type { ContextFieldView } from "./use-model-deploy-context";

interface ModelDeployContextStepProps {
  /** The configuration the selected profile launches with on the chosen target. */
  configuration?: ModelEngineConfiguration;
  /** What capacity answers on each context field: its bound, error and message. */
  contextFields: { perRequest: ContextFieldView; total: ContextFieldView };
  /** The total context capacity derives from the dialog's values. */
  derivedTotalContext?: number;
  disabled: boolean;
  engineParameterRefs: RefObject<Map<string, HTMLElement | null>>;
  /** The context parameters the profile exposes. */
  exposedParameters: readonly ParameterDefinition[];
  fieldErrors: FieldErrors;
  /** The context per request the backend fills while the input is empty, from the latest estimate. */
  filledContextPerRequest?: number;
  inputs: ReadonlyMap<string, string>;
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
 * The Context step of the model deploy dialog: the total context the requests share, which follows
 * the other two until set, the requests served at once, and the context one request may use, then
 * the profile's other basic engine parameters. Each field shows only when the selected profile
 * exposes its engine parameter, and draws the bound and messages capacity answers for it.
 */
export function ModelDeployContextStep({
  configuration,
  contextFields,
  derivedTotalContext,
  disabled,
  engineParameterRefs,
  exposedParameters,
  fieldErrors,
  filledContextPerRequest,
  inputs,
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
  // The operator's own total context caps the context per request; a following total never does,
  // since it starts from that value times the parallel requests.
  const ownTotal =
    totalContext && !totalFollows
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
      equals?: { label: string; value: number };
      following?: boolean;
      linked?: boolean;
    } = {},
  ) => (
    <SizeField
      // A range cut at the total offers the total as the pill, not as a second chip.
      bounded={view.end !== undefined && !(end !== undefined && view.end > end)}
      disabled={disabled}
      emptyValue={field.emptyValue}
      equals={field.equals}
      error={view.error}
      following={field.following}
      help={parameter.description}
      input={inputs.get(parameter.parameterId) ?? ""}
      inputRefs={engineParameterRefs}
      labelAddons={
        field.linked ? (
          <LinkToggle
            disabled={disabled}
            following={totalFollows}
            onCustomize={onCustomizeTotal}
            onFollow={onFollowTotal}
            source="the other context fields"
          />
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
      {totalContext || contextPerRequest ? null : (
        <p className="text-xs text-muted-foreground">This profile sets its context itself.</p>
      )}
      {totalContext
        ? contextField(totalContext, ends?.total, contextFields.total, {
            following: totalFollows,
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

/** The values a context field's slider spans: from its own minimum up to its derived end. */
function fieldRange(
  parameter: ParameterDefinition,
  end: number | undefined,
): SizeRange | undefined {
  if (end === undefined || parameter.parameterType.case !== "unsignedInteger") return undefined;

  return { maximum: end, minimum: Number(parameter.parameterType.value.minimum) };
}
