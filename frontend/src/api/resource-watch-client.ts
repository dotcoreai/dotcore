import { type Client, createClient, type Transport } from "@connectrpc/connect";

import { createConsoleTransport } from "@/api/console-transport";
import { consoleManagementOrigin } from "@/api/management-origin";
import { ResourceWatchService } from "@/gen/dotcore/watch/v1/service_pb";

export type ResourceWatchClient = Pick<Client<typeof ResourceWatchService>, "watchResources">;

export function createResourceWatchClient(
  endpoint: string | Transport = consoleManagementOrigin(),
): ResourceWatchClient {
  const generatedClient = createClient(ResourceWatchService, createConsoleTransport(endpoint));

  return { watchResources: generatedClient.watchResources };
}
