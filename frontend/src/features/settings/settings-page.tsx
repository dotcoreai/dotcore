import type { CallOptions } from "@connectrpc/connect";
import { type FormEvent, useEffect, useRef, useState } from "react";

import { useClients } from "@/api/clients";
import { classifyHuggingFaceTokenUpdateError } from "@/api/site-client";
import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Notice } from "@/components/ui/notice";
import {
  PageHeader,
  PageHeaderDescription,
  PageHeaderHeading,
  PageSectionHeading,
} from "@/components/ui/page-header";
import { SettingsSectionIcon } from "@/components/ui/section-icons";
import { Status } from "@/components/ui/status";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { fieldError } from "@/lib/field-message";
import { timing } from "@/lib/timing";

type ReadState =
  | { kind: "loading"; configured?: boolean }
  | { kind: "ready"; configured: boolean }
  | { kind: "failed"; configured?: never };
type TokenAction = "add" | "replace" | "remove";

/** Site-wide settings. The token status reports configuration, never the token itself. */
export function SettingsPage() {
  const { siteClient } = useClients();
  const [status, setStatus] = useState<ReadState>({ kind: "loading" });
  const [attempt, setAttempt] = useState(0);
  const [dialog, setDialog] = useState<{ action: TokenAction; open: boolean }>({
    action: "add",
    open: false,
  });
  const [pending, setPending] = useState(false);
  const [inputError, setInputError] = useState<"blank" | "invalid">();
  const [feedback, setFeedback] = useState<{
    action: TokenAction;
    unconfirmed: boolean;
    mayNotPersist: boolean;
  }>();
  const readPending = useDelayedLoading(status.kind === "loading");
  const updatePending = useDelayedLoading(pending);
  const request = useRef<AbortController | null>(null);
  const heading = useRef<HTMLHeadingElement>(null);
  const editButton = useRef<HTMLButtonElement>(null);
  const removeButton = useRef<HTMLButtonElement>(null);
  const cancelButton = useRef<HTMLButtonElement>(null);
  const input = useRef<HTMLInputElement>(null);
  const removing = dialog.action === "remove";
  const confirmLabel = removing ? "Remove token" : "Save token";
  const pendingLabel = removing ? "Removing…" : "Saving…";

  useEffect(() => {
    const controller = new AbortController();
    let active = true;
    void withTokenDeadline(controller, (options) =>
      siteClient.getHuggingFaceTokenStatus({}, options),
    ).then(
      ({ configured }) => {
        if (active) setStatus({ kind: "ready", configured });
      },
      () => {
        if (active) setStatus({ kind: "failed" });
      },
    );
    return () => {
      active = false;
      controller.abort();
    };
  }, [siteClient, attempt]);

  useEffect(
    () => () => {
      const controller = request.current;
      request.current = null;
      controller?.abort();
    },
    [],
  );

  const refresh = (configured?: boolean) => {
    setStatus({ kind: "loading", configured });
    setAttempt((current) => current + 1);
  };
  const clearDraft = () => {
    if (input.current) input.current.value = "";
    setInputError(undefined);
  };
  const open = (action: TokenAction) => {
    if (status.kind !== "ready") return;
    clearDraft();
    setDialog({ action, open: true });
  };
  const close = () => {
    clearDraft();
    setDialog((current) => ({ ...current, open: false }));
  };
  const submit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!dialog.open || request.current || status.kind !== "ready") return;

    const token = input.current?.value ?? "";
    if (!removing && !token.trim()) {
      setInputError("blank");
      input.current?.focus();
      return;
    }

    const controller = new AbortController();
    request.current = controller;
    setPending(true);
    setInputError(undefined);
    try {
      const { configured } = await withTokenDeadline(controller, (options) =>
        siteClient.updateHuggingFaceToken(
          { operation: removing ? { case: "remove", value: {} } : { case: "set", value: token } },
          options,
        ),
      );
      if (request.current !== controller) return;
      setFeedback(undefined);
      close();
      refresh(configured);
    } catch (error) {
      if (request.current !== controller) return;
      const kind = classifyHuggingFaceTokenUpdateError(error);
      if (kind === "invalid" && !removing) {
        setInputError("invalid");
        input.current?.focus();
        return;
      }
      setFeedback((previous) => ({
        action: dialog.action,
        unconfirmed: kind !== "persistence",
        mayNotPersist: kind === "persistence" || Boolean(previous?.mayNotPersist),
      }));
      close();
      // A lost reply or a failed disk write can follow a change to the running site.
      refresh();
    } finally {
      if (request.current === controller) {
        request.current = null;
        setPending(false);
      }
    }
  };

  const { configured } = status;
  const changeError = feedback
    ? feedback.unconfirmed
      ? unconfirmedChange(feedback.action, feedback.mayNotPersist)
      : persistenceFailure
    : undefined;
  const removeError = feedback?.action === "remove" && configured ? changeError : undefined;
  const editError = removeError ? undefined : changeError;
  const editLabel =
    configured === undefined ? "Edit token" : configured ? "Replace token" : "Add token";
  const error =
    inputError === "blank" ? blankToken : inputError === "invalid" ? invalidToken : undefined;

  return (
    <div className="flex max-w-2xl flex-col gap-6">
      <PageHeader>
        <div>
          <PageHeaderHeading icon={SettingsSectionIcon} ref={heading} tabIndex={-1}>
            Settings
          </PageHeaderHeading>
          <PageHeaderDescription>Settings for this site.</PageHeaderDescription>
        </div>
      </PageHeader>
      <section aria-labelledby="model-downloads-heading" className="flex flex-col gap-3">
        <PageSectionHeading id="model-downloads-heading">Model downloads</PageSectionHeading>
        <Card className="@container/token">
          <div className="flex flex-col gap-3 @md/token:flex-row @md/token:items-center @md/token:justify-between">
            <div className="flex min-h-14 min-w-0 flex-col justify-center">
              <p className="font-medium">Hugging Face token</p>
              {status.kind === "failed" ? (
                <Notice className="mt-1 px-2 py-1" role="alert" tone="destructive">
                  Could not load token status.
                </Notice>
              ) : configured === undefined ? (
                readPending && <Status>Loading token status…</Status>
              ) : (
                <p aria-live="polite" className="text-muted-foreground">
                  {configured ? "Configured" : "Not configured"}
                </p>
              )}
            </div>
            <div className="flex shrink-0 flex-wrap items-center gap-2">
              {status.kind === "failed" ? (
                <ActionButton
                  error={changeError}
                  onClick={() => {
                    heading.current?.focus();
                    refresh();
                  }}
                  type="button"
                  variant="outline"
                >
                  Try again
                </ActionButton>
              ) : (
                <>
                  <ActionButton
                    disabled={status.kind !== "ready"}
                    error={editError}
                    onClick={() => open(configured ? "replace" : "add")}
                    ref={editButton}
                    type="button"
                    variant="outline"
                  >
                    {editLabel}
                  </ActionButton>
                  {configured ? (
                    <ActionButton
                      disabled={status.kind !== "ready"}
                      error={removeError}
                      onClick={() => open("remove")}
                      ref={removeButton}
                      type="button"
                      variant="outline"
                    >
                      Remove token
                    </ActionButton>
                  ) : null}
                </>
              )}
            </div>
          </div>
        </Card>
      </section>
      <Dialog
        disablePointerDismissal
        onOpenChange={(next) => {
          if (!next && !request.current) close();
        }}
        open={dialog.open}
      >
        <DialogContent
          className="motion-reduce:animate-none!"
          finalFocus={() => {
            const opener = removing ? removeButton.current : editButton.current;
            if (opener && !opener.disabled) return opener;
            return editButton.current && !editButton.current.disabled
              ? editButton.current
              : heading.current;
          }}
          initialFocus={removing ? cancelButton : input}
          overlayClassName="motion-reduce:animate-none!"
          showCloseButton={false}
        >
          <DialogHeader>
            <DialogTitle>{dialogTitles[dialog.action]}</DialogTitle>
            <DialogDescription>
              {removing
                ? "New downloads will use each machine’s Hugging Face defaults. This does not revoke the token."
                : "Use this token for new Hugging Face model downloads."}
            </DialogDescription>
          </DialogHeader>
          <form autoComplete="off" className="contents" onSubmit={(event) => void submit(event)}>
            {removing ? null : (
              <Field controlId="hugging-face-token" error={error} label="Hugging Face token">
                {(control) => (
                  <Input
                    {...control}
                    autoComplete="new-password"
                    onChange={(event) => {
                      if (inputError === "invalid" || event.currentTarget.value.trim()) {
                        setInputError(undefined);
                      }
                    }}
                    readOnly={pending}
                    ref={input}
                    type="password"
                  />
                )}
              </Field>
            )}
            <DialogFooter>
              <Button
                disabled={pending}
                onClick={close}
                ref={cancelButton}
                type="button"
                variant="outline"
              >
                Cancel
              </Button>
              <Button
                className="min-w-30"
                disabled={pending}
                type="submit"
                variant={removing ? "destructive" : "default"}
              >
                {updatePending ? pendingLabel : confirmLabel}
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}

