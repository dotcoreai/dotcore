import { create, fromBinary, toBinary } from "@bufbuild/protobuf";
import { Code, createClient } from "@connectrpc/connect";
import { encodeEnvelope } from "@connectrpc/connect/protocol";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter, useLocation } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";

import { createConsoleClients } from "@/api/clients";
import { createConsoleSession } from "@/api/console-session";
import { ConsoleAccessGate } from "@/app/console-access-gate";
import { ConsoleHeader } from "@/app/console-header";
import { SidebarProvider } from "@/components/ui/sidebar";
import {
  GetSignInStatusResponseSchema,
  SignInRequestSchema,
  SignInResponseSchema,
  SignOutResponseSchema,
} from "@/gen/dotcore/access/v1/sessions_pb";
import { SiteService } from "@/gen/dotcore/site/v1/service_pb";
import { ResourceWatchService } from "@/gen/dotcore/watch/v1/service_pb";
import { productionTiming, setTiming } from "@/lib/timing";
import { setTestBrowserUrl } from "@/test/browser-location";
import { useFakeTimersWithWaits } from "@/test/fake-timers";
import { clientsWrapper } from "@/test/render-with-clients";
import { setupUser } from "@/test/user";
import { ThemeProvider } from "@/theme/theme-provider";

const management = "http://example.test:7000";
const inference = "http://example.test:7001";
const originalToken = "fixture.session";
const destination = "/models/shares?view=list#route";

