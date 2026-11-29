import type { FieldMessage } from "@/lib/field-message";

export type FieldErrors = ReadonlyMap<string, FieldMessage>;
export type FieldControls = ReadonlyMap<string, HTMLElement | null | undefined>;

/**
 * Builds an ordered map of local field errors from a form's validation results.
 * Entries without a message are omitted so callers can retain declaration order while validating
 * only fields that apply to the submitted form state.
 */
export function toFieldErrors(
  entries: Iterable<readonly [string, FieldMessage | undefined]>,
): FieldErrors {
  const errors = new Map<string, FieldMessage>();

  for (const [field, message] of entries) {
    if (message) errors.set(field, message);
  }

  return errors;
}

/**
 * Moves focus to the first invalid registered field that can take it, preserving validation
 * declaration order, and reports whether one did. Form-local callers invoke this after storing
 * errors; transport and backend errors do not use it.
 */
export function focusFirstInvalidField(errors: FieldErrors, controls: FieldControls): boolean {
  for (const field of errors.keys()) {
    const control = controls.get(field);
    if (!control) continue;

    control.focus();
    // A disabled or hidden control ignores focus.
    if (control.ownerDocument.activeElement === control) return true;
  }
  return false;
}

/** Returns the errors with one field's error set, or removed when there is none. */
export function withFieldError(
  errors: FieldErrors,
  field: string,
  error: FieldMessage | undefined,
): FieldErrors {
  const next = new Map(errors);
  if (error) next.set(field, error);
  else next.delete(field);
  return next;
}
