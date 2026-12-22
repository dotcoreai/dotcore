import { beforeEach, describe, expect, it, vi } from "vitest";

const { createGrpcWebTransport, createClient, metricsService } = vi.hoisted(() => {
  const metricsService = {
    listMetricDescriptors: vi.fn(),
    watchMetrics: vi.fn(),
    watchRecentInferenceRequests: vi.fn(),
  };

  return {
    createGrpcWebTransport: vi.fn(() => ({}) as never),
    createClient: vi.fn(() => metricsService),
    metricsService,
  };
});

vi.mock("@connectrpc/connect-web", () => ({ createGrpcWebTransport }));
vi.mock("@connectrpc/connect", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@connectrpc/connect")>()),
  createClient,
}));

const baseUrl = "http://192.0.2.10:6207";

describe("Metrics client", () => {
  beforeEach(() => {
    vi.resetModules();
    vi.clearAllMocks();
  });

  it("creates a MetricsService client over the shared console transport", async () => {
    const { MetricsService } = await import("@/gen/dotcore/metrics/v1/service_pb");
    const { createMetricsClient } = await import("./metrics-client");
    const client = createMetricsClient(baseUrl);
    const request = { query: { metric: "node.host.memory.total" } };
    metricsService.watchMetrics.mockReturnValue("stream");

    expect(client.metrics.watchMetrics(request as never)).toBe("stream");

    expect(createGrpcWebTransport).toHaveBeenCalledWith({
      baseUrl,
      interceptors: [expect.any(Function)],
    });
    expect(createClient).toHaveBeenCalledWith(MetricsService, expect.anything());
    expect(metricsService.watchMetrics).toHaveBeenCalledWith(request);
  });

  it("watches one scope's recent inference requests through the same service", async () => {
    const { createMetricsClient } = await import("./metrics-client");
    const client = createMetricsClient(baseUrl);
    const request = { scope: { case: "inferenceRouteId" as const, value: "route-a" } };
    metricsService.watchRecentInferenceRequests.mockReturnValue("requests");

    expect(client.metrics.watchRecentInferenceRequests(request)).toBe("requests");
    expect(metricsService.watchRecentInferenceRequests).toHaveBeenCalledWith(request);
  });
});
