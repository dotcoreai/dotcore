import type { ModelShare } from "@/gen/dotcore/access/v1/model_shares_pb";
import type { StatusProjection } from "@/lib/status-projection";

/**
 * Where a model share stands with the friend it was made for: waiting until the friend's site adds
 * it, added once it has, and revoked once the owner ends it, whether or not it was added.
 */
export type ModelShareState = "added" | "revoked" | "waiting";

/** The state of a share from its recorded times. */
export function modelShareState(share: ModelShare): ModelShareState {
  if (share.revokedAt) return "revoked";
  return share.acceptedAt ? "added" : "waiting";
}

/** The status every console surface renders for a share state. */
export function modelShareStatus(state: ModelShareState): StatusProjection {
  return modelShareStatuses[state];
}

const modelShareStatuses: Record<ModelShareState, StatusProjection> = {
  added: { label: "Added", tone: "success" },
  revoked: { label: "Revoked", tone: "neutral" },
  waiting: { label: "Waiting", tone: "info" },
};
