import { type Client, createClient } from "@connectrpc/connect";

import { createConsoleTransport } from "@/api/console-transport";
import { resolveManagementOrigin } from "@/api/management-origin";
import { ModelShareService } from "@/gen/dotcore/access/v1/model_shares_pb";

export type ModelShareClient = Pick<
  Client<typeof ModelShareService>,
  "createModelShare" | "revokeModelShare"
>;

const modelShareServerUrl = resolveManagementOrigin(
  import.meta.env.VITE_DOTCORE_MANAGEMENT_ORIGIN,
  {
    allowTestFallback: import.meta.env.MODE === "test",
    allowViteFallback: import.meta.env.DEV || import.meta.env.MODE === "test",
  },
);

/** Creates the model share client against the management origin the console was served with. */
export function createModelShareClient(baseUrl = modelShareServerUrl): ModelShareClient {
  const generatedClient = createClient(ModelShareService, createConsoleTransport(baseUrl));

  return {
    createModelShare: (request, options) => generatedClient.createModelShare(request, options),
    revokeModelShare: (request, options) => generatedClient.revokeModelShare(request, options),
  };
}
