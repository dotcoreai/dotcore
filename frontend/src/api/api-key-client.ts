import { type Client, createClient, type Transport } from "@connectrpc/connect";

import { ApiKeyService } from "@/gen/dotcore/access/v1/api_keys_pb";

export type ApiKeyClient = Client<typeof ApiKeyService>;

/** Manages inference keys through the console's management transport. */
export function createApiKeyClient(transport: Transport): ApiKeyClient {
  return createClient(ApiKeyService, transport);
}
