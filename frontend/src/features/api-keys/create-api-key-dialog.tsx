import { timestampFromDate } from "@bufbuild/protobuf/wkt";
import { Code, ConnectError } from "@connectrpc/connect";
import { type FormEvent, type RefObject, useEffect, useId, useRef, useState } from "react";

import type { ApiKeyClient } from "@/api/api-key-client";
import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
import { CodeCopyControl } from "@/components/ui/copy-control";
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
import type { ApiKey } from "@/gen/dotcore/access/v1/api_keys_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import { fieldError } from "@/lib/field-message";
import {
  type FieldErrors,
  focusFirstInvalidField,
  toFieldErrors,
  withFieldError,
} from "@/lib/form-validation";

/** Creates an inference key and holds its one-time disclosure until the dialog closes. */
export function CreateApiKeyDialog({
  client,
  open,
  opener,
  onClose,
  onCreate,
}: {
  client: ApiKeyClient;
  open: boolean;
  opener: RefObject<HTMLButtonElement | null>;
  onClose: () => void;
  onCreate: (key: ApiKey) => void;
}) {
  const id = useId();
  const nameInput = useRef<HTMLInputElement>(null);
  const expiryInput = useRef<HTMLInputElement>(null);
  const resultHeading = useRef<HTMLHeadingElement>(null);
  const request = useRef<AbortController | null>(null);
  const dirty = useDirtyFields<CreateField>(open);
  const [fieldErrors, setFieldErrors] = useState<FieldErrors>(new Map());
  const [failure, setFailure] = useState<string>();
  const [pending, setPending] = useState(false);
  const [secret, setSecret] = useState<string>();
  const showingPending = useDelayedLoading(pending);

  useEffect(() => () => request.current?.abort(), []);
  useEffect(() => {
    if (secret) resultHeading.current?.focus();
  }, [secret]);

  const close = () => {
    if (request.current) return;
    setSecret(undefined);
    setFieldErrors(new Map());
    setFailure(undefined);
    onClose();
  };

  const updateField = (field: CreateField, input: HTMLInputElement, event: "blur" | "change") => {
    if (event === "change") {
      dirty.markDirty(field);
      setFailure(undefined);
      if (!fieldErrors.has(field)) return;
    } else if (!dirty.isDirty(field)) return;
    setFieldErrors((current) => withFieldError(current, field, validate(field, input)));
  };

  const submit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const name = nameInput.current;
    const expiry = expiryInput.current;
    if (request.current || !name || !expiry) return;
    setFailure(undefined);
    const errors = toFieldErrors([
      ["name", validate("name", name)],
      ["expiry", validate("expiry", expiry)],
    ]);
    setFieldErrors(errors);
    if (
      focusFirstInvalidField(
        errors,
        new Map([
          ["name", name],
          ["expiry", expiry],
        ]),
      )
    )
      return;
    if (errors.size) return;

    const controller = new AbortController();
    request.current = controller;
    setPending(true);
    try {
      const date = expiryDate(expiry.value);
      const { key, secret } = await client.createApiKey(
        { name: name.value.trim(), expiresAt: date ? timestampFromDate(date) : undefined },
        { signal: controller.signal },
      );
      if (controller.signal.aborted) return;
      if (!key || !secret) {
        setFailure(uncertainCreate);
        return;
      }
      onCreate(key);
      setSecret(secret);
    } catch (error) {
      if (controller.signal.aborted) return;
      const code = ConnectError.from(error).code;
      if (code === Code.AlreadyExists) {
        setFieldErrors(
          toFieldErrors([["name", fieldError("Name in use", "Use a different name.")]]),
        );
      } else {
        setFailure(
          code === Code.InvalidArgument ? "The site rejected the name or expiry." : uncertainCreate,
        );
      }
    } finally {
      request.current = null;
      if (!controller.signal.aborted) setPending(false);
    }
  };

  return (
    <Dialog
      disablePointerDismissal
      onOpenChange={(next) => {
        if (!next) close();
      }}
      open={open}
    >
      <DialogContent
        className="motion-reduce:animate-none!"
        finalFocus={opener}
        initialFocus={nameInput}
        overlayClassName="motion-reduce:animate-none!"
        showCloseButton={false}
      >
        {open && secret ? (
          <>
            <DialogHeader>
              <DialogTitle className="outline-none" ref={resultHeading} tabIndex={-1}>
                API key created
              </DialogTitle>
              <DialogDescription>Save this key now. You won’t see it again.</DialogDescription>
            </DialogHeader>
            <code
              aria-label="API key"
              className="rounded-lg border bg-muted/40 p-3 font-mono text-xs leading-5 break-all select-all"
            >
              {secret}
            </code>
            <DialogFooter className="flex-row items-center justify-end">
              <CodeCopyControl label="API key" value={secret} />
              <Button onClick={close} type="button">
                Done
              </Button>
            </DialogFooter>
          </>
        ) : open ? (
          <>
            <DialogHeader>
              <DialogTitle>Create API key</DialogTitle>
              <DialogDescription>
                Name the key after the script or app that will use it.
              </DialogDescription>
            </DialogHeader>
            <form className="grid gap-4" noValidate onSubmit={(event) => void submit(event)}>
              <Field controlId={`${id}-name`} error={fieldErrors.get("name")} label="Name">
                {(control) => (
                  <Input
                    {...control}
                    autoComplete="off"
                    onBlur={(event) => updateField("name", event.currentTarget, "blur")}
                    onChange={(event) => updateField("name", event.currentTarget, "change")}
                    placeholder="e.g. Notebook assistant"
                    readOnly={pending}
                    ref={nameInput}
                    required
                  />
                )}
              </Field>
              <Field
                controlId={`${id}-expiry`}
                error={fieldErrors.get("expiry")}
                label="Expires on (optional)"
                summary="At the start of that day in your time zone."
              >
                {(control) => (
                  <Input
                    {...control}
                    onBlur={(event) => updateField("expiry", event.currentTarget, "blur")}
                    onChange={(event) => updateField("expiry", event.currentTarget, "change")}
                    readOnly={pending}
                    ref={expiryInput}
                    type="date"
                  />
                )}
              </Field>
              <DialogFooter>
                <Button disabled={pending} onClick={close} type="button" variant="outline">
                  Cancel
                </Button>
                <ActionButton disabled={pending} error={failure} type="submit">
                  {showingPending ? "Creating…" : "Create key"}
                </ActionButton>
              </DialogFooter>
            </form>
          </>
        ) : null}
      </DialogContent>
    </Dialog>
  );
}

type CreateField = "name" | "expiry";

function validate(field: CreateField, { validity, value }: HTMLInputElement) {
  if (field === "name") return value.trim() ? undefined : fieldError("Required", "Enter a name.");
  const date = expiryDate(value);
  if (
    validity.badInput ||
    (date && (!Number.isFinite(date.getTime()) || date.getFullYear() > 9999))
  ) {
    return fieldError("Invalid date", "Enter a valid expiry date.");
  }
  if (date && date.getTime() <= Date.now()) {
    return fieldError("Future date", "Choose a date after today.");
  }
}

function expiryDate(value: string) {
  return value ? new Date(`${value}T00:00:00`) : undefined;
}

const uncertainCreate =
  "Could not confirm creation. Reload the page to check the list before trying again.";
