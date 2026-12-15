import { type FormEvent, useRef, useState } from "react";

import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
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
import { validateRouteName } from "@/features/models/deployment-exposure";
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import { fieldError, type FieldMessage } from "@/lib/field-message";
import { type FieldErrors, focusFirstInvalidField, toFieldErrors } from "@/lib/form-validation";

/** What the operator entered to add a friend's model. */
export interface FriendModelValues {
  /** The route name the apps and clients call it by; empty takes the name the friend picked. */
  routeName: string;
  shareString: string;
}

/**
 * The dialog that adds a friend's model from the share string their site sent. Adding waits for
 * the connection to their site and checks that the share works, so the dialog stays open and
 * shows the failure on its button.
 */
export function FriendModelDialog({
  error,
  existingRouteNames = [],
  onOpenChange,
  onSubmit,
  open,
  pending = false,
}: {
  /** Why the last attempt failed, as a sentence. */
  error?: string;
  existingRouteNames?: readonly string[];
  onOpenChange: (open: boolean) => void;
  onSubmit: (values: FriendModelValues) => void;
  open: boolean;
  pending?: boolean;
}) {
  const [values, setValues] = useState<FriendModelValues>({ routeName: "", shareString: "" });
  const [fieldErrors, setFieldErrors] = useState<FieldErrors>(new Map());
  const dirtyFields = useDirtyFields<keyof FriendModelValues>(open);
  const shareStringRef = useRef<HTMLInputElement>(null);
  const routeNameRef = useRef<HTMLInputElement>(null);

  const errorFor = (field: keyof FriendModelValues, next: FriendModelValues) =>
    field === "shareString"
      ? validateShareString(next.shareString)
      : validateOptionalRouteName(next.routeName, existingRouteNames);
  const change = (field: keyof FriendModelValues, value: string) => {
    const next = { ...values, [field]: value };
    setValues(next);
    dirtyFields.markDirty(field);
    // An error on show is checked again as the operator types; a clean field waits for blur.
    if (fieldErrors.has(field)) setFieldError(field, errorFor(field, next));
  };
  const setFieldError = (field: keyof FriendModelValues, message: FieldMessage | undefined) =>
    setFieldErrors((errors) => {
      const next = new Map(errors);
      if (message) next.set(field, message);
      else next.delete(field);
      return next;
    });
  const blur = (field: keyof FriendModelValues) => {
    if (dirtyFields.isDirty(field)) setFieldError(field, errorFor(field, values));
  };
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (pending) return;

    const errors = toFieldErrors([
      ["shareString", errorFor("shareString", values)],
      ["routeName", errorFor("routeName", values)],
    ]);
    setFieldErrors(errors);
    if (
      focusFirstInvalidField(
        errors,
        new Map([
          ["shareString", shareStringRef.current],
          ["routeName", routeNameRef.current],
        ]),
      )
    )
      return;
    if (errors.size) return;

    onSubmit({ routeName: values.routeName.trim(), shareString: values.shareString.trim() });
  };

  return (
    <Dialog
      disablePointerDismissal
      modal
      onOpenChange={(next) => {
        if (!pending) onOpenChange(next);
      }}
      open={open}
    >
      <DialogContent aria-describedby="friend-model-description" initialFocus={shareStringRef}>
        <DialogHeader>
          <DialogTitle>Add a model from a friend</DialogTitle>
          <DialogDescription id="friend-model-description">
            Paste the share string your friend sent you. It works like a password, so keep it
            private.
          </DialogDescription>
        </DialogHeader>
        <form className="grid gap-4" id="friend-model-form" noValidate onSubmit={submit}>
          <Field
            controlId="friend-model-share-string"
            error={fieldErrors.get("shareString")}
            label="Share string"
          >
            {(control) => (
              <Input
                {...control}
                autoComplete="off"
                disabled={pending}
                onBlur={() => blur("shareString")}
                onChange={(event) => change("shareString", event.target.value)}
                ref={shareStringRef}
                required
                spellCheck={false}
                type="password"
                value={values.shareString}
              />
            )}
          </Field>
          <Field
            controlId="friend-model-route-name"
            error={fieldErrors.get("routeName")}
            help="The name your apps and clients use to call the model. Leave it empty to use the name your friend picked."
            label="Route name"
          >
            {(control) => (
              <Input
                {...control}
                disabled={pending}
                onBlur={() => blur("routeName")}
                onChange={(event) => change("routeName", event.target.value)}
                placeholder="Optional"
                ref={routeNameRef}
                value={values.routeName}
              />
            )}
          </Field>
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
            form="friend-model-form"
            type="submit"
          >
            {pending ? "Connecting…" : "Add model"}
          </ActionButton>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function validateShareString(shareString: string): FieldMessage | undefined {
  return shareString.trim() ? undefined : fieldError("Required", "Paste the share string.");
}

// An empty route name takes the friend's name, so only a typed one is checked.
function validateOptionalRouteName(
  routeName: string,
  existingRouteNames: readonly string[],
): FieldMessage | undefined {
  const trimmed = routeName.trim();
  return trimmed ? validateRouteName(trimmed, { existingRouteNames }) : undefined;
}
