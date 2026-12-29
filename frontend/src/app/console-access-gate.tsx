import { type ReactNode, useEffect, useState, useSyncExternalStore } from "react";

import type { ConsoleSession } from "@/api/console-session";
import { ConsoleTopBar } from "@/app/console-header";
import { ConsoleSecurityWarning } from "@/app/console-security-warning";
import { SignInForm } from "@/app/sign-in-form";
import { Button } from "@/components/ui/button";
import { Notice } from "@/components/ui/notice";
import { Status } from "@/components/ui/status";
import { ConsoleAccessContext } from "@/hooks/console-access-context";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";

/** Keeps protected pages and their data providers unmounted until the site allows access. */
export function ConsoleAccessGate({
  session,
  children,
}: {
  session: ConsoleSession;
  children: ReactNode;
}) {
  const access = useSyncExternalStore(session.subscribe, session.getState);
  const [checkAttempt, setCheckAttempt] = useState(0);
  const showChecking = useDelayedLoading(access.kind === "checking");

  useEffect(() => {
    const controller = new AbortController();
    void session.check(controller.signal);
    return () => controller.abort();
  }, [session, checkAttempt]);

  if (access.kind === "signed-in" || access.kind === "disabled") {
    return (
      <ConsoleAccessContext.Provider value={access.kind === "signed-in" ? session.signOut : null}>
        {children}
      </ConsoleAccessContext.Provider>
    );
  }

  // Leaving the router unmounted keeps the full destination in the URL without retaining its page.
  return (
    <div className="flex h-full flex-col">
      <ConsoleTopBar>{access.kind !== "sign-in" ? <ConsoleSecurityWarning /> : null}</ConsoleTopBar>
      <main className="flex min-h-0 flex-1 flex-col items-center overflow-auto bg-background px-3.5 pb-6 pt-18 max-md:pt-7">
        {access.kind === "sign-in" ? (
          <SignInForm
            ended={access.ended}
            signIn={session.signIn}
            signOutWarning={access.signOutWarning}
          />
        ) : null}
        {access.kind === "checking" && showChecking ? (
          <Status>Checking sign-in status</Status>
        ) : null}
        {access.kind === "unavailable" ? (
          <div className="grid w-full max-w-90 gap-3">
            <Notice role="alert" tone="destructive">
              {access.addressRefused
                ? "This address isn’t allowed. Use the site’s console address or configure the reverse proxy."
                : "Could not check sign-in status."}
            </Notice>
            <Button onClick={() => setCheckAttempt((attempt) => attempt + 1)} variant="outline">
              Try again
            </Button>
          </div>
        ) : null}
      </main>
    </div>
  );
}
