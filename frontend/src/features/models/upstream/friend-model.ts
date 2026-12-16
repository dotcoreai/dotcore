import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";
import {
  SharedModelState,
  SharingSiteConnection,
  type SharingSiteObservation,
} from "@/gen/dotcore/model/v1/state_pb";
import type { FieldMessage } from "@/lib/field-message";

/** Name of the model source that reaches another site through a model share. */
export const FRIEND_MODEL_NAME = "Friend's model";

/** How the sharing site was last reached: a short label, and what to do when it needs action. */
export interface FriendConnectionView {
  label: string;
  /** What happened and what the operator can do about it; absent when nothing is needed. */
  message?: FieldMessage;
}

/** Whether the deployment is a friend's model: an upstream model reached through a model share. */
export function isFriendModel(deployment: ModelDeployment): boolean {
  return Boolean(deployment.upstreamDesiredConfiguration?.endpoint?.tailcatAddress);
}

/** The connection to the sharing site at the last health check; "Checking" before the first. */
export function friendConnectionView(
  observation: SharingSiteObservation | undefined,
): FriendConnectionView {
  switch (observation?.connection) {
    case SharingSiteConnection.CONNECTED:
      return { label: "Connected" };
    case SharingSiteConnection.CONNECTING:
      return { label: "Connecting" };
    case SharingSiteConnection.OFFLINE:
      return {
        label: "Offline",
        message: {
          tag: "Unreachable",
          text: "Their site is offline or unreachable. It connects again on its own.",
          tone: "warning",
        },
      };
    case SharingSiteConnection.REVOKED:
      return {
        label: "Revoked",
        message: {
          tag: "Share revoked",
          text: "They revoked this share. Ask them for a new share string.",
          tone: "error",
        },
      };
    case SharingSiteConnection.VERSION_MISMATCH:
      return {
        label: "Update needed",
        message: {
          tag: "Update needed",
          text: "One of the two sites runs an older Dotcore. Update it to use this share.",
          tone: "warning",
        },
      };
    case SharingSiteConnection.FAILED:
      return {
        label: "Failed",
        message: {
          tag: "Site error",
          text: "Their site answered with an error. Check again later.",
          tone: "error",
        },
      };
    default:
      return { label: "Checking" };
  }
}

/** The owner's model state as the sharing site reports it; undefined when none is known. */
export function sharedModelStateLabel(state: SharedModelState): string | undefined {
  switch (state) {
    case SharedModelState.READY:
      return "Ready";
    case SharedModelState.SLEEPING:
      return "Asleep, wakes on request";
    case SharedModelState.STARTING:
      return "Starting";
    case SharedModelState.UNAVAILABLE:
      return "Unavailable";
    default:
      return undefined;
  }
}
