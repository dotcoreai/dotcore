import { type Client, createClient, type Transport } from "@connectrpc/connect";

import { createConsoleTransport } from "@/api/console-transport";
import { consoleManagementOrigin } from "@/api/management-origin";
import { ModelShareService } from "@/gen/dotcore/access/v1/model_shares_pb";

export type ModelShareClient = Pick<
  Client<typeof ModelShareService>,
  "createModelShare" | "revokeModelShare"
>;

/** Creates the model share client against the management origin the console was served with. */
export function createModelShareClient(
  endpoint: string | Transport = consoleManagementOrigin(),
): ModelShareClient {
  const generatedClient = createClient(ModelShareService, createConsoleTransport(endpoint));

  return {
    createModelShare: (request, options) => generatedClient.createModelShare(request, options),
    revokeModelShare: (request, options) => generatedClient.revokeModelShare(request, options),
  };
}
