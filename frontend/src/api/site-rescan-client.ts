import { type Client, createClient, type Transport } from "@connectrpc/connect";

import { createConsoleTransport } from "@/api/console-transport";
import { consoleManagementOrigin } from "@/api/management-origin";
import { SiteRescanService } from "@/gen/dotcore/site/v1/rescan_pb";

export type SiteRescanClient = Pick<
  Client<typeof SiteRescanService>,
  "approveRescan" | "cancelRescan" | "rejectRescan" | "startRescan" | "watchRescan"
>;

export function createSiteRescanClient(
  endpoint: string | Transport = consoleManagementOrigin(),
): SiteRescanClient {
  const generatedClient = createClient(SiteRescanService, createConsoleTransport(endpoint));

  return {
    approveRescan: (request, options) => generatedClient.approveRescan(request, options),
    cancelRescan: (request, options) => generatedClient.cancelRescan(request, options),
    rejectRescan: (request, options) => generatedClient.rejectRescan(request, options),
    startRescan: (request, options) => generatedClient.startRescan(request, options),
    watchRescan: (request, options) => generatedClient.watchRescan(request, options),
  };
}