describe("the console access gate", () => {
  it("does not mount protected content before sign-in, then restores the exact destination", async () => {
    const server = fakeSite();
    const app = openConsole();

    expect(screen.queryByText(destination)).not.toBeInTheDocument();
    const username = await screen.findByRole("textbox", { name: "Username" });
    expect(server.calls).toEqual([
      { name: "GetSignInStatus", authorization: null, redirect: "error" },
    ]);

    await app.user.type(username, "admin");
    await app.user.type(screen.getByLabelText("Password"), "test password");
    await app.user.click(screen.getByRole("button", { name: "Sign in" }));

    expect(await screen.findByText(destination)).toBeVisible();
    expect(server.calls.at(-1)).toEqual({
      name: "SignIn",
      authorization: null,
      redirect: "error",
    });

    app.unmount();
    openConsole();
    expect(screen.queryByText(destination)).not.toBeInTheDocument();
    expect(await screen.findByText(destination)).toBeVisible();
    expect(server.calls.at(-1)).toEqual({
      name: "GetSignInStatus",
      authorization: `Bearer ${originalToken}`,
      redirect: "error",
    });
  });

  it("never reuses a saved management bearer at another port", async () => {
    const server = fakeSite();
    const first = openConsole();
    await signIn(first.user);
    first.unmount();

    openConsole("http://example.test:17000");
    expect(await screen.findByRole("heading", { name: "Sign in" })).toBeVisible();
    expect(server.calls.at(-1)).toEqual({
      name: "GetSignInStatus",
      authorization: null,
      redirect: "error",
    });
    expect(window.localStorage.length).toBe(1);
  });

  it("keeps wrong credentials on the sign-in screen and does not persist a password", async () => {
    const server = fakeSite();
    const { user } = openConsole();
    await user.type(await screen.findByRole("textbox", { name: "Username" }), "wrong");
    await user.type(screen.getByLabelText("Password"), "not a valid test password");
    await user.click(screen.getByRole("button", { name: "Sign in" }));

    expect(await screen.findByText("Wrong username or password.")).toBeVisible();
    expect(screen.queryByText(destination)).not.toBeInTheDocument();
    expect(screen.getByLabelText("Password")).toHaveValue("");
    expect(window.localStorage.length).toBe(0);
    expect(server.calls.at(-1)?.authorization).toBeNull();
  });

  it("shows the server's wait and re-enables sign-in at its deadline", async () => {
    setTiming(productionTiming);
    useFakeTimersWithWaits();
    const server = fakeSite({
      throttle: grpcFailure(Code.ResourceExhausted, "Some unrelated wording", {
        "retry-after": "2",
      }),
    });
    const { user } = openConsole();
    await user.type(await screen.findByRole("textbox", { name: "Username" }), "admin");
    await user.type(screen.getByLabelText("Password"), "test password");
    await user.click(screen.getByRole("button", { name: "Sign in" }));

    expect(await screen.findByRole("button", { name: "Try again in 2s" })).toHaveAttribute(
      "aria-disabled",
      "true",
    );
    await act(async () => vi.advanceTimersByTimeAsync(1_000));
    expect(screen.getByRole("button", { name: "Try again in 1s" })).toHaveAttribute(
      "aria-disabled",
      "true",
    );
    await act(async () => vi.advanceTimersByTimeAsync(999));
    expect(screen.getByRole("button", { name: "Try again in 1s" })).toHaveAttribute(
      "aria-disabled",
      "true",
    );
    await act(async () => vi.advanceTimersByTimeAsync(1));
    expect(screen.getByRole("button", { name: "Sign in" })).not.toHaveAttribute(
      "aria-disabled",
      "true",
    );
    expect(server.calls.filter(({ name }) => name === "SignIn")).toHaveLength(1);
  });

  it.each([undefined, "0", "0.5", "+2", "2e1", "2, 3", "99999999999999999999"])(
    "uses the generic slowdown message with invalid retry metadata (%s)",
    async (retryAfter) => {
      fakeSite({
        throttle: grpcFailure(
          Code.ResourceExhausted,
          "Too many failed sign-ins from this address; try again in 2s",
          retryAfter === undefined ? {} : { "retry-after": retryAfter },
        ),
      });
      const { user } = openConsole();
      await user.type(await screen.findByRole("textbox", { name: "Username" }), "admin");
      await user.type(screen.getByLabelText("Password"), "test password");
      await user.click(screen.getByRole("button", { name: "Sign in" }));

      expect(await screen.findByRole("alert")).toHaveTextContent(
        "Too many failed attempts. Wait a moment and try again.",
      );
      expect(screen.getByRole("button", { name: "Sign in" })).not.toHaveAttribute(
        "aria-disabled",
        "true",
      );
    },
  );

  it("revokes on sign-out, clears local state and aborts open management requests", async () => {
    const server = fakeSite();
    const { session, user } = openConsole();
    await signIn(user);
    const watch = openWatch(session);
    await watch.opened;

    await user.click(screen.getByRole("button", { name: "Open profile menu" }));
    await user.click(await screen.findByRole("menuitem", { name: "Sign out" }));

    expect(await screen.findByRole("heading", { name: "Sign in" })).toBeVisible();
    expect(screen.queryByText(/session ended/i)).not.toBeInTheDocument();
    expect(screen.queryByText(destination)).not.toBeInTheDocument();
    expect(await watch.result).toMatchObject({ code: Code.Canceled });
    expect(watch.signal?.aborted).toBe(true);
    expect(window.localStorage.length).toBe(0);
    expect(server.calls).toContainEqual({
      name: "SignOut",
      authorization: `Bearer ${originalToken}`,
      redirect: "error",
    });
  });

  it.each([
    { refuseWatch: false, persistenceFailed: true, renew: false },
    { refuseWatch: true, persistenceFailed: false, renew: false },
    { refuseWatch: true, persistenceFailed: true, renew: false },
    { refuseWatch: true, persistenceFailed: true, renew: true },
  ])(
    "retains the right sign-out result (watch refusal: $refuseWatch, write failure: $persistenceFailed, new sign-in: $renew)",
    async ({ refuseWatch, persistenceFailed, renew }) => {
      const response = deferred<Response>();
      const server = fakeSite({ signOutResponse: response.promise });
      const { session, user } = openConsole();
      await signIn(user);
      const watch = openWatch(session);
      await watch.opened;

      const signingOut = session.signOut();
      await waitFor(() =>
        expect(server.calls.at(-1)).toMatchObject({
          name: "SignOut",
          authorization: `Bearer ${originalToken}`,
        }),
      );

      if (refuseWatch) {
        await act(async () => {
          watch.revoke();
          expect(await watch.result).toMatchObject({ code: Code.Unauthenticated });
        });
        expect(screen.getByRole("heading", { name: "Sign in" })).toBeVisible();
        expect(window.localStorage.length).toBe(0);
        expect(watch.signal?.aborted).toBe(true);
        expect(server.signOutSignal?.aborted).toBe(false);
      }

      if (renew) await signIn(user);

      await act(async () => {
        response.resolve(
          persistenceFailed
            ? grpcFailure(Code.Unavailable, "Some unrelated wording", {
                "dotcore-sign-out-persistence": "failed",
              })
            : grpc(toBinary(SignOutResponseSchema, create(SignOutResponseSchema))),
        );
        expect(await signingOut).toBeUndefined();
      });

      if (renew) {
        expect(screen.getByText(destination)).toBeVisible();
        expect(window.localStorage.length).toBe(1);
      } else {
        expect(screen.getByRole("heading", { name: "Sign in" })).toBeVisible();
        expect(screen.queryByText(destination)).not.toBeInTheDocument();
        expect(screen.queryByText(/session ended/i)).not.toBeInTheDocument();
        expect(window.localStorage.length).toBe(0);
        expect(watch.signal?.aborted).toBe(true);
        if (persistenceFailed) {
          expect(screen.getByRole("alert")).toHaveTextContent(
            "The session may become active again if the site restarts.",
          );
        } else {
          expect(screen.queryByRole("alert")).not.toBeInTheDocument();
        }
      }
    },
  );

  it.each(["network failure", "unmarked RPC failure"])(
    "keeps local access and gives a generic sign-out error on %s",
    async (failure) => {
      const response = deferred<Response>();
      fakeSite({ signOutResponse: response.promise });
      const { session, user } = openConsole();
      await signIn(user);

      await act(async () => {
        const result = session.signOut();
        if (failure === "network failure") response.reject(new TypeError("Offline"));
        else
          response.resolve(grpcFailure(Code.Unavailable, "The session may return after a restart"));
        expect(await result).toBe("Could not sign out. Try again.");
      });

      expect(screen.getByText(destination)).toBeVisible();
      expect(window.localStorage.length).toBe(1);
    },
  );

  it("clears the whole protected view when a running stream reports an ended session", async () => {
    fakeSite();
    const { session, user } = openConsole();
    await signIn(user);
    const watch = openWatch(session);
    await watch.opened;
    await act(async () => {
      watch.revoke();
      await watch.result;
    });

    expect(await screen.findByText(/your session ended/i)).toBeVisible();
    expect(screen.queryByText(destination)).not.toBeInTheDocument();
    expect(window.localStorage.length).toBe(0);

    await signIn(user);
    expect(screen.getByText(destination)).toBeVisible();
  });

  it("hides open-site content on concurrent anonymous management refusals, then restores it", async () => {
    const server = fakeSite({ disabled: true });
    const { session, user } = openConsole();
    expect(await screen.findByText(destination)).toBeVisible();
    const watch = openWatch(session);
    await watch.opened;
    const site = createClient(SiteService, session.transport);
    const status = deferred<void>();
    server.restoreAuthentication(status.promise);

    await act(async () => {
      watch.revoke();
      await Promise.all([
        expect(site.listConfiguredExecutionTargets({})).rejects.toMatchObject({
          code: Code.Unauthenticated,
        }),
        expect(site.listConfiguredExecutionTargets({})).rejects.toMatchObject({
          code: Code.Unauthenticated,
        }),
        expect(watch.result).resolves.toMatchObject({ code: Code.Unauthenticated }),
      ]);
    });

    expect(screen.queryByText(destination)).not.toBeInTheDocument();
    expect(server.calls.filter(({ name }) => name === "GetSignInStatus")).toEqual([
      { name: "GetSignInStatus", authorization: null, redirect: "error" },
      { name: "GetSignInStatus", authorization: null, redirect: "error" },
    ]);
    status.resolve();
    expect(await screen.findByRole("heading", { name: "Sign in" })).toBeVisible();

    await signIn(user);
    expect(screen.getByText(destination)).toBeVisible();
  });

  it("ignores permission and inference denials when the site is open", async () => {
    const server = fakeSite({ disabled: true, managementRefusal: Code.PermissionDenied });
    const { session } = openConsole();
    expect(await screen.findByText(destination)).toBeVisible();
    const site = createClient(SiteService, session.transport);

    await act(async () => {
      await expect(site.listConfiguredExecutionTargets({})).rejects.toMatchObject({
        code: Code.PermissionDenied,
      });
      expect((await session.fetchInference(`${inference}/v1/chat/completions`)).status).toBe(401);
    });

    expect(screen.getByText(destination)).toBeVisible();
    expect(server.calls.map(({ name }) => name)).toEqual([
      "GetSignInStatus",
      "ListConfiguredExecutionTargets",
      "completions",
    ]);
  });

  it("clears the former session when a protected site reopens without sign-in", async () => {
    fakeSite();
    const protectedConsole = openConsole();
    await signIn(protectedConsole.user);
    protectedConsole.unmount();
    expect(window.localStorage.length).toBe(1);

    const server = fakeSite({ disabled: true });
    openConsole();
    expect(await screen.findByText(destination)).toBeVisible();
    expect(server.calls[0].authorization).toBe(`Bearer ${originalToken}`);
    expect(window.localStorage.length).toBe(0);
  });

  it("opens an authentication-disabled site anonymously and leaves no sign-out item", async () => {
    const server = fakeSite({ disabled: true });
    const { user } = openConsole();
    expect(await screen.findByText(destination)).toBeVisible();
    expect(screen.queryByRole("heading", { name: "Sign in" })).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Open console menu" }));
    expect(await screen.findByRole("menuitem", { name: "Preferences" })).toBeVisible();
    expect(screen.queryByRole("menuitem", { name: "Sign out" })).not.toBeInTheDocument();
    expect(server.calls.map(({ name }) => name)).toEqual(["GetSignInStatus"]);
  });

  it.each([
    { url: "https://site.example", disabled: false, http: false },
    { url: "http://site.example", disabled: false, http: true },
    { url: "https://site.example", disabled: true, http: false },
    { url: "http://site.example", disabled: true, http: true },
    { url: "http://node.tailnet.ts.net", disabled: true, http: false },
  ])(
    "shows the independent warning reasons on $url (authentication disabled: $disabled)",
    async ({ url, disabled, http }) => {
      setTestBrowserUrl(url);
      fakeSite({ disabled });
      const { user } = openConsole();

      if (!disabled) {
        const form = await screen.findByRole("form", { name: "Sign in" });
        expect(within(form).queryByRole("button", { name: "Not encrypted" }) !== null).toBe(http);
        expect(within(screen.getByRole("banner")).queryByRole("button")).not.toBeInTheDocument();
        await signIn(user);
      } else {
        expect(await screen.findByText(destination)).toBeVisible();
      }

      const header = within(screen.getByRole("banner"));
      const menu = header.getByRole("button", {
        name: disabled ? "Open console menu" : "Open profile menu",
      });
      const warning = header.queryByRole("button", { name: "Insecure" });
      if (!disabled && !http) {
        expect(warning).not.toBeInTheDocument();
        return;
      }

      expect(header.getAllByRole("button", { name: "Insecure" })).toHaveLength(1);
      expect(warning?.nextElementSibling).toBe(menu);
      await user.click(header.getByRole("button", { name: "Insecure" }));
      const details = within(await screen.findByRole("dialog", { name: "Insecure" }));
      expect(
        details.getAllByRole("listitem").map((item) => item.querySelector("strong")?.textContent),
      ).toEqual([
        ...(http ? ["Connection not encrypted"] : []),
        ...(disabled ? ["Authentication disabled"] : []),
      ]);
      await user.keyboard("{Escape}");
      expect(screen.queryByRole("dialog", { name: "Insecure" })).not.toBeInTheDocument();
    },
  );

  it.each([
    ["http://localhost:8080", false],
    ["http://127.10.20.30", false],
    ["http://[0:0:0:0:0:0:0:1]", false],
    ["http://[::ffff:127.0.0.2]", false],
    ["http://NODE.TAILNET.TS.NET.:8080", false],
    ["http://localhost.example", true],
    ["http://dev.localhost", true],
    ["http://127.0.0.1.example", true],
    ["http://128.0.0.1", true],
    ["http://[::2]", true],
    ["http://[::ffff:128.0.0.1]", true],
    ["http://ts.net", true],
    ["http://prefix-ts.net", true],
    ["http://node.ts.net.example", true],
    ["http://node..ts.net", true],
    ["http://.ts.net", true],
  ] as const)("uses the browser hostname to decide the HTTP warning on %s", async (url, warn) => {
    setTestBrowserUrl(url);
    fakeSite();
    const { user } = openConsole();

    const form = await screen.findByRole("form", { name: "Sign in" });
    if (warn) {
      await user.click(within(form).getByRole("button", { name: "Not encrypted" }));
      expect(await screen.findByText("Connection not encrypted")).toBeVisible();
      expect(screen.queryByText("Authentication disabled")).not.toBeInTheDocument();
    } else {
      expect(within(form).queryByRole("button", { name: "Not encrypted" })).not.toBeInTheDocument();
    }
  });

  it("shows warning details on keyboard focus and leaves the menu next in the tab order", async () => {
    fakeSite({ disabled: true });
    const { user } = openConsole();
    await screen.findByText(destination);
    const menu = screen.getByRole("button", { name: "Open console menu" });
    const warning = screen.getByRole("button", { name: "Insecure" });

    act(() => menu.focus());
    await user.tab({ shift: true });
    expect(warning).toHaveFocus();
    expect(await screen.findByText("Authentication disabled")).toBeVisible();
    await user.tab();
    expect(menu).toHaveFocus();
    expect(screen.queryByRole("dialog", { name: "Insecure" })).not.toBeInTheDocument();
  });

  it.each([true, false])(
    "identifies only Dotcore address refusals and retries (marked: %s)",
    async (marked) => {
      fakeSite({
        disabled: true,
        failStatusOnce: grpcFailure(
          Code.PermissionDenied,
          "Denied",
          marked ? { "dotcore-address-refused": "true" } : {},
        ),
      });
      const { user } = openConsole();
      expect(await screen.findByRole("alert")).toHaveTextContent(
        marked
          ? "This address isn’t allowed. Use the site’s console address or configure the reverse proxy."
          : "Could not check sign-in status.",
      );
      await user.click(screen.getByRole("button", { name: "Try again" }));
      expect(await screen.findByText(destination)).toBeVisible();
    },
  );

  it("fails closed if the status read fails, then allows retry", async () => {
    fakeSite({ failStatusOnce: true });
    const { user } = openConsole();
    expect(await screen.findByText(/could not check sign-in status/i)).toBeVisible();
    expect(screen.queryByText(destination)).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Try again" }));
    expect(await screen.findByRole("heading", { name: "Sign in" })).toBeVisible();
  });

  it.each([false, true])(
    "sends chat and decisions to the configured inference origin (authentication disabled: %s)",
    async (disabled) => {
      fakeSite({ disabled });
      if (disabled) {
        window.localStorage.setItem(`dotcore:console-session:${management}`, originalToken);
      }
      const { session, user } = openConsole();
      if (disabled) await screen.findByText(destination);
      else await signIn(user);

      const clients = createConsoleClients(session);
      const fetch = vi.fn<(input: string, init: RequestInit) => Promise<Response>>(() =>
        Promise.resolve(
          Response.json({ error: { message: "Model refused the request" } }, { status: 401 }),
        ),
      );
      vi.stubGlobal("fetch", fetch);

      await expect(
        clients.chatClient.streamChat({ model: "fixture", messages: [] }).next(),
      ).resolves.toEqual({
        done: false,
        value: { type: "error", message: "Model refused the request" },
      });
      await expect(
        clients.decisionClient.ask({ model: "fixture", body: "{}" }),
      ).resolves.toMatchObject({
        kind: "failed",
        error: { status: 401, message: "Model refused the request" },
      });
      const policy = {
        authorization: disabled ? null : `Bearer ${originalToken}`,
        credentials: "omit",
        redirect: disabled ? undefined : "error",
      };
      expect(
        fetch.mock.calls.map(([url, init]) => ({
          url,
          authorization: new Headers(init.headers).get("Authorization"),
          accept: new Headers(init.headers).get("Accept"),
          credentials: init.credentials,
          redirect: init.redirect,
        })),
      ).toEqual([
        { url: `${inference}/v1/chat/completions`, accept: "text/event-stream", ...policy },
        { url: `${inference}/v1/systemone`, accept: "application/json", ...policy },
      ]);
      expect(screen.getByText(destination)).toBeVisible();
    },
  );

  it("does not attach the session to other origins or non-HTTP URLs", async () => {
    fakeSite();
    const { session, user } = openConsole();
    await signIn(user);

    const fetch = vi.fn<(input: string, init?: RequestInit) => Promise<Response>>(() =>
      Promise.resolve(new Response(null, { status: 204 })),
    );
    vi.stubGlobal("fetch", fetch);
    const urls = [
      `${management}/v1/chat/completions`,
      "http://example.test.example:7001/v1/chat/completions",
      "https://example.test:7001/v1/chat/completions",
      `blob:${inference}/fixture`,
      "/v1/chat/completions",
    ];

    for (const url of urls) await session.fetchInference(url);

    expect(
      fetch.mock.calls.map(([url, init]) => [url, new Headers(init?.headers).get("Authorization")]),
    ).toEqual(urls.map((url) => [url, null]));
  });

  it("requires fetch to reject redirects even if its caller allows them", async () => {
    fakeSite();
    const { session, user } = openConsole();
    await signIn(user);

    const failure = new TypeError("Redirect not allowed");
    const fetch = vi.fn().mockRejectedValue(failure);
    vi.stubGlobal("fetch", fetch);
    const url = `${inference}/v1/chat/completions`;

    await expect(session.fetchInference(url, { redirect: "follow" })).rejects.toBe(failure);
    expect(fetch).toHaveBeenCalledExactlyOnceWith(
      url,
      expect.objectContaining({ redirect: "error" }),
    );
    expect(screen.getByText(destination)).toBeVisible();
  });

  it("cancels only the dropped request on caller abort, then cancels both clients on sign-out", async () => {
    fakeSite();
    const { session, user } = openConsole();
    await signIn(user);

    const clients = createConsoleClients(session);
    const backendFetch = globalThis.fetch;
    const pending = vi.fn(
      (_input: string, { signal }: RequestInit) =>
        new Promise<Response>((_, reject) => {
          signal?.addEventListener(
            "abort",
            () => reject(new DOMException("The request was aborted", "AbortError")),
            { once: true },
          );
        }),
    );
    vi.stubGlobal("fetch", (input: string, init: RequestInit) =>
      input.startsWith(`${management}/`) ? backendFetch(input, init) : pending(input, init),
    );

    const caller = new AbortController();
    const dropped = clients.decisionClient.ask({
      model: "fixture",
      body: "{}",
      signal: caller.signal,
    });
    const chat = clients.chatClient.streamChat({ model: "fixture", messages: [] }).next();
    const decision = clients.decisionClient.ask({ model: "fixture", body: "{}" });
    await waitFor(() => expect(pending).toHaveBeenCalledTimes(3));
    const aborted = () => pending.mock.calls.map(([, init]) => init.signal?.aborted);

    caller.abort();
    expect(aborted()).toEqual([true, false, false]);
    await expect(dropped).resolves.toBeUndefined();

    await act(async () => {
      await session.signOut();
    });
    expect(aborted()).toEqual([true, true, true]);
    await expect(chat).resolves.toEqual({ done: true, value: undefined });
    await expect(decision).resolves.toBeUndefined();
  });
});

