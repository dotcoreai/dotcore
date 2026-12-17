import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";

/** What to do with a deployment the service accepted. */
export interface AcceptedDeploymentHandlers {
  /** Shows the deployment at once, ahead of the live watch. */
  applyOverlay: (deployment: ModelDeployment) => void;
  /** Opens the deployment's panel. */
  open: (modelDeploymentId: string) => void;
  /** The failure to throw when the response carries no deployment ID. */
  missingIdMessage: string;
}

/**
 * Takes the deployment a create request returned: checks it has an ID, shows it, and opens its
 * panel. Throws when the response carries no deployment ID.
 */
export function acceptDeployment(
  deployment: ModelDeployment | undefined,
  { applyOverlay, missingIdMessage, open }: AcceptedDeploymentHandlers,
): void {
  if (!deployment?.modelDeploymentId.trim()) throw new Error(missingIdMessage);

  applyOverlay(deployment);
  open(deployment.modelDeploymentId);
}
