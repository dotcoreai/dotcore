import type { Dispatch, SetStateAction } from "react";

import type { FieldMessage } from "@/components/ui/field-message-model";
import {
  type ContextFieldBound,
  launchRejectionMessage,
  overcommitMessage,
  unusedTotalMessage,
} from "@/features/models/runtime/context-answers";
import { requestCount } from "@/features/models/runtime/context-slider-ends";
import {
  CONTEXT_PER_REQUEST_PARAMETER_ID,
  engineParameterError,
  PARALLEL_REQUESTS_PARAMETER_ID,
  TOTAL_CONTEXT_PARAMETER_ID,
} from "@/features/models/runtime/engine-parameter-values";
import type { ParameterDefinition } from "@/gen/dotcore/catalog/v1/parameter_pb";
import type { ExactPlacement } from "@/gen/dotcore/deployment/v1/placement_pb";
import type { DirtyFields } from "@/hooks/use-dirty-fields";
import type { FieldErrors } from "@/lib/form-validation";
import { formatCompactCount } from "@/lib/format";
import { parseSafeInteger } from "@/lib/safe-integer";

import {
  customTotalContext,
  followingContext,
  type LaunchContext,
  type ModelDeployField,
  raisedTotalContext,
  scenarioInput,
  settledContext,
  totalFollows,
} from "./model-deploy-launch";
import type { ResourceEstimate } from "./use-resource-estimate";

/**
 * The deploy dialog's Context step: edits to the launch's shared context, and what capacity
 * answers about it on the selected target: each context field's bound, whether the values are
 * overcommitted, and why a launch would reject them. A settled edit sizes the context's read,
 * which starts the other values from it.
 */
