import type { RefObject } from "react";
import { useEffect, useMemo, useRef, useState } from "react";

import { inferenceRouteBindings } from "@/domain/application-projection";
import { validateDeploymentName } from "@/domain/deployment-name";
import {
  defaultExecutionTarget,
  executionTargetKey,
  executionTargetName,
  executionTargetPresentation,
} from "@/domain/execution-target";
import { parameterInputError } from "@/domain/parameter-view";
import { servesChat } from "@/domain/request-kinds";
import {
  checkDeployMachine,
  machineRequiredError,
  machineSiteError,
  machineUnavailableError,
  machineUncheckedMessage,
} from "@/features/deployments/deploy-machine";
import { deployWizardShellProps } from "@/features/deployments/deploy-wizard-shell-props";
import { DeploymentWizardShell } from "@/features/deployments/deployment-wizard-shell";
import {
  type ConfiguredExecutionTargetLoader,
  useConfiguredExecutionTargets,
} from "@/features/deployments/use-configured-execution-targets";
import { useDeployWizard } from "@/features/deployments/use-deploy-wizard";
import type {
  ApplicationStorageChoice,
  GetApplicationDeploymentDefaultsResponse,
} from "@/gen/dotcore/application/v1/service_pb";
import type { Application } from "@/gen/dotcore/catalog/v1/application_pb";
import type { ParameterValue } from "@/gen/dotcore/catalog/v1/parameter_pb";
import type { InferenceRouteView } from "@/gen/dotcore/inference/v1/routes_pb";
import {
  type ConfiguredExecutionTarget,
  ExecutionTargetWorkloadKind,
} from "@/gen/dotcore/site/v1/service_pb";
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import { fieldError, type FieldMessage } from "@/lib/field-message";
import { type FieldErrors, toFieldErrors, withFieldError } from "@/lib/form-validation";

import {
  type ApplicationParameterField,
  applicationParameterFields,
  applicationParameterGroups,
  changedParameterValues,
  defaultParameterInputs,
  enabledParameterFields,
  parameterOverrides,
} from "../application-parameters";
import {
  changedStorageChoices,
  defaultStorageInputs,
  storageChoiceFields,
  storageChoiceKey,
  storageChoiceOverrides,
} from "../application-storage";
import { ApplicationDeployAdvancedStep } from "./application-deploy-advanced-step";
import { ApplicationDeployRouteStep } from "./application-deploy-route-step";
import {
  ApplicationDeploySettingsStep,
  type ApplicationParametersFormProps,
} from "./application-deploy-settings-step";
import { ApplicationDeploySummaryStep } from "./application-deploy-summary-step";
import { ApplicationDeployTargetStep } from "./application-deploy-target-step";

/** Every step in flow order; the wizard shows those with fields, and Machine and Advanced per mode. */
const APPLICATION_DEPLOY_STEPS = [
  "Inference route",
  "Machine",
  "Settings",
  "Advanced",
  "Deploy",
] as const;

type ApplicationDeployStep = (typeof APPLICATION_DEPLOY_STEPS)[number];

/** The step bar's short names, which keep its labels on one line. */
const APPLICATION_DEPLOY_STEP_LABELS: Readonly<Partial<Record<ApplicationDeployStep, string>>> = {
  "Inference route": "Route",
};

export interface DeploymentCreationOptions {
  applicationDeploymentName?: string;
  inferenceRouteId?: string;
  expectedInferenceRouteGeneration: bigint;
  /** Parameter values the operator changed from their defaults. */
  parameterValues?: readonly ParameterValue[];
  /** Storage placements the operator moved off their catalog default. */
  storageChoices?: readonly ApplicationStorageChoice[];
}

export interface ApplicationDeployDialogProps {
  application: Application;
  deploymentDefaults?: GetApplicationDeploymentDefaultsResponse;
  error?: string;
  onOpenChange: (open: boolean) => void;
  onSubmit: (
    placement: { siteNodeId: string; executionTargetId: string },
    options: DeploymentCreationOptions,
  ) => void;
  open: boolean;
  pending: boolean;
  executionTargets: readonly ConfiguredExecutionTarget[];
  listConfiguredExecutionTargets?: ConfiguredExecutionTargetLoader;
  routes?: readonly InferenceRouteView[];
  canCreate?: boolean;
  executionTargetError?: string;
  executionTargetsCurrent?: boolean;
  openerRef?: RefObject<HTMLElement | null>;
  routeError?: string;
  routesCurrent?: boolean;
}

