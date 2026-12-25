import { type Client, createClient, type Transport } from "@connectrpc/connect";

import { createConsoleTransport } from "@/api/console-transport";
import { consoleManagementOrigin } from "@/api/management-origin";
import { MetricsService } from "@/gen/dotcore/metrics/v1/service_pb";

type MetricsServiceClient = Pick<
  Client<typeof MetricsService>,
  "listMetricDescriptors" | "watchMetrics" | "watchRecentInferenceRequests"
>;

export interface MetricsClient {
  metrics: MetricsServiceClient;
}

export function createMetricsClient(
  endpoint: string | Transport = consoleManagementOrigin(),
): MetricsClient {
  const transport = createConsoleTransport(endpoint);
  const metrics = createClient(MetricsService, transport);

  return {
    metrics: {
      listMetricDescriptors: metrics.listMetricDescriptors,
      watchMetrics: metrics.watchMetrics,
      watchRecentInferenceRequests: metrics.watchRecentInferenceRequests,
    },
  };
}
