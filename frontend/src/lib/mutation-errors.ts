import { Code, ConnectError } from "@connectrpc/connect";

/** Error codes that mean the service rejected the request, so its outcome is known. */
export const rejectedMutationCodes = new Set([
  Code.InvalidArgument,
  Code.NotFound,
  Code.AlreadyExists,
  Code.PermissionDenied,
  Code.Unauthenticated,
  Code.FailedPrecondition,
  Code.ResourceExhausted,
  Code.OutOfRange,
  Code.Unimplemented,
]);

/**
 * Describes a failed mutation for the operator, separating known rejections from unknown
 * outcomes: the action, what happened, and the service's reason as one sentence. `uncertainHint`
 * supplies the domain-specific "check ..." guidance appended to an uncertain-outcome message.
 */
export function describeMutationError(
  action: string,
  error: unknown,
  uncertainHint: (action: string) => string,
): string {
  const connectError = ConnectError.from(error);
  const reason = sentence(serviceReason(connectError));

  if (rejectedMutationCodes.has(connectError.code)) {
    return `${action} was rejected: ${reason}`;
  }

  return `${action} may not have completed: ${reason} ${uncertainHint(action)}`;
}

/**
 * The service's reason for a failed call: its message, or, when it sends none, what its status
 * means in plain words, so the operator can still tell a permission problem from an outage.
 */
export function serviceReason(error: unknown): string {
  const connectError = ConnectError.from(error);
  if (connectError.rawMessage.trim()) return connectError.rawMessage;

  return `${statusWords[connectError.code] ?? "unknown error"} (no details from the service)`;
}

/** A service's reason as one sentence ending in one period, whatever punctuation it ends with. */
export function sentence(text: string): string {
  const trimmed = text.trim().replace(/[.\s]+$/, "");
  return /[!?]$/.test(trimmed) ? trimmed : `${trimmed}.`;
}

const statusWords: Partial<Record<Code, string>> = {
  [Code.Canceled]: "cancelled",
  [Code.Unknown]: "unknown error",
  [Code.InvalidArgument]: "invalid request",
  [Code.DeadlineExceeded]: "timed out",
  [Code.NotFound]: "not found",
  [Code.AlreadyExists]: "already exists",
  [Code.PermissionDenied]: "permission denied",
  [Code.ResourceExhausted]: "out of resources",
  [Code.FailedPrecondition]: "not possible in the current state",
  [Code.Aborted]: "aborted by a conflicting change",
  [Code.OutOfRange]: "out of range",
  [Code.Unimplemented]: "not supported",
  [Code.Internal]: "internal error",
  [Code.Unavailable]: "unavailable",
  [Code.DataLoss]: "data loss",
  [Code.Unauthenticated]: "not signed in",
};
