import type { ReactNode, RefObject } from "react";

import { Detail } from "@/components/ui/detail-list";
import { FieldMessageTag } from "@/components/ui/field-message";
import { Status } from "@/components/ui/status";
import { executionTargetName } from "@/domain/execution-target";
import { DeploymentSummaryStep } from "@/features/deployments/deployment-summary-step";
import {
  CONTEXT_PER_REQUEST_PARAMETER_ID,
  PARALLEL_REQUESTS_PARAMETER_ID,
  TOTAL_CONTEXT_PARAMETER_ID,
} from "@/features/models/runtime/engine-parameter-values";
import type { ChangedEngineParameter } from "@/features/models/runtime/local-deployment-configuration";
import { type MemoryModeKind, memoryModeLabels } from "@/features/models/runtime/memory-mode";
import type { ParameterDefinition } from "@/gen/dotcore/catalog/v1/parameter_pb";
import type { ConfiguredExecutionTarget } from "@/gen/dotcore/site/v1/service_pb";
import type { FieldMessage } from "@/lib/field-message";
import { formatCompactCount } from "@/lib/format";

/**
 * The deploy dialog's Review & deploy step: the deployment name and route, and a summary of the
 * machine, profile, weights, a picked engine release, memory mode, context, the basic capabilities, each changed parameter, the other
 * customized advanced settings and every warning that stands for the launch.
 */
export function ModelDeploySummaryStep({
  capabilities,
  changedParameters,
  customizations,
  disabled,
  engineRelease,
  exposureFields,
  filledContextPerRequest,
  inputs,
  launchValuesLoadingVisible,
  memoryMode,
  name,
  nameError,
  nameRef,
  onNameBlur,
  onNameChange,
  profileName,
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
      onNameBlur={onNameBlur}
      onNameChange={onNameChange}
      nameFields={exposureFields}
      stepName="Review & deploy"
    >
      <Detail label="Machine" value={target ? executionTargetName(target) : "None"} />
      <Detail label="Profile" value={profileName} />
      {weights ? <Detail label="Weights" value={weights} /> : null}
      {engineRelease ? <Detail label="Engine release" value={engineRelease} /> : null}
      {memoryMode ? <Detail label="Memory mode" value={memoryModeLabels[memoryMode]} /> : null}
      <Detail
        label="Context"
        value={
          launchValuesLoadingVisible ? (
            <Status className="justify-end text-xs font-normal">Loading launch values…</Status>
          ) : (
            contextSummary(inputs, filledContextPerRequest)
          )
        }
      />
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
      {warnings.length ? (
        <Detail
          label="Warnings"
          value={
            <span className="flex flex-wrap justify-end gap-x-3 gap-y-1 font-normal">
              {warnings.map((warning) => (
                <FieldMessageTag key={warning.text} message={warning} />
              ))}
            </span>
          }
        />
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
  /** The engine release the operator picked over the server's; absent for the server's. */
  engineRelease?: string;
  /** The route fields shown under the name. */
  exposureFields: ReactNode;
  /** The context per request resolution fills in when the launch leaves it empty. */
  filledContextPerRequest?: number;
  /** The launch's engine parameter inputs. */
  inputs: ReadonlyMap<string, string>;
  launchValuesLoadingVisible: boolean;
  /** The launch's memory mode; undefined while the server picks it. */
  memoryMode?: MemoryModeKind;
  name: string;
  nameError?: FieldMessage;
  nameRef: RefObject<HTMLInputElement | null>;
  onNameBlur: () => void;
  onNameChange: (name: string) => void;
  profileName: string;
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
