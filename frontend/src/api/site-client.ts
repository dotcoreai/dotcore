import { type Client, Code, ConnectError, createClient, type Transport } from "@connectrpc/connect";

import { createConsoleTransport } from "@/api/console-transport";
import { consoleManagementOrigin } from "@/api/management-origin";
import { SiteService } from "@/gen/dotcore/site/v1/service_pb";

export type SiteClient = Pick<
  Client<typeof SiteService>,
  | "getHuggingFaceTokenStatus"
  | "listConfiguredExecutionTargets"
  | "updateConsoleSettings"
  | "updateHuggingFaceToken"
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
    getHuggingFaceTokenStatus: (request, options) =>
      generatedClient.getHuggingFaceTokenStatus(request, options),
    updateHuggingFaceToken: (request, options) =>
      generatedClient.updateHuggingFaceToken(request, options),
  };
}

/** Classifies a rejected token update without retaining its error or request details. */
export function classifyHuggingFaceTokenUpdateError(error: unknown) {
  const failure = ConnectError.from(error);
  if (failure.metadata.get("dotcore-hugging-face-token-persistence") === "failed") {
    return "persistence";
  }
  return failure.code === Code.InvalidArgument ? "invalid" : "unconfirmed";
}
