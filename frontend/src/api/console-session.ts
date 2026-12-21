import { Code, ConnectError, createClient } from "@connectrpc/connect";

import { createConsoleTransport, type SessionCredential } from "@/api/console-transport";
import { SessionService } from "@/gen/dotcore/access/v1/sessions_pb";
import { getBrowserStorage, type StorageLike } from "@/lib/browser-storage";

type ConsoleAccess =
  | { kind: "checking" | "unavailable" | "disabled" | "signed-in" }
  | { kind: "sign-in"; ended: boolean };

export type ConsoleSession = ReturnType<typeof createConsoleSession>;

/**
 * Keeps the console's access state and the session for its configured site. It verifies saved
 * sessions before opening protected views and cancels work belonging to a session when it ends.
 */
export function createConsoleSession(managementOrigin: string, storage = getBrowserStorage()) {
  const storageKey = `dotcore:console-session:${new URL(managementOrigin).origin}`;
  let credential = makeCredential(readToken(storage, storageKey));
  let signingOut: typeof credential;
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
        if (state.kind !== "signed-in" || credential !== rejected) return;
        const ended = signingOut !== rejected;
        clearCredential();
        publish({ kind: "sign-in", ended });
      },
    },
  );
  const client = createClient(SessionService, transport);

  return {
    transport,
    getState: () => state,
    subscribe(this: void, listener: () => void) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    async check(signal: AbortSignal) {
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
      } catch {
        if (!signal.aborted) publish({ kind: "unavailable" });
      }
    },
    async signIn(this: void, username: string, password: string, signal: AbortSignal) {
      if (state.kind !== "sign-in") return;
      try {
        const { sessionToken } = await client.signIn({ username, password }, { signal });
        if (signal.aborted) return;

        credential = makeCredential(sessionToken);
        if (!credential) return { message: "Sign-in failed. Try again." };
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
      try {
        await client.signOut({});
        if (credential !== current) return;

        clearCredential();
        publish({ kind: "sign-in", ended: false });
      } catch {
        if (credential === current) return "Could not sign out. Try again.";
      } finally {
        signingOut = undefined;
      }
    },
    fetchInference(this: void, input: string, init?: RequestInit) {
      const active = state.kind === "signed-in" ? credential : undefined;
      if (!active) return globalThis.fetch(input, init);

      // Inference is anonymous. A refusal from an upstream is not a console session failure.
      return globalThis.fetch(input, {
        ...init,
        signal: init?.signal
          ? AbortSignal.any([init.signal, active.controller.signal])
          : active.controller.signal,
      });
    },
  };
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
    const wait = /; try again in (\d+)s$/.exec(failure.rawMessage);
    const seconds = Number(wait?.[1]);
    return {
      message: "Too many failed attempts. Wait a moment and try again.",
      retryAfterMs: Number.isSafeInteger(seconds) && seconds > 0 ? seconds * 1_000 : undefined,
    };
  }

  return { message: "Sign-in failed. Try again." };
}
