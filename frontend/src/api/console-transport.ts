import { Code, ConnectError, type Interceptor, type Transport } from "@connectrpc/connect";
import { createGrpcWebTransport } from "@connectrpc/connect-web";

import { SessionService } from "@/gen/dotcore/access/v1/sessions_pb";
import { type DeveloperSettings, readDeveloperSettings } from "@/lib/console-preferences";

/** Seams of the latency interceptor; each defaults to the production behavior. */
export interface LatencyDependencies {
  /** Draws a number in [0, 1). */
  random?: () => number;
  /** Returns the current developer settings; called once per request. */
  readSettings?: () => DeveloperSettings;
  /** Waits `delayMs`, rejecting with the signal's reason when it aborts first. */
  sleep?: (delayMs: number, signal: AbortSignal) => Promise<void>;
}

/**
 * Creates the gRPC-Web transport every Console API client shares, so cross-cutting request policy
 * such as synthetic latency has one place to live.
 */
export function createConsoleTransport(
  endpoint: string | Transport,
  latency: LatencyDependencies = {},
  session?: SessionAuthorization,
) {
  if (typeof endpoint !== "string") return endpoint;

  const interceptors = [createLatencyInterceptor(latency)];
  if (session) interceptors.unshift(sessionInterceptor(new URL(endpoint).origin, session));
  return createGrpcWebTransport({ baseUrl: endpoint, interceptors });
}

/**
 * Delays each call by a random time within the configured developer range before it is dispatched.
 * Settings are read per call so toggling takes effect without recreating clients. Unary and server
 * stream calls share this path: a stream is delayed once at start and its messages are untouched.
 */
export function createLatencyInterceptor({
  random = Math.random,
  readSettings = readDeveloperSettings,
  sleep = sleepUntilAborted,
}: LatencyDependencies = {}): Interceptor {
  return (next) => async (request) => {
    const { latencyEnabled, latencyMinMs, latencyMaxMs } = readSettings();

    if (latencyEnabled) {
      // The request signal already combines the caller's abort and the call's timeout, so the
      // delay counts against the deadline like real server latency would.
      await sleep(
        latencyMinMs + Math.floor(random() * (latencyMaxMs - latencyMinMs + 1)),
        request.signal,
      );
    }

    return next(request);
  };
}

export interface SessionCredential {
  token: string;
  controller: AbortController;
}

interface SessionAuthorization {
  credential(): SessionCredential | undefined;
  rejected(credential: SessionCredential | undefined): void;
}

function sessionInterceptor(origin: string, session: SessionAuthorization): Interceptor {
  return (next) => async (request) => {
    const sessionMethod =
      request.service.typeName === SessionService.typeName ? request.method.name : undefined;
    if (new URL(request.url).origin !== origin || sessionMethod === "SignIn") return next(request);

    const credential = session.credential();
    if (credential) request.header.set("Authorization", `Bearer ${credential.token}`);

    // Sign-out revokes the credential before returning the result of saving that change.
    if (sessionMethod === "SignOut") return next(request);

    const signal = credential
      ? AbortSignal.any([request.signal, credential.controller.signal])
      : request.signal;
    const onError = (error: unknown): never => {
      if (
        !signal.aborted &&
        !sessionMethod &&
        ConnectError.from(error).code === Code.Unauthenticated
      ) {
        session.rejected(credential);
      }
      throw error;
    };

    try {
      const response = await next({ ...request, signal });
      if (!response.stream) return response;

      const messages = response.message;
      const message = (async function* () {
        try {
          for await (const item of messages) {
            signal.throwIfAborted();
            yield item;
          }
        } catch (error) {
          onError(error);
        }
      })();
      return { ...response, message };
    } catch (error) {
      return onError(error);
    }
  };
}

function sleepUntilAborted(delayMs: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      reject(ConnectError.from(signal.reason));
      return;
    }

    const onAbort = () => {
      clearTimeout(timer);
      reject(ConnectError.from(signal.reason));
    };
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort);
      resolve();
    }, delayMs);

    signal.addEventListener("abort", onAbort, { once: true });
  });
}
