import { type FormEvent, useRef, useState } from "react";

import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
import { CodeCopyControl } from "@/components/ui/copy-control";
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { fieldError, type FieldMessage } from "@/lib/field-message";

/** A route the operator can share, by identity and the name callers know it by. */
export interface ShareableRoute {
  inferenceRouteId: string;
  name: string;
}

/**
 * The dialog that shares a model with a friend's site. The first screen asks who the share is for
 * and which of the model's routes to share; once created, the second shows the share string, the
 * only time it is available, with a copy button.
 */
export function ModelShareDialog({
  modelName,
  onCreate,
  onOpenChange,
  open,
  routes,
}: {
  modelName: string;
  /** Creates the share and resolves to its share string; rejects with the reason it failed. */
  onCreate: (inferenceRouteId: string, sharedWith: string) => Promise<string>;
  onOpenChange: (open: boolean) => void;
  open: boolean;
  routes: readonly ShareableRoute[];
}) {
  const [chosenRouteId, setRouteId] = useState(routes[0]?.inferenceRouteId ?? "");
  const [sharedWith, setSharedWith] = useState("");
  const [sharedWithError, setSharedWithError] = useState<FieldMessage>();
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string>();
  const [created, setCreated] = useState<{ shareString: string; sharedWith: string }>();
  const sharedWithRef = useRef<HTMLInputElement>(null);
  // The watched routes can drop the chosen one; fall back to the first so the select and submit agree.
  const routeId = routes.some((route) => route.inferenceRouteId === chosenRouteId)
    ? chosenRouteId
    : (routes[0]?.inferenceRouteId ?? "");

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (pending) return;

    const name = sharedWith.trim();
    const invalid = name ? undefined : fieldError("Required", "Enter who the share is for.");
    setSharedWithError(invalid);
    if (invalid) {
      sharedWithRef.current?.focus();
      return;
    }

    setPending(true);
    setError(undefined);
    try {
      setCreated({ shareString: await onCreate(routeId, name), sharedWith: name });
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : "The share could not be created.");
    } finally {
      setPending(false);
    }
  };

  return (
    <Dialog
      disablePointerDismissal
      modal
      onOpenChange={(next, details) => {
        if (pending) return;
        // The share string is shown once: only Done (a close press) leaves the second screen.
        if (created && details.reason !== "close-press") return;
        onOpenChange(next);
      }}
      open={open}
    >
      <DialogContent
        aria-describedby="model-share-description"
        initialFocus={created ? undefined : sharedWithRef}
        // The share string is shown once, so only Done leaves the second screen.
        showCloseButton={!created}
      >
        {created ? (
          <>
            <DialogHeader>
              <DialogTitle>Share string for {created.sharedWith}</DialogTitle>
              <DialogDescription id="model-share-description">
                Send it to {created.sharedWith} privately. It is shown only once, and anyone who has
                it can use {modelName} until you revoke the share.
              </DialogDescription>
            </DialogHeader>
            <p
              aria-label="Share string"
              className="max-h-32 overflow-y-auto rounded-lg border border-input bg-card p-2.5 font-mono text-xs break-all select-all"
            >
              {created.shareString}
            </p>
            <DialogFooter>
              <CodeCopyControl label="share string" value={created.shareString} />
              <DialogClose render={<Button type="button">Done</Button>} />
            </DialogFooter>
          </>
        ) : (
          <>
            <DialogHeader>
              <DialogTitle>Share {modelName}</DialogTitle>
              <DialogDescription id="model-share-description">
                Their requests wake the model like any other request, and can pause models that take
                turns with it in a swap group.
              </DialogDescription>
            </DialogHeader>
            <form
              className="grid gap-4"
              id="model-share-form"
              noValidate
              onSubmit={(event) => void submit(event)}
            >
              <Field
                controlId="model-share-with"
                error={sharedWithError}
                help="A name for you to recognize the share by, such as your friend's name."
                label="Who is it for"
              >
                {(control) => (
                  <Input
                    {...control}
                    disabled={pending}
                    onChange={(event) => {
                      setSharedWith(event.target.value);
                      if (sharedWithError) setSharedWithError(undefined);
                    }}
                    ref={sharedWithRef}
                    required
                    value={sharedWith}
                  />
                )}
              </Field>
              {routes.length > 1 ? (
                <Field
                  controlId="model-share-route"
                  help="The route your friend's requests use. The model's other routes stay private."
                  label="Route"
                >
                  {(control) => (
                    <NativeSelect
                      className="w-full"
                      disabled={pending}
                      onChange={(event) => setRouteId(event.target.value)}
                      value={routeId}
                      {...control}
                    >
                      {routes.map((route) => (
                        <NativeSelectOption
                          key={route.inferenceRouteId}
                          value={route.inferenceRouteId}
                        >
                          {route.name}
                        </NativeSelectOption>
                      ))}
                    </NativeSelect>
                  )}
                </Field>
              ) : null}
            </form>
            <DialogFooter>
              <DialogClose
                render={
                  <Button disabled={pending} type="button" variant="outline">
                    Cancel
                  </Button>
                }
              />
              <ActionButton
                disabled={pending}
                error={pending ? undefined : error}
                form="model-share-form"
                type="submit"
              >
                {pending ? "Creating…" : "Create share"}
              </ActionButton>
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  );
}
