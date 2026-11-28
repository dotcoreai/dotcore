import type { ReactNode, RefObject } from "react";

import { Detail } from "@/components/ui/detail-list";
import type { FieldMessage } from "@/components/ui/field-message-model";
import { Notice } from "@/components/ui/notice";
import { executionTargetName } from "@/domain/execution-target";
import { DeploymentSummaryStep } from "@/features/deployments/deployment-summary-step";
import {
  CONTEXT_PER_REQUEST_PARAMETER_ID,
  PARALLEL_REQUESTS_PARAMETER_ID,
  TOTAL_CONTEXT_PARAMETER_ID,
} from "@/features/models/runtime/engine-parameter-values";
import type { ChangedEngineParameter } from "@/features/models/runtime/local-deployment-configuration";
import type { ParameterDefinition } from "@/gen/dotcore/catalog/v1/parameter_pb";
import type { ConfiguredExecutionTarget } from "@/gen/dotcore/site/v1/service_pb";
import { formatCompactCount } from "@/lib/format";

/**
 * The deploy dialog's Review & deploy step: a launch rejection no field fixes, notices about the
 * site, every warning that stands for the launch, the deployment name and route, and a summary of the target, profile, weights, context, the basic
 * capabilities, each changed parameter and the other customized advanced settings.
 */
export function ModelDeploySummaryStep({
  capabilities,
  changedParameters,
  customizations,
  disabled,
  exposureFields,
  filledContextPerRequest,
  inputs,
  launchValuesLoadingVisible,
  name,
  nameError,
  nameRef,
  onNameBlur,
  onNameChange,
  profileName,
  rejection,
  siteNotice,
  target,
  warnings,
  weights,
}: ModelDeploySummaryStepProps) {
  return (
    <DeploymentSummaryStep
      disabled={disabled}
      name={name}
      nameError={nameError}
      nameInputId="model-deployment-name"
      nameRef={nameRef}
      notices={
        <>
          {siteNotice}
          {launchValuesLoadingVisible ? (
            <p className="text-xs text-muted-foreground" role="status">
              Loading launch values…
            </p>
          ) : null}
          {rejection ? (
            <Notice icon role="alert" tone="destructive">
              {rejection.text}
            </Notice>
          ) : null}
          {warnings.map((warning) => (
            <Notice icon key={warning.text} role="note" tone="warning">
              {warning.text}
            </Notice>
          ))}
        </>
      }
      onNameBlur={onNameBlur}
      onNameChange={onNameChange}
      nameFields={exposureFields}
      stepName="Review & deploy"
    >
      <Detail label="Runs on" value={target ? executionTargetName(target) : "None"} />
      <Detail label="Profile" value={profileName} />
      {weights ? <Detail label="Weights" value={weights} /> : null}
      <Detail label="Context" value={contextSummary(inputs, filledContextPerRequest)} />
      {capabilities.map(({ label, value }) => (
        <Detail key={label} label={label} value={value} />
      ))}
      {changedParameters.map(({ parameter, value }) => (
        <Detail
          key={parameter.parameterId}
          label={parameter.displayName}
          value={typedText(parameter, inputs) ? value : capitalized(value)}
        />
      ))}
      {customizations.length ? (
        <Detail label="Advanced" value={`Customized: ${customizations.join(" · ")}`} />
      ) : null}
    </DeploymentSummaryStep>
  );
}

export interface ModelDeploySummaryStepProps {
  /** The basic model options and their values, such as vision on or off. */
  capabilities: readonly { label: string; value: string }[];
  /** The engine parameters outside the context whose values differ from the defaults. */
  changedParameters: readonly ChangedEngineParameter[];
  /** The other advanced settings that differ from the defaults, in a few words each. */
  customizations: readonly string[];
  disabled: boolean;
  /** The route fields shown under the name. */
  exposureFields: ReactNode;
  /** The context per request resolution fills in when the launch leaves it empty. */
  filledContextPerRequest?: number;
  /** The launch's engine parameter inputs. */
  inputs: ReadonlyMap<string, string>;
  launchValuesLoadingVisible: boolean;
  name: string;
  nameError?: string;
  nameRef: RefObject<HTMLInputElement | null>;
  onNameBlur: () => void;
  onNameChange: (name: string) => void;
  profileName: string;
  /** Why a launch would reject the values, when no field fixes it. */
  rejection?: FieldMessage;
  /** A notice about the site's execution targets, when none can deploy. */
  siteNotice?: ReactNode;
  target?: ConfiguredExecutionTarget;
  /** Every warning that stands for the launch, from its fields and its memory. */
  warnings: readonly FieldMessage[];
  /** The profile's weights, such as their quantization. */
  weights?: string;
}

/**
 * The launch's context in a few words, such as "32k per request · 4 parallel · 128k total". An
 * empty context per request reads as the value resolution fills in.
 */
function contextSummary(
  inputs: ReadonlyMap<string, string>,
  filledPerRequest: number | undefined,
): string {
  const tokens = (input: string) =>
    /^\d+$/.test(input) ? formatCompactCount(Number(input)) : input;
  const total = inputs.get(TOTAL_CONTEXT_PARAMETER_ID) ?? "";
  const perRequest =
    inputs.get(CONTEXT_PER_REQUEST_PARAMETER_ID) ||
    (filledPerRequest === undefined ? "" : String(filledPerRequest));
  const parallel = inputs.get(PARALLEL_REQUESTS_PARAMETER_ID) ?? "";
  return [
    perRequest && `${tokens(perRequest)} per request`,
    parallel && `${parallel} parallel`,
    total && `${tokens(total)} total`,
  ]
    .filter(Boolean)
    .join(" · ");
}

// A string parameter's typed input is shown as typed, never capitalized like a value label.
function typedText(parameter: ParameterDefinition, inputs: ReadonlyMap<string, string>): boolean {
  const kind = parameter.parameterType.case;
  return (
    (kind === "stringEnum" || kind === "text" || kind === "secret") &&
    Boolean(inputs.get(parameter.parameterId))
  );
}

function capitalized(text: string): string {
  return `${text.charAt(0).toUpperCase()}${text.slice(1)}`;
}
