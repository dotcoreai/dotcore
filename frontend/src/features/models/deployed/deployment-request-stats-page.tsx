import { useMemo } from "react";
import { useParams } from "react-router-dom";

import { ModelsSectionIcon } from "@/components/ui/section-icons";
import { deploymentLabel } from "@/domain/route-projection";
import {
  RequestCounterpart,
  RequestStatsPage,
} from "@/features/metrics/recent-requests/request-stats-page";
import { deploymentRequestCards } from "@/features/metrics/request-card-specs";
import { useWatchedModelDeployments, useWatchedRoutes } from "@/resource-watch/resource-watch";

/**
 * A model deployment's request stats page: its request cards, measured per attempt, and its
 * attempts from every route that dispatched to it, each naming that route.
 */
export function DeploymentRequestStatsPage() {
  const { modelDeploymentId = "" } = useParams();
  const deployments = useWatchedModelDeployments()?.value?.deployments;
  const routes = useWatchedRoutes()?.value?.routes;
  const specs = useMemo(() => deploymentRequestCards(modelDeploymentId), [modelDeploymentId]);
  const scope = useMemo(
    () => ({ id: modelDeploymentId, kind: "deployment" as const }),
    [modelDeploymentId],
  );
  const deployment = deployments?.find((entry) => entry.modelDeploymentId === modelDeploymentId);
  const names = new Map(
    (routes ?? []).flatMap((view) =>
      view.route ? [[view.route.inferenceRouteId, view.route.name] as const] : [],
    ),
  );

  return (
    <RequestStatsPage
      counterpart={(row) => (
        <RequestCounterpart
          colorKey={row.inferenceRouteId}
          known={routes !== undefined}
          name={names.get(row.inferenceRouteId)}
        />
      )}
      icon={ModelsSectionIcon}
      key={modelDeploymentId}
      scope={scope}
      specs={specs}
      subject={
        deployments === undefined
          ? undefined
          : deployment
            ? { colorKey: modelDeploymentId, name: deploymentLabel(deployment) }
            : "missing"
      }
    />
  );
}
