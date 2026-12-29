import { Code, ConnectError, createClient } from "@connectrpc/connect";

import { createConsoleTransport, type SessionCredential } from "@/api/console-transport";
import { consoleInferenceOrigin } from "@/api/inference-origin";
import { SessionService } from "@/gen/dotcore/access/v1/sessions_pb";
import { getBrowserStorage, type StorageLike } from "@/lib/browser-storage";

type ConsoleAccess =
  | { kind: "checking" | "disabled" | "signed-in" }
  | { kind: "unavailable"; addressRefused: boolean }
  | { kind: "sign-in"; ended: boolean; signOutWarning?: string };

export type ConsoleSession = ReturnType<typeof createConsoleSession>;

/**
 * Keeps the console's access state and the session for its configured site. It verifies saved
 * sessions before opening protected views and cancels work belonging to a session when it ends.
 */
export function createConsoleSession(managementOrigin: string, storage = getBrowserStorage()) {
  const inferenceOrigin = consoleInferenceOrigin();
  const storageKey = `dotcore:console-session:${new URL(managementOrigin).origin}`;
  let credential = makeCredential(readToken(storage, storageKey));
  let signingOut: typeof credential;
  let statusSignal: AbortSignal | undefined;
  let state: ConsoleAccess = { kind: "checking" };
  const listeners = new Set<() => void>();

  const publish = (next: ConsoleAccess) => {
    state = next;
    for (const listener of listeners) listener();
  };

  const clearCredential = () => {
    if (!credential) return;
    const old = credential;
    credential = undefined;
    old.controller.abort();
    // A later sign-in in another tab may have replaced the saved session.
    if (readToken(storage, storageKey) === old.token) storeToken(storage, storageKey);
  };

  const transport = createConsoleTransport(
    managementOrigin,
    {},
    {
      credential: () => credential,
      rejected: (rejected) => {
        if (credential !== rejected) return;
        if (!rejected) {
          // The first refusal gates the console while status is read; later refusals share it.
          if (state.kind === "disabled" && statusSignal && !statusSignal.aborted) {
            void check(statusSignal);
          }
          return;
        }
        if (state.kind !== "signed-in") return;
        const ended = signingOut !== rejected;
        clearCredential();
        publish({ kind: "sign-in", ended });
      },
    },
  );
  const client = createClient(SessionService, transport);

  const check = async (signal: AbortSignal) => {
    statusSignal = signal;
    publish({ kind: "checking" });
    try {
      const status = await client.getSignInStatus({}, { signal });
      if (signal.aborted) return;

      if (status.authenticationDisabled) {
        clearCredential();
        publish({ kind: "disabled" });
      } else if (status.signedIn && credential) {
        publish({ kind: "signed-in" });
      } else {
        const ended = credential !== undefined;
        clearCredential();
        publish({ kind: "sign-in", ended });
      }
    } catch (error) {
      if (signal.aborted) return;
      const failure = ConnectError.from(error);
      publish({
        kind: "unavailable",
        addressRefused:
          failure.code === Code.PermissionDenied &&
          failure.metadata.get("dotcore-address-refused") === "true",
      });
    }
  };

  return {
    transport,
    inferenceOrigin,
    getState: () => state,
    subscribe(this: void, listener: () => void) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    check,
    async signIn(this: void, username: string, password: string, signal: AbortSignal) {
      if (state.kind !== "sign-in") return;
      try {
        const { sessionToken } = await client.signIn({ username, password }, { signal });
        if (signal.aborted) return;

        credential = makeCredential(sessionToken);
        if (!credential) return { message: "Sign-in failed. Try again." };
        signingOut = undefined;
        storeToken(storage, storageKey, credential.token);
        publish({ kind: "signed-in" });
      } catch (error) {
        if (!signal.aborted) return signInFailure(error);
      }
    },
    async signOut(this: void) {
      if (state.kind !== "signed-in" || !credential || signingOut) return;
      const current = credential;
      signingOut = current;

      const finish = (signOutWarning?: string) => {
        if (signingOut !== current || (credential !== current && state.kind !== "sign-in")) return;
        clearCredential();
        publish({ kind: "sign-in", ended: false, signOutWarning });
      };

      try {
        await client.signOut({});
        finish();
      } catch (error) {
        if (signingOut !== current) return;

        const failure = ConnectError.from(error);
        if (failure.metadata.get("dotcore-sign-out-persistence") === "failed") {
          finish(
            "The site could not save your sign-out. The session may become active again if the site restarts.",
          );
        } else if (failure.code === Code.Unauthenticated) {
          finish();
        } else if (credential === current) {
          return "Could not sign out. Try again.";
        } else {
          finish("Could not confirm sign-out.");
        }
      } finally {
        if (signingOut === current) signingOut = undefined;
      }
    },
    fetchInference(this: void, input: string, init?: RequestInit) {
      const active = state.kind === "signed-in" ? credential : undefined;
      const target = active && inferenceTarget(input, inferenceOrigin);
      const headers = new Headers(init?.headers);
      if (active && target) headers.set("Authorization", `Bearer ${active.token}`);
      else headers.delete("Authorization");

      const sessionSignal = active?.controller.signal;
      // Fetch the URL we checked and never carry the session through a redirect.
      return globalThis.fetch(target ?? input, {
        ...init,
        headers,
        credentials: "omit",
        redirect: target ? "error" : init?.redirect,
        signal:
          sessionSignal && init?.signal
            ? AbortSignal.any([init.signal, sessionSignal])
            : (sessionSignal ?? init?.signal),
      });
    },
  };
}

function inferenceTarget(input: string, origin: string): string | undefined {
  try {
    const url = new URL(input);
    if ((url.protocol === "https:" || url.protocol === "http:") && url.origin === origin) {
      return url.href;
    }
  } catch {
    // Relative and invalid inputs are left to fetch without a session.
  }
}

function makeCredential(token: string | undefined): SessionCredential | undefined {
  return token ? { token, controller: new AbortController() } : undefined;
}

function readToken(storage: StorageLike | undefined, key: string) {
  try {
    return storage?.getItem(key) || undefined;
  } catch {
    return undefined;
  }
}

function storeToken(storage: StorageLike | undefined, key: string, token?: string) {
  try {
    if (token) storage?.setItem(key, token);
    else storage?.removeItem(key);
  } catch {
    // A browser that denies storage can still sign in for the current page.
  }
}

function signInFailure(error: unknown): { message: string; retryAfterMs?: number } {
  const failure = ConnectError.from(error);
  if (failure.code === Code.Unauthenticated) return { message: "Wrong username or password." };

  if (failure.code === Code.ResourceExhausted) {
    const retryAfter = failure.metadata.get("retry-after");
    const retryAfterMs = retryAfter && /^\d+$/.test(retryAfter) ? Number(retryAfter) * 1_000 : 0;
    return {
      message: "Too many failed attempts. Wait a moment and try again.",
      retryAfterMs:
        Number.isSafeInteger(retryAfterMs) && retryAfterMs > 0 ? retryAfterMs : undefined,
    };
  }

  return { message: "Sign-in failed. Try again." };
}
