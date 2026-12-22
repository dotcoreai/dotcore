import { useMemo } from "react";
import { useParams } from "react-router-dom";

import { RoutesSectionIcon } from "@/components/ui/section-icons";
import { deploymentLabel } from "@/domain/route-projection";
import {
  RequestCounterpart,
  RequestStatsPage,
} from "@/features/metrics/recent-requests/request-stats-page";
import { routeRequestCards } from "@/features/metrics/request-card-specs";
import { useWatchedModelDeployments, useWatchedRoutes } from "@/resource-watch/resource-watch";

/**
 * An inference route's request stats page: the route's request cards and its public requests,
 * each naming the deployment its current or last attempt went to.
 */
export function RouteRequestStatsPage() {
  const { inferenceRouteId = "" } = useParams();
  const routes = useWatchedRoutes()?.value?.routes;
  const deployments = useWatchedModelDeployments()?.value?.deployments;
  const specs = useMemo(() => routeRequestCards(inferenceRouteId), [inferenceRouteId]);
  const scope = useMemo(
    () => ({ id: inferenceRouteId, kind: "route" as const }),
    [inferenceRouteId],
  );
  const route = routes?.find((view) => view.route?.inferenceRouteId === inferenceRouteId)?.route;
  const names = new Map(
    (deployments ?? []).map((deployment) => [
      deployment.modelDeploymentId,
      deploymentLabel(deployment),
    ]),
  );

  return (
    <RequestStatsPage
      counterpart={(row) =>
        row.modelDeploymentId ? (
          <RequestCounterpart
            colorKey={row.modelDeploymentId}
            known={deployments !== undefined}
            name={names.get(row.modelDeploymentId)}
          />
        ) : undefined
      }
      icon={RoutesSectionIcon}
      key={inferenceRouteId}
      scope={scope}
      specs={specs}
      subject={
        routes === undefined
          ? undefined
          : route
            ? { colorKey: inferenceRouteId, name: route.name }
            : "missing"
      }
    />
  );
}