function openConsole(origin = management) {
  window.__DOTCORE_CONFIG__ = { managementOrigin: origin, inferenceOrigin: inference };
  const session = createConsoleSession(origin);
  const Clients = clientsWrapper({});
  return {
    session,
    user: setupUser(),
    ...render(
      <ThemeProvider>
        <Clients>
          <MemoryRouter initialEntries={[destination]}>
            <ConsoleAccessGate session={session}>
              <SidebarProvider>
                <ConsoleHeader />
              </SidebarProvider>
              <ProtectedLocation />
            </ConsoleAccessGate>
          </MemoryRouter>
        </Clients>
      </ThemeProvider>,
    ),
  };
}

function ProtectedLocation() {
  const { pathname, search, hash } = useLocation();
  return <p>{pathname + search + hash}</p>;
}

async function signIn(user: ReturnType<typeof setupUser>) {
  await user.type(await screen.findByRole("textbox", { name: "Username" }), "admin");
  await user.type(screen.getByLabelText("Password"), "test password");
  await user.click(screen.getByRole("button", { name: "Sign in" }));
  expect(await screen.findByText(destination)).toBeVisible();
}

function fakeSite({
  disabled = false,
  failStatusOnce = false,
  throttle,
  signOutResponse,
  managementRefusal,
}: {
  disabled?: boolean;
  failStatusOnce?: boolean | Response;
  throttle?: Response;
  signOutResponse?: Promise<Response>;
  managementRefusal?: Code;
} = {}) {
  const calls: { name: string; authorization: string | null; redirect?: RequestRedirect }[] = [];
  let authorized = false;
  let statusBarrier: Promise<void> | undefined;
  let signOutSignal: AbortSignal | undefined;
  vi.stubGlobal("fetch", (input: string, init: RequestInit = {}) => {
    const name = input.split("/").at(-1)!;
    const authorization = new Headers(init.headers).get("Authorization");
    calls.push({ name, authorization, redirect: init.redirect });

    switch (name) {
      case "GetSignInStatus": {
        if (failStatusOnce) {
          const failure = failStatusOnce;
          failStatusOnce = false;
          if (failure instanceof Response) return failure;
          throw new TypeError("Offline");
        }
        const sendStatus = () =>
          grpc(
            toBinary(
              GetSignInStatusResponseSchema,
              create(GetSignInStatusResponseSchema, {
                authenticationDisabled: disabled,
                signedIn: authorized && authorization === `Bearer ${originalToken}`,
              }),
            ),
          );
        return statusBarrier ? statusBarrier.then(sendStatus) : sendStatus();
      }
      case "SignIn": {
        if (throttle) return throttle;
        const request = fromBinary(SignInRequestSchema, (init.body as Uint8Array).subarray(5));
        if (request.username !== "admin" || request.password !== "test password") {
          return grpcFailure(16);
        }
        authorized = true;
        return grpc(
          toBinary(
            SignInResponseSchema,
            create(SignInResponseSchema, { sessionToken: originalToken }),
          ),
        );
      }
      case "SignOut":
        signOutSignal = init.signal ?? undefined;
        authorized = false;
        return (
          signOutResponse ?? grpc(toBinary(SignOutResponseSchema, create(SignOutResponseSchema)))
        );
      case "ListConfiguredExecutionTargets":
        if (managementRefusal) return grpcFailure(managementRefusal);
        return grpc(new Uint8Array());
      case "completions":
        return new Response(null, { status: 401 });
      default:
        throw new Error("Unexpected request: " + name);
    }
  });
  return {
    calls,
    get signOutSignal() {
      return signOutSignal;
    },
    restoreAuthentication(barrier: Promise<void>) {
      disabled = false;
      managementRefusal = Code.Unauthenticated;
      statusBarrier = barrier;
    },
  };
}

