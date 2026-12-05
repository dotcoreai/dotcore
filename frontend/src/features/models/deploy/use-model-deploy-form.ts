import { useRef, useState } from "react";

import { validateDeploymentName } from "@/domain/deployment-name";
import { executionTargetKey, placedExecutionTargetName } from "@/domain/execution-target";
import {
  checkDeployMachine,
  machineRequiredError,
  machineUnavailableError,
  machineUncheckedMessage,
} from "@/features/deployments/deploy-machine";
import { useDeployWizard } from "@/features/deployments/use-deploy-wizard";
import {
  deploymentExposure,
  type DeploymentExposureValues,
  deploymentExposureValues,
  routeBlockingMessage,
  validateDeploymentExposure,
} from "@/features/models/deployment-exposure";
import { defaultMemoryBasis } from "@/features/models/profiles/profile-compatibility";
import { defaultCatalogChips } from "@/features/models/profiles/profile-table-seed";
import {
  type EngineReleaseChoice,
  engineReleaseChoiceLabel,
} from "@/features/models/runtime/engine-release-choices";
import { deploymentMemoryMode } from "@/features/models/runtime/memory-mode";
import { ParameterVisibility } from "@/gen/dotcore/catalog/v1/parameter_pb";
import type { ExactPlacement } from "@/gen/dotcore/deployment/v1/placement_pb";
import { ExecutionTargetWorkloadKind } from "@/gen/dotcore/site/v1/service_pb";
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import type { FieldMessage } from "@/lib/field-message";
import { type FieldErrors, toFieldErrors, withFieldError } from "@/lib/form-validation";
import { formatCount } from "@/lib/format";

import type { ModelDeployFormOptions } from "./model-deploy-form-options";
import {
  launchModeValues,
  launchRejectionField,
  type LocalDeploymentValues,
  MODEL_DEPLOY_ADVANCED_STEPS,
  MODEL_DEPLOY_STEPS,
  type ModelDeployField,
  type ModelDeployStep,
  scenarioContext,
  totalFollows,
} from "./model-deploy-launch";
import { useModelDeployContext } from "./use-model-deploy-context";
import { useCustomArguments, useLiveCommandPreview } from "./use-model-deploy-engine";
import { useModelDeployMachine } from "./use-model-deploy-machine";
import { useModelDeployMemoryMode } from "./use-model-deploy-memory-mode";
import { useModelDeployMemoryPreview } from "./use-model-deploy-memory-preview";
import { useModelDeployOptions } from "./use-model-deploy-options";
import { useModelDeployParameters } from "./use-model-deploy-parameters";
import { estimateFor } from "./use-resource-estimate";

/**
 * The deploy dialog's form: the launch the operator builds across the steps, its validation and
 * the submit. The machine and profile, the context, the engine parameters, the model options and
 * the engine's custom arguments and command each come from their own hook; this one ties them to
 * the steps.
 */
