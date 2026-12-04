import { ContextOvercommitConsequence } from "@/gen/dotcore/model/v1/deployment_pb";
import {
  type ContextBound,
  ContextBoundReason,
  type LaunchRejection,
  LaunchRejectionReason,
} from "@/gen/dotcore/model/v1/service_pb";
import { fieldError, type FieldMessage } from "@/lib/field-message";
import { formatCompactCount, formatExactTokens, formatQuantity } from "@/lib/format";

/**
 * The largest value one context field can take with the other context values, and what sets it,
 * as the capacity component answers it. Advisory: whether a value launches is the launch
 * rejection's answer.
 */
export interface ContextFieldBound {
  reason: ContextBoundReason;
  tokens: number;
}

/** Why a launch rejects one engine parameter's value, in the parameter's unit. */
export interface ParameterLaunchRejection {
  limit: number;
  parameterId: string;
  reason: LaunchRejectionReason;
  value: number;
}

/** A context bound from its answer; undefined without one. */
export function contextFieldBound(bound: ContextBound | undefined): ContextFieldBound | undefined {
  return bound ? { reason: bound.reason, tokens: Number(bound.tokens) } : undefined;
}

/** A launch rejection from its answer; undefined without one. */
export function parameterLaunchRejection(
  rejection: LaunchRejection | undefined,
): ParameterLaunchRejection | undefined {
  return rejection
    ? {
        limit: Number(rejection.limit),
        parameterId: rejection.parameterId,
        reason: rejection.reason,
        value: Number(rejection.value),
      }
    : undefined;
}

/**
 * What an overcommitted total context means, as a warning on the total context; undefined when
 * the engine moves requests to host memory instead, which needs no message.
 */
export function overcommitMessage(
  consequence: ContextOvercommitConsequence,
  {
    derivedTotal,
    parallelRequests,
    total,
  }: { derivedTotal?: number; parallelRequests: number; total?: number },
): FieldMessage | undefined {
  const what = overcommitConsequence(consequence);
  if (!what) return undefined;

  const below =
    total !== undefined && derivedTotal !== undefined
      ? `Total context (${formatCompactCount(total)}) is below the ${formatCompactCount(derivedTotal)} ${requestsNeed(parallelRequests)}.`
      : `Total context is below what ${requestsNeed(parallelRequests)}.`;
  return {
    tag: what.tag,
    text: `${below} ${what.sentence} Raise the total context, or lower the context per request or the parallel requests.`,
    tone: "warning",
  };
}

/**
 * What an overcommitted start means, for a proposal that starts with it; undefined when the
 * engine moves requests to host memory instead.
 */
export function startingOvercommitMessage(
  consequence: ContextOvercommitConsequence,
): FieldMessage | undefined {
  const what = overcommitConsequence(consequence);
  return what
    ? {
        tag: what.tag,
        text: `It starts with less total context than all its parallel requests need at their full context per request. ${what.sentence}`,
        tone: "warning",
      }
    : undefined;
}

/**
 * What a deployed deployment's overcommitted started context means, as a warning on its total
 * context; undefined when the engine moves requests to host memory instead.
 */
export function startedOvercommitMessage(
  consequence: ContextOvercommitConsequence,
): FieldMessage | undefined {
  const what = overcommitConsequence(consequence);
  return what
    ? {
        tag: what.tag,
        text: `It started with less total context than all its parallel requests need at their full context per request. ${what.sentence}`,
        tone: "warning",
      }
    : undefined;
}

/** A by-context deployment that started below its resolved total context, as a note on its total. */
export function startedBelowResolvedMessage(started: bigint, resolved: bigint): FieldMessage {
  return {
    tag: "Below resolved",
    text: `The engine started with ${formatCompactCount(Number(started))} total context, below the ${formatCompactCount(Number(resolved))} resolved.`,
    tone: "note",
  };
}

/**
 * A total context above what the engine can use, as a note on the total context; undefined while
 * the total is within its bound or another limit sets the bound.
 */
export function unusedTotalMessage(
  bound: ContextFieldBound | undefined,
  total: number | undefined,
): FieldMessage | undefined {
  if (
    bound?.reason !== ContextBoundReason.ENGINE_CANNOT_USE_MORE ||
    total === undefined ||
    total <= bound.tokens
  )
    return undefined;

  const unused = formatCompactCount(total - bound.tokens);
  return {
    tag: `${unused} unused`,
    text: `The engine can't use total context above ${formatCompactCount(bound.tokens)} with these values, so the extra ${unused} only takes memory. Lower the total context to ${formatCompactCount(bound.tokens)}.`,
    tone: "note",
  };
}

/** Why a launch rejects a parameter's value, as an error on its field, in the parameter's unit. */
export function launchRejectionMessage(
  rejection: ParameterLaunchRejection,
  { label, unit }: { label: string; unit: string },
): FieldMessage {
  const size = (value: number) =>
    unit === "tokens" ? formatExactTokens(value) : formatQuantity(value, unit);
  const value = size(rejection.value);
  const limit = size(rejection.limit);
  switch (rejection.reason) {
    case LaunchRejectionReason.ABOVE_MODEL_MAXIMUM:
      return fieldError(
        "Above model maximum",
        `${label} (${value}) is above the model maximum (${limit}). Lower it to ${limit} or less.`,
      );
    case LaunchRejectionReason.ABOVE_TOTAL_CONTEXT:
      return fieldError(
        "Above total context",
        `${label} (${value}) is more than one request can take from the total context (${limit}). Lower it to ${limit} or less, or raise the total context.`,
      );
    case LaunchRejectionReason.ABOVE_DERIVED_TOTAL:
      return fieldError(
        "Too large",
        `${label} (${value}) is above ${limit}, the most the engine accepts with these values. Lower it to ${limit} or less.`,
      );
    case LaunchRejectionReason.NOT_STEP_MULTIPLE: {
      const lower = Math.floor(rejection.value / rejection.limit) * rejection.limit;
      const choices = [lower, lower + rejection.limit].filter((choice) => choice > 0).map(size);
      return fieldError(
        `Not a multiple of ${limit}`,
        `${label} (${value}) must be a multiple of ${limit} at this size. Use ${choices.join(" or ")}.`,
      );
    }
    case LaunchRejectionReason.REQUIRED:
      return fieldError(
        "Required",
        `${label} is required, since the engine can't decide it. Set a value.`,
      );
    case LaunchRejectionReason.UNSPECIFIED:
      return fieldError("Can't launch", `${label} (${value}) can't launch with these values.`);
  }
}

function overcommitConsequence(
  consequence: ContextOvercommitConsequence,
): { sentence: string; tag: string } | undefined {
  switch (consequence) {
    case ContextOvercommitConsequence.ACTIVE_REQUESTS_FAIL:
      return {
        sentence: "If the requests fill it, every active request fails.",
        tag: "Requests may fail",
      };
    case ContextOvercommitConsequence.REQUESTS_RECOMPUTED:
      return {
        sentence:
          "If the requests fill it, a request is stopped and processed again from the start once there is room, so it finishes later.",
        tag: "Requests may slow down",
      };
    case ContextOvercommitConsequence.REQUESTS_SWAP_TO_HOST:
    case ContextOvercommitConsequence.UNSPECIFIED:
      return undefined;
  }
}

function requestsNeed(parallelRequests: number): string {
  return parallelRequests === 1
    ? "one request needs at its full context per request"
    : `all ${parallelRequests} parallel requests need at their full context per request`;
}
