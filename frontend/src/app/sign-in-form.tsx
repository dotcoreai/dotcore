import { type FormEvent, useEffect, useId, useRef, useState } from "react";

import type { ConsoleSession } from "@/api/console-session";
import { ConsoleSecurityWarning } from "@/app/console-security-warning";
import { ActionButton } from "@/components/ui/action-button";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Notice } from "@/components/ui/notice";
import { Status } from "@/components/ui/status";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { timing } from "@/lib/timing";

/** The administrator's credentials, with feedback for refused or slowed sign-ins. */
export function SignInForm({
  ended,
  signOutWarning,
  signIn,
}: {
  ended: boolean;
  signOutWarning?: string;
  signIn: ConsoleSession["signIn"];
}) {
  const id = useId();
  const request = useRef<AbortController | undefined>(undefined);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string>();
  const [retryUntil, setRetryUntil] = useState<number>();
  const [remainingSeconds, setRemainingSeconds] = useState(0);
  const password = useRef<HTMLInputElement>(null);
  const showPending = useDelayedLoading(pending);

  useEffect(() => () => request.current?.abort(), []);

  useEffect(() => {
    if (retryUntil === undefined) return;
    let timer: ReturnType<typeof setTimeout>;
    const tick = () => {
      const remaining = retryUntil - Date.now();
      setRemainingSeconds(Math.max(0, Math.ceil(remaining / 1_000)));
      if (remaining > 0) timer = setTimeout(tick, Math.min(remaining, timing().signInRetryTickMs));
      else setRetryUntil(undefined);
    };
    timer = setTimeout(tick, Math.min(retryUntil - Date.now(), timing().signInRetryTickMs));
    return () => clearTimeout(timer);
  }, [retryUntil]);

  const submit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (request.current || remainingSeconds) return;

    const values = new FormData(event.currentTarget);
    const username = values.get("username");
    const enteredPassword = values.get("password");
    if (typeof username !== "string" || typeof enteredPassword !== "string") return;
    setError(undefined);
    setPending(true);
    const controller = new AbortController();
    request.current = controller;
    const failure = await signIn(username, enteredPassword, controller.signal);
    request.current = undefined;
    if (controller.signal.aborted) return;
    setPending(false);

    if (failure) {
      setError(failure.message);
      if (password.current) password.current.value = "";
      if (failure.retryAfterMs) {
        setRemainingSeconds(Math.ceil(failure.retryAfterMs / 1_000));
        setRetryUntil(Date.now() + failure.retryAfterMs);
      }
    }
  };

  const retryLabel = remainingSeconds > 0 ? `Try again in ${remainingSeconds}s` : undefined;

  return (
    <form
      aria-labelledby={`${id}-title`}
      className="grid w-full max-w-90 gap-3.5 rounded-lg border border-border bg-card px-5.5 pb-5 pt-5.5 text-sm leading-normal"
      onSubmit={(event) => void submit(event)}
    >
      {ended ? (
        <Notice role="status">
          Your session ended. Sign in again to return to the previous page.
        </Notice>
      ) : null}
      <div className="flex items-center justify-between gap-2">
        <h1 className="text-lg/normal font-semibold tracking-tight" id={`${id}-title`}>
          Sign in
        </h1>
        <ConsoleSecurityWarning inSignInForm />
      </div>
      <Field controlId={`${id}-username`} label="Username">
        {(props) => <Input {...props} autoComplete="username" name="username" required />}
      </Field>
      <Field controlId={`${id}-password`} label="Password">
        {(props) => (
          <Input
            {...props}
            autoComplete="current-password"
            name="password"
            ref={password}
            required
            type="password"
          />
        )}
      </Field>
      <div className="relative grid">
        <ActionButton
          aria-busy={pending}
          className="w-full"
          disabled={pending || remainingSeconds > 0}
          error={[signOutWarning, error].filter(Boolean).join(" ") || undefined}
          size="lg"
          type="submit"
        >
          {retryLabel ?? "Sign in"}
        </ActionButton>
        {showPending ? (
          <Status className="absolute left-1/2 top-full mt-1 w-max -translate-x-1/2">
            Signing in
          </Status>
        ) : null}
      </div>
    </form>
  );
}
