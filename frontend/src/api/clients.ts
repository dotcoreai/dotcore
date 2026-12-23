import { createContext, useContext } from "react";

import { type ApiKeyClient, createApiKeyClient } from "@/api/api-key-client";
import { type ApplicationClient, createApplicationClient } from "@/api/application-client";
import { type ChatClient, createChatClient } from "@/api/chat-client";
import type { ConsoleSession } from "@/api/console-session";
import { createDecisionClient, type DecisionClient } from "@/api/decision-client";
import {
  createDiagnosticLogOperations,
  type DiagnosticLogOperations,
} from "@/api/diagnostic-log-client";
import { createMetricsClient, type MetricsClient } from "@/api/metrics-client";
import { createModelClient, type ModelClient } from "@/api/model-client";
import { createModelShareClient, type ModelShareClient } from "@/api/model-share-client";
import { createResourceWatchClient, type ResourceWatchClient } from "@/api/resource-watch-client";
import { createRouteClient, type RouteClient } from "@/api/route-client";
import { createSchedulingClient, type SchedulingClient } from "@/api/scheduling-client";
import { createSiteClient, type SiteClient } from "@/api/site-client";
import {
  createSiteMembershipClient,
  type SiteMembershipClient,
} from "@/api/site-membership-client";
import { createSiteRescanClient, type SiteRescanClient } from "@/api/site-rescan-client";

/**
 * Every API client the console uses, one per backend service. Pages and providers read them from
 * the clients context, so the app supplies the production clients once and tests supply fakes.
 */
export interface ConsoleClients {
  apiKeyClient: ApiKeyClient;
  applicationClient: ApplicationClient;
  chatClient: ChatClient;
  decisionClient: DecisionClient;
  diagnosticLogOperations: DiagnosticLogOperations;
  metricsClient: MetricsClient;
  modelClient: ModelClient;
  modelShareClient: ModelShareClient;
  resourceWatchClient: ResourceWatchClient;
  routeClient: RouteClient;
  schedulingClient: SchedulingClient;
  siteClient: SiteClient;
  siteMembershipClient: SiteMembershipClient;
  siteRescanClient: SiteRescanClient;
}

export const ClientsContext = createContext<ConsoleClients | undefined>(undefined);

/** Creates the production clients, each talking to the backend the console was served with. */
export function createConsoleClients(session: ConsoleSession): ConsoleClients {
  const { inferenceOrigin } = session;
  return {
    apiKeyClient: createApiKeyClient(session.transport),
    applicationClient: createApplicationClient(session.transport),
    chatClient: createChatClient(inferenceOrigin, session.fetchInference),
    decisionClient: createDecisionClient(inferenceOrigin, session.fetchInference),
    diagnosticLogOperations: createDiagnosticLogOperations(session.transport),
    metricsClient: createMetricsClient(session.transport),
    modelClient: createModelClient(session.transport),
    modelShareClient: createModelShareClient(session.transport),
    resourceWatchClient: createResourceWatchClient(session.transport),
    routeClient: createRouteClient(session.transport),
    schedulingClient: createSchedulingClient(session.transport),
    siteClient: createSiteClient(session.transport),
    siteMembershipClient: createSiteMembershipClient(session.transport),
    siteRescanClient: createSiteRescanClient(session.transport),
  };
}

/** Reads the console's API clients from the nearest clients provider. */
export function useClients(): ConsoleClients {
  const clients = useContext(ClientsContext);
  if (!clients) throw new Error("useClients must be used inside ClientsProvider.");
  return clients;
}
