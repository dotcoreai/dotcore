import { modelDeploymentPresentationName } from "@/domain/model-projection";
import type { InferenceRouteView } from "@/gen/dotcore/inference/v1/routes_pb";
import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";

import type { ShareableModel } from "./model-share-dialog";

/** The local model deployments a route reaches, each with those routes, as the dialog offers them. */
export function shareableModelsOf(
  deployments: readonly ModelDeployment[],
  routes: readonly InferenceRouteView[],
): ShareableModel[] {
  return deployments.flatMap((deployment) => {
    if (deployment.snapshot?.source.case !== "local") return [];

    const reaching = routes.flatMap((view) =>
      view.route?.fallbackGroups.some((group) =>
        group.modelDeploymentIds.includes(deployment.modelDeploymentId),
      )
        ? [{ inferenceRouteId: view.route.inferenceRouteId, name: view.route.name }]
        : [],
    );
    return reaching.length
      ? [
          {
            id: deployment.modelDeploymentId,
            name: modelDeploymentPresentationName(deployment),
            routes: reaching,
          },
        ]
      : [];
  });
}
