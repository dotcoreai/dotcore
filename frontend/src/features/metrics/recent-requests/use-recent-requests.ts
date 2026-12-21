import { Code } from "@connectrpc/connect";
import { useEffect, useState } from "react";

import type { MetricsClient } from "@/api/metrics-client";
import type { WatchRecentInferenceRequestsResponse } from "@/gen/dotcore/metrics/v1/service_pb";
import { createPollTimer } from "@/lib/poll-timer";
import { runStreamLoop } from "@/lib/stream-loop";
import { timing } from "@/lib/timing";

import {
  applyRecentRequestsEvent,
  type RecentRequests,
  type RecentRequestsScope,
} from "./recent-requests";

/**
 * The connection of a recent requests watch: waiting for its first snapshot, following live
 * changes, reconnecting with the last rows kept in view, or unavailable for good, such as when the
 * scope doesn't exist or the server doesn't serve the read.
 */
type RecentRequestsConnection = "connecting" | "live" | "reconnecting" | "unavailable";

/** A recent requests watch: its connection and, once a snapshot arrived, the rows it holds. */
export interface RecentRequestsRead {
  connection: RecentRequestsConnection;
  requests: RecentRequests | undefined;
}

/**
 * Watches one scope's recent requests while mounted, in one stream. Each open starts with a
 * snapshot that replaces every row held, so a reconnect never keeps rows the server dropped. A
 * dropped stream reopens with backoff and closes while the page is hidden. Retained rows stay out
 * of date until the next snapshot. A rejected scope or an unserved read stops for good, and
 * changing the scope drops the previous scope's rows at once.
 */
export function useRecentRequests(
  client: MetricsClient,
  scope: RecentRequestsScope,
): RecentRequestsRead {
  const { id, kind } = scope;
  const scopeKey = `${kind}:${id}`;
  const [state, setState] = useState<RecentRequestsRead & { scopeKey: string }>();

  useEffect(() => {
    let held: RecentRequests | undefined;
    let awaitingSnapshot = true;
    let disposed = false;
    const publish = (connection: RecentRequestsConnection) => {
      if (!disposed) setState({ connection, requests: held, scopeKey });
    };

    const stop = runStreamLoop<WatchRecentInferenceRequestsResponse>({
      onFailure: (_error, terminal) => publish(terminal ? "unavailable" : "reconnecting"),
      onMessage: (response, markLive) => {
        if (response.event.case === "snapshot") {
          awaitingSnapshot = false;
          markLive();
        }
        if (awaitingSnapshot) return;

        held = applyRecentRequestsEvent(held, response, Date.now());
        if (held) publish("live");
      },
      open: (signal) => {
        awaitingSnapshot = true;
        if (held) publish("reconnecting");

        return client.metrics.watchRecentInferenceRequests(
          {
            scope: {
              case: kind === "route" ? "inferenceRouteId" : "modelDeploymentId",
              value: id,
            },
          },
          { signal },
        );
      },
      terminalCodes,
    });

    return () => {
      disposed = true;
      stop();
    };
  }, [client, id, kind, scopeKey]);

  // Another scope's rows never show, not even for the render before the new stream answers.
  if (state?.scopeKey !== scopeKey) return { connection: "connecting", requests: undefined };

  return { connection: state.connection, requests: state.requests };
}

/**
 * The site manager's current time, by the offset its watch measured, moving on each tick while
 * `ticking` and the page is visible, so in-flight rows count their elapsed time locally.
 */
export function useServerNow(clockOffsetMs: number, ticking: boolean): number {
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    if (!ticking) return;

    const timer = createPollTimer(
      () => {
        setNow(Date.now());
        timer.arm(timing().liveElapsedTickMs);
      },
      { onVisible: () => timer.arm(0) },
    );
    // The first tick reads the clock at once, since the last one may be long past.
    timer.arm(0);
    return () => timer.dispose();
  }, [ticking]);

  return now + clockOffsetMs;
}

/**
 * Errors every reopen would hit again: an invalid or missing scope, or a server that doesn't serve
 * the read.
 */
const terminalCodes: readonly Code[] = [Code.InvalidArgument, Code.NotFound, Code.Unimplemented];
