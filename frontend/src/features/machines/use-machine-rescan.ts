import { ConnectError } from "@connectrpc/connect";
import { useCallback, useEffect, useState } from "react";

import type { SiteRescanClient } from "@/api/site-rescan-client";
import type {
  RescanAttemptOutcome,
  RescanProposal,
  RescanState,
  StartRescanResponse,
} from "@/gen/dotcore/site/v1/rescan_pb";

/**
 * What the console knows about one node re-scan: its invitation, the latest state the manager
 * reported, the answers that ended without a replacement, and why it can't continue.
 */
export interface MachineRescanSession {
  /** The started re-scan; absent while it starts. */
  started?: StartRescanResponse;
  /** When the re-scan started, to size the countdown against its whole lifetime. */
  startedAt?: Date;
  /** The latest state the manager reported. */
  state?: RescanState;
  /** The latest proposal that asked for a decision, kept to name the node once the re-scan ends. */
  proposal?: RescanProposal;
  /** Every answer that ended without a replacement, oldest first, each once. */
  attempts: RescanAttemptOutcome[];
  /** Why the re-scan could not start or the watch broke off. */
  error?: string;
}

/**
 * Starts a re-scan invitation for `nodeId` on mount and follows it until a final state. Unmounting
 * before a final state cancels the re-scan, so closing the dialog never leaves an open invitation.
 * `restart` starts a new invitation, which replaces the node's re-scan still pending on the manager.
 */
export function useMachineRescan(
  client: SiteRescanClient,
  nodeId: string,
): { restart: () => void; session: MachineRescanSession } {
  const [attempt, setAttempt] = useState(0);
  const [session, setSession] = useState<MachineRescanSession>(newSession);

  useEffect(() => {
    const abort = new AbortController();
    let rescanId: string | undefined;
    let ended = false;

    async function follow() {
      try {
        const started = await client.startRescan({ nodeId }, { signal: abort.signal });
        rescanId = started.rescanId;
        setSession((current) => ({ ...current, started, startedAt: new Date() }));

        for await (const message of client.watchRescan({ rescanId }, { signal: abort.signal })) {
          if (message.event.case !== "state") continue;

          const state = message.event.value;
          ended = isFinal(state);
          setSession((current) => ({
            ...current,
            state,
            attempts: withAttempt(current.attempts, state),
            proposal:
              state.state.case === "awaitingApproval"
                ? state.state.value.proposal
                : current.proposal,
          }));
          if (ended) return;
        }

        if (!abort.signal.aborted) {
          setSession((current) => ({ ...current, error: "Lost the connection to the manager." }));
        }
      } catch (error) {
        if (abort.signal.aborted) return;
        setSession((current) => ({ ...current, error: ConnectError.from(error).rawMessage }));
      }
    }

    void follow();

    return () => {
      abort.abort();
      if (rescanId && !ended) void client.cancelRescan({ rescanId }).catch(() => undefined);
    };
  }, [client, nodeId, attempt]);

  const restart = useCallback(() => {
    setSession(newSession());
    setAttempt((current) => current + 1);
  }, []);

  return { restart, session };
}

function newSession(): MachineRescanSession {
  return { attempts: [] };
}

// The watch reports only the latest answer, so the time it carries tells a new answer from a state
// repeated after another change.
function withAttempt(attempts: RescanAttemptOutcome[], state: RescanState): RescanAttemptOutcome[] {
  const latest = state.state.case === "waiting" ? state.state.value.lastAttempt : undefined;
  if (!latest) return attempts;

  const seen = attempts.some((attempt) => attemptTimeKey(attempt) === attemptTimeKey(latest));
  return seen ? attempts : [...attempts, latest];
}

function attemptTimeKey(attempt: RescanAttemptOutcome): string {
  return `${attempt.at?.seconds ?? 0}:${attempt.at?.nanos ?? 0}`;
}

function isFinal(state: RescanState): boolean {
  switch (state.state.case) {
    case "committed":
    case "cancelled":
    case "noOp":
    case "expired":
    case "failed":
      return true;
    default:
      return false;
  }
}
