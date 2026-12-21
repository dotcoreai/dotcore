import { type Client, createClient, type Transport } from "@connectrpc/connect";

import { createConsoleTransport } from "@/api/console-transport";
import { consoleManagementOrigin } from "@/api/management-origin";
import { RouteService } from "@/gen/dotcore/inference/v1/routes_pb";

type RouteServiceClient = Pick<
  Client<typeof RouteService>,
  "listRoutes" | "getRoute" | "createRoute" | "replaceRoute" | "deleteRoute"
>;

export interface RouteClient {
  route: RouteServiceClient;
}

export function createRouteClient(
  endpoint: string | Transport = consoleManagementOrigin(),
): RouteClient {
  const transport = createConsoleTransport(endpoint);
  const route = createClient(RouteService, transport);

  return {
    route: {
      listRoutes: route.listRoutes,
      getRoute: route.getRoute,
      createRoute: route.createRoute,
      replaceRoute: route.replaceRoute,
      deleteRoute: route.deleteRoute,
    },
  };
}
