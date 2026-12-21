import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { EmptySchema } from "@bufbuild/protobuf/wkt";
import { Code, ConnectError } from "@connectrpc/connect";

import type { MetricsClient } from "@/api/metrics-client";
import {
  type RecentInferenceRequest,
  RecentInferenceRequestKeySchema,
  RecentInferenceRequestSchema,
  type RecentInferenceRequestsCoverage,
  RecentInferenceRequestsCoverageSchema,
  RecentInferenceRequestState,
} from "@/gen/dotcore/metrics/v1/inference_request_pb";
import {
  type WatchRecentInferenceRequestsRequest,
  type WatchRecentInferenceRequestsResponse,
  WatchRecentInferenceRequestsResponseSchema,
} from "@/gen/dotcore/metrics/v1/service_pb";

/** Epoch milliseconds the rows of recent request tests count from. */
export const recentEpochMs = Date.UTC(2026, 10, 18, 14, 0);

/**
 * A route or deployment row started `startSeconds` after the test epoch, streaming and in flight
 * unless the given fields say otherwise.
 */
export function recentRequest(
  requestId: string,
  startSeconds: number,
  init: Omit<
    Exclude<MessageInitShape<typeof RecentInferenceRequestSchema>, RecentInferenceRequest>,
    "key" | "startedAt"
  > & { attempt?: number } = {},
): RecentInferenceRequest {
  const { attempt = 0, ...fields } = init;

  return create(RecentInferenceRequestSchema, {
    key: create(RecentInferenceRequestKeySchema, { attempt, requestId }),
    startedAt: timestamp(recentEpochMs + startSeconds * 1000),
    state: RecentInferenceRequestState.PROCESSING,
    streaming: true,
    ...fields,
  });
}

/** A timestamp at epoch milliseconds. */
export function timestamp(epochMs: number) {
  return {
    nanos: (epochMs % 1000) * 1_000_000,
    seconds: BigInt(Math.floor(epochMs / 1000)),
  };
}

/** A duration of milliseconds. */
export function duration(ms: number) {
  return { nanos: (ms % 1000) * 1_000_000, seconds: BigInt(Math.floor(ms / 1000)) };
}

export function snapshotEvent(
  requests: RecentInferenceRequest[],
  {
    coverage,
    sentAtMs,
  }: {
    coverage?: MessageInitShape<typeof RecentInferenceRequestsCoverageSchema>;
    sentAtMs?: number;
  } = {},
): WatchRecentInferenceRequestsResponse {
  return create(WatchRecentInferenceRequestsResponseSchema, {
    event: {
      case: "snapshot",
      value: {
        coverage: create(RecentInferenceRequestsCoverageSchema, coverage ?? {}),
        requests,
      },
    },
    sentAt: sentAtMs === undefined ? undefined : timestamp(sentAtMs),
  });
}

export function upsertEvent(
  request: RecentInferenceRequest,
  sentAtMs?: number,
): WatchRecentInferenceRequestsResponse {
  return create(WatchRecentInferenceRequestsResponseSchema, {
    event: { case: "upsert", value: request },
    sentAt: sentAtMs === undefined ? undefined : timestamp(sentAtMs),
  });
}

export function removedEvent(requestId: string, attempt = 0): WatchRecentInferenceRequestsResponse {
  return create(WatchRecentInferenceRequestsResponseSchema, {
    event: { case: "removed", value: { attempt, requestId } },
  });
}

export function coverageEvent(
  coverage: MessageInitShape<typeof RecentInferenceRequestsCoverageSchema>,
): WatchRecentInferenceRequestsResponse {
  return create(WatchRecentInferenceRequestsResponseSchema, {
    event: { case: "coverage", value: coverage as RecentInferenceRequestsCoverage },
  });
}

export function heartbeatEvent(sentAtMs: number): WatchRecentInferenceRequestsResponse {
  return create(WatchRecentInferenceRequestsResponseSchema, {
    event: { case: "heartbeat", value: create(EmptySchema) },
    sentAt: timestamp(sentAtMs),
  });
}

/**
 * A fake recent requests watch: records every stream opened and its abort signal, and lets a test
 * push events into one stream, end it, or fail it with a code as the server would.
 */
export class FakeRecentRequestsWatch {
  readonly requests: WatchRecentInferenceRequestsRequest[] = [];
  readonly signals: AbortSignal[] = [];
  private readonly streams: FakeStream[] = [];

  watch(): MetricsClient["metrics"]["watchRecentInferenceRequests"] {
    return (request, options) => {
      const stream = new FakeStream();
      this.requests.push(request as WatchRecentInferenceRequestsRequest);
      this.signals.push(options?.signal ?? new AbortController().signal);
      this.streams.push(stream);
      options?.signal?.addEventListener("abort", () => stream.close());

      return stream.messages();
    };
  }

  /** Sends a message on the stream opened at `index`, the latest by default. */
  push(message: WatchRecentInferenceRequestsResponse, index = this.streams.length - 1) {
    this.streams[index]?.push(message);
  }

  /** Ends the latest stream with an error of `code`. */
  fail(code: Code, index = this.streams.length - 1) {
    this.streams[index]?.close(new ConnectError("watch failed", code));
  }
}

/** One open stream: queued messages, then its end or error. */
class FakeStream {
  private readonly queue: WatchRecentInferenceRequestsResponse[] = [];
  private closed: { error?: Error } | undefined;
  private wake: (() => void) | undefined;

  push(message: WatchRecentInferenceRequestsResponse) {
    this.queue.push(message);
    this.wake?.();
  }

  close(error?: Error) {
    this.closed ??= { error };
    this.wake?.();
  }

  async *messages(): AsyncGenerator<WatchRecentInferenceRequestsResponse> {
    for (;;) {
      const next = this.queue.shift();
      if (next) {
        yield next;
      } else if (this.closed) {
        if (this.closed.error) throw this.closed.error;
        return;
      } else {
        await new Promise<void>((resolve) => (this.wake = resolve));
      }
    }
  }
}
