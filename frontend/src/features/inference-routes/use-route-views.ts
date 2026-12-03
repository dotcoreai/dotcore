import type { InferenceRouteView } from "@/gen/dotcore/inference/v1/routes_pb";
import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";
import {
  type StreamedListKeys,
  useAcceptedMutations,
  useHeld,
} from "@/hooks/use-accepted-mutations";
import { useWatchedModelDeployments, useWatchedRoutes } from "@/resource-watch/resource-watch";

/** The routes and model deployments of the routes page, from the console's resource watch. */
export interface RouteViews {
  /** Shows an accepted route create or replace until the stream shows it. */
  acceptRoute: (view: InferenceRouteView) => void;
  deployments?: ModelDeployment[];
  /** Why the routes could not be loaded, while the watch is down before their first payload. */
  loadError?: string;
  /** Hides a route whose deletion was accepted until the stream no longer lists it. */
  removeRoute: (inferenceRouteId: string) => void;
  /** Absent until the first payload. */
  routes?: InferenceRouteView[];
}

/**
 * Routes and model deployments streamed from the resource watch with accepted route mutations laid
 * over them. While `hold` is set (a route is being edited or saved) the streamed lists stay as they
 * were when the hold began, so a stream update cannot replace the form's route; accepted mutations
 * still show.
 */
export function useRouteViews(hold: boolean): RouteViews {
  const watchedRoutes = useWatchedRoutes();
  const watchedDeployments = useWatchedModelDeployments();
  const routes = useAcceptedMutations(watchedRoutes?.value?.routes, hold, routeKeys);
  const deployments = useHeld(watchedDeployments?.value?.deployments, hold);

  return {
    acceptRoute: routes.accept,
    deployments,
    loadError:
      watchedRoutes?.failed && !watchedRoutes.value
        ? "Loading routes failed: the resource watch is unavailable."
        : undefined,
    removeRoute: routes.remove,
    routes: routes.items,
  };
}

const routeKeys: StreamedListKeys<InferenceRouteView> = {
  generation: (view) => view.route?.generation ?? 0n,
  id: (view) => view.route?.inferenceRouteId,
};
