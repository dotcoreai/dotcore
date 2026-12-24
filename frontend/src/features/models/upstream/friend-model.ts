import { Code, ConnectError } from "@connectrpc/connect";

import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";
import type { AlreadyAddedSharedModel } from "@/gen/dotcore/model/v1/service_pb";
import {
  SharedModelState,
  SharingSiteConnection,
  type SharingSiteObservation,
} from "@/gen/dotcore/model/v1/state_pb";
import type { FieldMessage } from "@/lib/field-message";
import { sentence, serviceReason } from "@/lib/mutation-errors";

/** Name of the model source that reaches another site through a model share. */
export const FRIEND_MODEL_NAME = "Friend's model";

/** How the sharing site was last reached: a short label, and what to do when it needs action. */
export interface FriendConnectionView {
  label: string;
  /** What happened and what the operator can do about it; absent when nothing is needed. */
  message?: FieldMessage;
}

/** What the operator entered to add a friend's model. */
export interface FriendModelValues {
  /** The route name the apps and clients call it by. */
  routeName: string;
  shareString: string;
}

/** What adding a friend's model answers. */
export interface AddedFriendModel {
  /** The deployment added, or the one added before. */
  deployment: ModelDeployment;
  /** Set when the same share was already added; nothing was saved. */
  alreadyAdded?: AlreadyAddedSharedModel;
}

/** The friend's model to open: one just added, or one that was added before. */
export type OpenedFriendModel =
  { kind: "added"; deployment: ModelDeployment } | { kind: "existing"; modelDeploymentId: string };

/** Why a share string can't be added, and what to do about it. */
export interface ShareRefusal {
  title: string;
  text: string;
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

/** Why the model service refused to check or add a share string, in the operator's words. */
export function shareRefusal(failure: unknown): ShareRefusal {
  const error = ConnectError.from(failure);
  const reason = refusalReason(error);

  if (error.code === Code.InvalidArgument) {
    return { title: "This share string can't be read", text: sentence(capitalize(reason)) };
  }
  if (reason === "The share was revoked") {
    return { title: "This share was revoked", text: "Ask your friend for a new share string." };
  }
  if (/offline|did not connect/i.test(reason)) {
    return {
      title: "Their site is unreachable",
      text: "Paste the share string again once their site is online.",
    };
  }
  return { title: "This share string can't be added", text: sentence(capitalize(reason)) };
}

// A failed check of the sharing site leads with its summary, before the request details.
const PREFLIGHT_PREFIX = "Upstream endpoint preflight failed: ";

function refusalReason(error: ConnectError): string {
  const reason = serviceReason(error);
  return reason.startsWith(PREFLIGHT_PREFIX)
    ? reason.slice(PREFLIGHT_PREFIX.length).split(";")[0].trim()
    : reason;
}

function capitalize(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}