export function useModelDeployContext({
  contextParameters,
  derivedParameterIds,
  dirtyFields,
  engineParameterInputs,
  engineParameterInputsRef,
  estimate,
  exposedParameters,
  fieldErrors,
  context,
  placement,
  profileId,
  setContext,
  setFieldError,
  setFieldErrors,
}: {
  context: LaunchContext;
  /** The context parameters the profile exposes. */
  contextParameters: readonly ParameterDefinition[];
  derivedParameterIds: ReadonlySet<string>;
  dirtyFields: DirtyFields<ModelDeployField>;
  engineParameterInputs: ReadonlyMap<string, string>;
  /** The latest inputs, for checks that run after the render a change causes. */
  engineParameterInputsRef: { current: ReadonlyMap<string, string> };
  estimate: ResourceEstimate;
  /** Every engine parameter the profile exposes, which a launch rejection may name. */
  exposedParameters: readonly ParameterDefinition[];
  fieldErrors: FieldErrors;
  placement: ExactPlacement | null;
  profileId: string;
  setContext: Dispatch<SetStateAction<LaunchContext>>;
  setFieldError: (field: string, error: string | undefined) => void;
  setFieldErrors: Dispatch<SetStateAction<FieldErrors>>;
}) {
  // Capacity's answers hold only for the estimate of the selected profile on the selected target;
  // while the next one loads, the last one for them stays.
  const estimateMatches =
    placement !== null &&
    estimate.profileId === profileId &&
    estimate.placement?.siteNodeId === placement.siteNodeId &&
    estimate.placement.executionTargetId === placement.executionTargetId;
  const answers = estimateMatches ? estimate : undefined;
  const shownTotal = tokens(engineParameterInputs.get(TOTAL_CONTEXT_PARAMETER_ID));
  const parameter = (parameterId: string) =>
    exposedParameters.find((candidate) => candidate.parameterId === parameterId);

  const rejection = answers?.launchRejection;
  const rejectedParameter = rejection && parameter(rejection.parameterId);
  const launchRejection = rejection && {
    message: launchRejectionMessage(rejection, {
      label: rejectedParameter?.displayName ?? rejection.parameterId,
      unit:
        rejectedParameter?.parameterType.case === "unsignedInteger"
          ? rejectedParameter.parameterType.value.unit
          : "",
    }),
    /** The field that fixes it, when the profile exposes it. */
    parameter: rejectedParameter,
  };
  const overcommit =
    answers?.overcommit === undefined
      ? undefined
      : overcommitMessage(answers.overcommit, {
          derivedTotal: answers.derivedTotalContext,
          parallelRequests: requestCount(engineParameterInputs.get(PARALLEL_REQUESTS_PARAMETER_ID)),
          total: shownTotal,
        });
  const unused = unusedTotalMessage(answers?.totalContextBound, shownTotal);
  const raised: FieldMessage | undefined =
    context.totalRaised && shownTotal !== undefined
      ? {
          tag: "Raised to fit",
          text: `Raised to ${formatCompactCount(shownTotal)} so one request at the new context per request fits.`,
          tone: "note",
        }
      : undefined;
  const field = (parameterId: string, bound: ContextFieldBound | undefined): ContextFieldView => {
    return {
      end: bound?.tokens,
      error:
        fieldErrors.get(parameterId) ??
        (launchRejection?.parameter?.parameterId === parameterId
          ? launchRejection.message
          : undefined),
    };
  };
  const revalidate = (nextInputs: ReadonlyMap<string, string>) => {
    for (const shownParameter of contextParameters)
      if (fieldErrors.has(shownParameter.parameterId))
        setFieldError(
          shownParameter.parameterId,
          engineParameterError(shownParameter, nextInputs, derivedParameterIds),
        );
  };
  // A settled context per request above the operator's total context raises the total to it.
  const settle = (next: LaunchContext, parameterId: string, shownPerRequest: string) => {
    const raisedNext =
      parameterId === CONTEXT_PER_REQUEST_PARAMETER_ID
        ? raisedTotalContext(next, next.edits.perRequest ?? shownPerRequest)
        : next;
    return settledContext(raisedNext, shownPerRequest);
  };

  return {
    // A typed context settles once left, as a settled change does.
    blurContext: (parameter: ParameterDefinition) => {
      if (!dirtyFields.isDirty(parameter.parameterId)) return;
      const shownPerRequest = engineParameterInputs.get(CONTEXT_PER_REQUEST_PARAMETER_ID) ?? "";
      setContext((previous) => settle(previous, parameter.parameterId, shownPerRequest));
      // Runs after a change the blur preceded, such as a total context preset clicked while the
      // context per request had focus, and re-validates any context field the settling moved.
      setTimeout(() =>
        setFieldErrors((errors) => {
          const nextErrors = new Map(errors);
          for (const shownParameter of contextParameters) {
            if (shownParameter !== parameter && !errors.has(shownParameter.parameterId)) continue;
            const error = engineParameterError(
              shownParameter,
              engineParameterInputsRef.current,
              derivedParameterIds,
            );
            if (error) nextErrors.set(shownParameter.parameterId, error);
            else nextErrors.delete(shownParameter.parameterId);
          }
          return nextErrors;
        }),
      );
    },
    // A context change edits the shared context: the edited value becomes the operator's, and a
    // total context left alone keeps following. A settled change, from a slider or preset, also
    // sizes the context's read when valid, so it starts the rest from it; typing waits until the
    // input is left.
    changeContext: (parameter: ParameterDefinition, nextInput: string, settled?: boolean) => {
      const edited = scenarioInput(parameter.parameterId);
      if (!edited) return;

      dirtyFields.markDirty(parameter.parameterId);
      const shownPerRequest = engineParameterInputs.get(CONTEXT_PER_REQUEST_PARAMETER_ID) ?? "";
      setContext((previous) => {
        const next: LaunchContext = {
          ...previous,
          edits: { ...previous.edits, [edited]: nextInput },
          totalRaised: edited === "total" ? undefined : previous.totalRaised,
        };
        return settled ? settle(next, parameter.parameterId, shownPerRequest) : next;
      });
      // A shown error re-validates, including one the changed value clears on another field.
      revalidate(new Map(engineParameterInputs).set(parameter.parameterId, nextInput));
    },
    /** The total context stops following and keeps the shown value as the operator's. */
    customizeTotal: () => {
      dirtyFields.markDirty(TOTAL_CONTEXT_PARAMETER_ID);
      setContext((previous) =>
        customTotalContext(previous, engineParameterInputs.get(TOTAL_CONTEXT_PARAMETER_ID) ?? ""),
      );
    },
    /** The total context follows the context per request and parallel requests again. */
    followTotal: () => {
      setContext(followingContext);
      setFieldError(TOTAL_CONTEXT_PARAMETER_ID, undefined);
    },
    /** What the step draws on each context field. */
    fields: {
      perRequest: field(CONTEXT_PER_REQUEST_PARAMETER_ID, answers?.contextPerRequestBound),
      total: {
        ...field(TOTAL_CONTEXT_PARAMETER_ID, answers?.totalContextBound),
        // A raise the console made still says so inside a warning that takes its place.
        message:
          overcommit && raised
            ? { ...overcommit, text: `${raised.text} ${overcommit.text}` }
            : (overcommit ?? unused ?? raised),
        tone: overcommit ? ("warning" as const) : undefined,
      },
    },
    /** The derived total of the dialog's values, which the total slider reaches at least. */
    derivedTotalContext: answers?.derivedTotalContext,
    /** Why a launch would reject the values, with the exposed field that fixes it, if any. */
    launchRejection,
    /** The context warnings that stand for the launch, for the review step. */
    standingWarnings: [overcommit, unused].flatMap((message) => (message ? [message] : [])),
    totalFollows: totalFollows(context),
  };
}

/** What the Context step draws on one context field from capacity's answers. */
export interface ContextFieldView {
  /** The field's bound, where its slider and chips end; absent when nothing bounds it. */
  end?: number;
  /** A validation error or a launch rejection on the field. */
  error?: FieldMessage | string;
  /** A warning or note about the value. */
  message?: FieldMessage;
  /** `warning` while the value is overcommitted. */
  tone?: "warning";
}

function tokens(input: string | undefined): number | undefined {
  return parseSafeInteger(input?.trim() ?? "");
}