const dialogTitles = {
  add: "Add Hugging Face token",
  replace: "Replace Hugging Face token",
  remove: "Remove Hugging Face token?",
};
const blankToken = fieldError("Token required", "Enter a Hugging Face token.");
const invalidToken = fieldError("Invalid token", "Check the token and try again.");
const persistenceFailure = "The token change took effect but may not survive a restart.";

function unconfirmedChange(action: TokenAction, mayNotPersist: boolean) {
  const guidance =
    action === "replace"
      ? "Could not confirm the replacement. Enter the token you want to use and save it again."
      : "Could not confirm the token change. Check the current status before trying again.";
  return mayNotPersist
    ? `${guidance} An earlier token change took effect but may not survive a restart.`
    : guidance;
}

async function withTokenDeadline<T>(
  controller: AbortController,
  send: (options: CallOptions) => Promise<T>,
): Promise<T> {
  const { signal } = controller;
  const timeoutMs = timing().siteTokenRequestTimeoutMs;
  // Bound the UI wait even if the transport is slow to settle after cancellation.
  const timer = setTimeout(() => controller.abort(new Error("Token request timed out")), timeoutMs);
  let onAbort: () => void = () => {};
  const aborted = new Promise<never>((_, reject) => {
    onAbort = () => {
      const reason: unknown = signal.reason;
      reject(reason instanceof Error ? reason : new Error("Token request canceled"));
    };
    signal.addEventListener("abort", onAbort, { once: true });
  });
  try {
    return await Promise.race([aborted, send({ signal, timeoutMs })]);
  } finally {
    clearTimeout(timer);
    signal.removeEventListener("abort", onAbort);
  }
}
