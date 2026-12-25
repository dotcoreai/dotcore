import { type Client, createClient, type Transport } from "@connectrpc/connect";

import { createConsoleTransport } from "@/api/console-transport";
import { consoleManagementOrigin } from "@/api/management-origin";
import { SiteService } from "@/gen/dotcore/site/v1/service_pb";

export type SiteClient = Pick<
  Client<typeof SiteService>,
  "listConfiguredExecutionTargets" | "updateConsoleSettings"
>;

export function createSiteClient(
  endpoint: string | Transport = consoleManagementOrigin(),
): SiteClient {
  const generatedClient = createClient(SiteService, createConsoleTransport(endpoint));

  return {
    listConfiguredExecutionTargets: (request, options) =>
      generatedClient.listConfiguredExecutionTargets(request, options),
    updateConsoleSettings: (request, options) =>
      generatedClient.updateConsoleSettings(request, options),
  };
}