export function useModelDeployForm(options: ModelDeployFormOptions) {
  const {
    applications,
    catalogChips = defaultCatalogChips,
    deployments,
    existingRouteNames = [],
    initialExposure,
    initialName,
    memoryBasis = defaultMemoryBasis,
    model,
    onEstimate,
    onPreview,
    onPreviewMemory,
    onSubmit,
    open,
    pending,
    routeConflict,
    scenario: startScenario,
  } = options;
  const dirtyFields = useDirtyFields<ModelDeployField>(open);
  const [exposureValues, setExposureValues] = useState<DeploymentExposureValues>(() =>
    initialExposure
      ? deploymentExposureValues(initialExposure, initialName ?? model.displayName)
      : { exposure: "direct" },
  );
  // The launch's context, starting from the opener's; changing it leaves the opener alone.
  const [context, setContext] = useState(() => scenarioContext(startScenario));
  const [name, setName] = useState(initialName ?? model.displayName);
  const [fieldErrors, setFieldErrors] = useState<FieldErrors>(new Map());
  // Whether Deploy is checking the machine against fresh site state.
  const [checkingMachine, setCheckingMachine] = useState(false);
  // Why the last Deploy stopped before reaching the opener, when no field explains it.
  const [submitError, setSubmitError] = useState<string>();
  const nameRef = useRef<HTMLInputElement>(null);
  const routeNameRef = useRef<HTMLInputElement>(null);
  const profileRef = useRef<HTMLInputElement>(null);
  const executionTargetRef = useRef<HTMLElement>(null);
  const setFieldError = (field: string, nextError: FieldMessage | undefined) =>
    setFieldErrors((errors) => withFieldError(errors, field, nextError));

  const machine = useModelDeployMachine(
    { ...options, catalogChips, memoryBasis },
    { dirtyFields, scenario: context.scenario, setFieldErrors },
  );
  const { configuration, placement, profile, profileId, selection } = machine;
  // The machine Deploy found unavailable while the dialog placed it, until another lands in its
  // place and the Machine field's error no longer applies.
  const [replacedPlacement, setReplacedPlacement] = useState<string>();
  if (
    replacedPlacement !== undefined &&
    placement &&
    executionTargetKey(placement) !== replacedPlacement
  ) {
    setReplacedPlacement(undefined);
    setFieldError("placement", undefined);
  }
  const memoryMode = useModelDeployMemoryMode(profileId, placement, machine.engineReleasePick);
  const parameters = useModelDeployParameters({
    context,
    contextStart: machine.start,
    derivedParameterIds: machine.derivedParameterIds,
    dirtyFields,
    engineDecided: memoryMode.engineDecided,
    engineRelease: machine.engineRelease,
    exposedParameters: machine.exposedParameters,
    fieldErrors,
    memoryMode: memoryMode.mode,
    profile,
    scenarioValues: machine.scenarioValues,
    selection,
    setFieldError,
    setFieldErrors,
  });
  const { engineParameterInputs } = parameters;
  // The values the estimate reads and the deploy sends, so the deploy lands in the estimate's mode.
  const values = launchModeValues(parameters.values, memoryMode.mode, totalFollows(context));
  const modelOptions = useModelDeployOptions({
    configuration,
    dirtyFields,
    fieldErrors,
    model,
    profile,
    selection,
    setFieldError,
  });
  const { optionOverrides } = modelOptions;
  const customArguments = useCustomArguments(selection.values.customArgumentTokens);
  const customArgumentTokens = customArguments.tokens;
  const memory = useModelDeployMemoryPreview({
    applications,
    compatibilityRead: machine.tableRead.compatibility,
    customArgumentTokens,
    deployments,
    engineReleaseId: machine.engineReleasePick,
    launchValuesPending: machine.launchValuesPending,
    memoryMode: memoryMode.mode,
    model,
    name,
    onEstimate,
    onPreviewMemory,
    optionOverrides,
    placement,
    profile,
    profileId,
    selectedExecutionTarget: machine.selectedExecutionTarget,
    targetsLoading: machine.targetsLoading,
    targetsLoadingPresentation: machine.targetsLoadingPresentation,
    values,
  });
  const memoryModeOffers = memoryMode.follow(memory.estimate);
  const engineReleases = estimateFor(memory.estimate, profileId, placement)?.engineReleases;
  machine.followEngineReleases(engineReleases);
  const contextStep = useModelDeployContext({
    context,
    contextParameters: parameters.contextParameters,
    derivedParameterIds: machine.derivedParameterIds,
    dirtyFields,
    engineParameterInputs,
    engineParameterInputsRef: parameters.engineParameterInputsRef,
    estimate: memory.estimate,
    exposedParameters: machine.exposedParameters,
    fieldErrors,
    memoryMode: memoryMode.mode,
    placement,
    profileId,
    setContext,
    setFieldError,
    setFieldErrors,
  });
  // A launch rejection stops the step whose field fixes it, or the review step when no field does.
  const rejection = contextStep.launchRejection;
  const rejectionStep: ModelDeployStep | undefined = !rejection
    ? undefined
    : !rejection.parameter
      ? "Review & deploy"
      : parameters.advancedParameters.includes(rejection.parameter)
        ? "Performance & memory"
        : "Context";
  const rejectionError = (step: ModelDeployStep): [string, FieldMessage | undefined] => [
    launchRejectionField,
    // Held while the next estimate loads: leaving a field restarts it, so Next would pass.
    rejectionStep === step ? rejection?.message : undefined,
  ];

  const following = exposureValues.routeName === undefined;
  const routeBlocking = routeBlockingMessage({
    conflict: routeConflict,
    deploymentName: name,
    existingRouteNames,
    values: exposureValues,
  });
  const validateRoute = (
    values = exposureValues,
    deploymentName = name,
  ): FieldMessage | undefined =>
    validateDeploymentExposure(values, deploymentName, existingRouteNames);
  // The launch the preview reads and the deploy submits; undefined while a value is invalid.
  const launch = (target: ExactPlacement | null): LocalDeploymentValues | undefined =>
    profile && values && optionOverrides && target
      ? {
          configuration: {
            customArgumentTokens,
            engineParameterValues: values,
            engineReleaseId: machine.engineReleasePick,
            memoryMode: memoryMode.mode && deploymentMemoryMode(memoryMode.mode),
            // Left unset, so resolution takes the profile's weights.
            modelArtifactBindingId: "",
            optionOverrides,
          },
          exposure: deploymentExposure(exposureValues, name),
          name: name.trim(),
          profileId,
          placement: target,
        }
      : undefined;

  // The Machine field's error for a placement: the site's machines leaving nothing to choose, or
  // none chosen while a profile is.
  const placementError = (target: ExactPlacement | null): FieldMessage | undefined =>
    machine.siteError ?? (!machine.profileError && !target ? machineRequiredError : undefined);

  const stepErrors = (activeStep: ModelDeployStep): FieldErrors => {
    switch (activeStep) {
      case "Model & machine":
        return toFieldErrors([
          ["placement", placementError(placement)],
          ["profileId", machine.profileError],
        ]);
      case "Capabilities":
        return toFieldErrors(modelOptions.errorsAt(ParameterVisibility.BASIC));
      case "Context":
        return toFieldErrors([
          ...parameters.parameterErrors(parameters.contextParameters),
          ...parameters.parameterErrors(parameters.basicParameters),
          rejectionError("Context"),
        ]);
      case "Performance & memory":
        return toFieldErrors([
          ...parameters.parameterErrors(parameters.advancedParameters),
          ...modelOptions.errorsAt(ParameterVisibility.ADVANCED),
          rejectionError("Performance & memory"),
        ]);
      // A rejected command blocks the deploy, not the way through the steps.
      case "Command":
        return new Map();
      case "Review & deploy": {
        const nameError = validateDeploymentName(name);
        // A route following an invalid name is explained by the name's own error.
        const routeError = following && nameError ? undefined : (validateRoute() ?? routeBlocking);
        return toFieldErrors([
          ["name", nameError],
          ["routeName", routeError],
          rejectionError("Review & deploy"),
        ]);
      }
    }
  };
  const fieldControls = () =>
    new Map<string, HTMLElement | null>([
      ["profileId", profileRef.current],
      ["placement", executionTargetRef.current],
      ...parameters.fieldControls(),
      ...modelOptions.fieldControls(),
      [
        launchRejectionField,
        rejection?.parameter
          ? (parameters.engineParameterRefs.current.get(rejection.parameter.parameterId) ?? null)
          : null,
      ],
      ["name", nameRef.current],
      ["routeName", routeNameRef.current],
    ]);
  const wizard = useDeployWizard<ModelDeployStep>({
    advancedSteps: MODEL_DEPLOY_ADVANCED_STEPS,
    errorsFor: stepErrors,
    fieldControls,
    hasFields: (step) => {
      switch (step) {
        case "Capabilities":
          return modelOptions.basicControls.length > 0;
        case "Performance & memory":
          return (
            parameters.advancedParameters.length > 0 || modelOptions.advancedControls.length > 0
          );
        case "Command":
          return Boolean(configuration);
        default:
          return true;
      }
    },
    // Advanced inputs never reach a basic launch, so leaving advanced mode returns them to the
    // profile's values.
    onAdvancedOff: () => {
      machine.pickEngineRelease(undefined);
      parameters.resetAdvanced();
      modelOptions.resetAdvanced();
      customArguments.reset();
    },
    // The target placed for the operator stays theirs, so a refresh can't take it away unasked.
    onLeaveFirstStep: () => {
      if (machine.pickedPlacement === undefined && placement) machine.setPickedPlacement(placement);
    },
    onSubmit: () => void submit(),
    open,
    order: MODEL_DEPLOY_STEPS,
    setFieldErrors,
  });
  // The first step before the Command step with errors, which holds back the command.
  const commandBlockedBy = MODEL_DEPLOY_STEPS.slice(0, MODEL_DEPLOY_STEPS.indexOf("Command")).find(
    (step) => wizard.steps.includes(step) && stepErrors(step).size > 0,
  );
  const commandPreview = useLiveCommandPreview({
    active: open && wizard.step === "Command",
    blocked: commandBlockedBy !== undefined,
    onPreview,
    request: launch(placement),
  });

  // The Command step only exists in advanced mode, so going there turns Advanced on.
  const revealEngine = () => {
    if (!wizard.advanced) wizard.toggleAdvanced(true);
    wizard.goTo("Command");
  };

  const submit = async () => {
    setSubmitError(undefined);
    if (wizard.revealFirstError()) return;
    // The latest command preview for these values was rejected, which the Command step shows.
    if (commandPreview.rejection) {
      revealEngine();
      return;
    }
    setFieldErrors(new Map());
    if (pending || !placement) return;
    if (machine.launchValuesPending) {
      setSubmitError("Launch values are still loading. Deploy again in a moment.");
      return;
    }
    if (!launch(placement)) {
      setSubmitError(launchNotReadyMessage);
      return;
    }

    setCheckingMachine(true);
    const selectedPlacement = placement;
    const check = await checkDeployMachine(
      machine.refreshExecutionTargets,
      selectedPlacement,
      ExecutionTargetWorkloadKind.MODEL,
    );
    setCheckingMachine(false);
    if (check === "unchecked") {
      setSubmitError(machineUncheckedMessage);
      return;
    }
    if (check === "unavailable") {
      // A chosen machine is chosen again; an automatic one gives way to the profile's remaining
      // machines.
      machine.setPickedPlacement(machine.pickedPlacement ? null : undefined);
      if (!machine.pickedPlacement) setReplacedPlacement(executionTargetKey(selectedPlacement));
      wizard.reveal(
        "Model & machine",
        new Map([
          [
            "placement",
            machineUnavailableError(
              placedExecutionTargetName(selectedPlacement, machine.executionTargets),
            ),
          ],
        ]),
      );
      return;
    }

    const submitted = launch(selectedPlacement);
    if (submitted) onSubmit(submitted);
    else setSubmitError(launchNotReadyMessage);
  };

  return {
    commandBlockedBy,
    commandPreview,
    context: contextStep,
    checkingMachine,
    customArguments,
    dirtyFields,
    /**
     * The engine releases the launch can run, as the estimate answers them, the one it runs, and
     * whether the operator picked it over the server's.
     */
    engineRelease: {
      choices: engineReleases?.choices ?? [],
      choose: machine.pickEngineRelease,
      /** The picked release as the review names it; undefined while the launch runs the server's. */
      pickedLabel: pickedReleaseLabel(machine.engineReleasePick, engineReleases?.choices ?? []),
      value: machine.engineReleasePick ?? engineReleases?.resolvedId,
    },
    executionTargetRef,
    exposureValues,
    fieldErrors,
    following,
    machine,
    memory,
    /** The launch's memory mode, the modes offered for it, and the operator's choice of one. */
    memoryMode: {
      choose: memoryMode.choose,
      engineDecided: memoryMode.engineDecided,
      mode: memoryMode.mode,
      offers: memoryModeOffers,
    },
    modelOptions,
    name,
    nameRef,
    parameters,
    placementError,
    profileRef,
    // Settings a profile change resets.
    revealEngine,
    resetsRuntime: parameters.customizations.length > 0 || modelOptions.changed,
    routeBlocking,
    routeNameRef,
    setExposureValues,
    setFieldError,
    setName,
    submitError,
    // What the summary lists beside the context and the changed parameters: the advanced options
    // that differ from the profile's, and the custom arguments.
    summaryCustomizations: [
      ...modelOptions.customizations,
      ...(customArgumentTokens.length
        ? [formatCount(customArgumentTokens.length, "custom argument")]
        : []),
    ],
    validateRoute,
    wizard,
  };
}

// The picked release as its choice reads, or its ID while the choices are unknown.
function pickedReleaseLabel(
  picked: string | undefined,
  choices: readonly EngineReleaseChoice[],
): string | undefined {
  if (picked === undefined) return undefined;

  const choice = choices.find(({ engineReleaseId }) => engineReleaseId === picked);
  return choice ? engineReleaseChoiceLabel(choice) : picked;
}

// Deploy found a setting the launch needs without a usable value, with no field showing why.
const launchNotReadyMessage =
  "Some launch settings have no usable value. Review each step, then deploy again.";
