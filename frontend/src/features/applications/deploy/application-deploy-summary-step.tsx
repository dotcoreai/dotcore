import type { RefObject } from "react";

import { Detail } from "@/components/ui/detail-list";
import { StatusBadge, StatusText } from "@/components/ui/status-badge";
import { parameterDisplayValue, type ParameterViewValue } from "@/domain/parameter-view";
import { projectRouteHealth } from "@/domain/route-projection";
import { DeploymentSummaryStep } from "@/features/deployments/deployment-summary-step";
import type { StoragePlacement } from "@/gen/dotcore/catalog/v1/storage_pb";
import type { InferenceRouteView } from "@/gen/dotcore/inference/v1/routes_pb";
import type { ConfiguredExecutionTarget } from "@/gen/dotcore/site/v1/service_pb";
import type { FieldMessage } from "@/lib/field-message";

import { formatGpuDevices } from "../application-gpu-devices";
import type { ApplicationParameterField } from "../application-parameters";
import {
  type StorageChoiceField,
  storageChoiceKey,
  storagePlacementLabel,
} from "../application-storage";

interface ApplicationDeploySummaryStepProps {
  /** The parameters the operator changed from their catalog defaults, with their values. */
  changedParameters: readonly { field: ApplicationParameterField; value: ParameterViewValue }[];
  /** The storage bindings the operator moved off their catalog default. */
  changedStorage: readonly { field: StorageChoiceField; placement: StoragePlacement }[];
  disabled: boolean;
  loginWarning?: string;
  name: string;
  nameError?: FieldMessage;
  nameRef: RefObject<HTMLInputElement | null>;
  onNameBlur: () => void;
  onNameChange: (name: string) => void;
  /** The route link, for an application that takes a route. */
  route?: {
    selected?: InferenceRouteView;
    selectedId: string;
  };
  target?: ConfiguredExecutionTarget;
  /** The chosen machine's name, or what stands in for it. */
  targetLabel: string;
}

/**
 * The Deploy step of the application deploy dialog: the deployment name, and a summary of the
 * route link, the machine and every setting changed from its default.
 */
export function ApplicationDeploySummaryStep({
  changedParameters,
  changedStorage,
  disabled,
  loginWarning,
  name,
  nameError,
  nameRef,
  onNameBlur,
  onNameChange,
  route,
  target,
  targetLabel,
}: ApplicationDeploySummaryStepProps) {
  return (
    <DeploymentSummaryStep
      disabled={disabled}
      name={name}
      nameError={nameError}
      nameInputId="application-deployment-name"
      nameRef={nameRef}
      onNameBlur={onNameBlur}
      onNameChange={onNameChange}
    >
      {route ? (
        <Detail
          label="Inference route"
          value={
            route.selected?.route ? (
              <span className="inline-flex flex-wrap items-center justify-end gap-2">
                {route.selected.route.name}
                <StatusBadge status={projectRouteHealth(route.selected).status} />
              </span>
            ) : route.selectedId ? (
              "Removed route"
            ) : (
              "None"
            )
          }
        />
      ) : null}
      <Detail label="Machine" value={targetLabel} />
      {loginWarning ? (
        <Detail
          label="App login"
          value={<StatusText status={{ label: loginWarning, tone: "warning" }} />}
        />
      ) : null}
      {target ? (
        <Detail label="GPU devices" value={formatGpuDevices(target.acceleratorDeviceIds)} />
      ) : null}
      {changedParameters.map(({ field, value }) => (
        <Detail
          key={field.view.id}
          label={field.view.label}
          value={parameterDisplayValue(field.view, value)}
        />
      ))}
      {changedStorage.map(({ field, placement }) => (
        <Detail
          key={storageChoiceKey(field)}
          label={field.displayName}
          value={storagePlacementLabel(placement)}
        />
      ))}
    </DeploymentSummaryStep>
  );
}
