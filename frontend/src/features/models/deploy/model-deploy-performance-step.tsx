import type { ReactNode, RefObject } from "react";

import {
  DeploymentForm,
  DeploymentStepHeading,
} from "@/features/deployments/deployment-form-layout";
import { EngineParametersForm } from "@/features/models/runtime/engine-parameters";
import type { MemoryParameterSizes } from "@/features/models/runtime/memory-parameter-sizes";
import type { ParameterDefinition, ParameterGroup } from "@/gen/dotcore/catalog/v1/parameter_pb";
import type { FieldErrors } from "@/lib/form-validation";

interface ModelDeployPerformanceStepProps {
  /** The parameters the launch's memory mode leaves to the engine. */
  engineDecided: ReadonlySet<string>;
  engineParameterRefs: RefObject<Map<string, HTMLElement | null>>;
  /** The advanced engine parameters outside the context. */
  exposedParameters: readonly ParameterDefinition[];
  fieldErrors: FieldErrors;
  inputs: ReadonlyMap<string, string>;
  /** The latest estimate's memory parameter sizes, for the memory parameters' sliders. */
  memoryParameterSizes?: MemoryParameterSizes;
  onParameterBlur: (parameter: ParameterDefinition) => void;
  onParameterChange: (parameter: ParameterDefinition, input: string) => void;
  /** The advanced model option fields, after the parameters. */
  options: ReactNode;
  /** The engine's parameter groups the configuration keeps. */
  parameterGroups: readonly ParameterGroup[];
}

/**
 * The Performance & memory step of the model deploy dialog, shown in advanced mode: the profile's
 * advanced engine parameters laid out by the engine's parameter groups, then the advanced model
 * options. A parameter the engine decides shows so, with no value.
 */
export function ModelDeployPerformanceStep({
  engineDecided,
  engineParameterRefs,
  exposedParameters,
  fieldErrors,
  inputs,
  memoryParameterSizes,
  onParameterBlur,
  onParameterChange,
  options,
  parameterGroups,
}: ModelDeployPerformanceStepProps) {
  return (
    <DeploymentForm className="gap-4">
      <DeploymentStepHeading>Performance &amp; memory</DeploymentStepHeading>
      {exposedParameters.length ? (
        <EngineParametersForm
          engineDecides={engineDecided}
          errors={fieldErrors}
          groups={parameterGroups}
          inputRefs={engineParameterRefs}
          inputs={inputs}
          memoryParameterSizes={memoryParameterSizes}
          onBlur={onParameterBlur}
          onChange={onParameterChange}
          parameters={exposedParameters}
        />
      ) : null}
      {options}
    </DeploymentForm>
  );
}