/**
 * Deploys a catalog application through the shared step shape: Inference route when the application
 * takes one, Machine, Settings with the basic parameters, Advanced with the advanced parameters and
 * storage choices, and Deploy. Basic mode deploys on the default machine unless several can take
 * the deployment; the Advanced checkbox adds Machine and Advanced without discarding entered
 * values. Deploy checks the chosen machine against fresh site state first.
 */
export function ApplicationDeployDialog({
  application,
  deploymentDefaults,
  error,
  onOpenChange,
  onSubmit,
  open,
  pending,
  executionTargets,
  listConfiguredExecutionTargets,
  routes = [],
  canCreate = true,
  executionTargetError,
  executionTargetsCurrent = true,
  openerRef,
  routeError,
  routesCurrent = true,
}: ApplicationDeployDialogProps) {
  const refreshedTargets = useConfiguredExecutionTargets(listConfiguredExecutionTargets, open, {
    initialCurrent: executionTargetsCurrent,
    initialExecutionTargets: executionTargets,
  });
  const effectiveExecutionTargets = listConfiguredExecutionTargets
    ? refreshedTargets.executionTargets
    : executionTargets;
  const effectiveExecutionTargetsCurrent = listConfiguredExecutionTargets
    ? refreshedTargets.current
    : executionTargetsCurrent;
  const effectiveExecutionTargetError = listConfiguredExecutionTargets
    ? (executionTargetError ?? refreshedTargets.error)
    : executionTargetError;
  const routeBindings = useMemo(() => inferenceRouteBindings(application), [application]);
  const orderedExecutionTargets = useMemo(
    () =>
      orderConfiguredExecutionTargets(
        effectiveExecutionTargets.filter(
          (target) => target.workloadKind === ExecutionTargetWorkloadKind.APPLICATION,
        ),
      ),
    [effectiveExecutionTargets],
  );
  const deployableExecutionTargets = useMemo(
    () =>
      orderedExecutionTargets.filter((target) => executionTargetPresentation(target).deployable),
    [orderedExecutionTargets],
  );
  const dirtyFields = useDirtyFields<DeployField>(open);
  const parameterFields = useMemo(
    () =>
      applicationParameterFields(application.graph?.parameters, deploymentDefaults?.loginDefault),
    [application.graph?.parameters, deploymentDefaults?.loginDefault],
  );
  const parameterGroups = useMemo(
    () => applicationParameterGroups(application.graph?.parameterGroups),
    [application],
  );
  const basicParameterFields = parameterFields.filter((field) => !field.advanced);
  const advancedParameterFields = parameterFields.filter((field) => field.advanced);
  const [parameterInputs, setParameterInputs] = useState(() =>
    defaultParameterInputs(parameterFields),
  );
  // Disabled parameters keep their inputs, so switching them back on restores what was typed.
  const enabledParameterIds = new Set(
    enabledParameterFields(parameterFields, parameterGroups, parameterInputs).map(
      (field) => field.view.id,
    ),
  );
  const storageFields = useMemo(() => storageChoiceFields(application), [application]);
  const [storageInputs, setStorageInputs] = useState(() => defaultStorageInputs(storageFields));
  const parameterRefs = useRef(new Map<string, HTMLElement | null>());
  const parameterView = (parameterId: string) =>
    parameterFields.find((field) => field.view.id === parameterId)?.view;
  const defaultTarget = defaultExecutionTarget(orderedExecutionTargets);
  const defaultMachineKey = defaultTarget ? executionTargetKey(defaultTarget) : "";
  // The chosen machine's target key, empty until a current default or operator choice exists.
  const [machineKey, setMachineKey] = useState(() =>
    effectiveExecutionTargetsCurrent ? defaultMachineKey : "",
  );
  // Whether Deploy is checking the machine against fresh site state.
  const [checkingMachine, setCheckingMachine] = useState(false);
  // Why the last Deploy stopped before reaching the opener, when no field explains it.
  const [submitError, setSubmitError] = useState<string>();
  const [deploymentName, setDeploymentName] = useState(application.displayName);
  const [selectedRouteId, setSelectedRouteId] = useState("");
  const [fieldErrors, setFieldErrors] = useState<FieldErrors>(new Map());
  const targetDefaultAppliedRef = useRef(Boolean(machineKey));
  // The machine Deploy found unavailable while the dialog picked it, until the site's default
  // lands in its place and the Machine field's error no longer applies.
  const [replacedMachineKey, setReplacedMachineKey] = useState<string>();
  if (replacedMachineKey !== undefined && machineKey && machineKey !== replacedMachineKey) {
    setReplacedMachineKey(undefined);
    setFieldErrors((current) => withFieldError(current, "placement", undefined));
  }
  const deploymentNameRef = useRef<HTMLInputElement>(null);
  const executionTargetRef = useRef<HTMLElement>(null);
  const routeRef = useRef<HTMLInputElement>(null);
  const selectedExecutionTarget = orderedExecutionTargets.find(
    (target) => executionTargetKey(target) === machineKey,
  );
  const chatRoutes = routes.filter((view) => servesChat(view.requestKinds));
  const selectedRoute = routes.find((view) => view.route?.inferenceRouteId === selectedRouteId);
  // What the Machine field says when the site's machines leave nothing to choose.
  const siteError =
    effectiveExecutionTargetError || effectiveExecutionTargetsCurrent
      ? machineSiteError({
          deployableCount: deployableExecutionTargets.length,
          kind: "apps",
          loadError: effectiveExecutionTargetError,
          targetCount: orderedExecutionTargets.length,
        })
      : undefined;
  const routeSelectionError =
    validateApplicationRouteSelection(selectedRouteId, selectedRoute) ??
    (selectedRouteId && !routesCurrent
      ? fieldError("Not current", routeError ?? "The routes are still loading. Try again shortly.")
      : undefined);
  const creationOptions = buildCreationOptions(selectedRoute);

  useEffect(() => {
    if (
      !open ||
      !effectiveExecutionTargetsCurrent ||
      targetDefaultAppliedRef.current ||
      !defaultMachineKey
    )
      return;
    targetDefaultAppliedRef.current = true;
    queueMicrotask(() => setMachineKey(defaultMachineKey));
  }, [defaultMachineKey, effectiveExecutionTargetsCurrent, open]);

  const setFieldError = (field: string, nextError: FieldMessage | undefined) =>
    setFieldErrors((current) => withFieldError(current, field, nextError));
  // A shown route error is checked again once the routes become current, so a "Not current" tag
  // never outlives the read it waited for.
  const [checkedRoutesCurrent, setCheckedRoutesCurrent] = useState(routesCurrent);
  if (checkedRoutesCurrent !== routesCurrent) {
    setCheckedRoutesCurrent(routesCurrent);
    if (routesCurrent && fieldErrors.has("inferenceRoute"))
      setFieldError("inferenceRoute", routeSelectionError);
  }
  // The Machine field's error for a choice: the site's machines leaving nothing to choose, none
  // chosen, or a chosen machine that no longer takes deployments.
  const placementError = (target: ConfiguredExecutionTarget | undefined) =>
    siteError ??
    (!target
      ? machineRequiredError
      : executionTargetPresentation(target).deployable
        ? undefined
        : machineUnavailableError(executionTargetName(target)));
  const parameterErrors = (
    fields: readonly ApplicationParameterField[],
  ): [string, FieldMessage | undefined][] =>
    fields
      .filter((field) => enabledParameterIds.has(field.view.id))
      .map((field) => [
        parameterErrorKey(field.view.id),
        parameterInputError(field.view, parameterInputs.get(field.view.id) ?? ""),
      ]);
  const stepErrors = (activeStep: ApplicationDeployStep): FieldErrors => {
    switch (activeStep) {
      case "Inference route":
        return toFieldErrors([["inferenceRoute", routeSelectionError]]);
      case "Machine":
        return toFieldErrors([["placement", placementError(selectedExecutionTarget)]]);
      case "Settings":
        return toFieldErrors(parameterErrors(basicParameterFields));
      case "Advanced":
        return toFieldErrors(parameterErrors(advancedParameterFields));
      case "Deploy":
        return toFieldErrors([["name", validateDeploymentName(deploymentName)]]);
    }
  };
  const fieldControls = () =>
    new Map<string, HTMLElement | null>([
      ["inferenceRoute", routeRef.current],
      ...parameterFields.map((field): [string, HTMLElement | null] => [
        parameterErrorKey(field.view.id),
        parameterRefs.current.get(field.view.id) ?? null,
      ]),
      ["name", deploymentNameRef.current],
      ["placement", executionTargetRef.current],
    ]);
  const severalTargets = deployableExecutionTargets.length > 1;
  const wizard = useDeployWizard<ApplicationDeployStep>({
    advancedSteps: ["Advanced"],
    // Basic mode asks for the machine only when several can take the deployment.
    basicShows: (candidate) => candidate !== "Machine" || severalTargets,
    errorsFor: stepErrors,
    fieldControls,
    hasFields: (candidate) => {
      switch (candidate) {
        case "Inference route":
          return routeBindings.length > 0;
        case "Settings":
          return basicParameterFields.length > 0;
        case "Advanced":
          return advancedParameterFields.length > 0 || storageFields.length > 0;
        case "Machine":
        case "Deploy":
          return true;
      }
    },
    onSubmit: () => void submit(),
    open,
    order: APPLICATION_DEPLOY_STEPS,
    setFieldErrors,
  });
  const { step } = wizard;

  const submit = async () => {
    setSubmitError(undefined);
    if (wizard.revealFirstError()) return;
    if (pending || !selectedExecutionTarget) return;
    if (!canCreate) {
      setSubmitError("Couldn't confirm the site's current state. Deploy again in a moment.");
      return;
    }

    const selectedPlacement = {
      siteNodeId: selectedExecutionTarget.siteNodeId,
      executionTargetId: selectedExecutionTarget.executionTargetId,
    };
    if (listConfiguredExecutionTargets) {
      setCheckingMachine(true);
      const check = await checkDeployMachine(
        refreshedTargets.refresh,
        selectedPlacement,
        ExecutionTargetWorkloadKind.APPLICATION,
      );
      setCheckingMachine(false);
      if (check === "unchecked") {
        setSubmitError(machineUncheckedMessage);
        return;
      }
      if (check === "unavailable") {
        setMachineKey("");
        // A machine the dialog picked gives way to the site's default among the fresh machines.
        if (!dirtyFields.isDirty("placement")) {
          targetDefaultAppliedRef.current = false;
          setReplacedMachineKey(executionTargetKey(selectedExecutionTarget));
        }
        wizard.reveal(
          "Machine",
          new Map([
            ["placement", machineUnavailableError(executionTargetName(selectedExecutionTarget))],
          ]),
        );
        return;
      }
    }

    onSubmit(selectedPlacement, {
      ...creationOptions,
      applicationDeploymentName: deploymentName.trim(),
      parameterValues: parameterOverrides(parameterFields, parameterGroups, parameterInputs),
      storageChoices: storageChoiceOverrides(storageFields, storageInputs),
    });
  };
  const parametersForm: ApplicationParametersFormProps = {
    errors: parameterIdErrors(fieldErrors),
    groups: parameterGroups,
    inputRefs: parameterRefs,
    inputs: parameterInputs,
    onBlur: (parameterId) => {
      const view = parameterView(parameterId);
      const key = parameterErrorKey(parameterId);
      if (view && dirtyFields.isDirty(key))
        setTimeout(() =>
          setFieldError(key, parameterInputError(view, parameterInputs.get(parameterId) ?? "")),
        );
    },
    onChange: (parameterId, input) => {
      const key = parameterErrorKey(parameterId);
      dirtyFields.markDirty(key);
      setParameterInputs((current) => new Map(current).set(parameterId, input));
      const view = parameterView(parameterId);
      if (view && fieldErrors.has(key)) setFieldError(key, parameterInputError(view, input));
    },
  };
  return (
    <DeploymentWizardShell
      {...deployWizardShellProps(wizard, {
        pending: pending || checkingMachine,
        stepLabels: APPLICATION_DEPLOY_STEP_LABELS,
      })}
      onOpenChange={onOpenChange}
      open={open}
      openerRef={openerRef}
      pending={pending || checkingMachine}
      resourceColorKey={application.applicationId}
      resourceName={application.displayName}
      submitError={step === "Deploy" ? (submitError ?? error) : undefined}
      title="Deploy application"
    >
      {step === "Inference route" ? (
        <ApplicationDeployRouteStep
          disabled={pending}
          error={fieldErrors.get("inferenceRoute")}
          loadError={routeError}
          onChange={(routeId) => {
            setSelectedRouteId(routeId);
            if (fieldErrors.has("inferenceRoute"))
              setFieldError(
                "inferenceRoute",
                validateApplicationRouteSelection(
                  routeId,
                  routes.find((view) => view.route?.inferenceRouteId === routeId),
                ),
              );
          }}
          routeRef={routeRef}
          routes={chatRoutes}
          routesCurrent={routesCurrent}
          selectedRoute={selectedRoute}
          selectedRouteId={selectedRouteId}
        />
      ) : null}
      {step === "Machine" ? (
        <ApplicationDeployTargetStep
          disabled={pending}
          error={fieldErrors.get("placement")}
          executionTargets={orderedExecutionTargets}
          inputRef={executionTargetRef}
          loading={refreshedTargets.loading}
          onBlur={() => {
            if (dirtyFields.isDirty("placement"))
              setTimeout(() => setFieldError("placement", placementError(selectedExecutionTarget)));
          }}
          onSelect={(target) => {
            dirtyFields.markDirty("placement");
            setMachineKey(target ? executionTargetKey(target) : "");
            if (fieldErrors.has("placement")) setFieldError("placement", placementError(target));
          }}
          selectedExecutionTarget={selectedExecutionTarget}
          siteMessage={siteError}
          targetsCurrent={effectiveExecutionTargetsCurrent}
        />
      ) : null}
      {step === "Settings" ? (
        <ApplicationDeploySettingsStep fields={basicParameterFields} form={parametersForm} />
      ) : null}
      {step === "Advanced" ? (
        <ApplicationDeployAdvancedStep
          fields={advancedParameterFields}
          form={parametersForm}
          onStorageChange={(field, placement) =>
            setStorageInputs((current) => new Map(current).set(storageChoiceKey(field), placement))
          }
          storageFields={storageFields}
          storageInputs={storageInputs}
        />
      ) : null}
      {step === "Deploy" ? (
        <ApplicationDeploySummaryStep
          loginWarning={deploymentDefaults?.warning}
          changedParameters={changedParameterValues(
            parameterFields,
            parameterGroups,
            parameterInputs,
          )}
          changedStorage={changedStorageChoices(storageFields, storageInputs)}
          disabled={pending}
          name={deploymentName}
          nameError={fieldErrors.get("name")}
          nameRef={deploymentNameRef}
          onNameBlur={() => {
            if (dirtyFields.isDirty("name"))
              setTimeout(() => setFieldError("name", validateDeploymentName(deploymentName)));
          }}
          onNameChange={(nextName) => {
            dirtyFields.markDirty("name");
            setDeploymentName(nextName);
            if (fieldErrors.has("name")) setFieldError("name", validateDeploymentName(nextName));
          }}
          route={
            routeBindings.length
              ? { selected: selectedRoute, selectedId: selectedRouteId }
              : undefined
          }
          target={selectedExecutionTarget}
          targetLabel={
            selectedExecutionTarget ? executionTargetName(selectedExecutionTarget) : "None"
          }
        />
      ) : null}
    </DeploymentWizardShell>
  );
}