function openWatch(session: ReturnType<typeof createConsoleSession>) {
  const originalFetch = globalThis.fetch;
  let controller: ReadableStreamDefaultController<Uint8Array>;
  let signal: AbortSignal | undefined;
  vi.stubGlobal("fetch", (input: string, init: RequestInit) => {
    if (!input.endsWith("/WatchResources")) return originalFetch(input, init);
    signal = init.signal ?? undefined;
    const body = new ReadableStream<Uint8Array>({
      start(current) {
        controller = current;
        signal?.addEventListener("abort", () => current.error(signal?.reason), { once: true });
      },
    });
    return new Response(body, { headers: { "Content-Type": "application/grpc-web+proto" } });
  });
  const client = createClient(ResourceWatchService, session.transport);
  const reader = client.watchResources({})[Symbol.asyncIterator]();
  const result = reader.next().catch((error: unknown) => error);
  return {
    opened: waitFor(() => expect(signal).toBeDefined()),
    get signal() {
      return signal;
    },
    revoke: () => {
      controller.enqueue(trailer(16));
      controller.close();
    },
    result,
  };
}

function grpc(message: Uint8Array) {
  const frames = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(encodeEnvelope(0, message));
      controller.enqueue(trailer(0));
      controller.close();
    },
  });
  return new Response(frames, { headers: { "Content-Type": "application/grpc-web+proto" } });
}

function grpcFailure(code: number, message = "", metadata: Record<string, string> = {}) {
  return new Response(null, {
    headers: {
      "Content-Type": "application/grpc-web+proto",
      "Grpc-Status": String(code),
      "Grpc-Message": encodeURIComponent(message),
      ...metadata,
    },
  });
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((fulfilled, refused) => {
    resolve = fulfilled;
    reject = refused;
  });
  return { promise, resolve, reject };
}

function trailer(code: number) {
  return encodeEnvelope(128, new TextEncoder().encode(`grpc-status: ${code}\r\n`));
}
