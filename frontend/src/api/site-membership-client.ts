import { type Client, createClient, type Transport } from "@connectrpc/connect";

import { createConsoleTransport } from "@/api/console-transport";
import { consoleManagementOrigin } from "@/api/management-origin";
import { SiteMembershipService } from "@/gen/dotcore/site/v1/membership_pb";

export type SiteMembershipClient = Pick<
  Client<typeof SiteMembershipService>,
  "approveJoin" | "cancelJoin" | "rejectJoin" | "removeMachine" | "startJoin" | "watchJoin"
>;

export function createSiteMembershipClient(
  endpoint: string | Transport = consoleManagementOrigin(),
): SiteMembershipClient {
  const generatedClient = createClient(SiteMembershipService, createConsoleTransport(endpoint));

  return {
    approveJoin: (request, options) => generatedClient.approveJoin(request, options),
    cancelJoin: (request, options) => generatedClient.cancelJoin(request, options),
    rejectJoin: (request, options) => generatedClient.rejectJoin(request, options),
    removeMachine: (request, options) => generatedClient.removeMachine(request, options),
    startJoin: (request, options) => generatedClient.startJoin(request, options),
    watchJoin: (request, options) => generatedClient.watchJoin(request, options),
  };
}