function orderConfiguredExecutionTargets(
  executionTargets: readonly ConfiguredExecutionTarget[],
): ConfiguredExecutionTarget[] {
  return [...executionTargets].sort(
    (left, right) =>
      left.siteNodeId.localeCompare(right.siteNodeId) ||
      left.executionTargetId.localeCompare(right.executionTargetId),
  );
}

function validateApplicationRouteSelection(
  routeId: string,
  route: InferenceRouteView | undefined,
): FieldMessage | undefined {
  if (!routeId || route) return undefined;
  return fieldError(
    "Route removed",
    "The selected inference route no longer exists. Select another route or no route.",
  );
}

// Fields whose dirty state gates validation: the fixed fields and one key per parameter.
type DeployField = "name" | "placement" | `parameter:${string}`;

// Parameter error keys share the dialog's field-error map with its fixed fields.
function parameterErrorKey(parameterId: string): `parameter:${string}` {
  return `parameter:${parameterId}`;
}

// The parameter errors of the dialog's field-error map, keyed by parameter ID.
function parameterIdErrors(errors: FieldErrors): FieldErrors {
  return new Map(
    [...errors].flatMap(([key, error]): [string, FieldMessage][] =>
      key.startsWith("parameter:") ? [[key.slice("parameter:".length), error]] : [],
    ),
  );
}

function buildCreationOptions(route: InferenceRouteView | undefined): DeploymentCreationOptions {
  return {
    inferenceRouteId: route?.route?.inferenceRouteId || undefined,
    expectedInferenceRouteGeneration: route?.route?.generation ?? 0n,
  };
}
