import { type FormEvent, useRef, useState } from "react";

import { ActionButton } from "@/components/ui/action-button";
import { Combobox, type ComboboxOption } from "@/components/ui/combobox";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import type { FieldMessage } from "@/lib/field-message";
import { type FieldErrors, focusFirstInvalidField, withFieldError } from "@/lib/form-validation";

import { type RuleEditorState, validateRuleEditor } from "./rule-draft";

/**
 * The one form that creates and edits an idle rule: its name, when it pauses its models, whether a
 * request wakes them, and the models it targets. A field shows its error as a tag after the
 * operator edits it and leaves it, and rechecks it on every change while the tag shows. Saving
 * checks every field, focuses the first invalid one, and calls `onSave` only for a valid draft. A
 * server error from the last save shows on the Save button.
 */
export function RuleEditor({
  deployments,
  editor,
  errors,
  loading = false,
  onChange,
  onErrors,
  onSave,
  pending = false,
  serverError,
  takenNames,
}: {
  deployments: readonly ComboboxOption[];
  editor: RuleEditorState;
  errors: FieldErrors;
  loading?: boolean;
  onChange: (editor: RuleEditorState) => void;
  onErrors: (errors: FieldErrors) => void;
  onSave: () => void;
  pending?: boolean;
  serverError?: string;
  takenNames: ReadonlySet<string>;
}) {
  const nameRef = useRef<HTMLInputElement>(null);
  const idleTimeRef = useRef<HTMLInputElement>(null);
  const wakeRef = useRef<HTMLButtonElement>(null);
  const loadingMessageVisible = useDelayedLoading(loading);
  const dirty = useDirtyFields<RuleField>(true);
  const ruleKey = `${editor.view?.rule?.schedulingRuleId ?? ""}:${editor.view?.rule?.generation ?? 0n}`;
  const [shownRuleKey, setShownRuleKey] = useState(ruleKey);
  // A reloaded rule starts a new edit, so earlier changes no longer gate validation.
  if (shownRuleKey !== ruleKey) {
    setShownRuleKey(ruleKey);
    dirty.reset();
  }

  const validate = (draft: RuleEditorState) => validateRuleEditor(draft, takenNames);

  // A change can fix or break another field, such as turning pausing off, so every field that
  // shows an error is checked again.
  const recheckShown = (draft: RuleEditorState) => {
    if (!errors.size) return;

    const validation = validate(draft);
    const next = new Map<string, FieldMessage>();
    for (const field of errors.keys()) {
      const message = validation.get(field);
      if (message) next.set(field, message);
    }
    onErrors(next);
  };

  const checkOnBlur = (field: RuleField) => {
    if (!dirty.isDirty(field)) return;
    onErrors(withFieldError(errors, field, validate(editor).get(field)));
  };

  const change = (field: RuleField, draft: RuleEditorState) => {
    dirty.markDirty(field);
    onChange(draft);
    recheckShown(draft);
  };

  const submit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (pending) return;

    const validation = validate(editor);
    onErrors(validation);
    if (validation.size) {
      focusFirstInvalidField(
        validation,
        new Map<string, HTMLElement | null>([
          ["name", nameRef.current],
          ["idleTime", idleTimeRef.current],
          ["wakeOnRequest", wakeRef.current],
        ]),
      );
      return;
    }

    onSave();
  };

  return (
    <form
      aria-label={editor.view ? "Edit rule" : "New rule"}
      className="grid gap-4"
      noValidate
      onSubmit={submit}
    >
      <Field
        className="gap-1.5 text-sm font-medium"
        controlId="rule-name"
        error={errors.get("name")}
        label="Rule name"
      >
        {(control) => (
          <Input
            {...control}
            autoComplete="off"
            onBlur={() => checkOnBlur("name")}
            onChange={(event) => change("name", { ...editor, name: event.target.value })}
            ref={nameRef}
            value={editor.name}
          />
        )}
      </Field>
      <div className="grid gap-2.5">
        <Field
          className="text-sm font-medium"
          controlId="rule-pause-when-idle"
          label="Pause when idle"
          layout="inline"
          summary="No requests for this long pauses the model and frees its memory."
        >
          {(control) => (
            <Switch
              {...control}
              checked={editor.pauseWhenIdle}
              onCheckedChange={(pauseWhenIdle) =>
                change("pauseWhenIdle", { ...editor, pauseWhenIdle })
              }
            />
          )}
        </Field>
        <Field
          className="gap-1.5 pl-11 text-sm font-medium"
          controlId="rule-idle-time"
          error={errors.get("idleTime")}
          facts="Hours, minutes and seconds, such as 30m, 1h30m or 90s."
          label="Idle time"
        >
          {(control) => (
            <Input
              {...control}
              autoComplete="off"
              disabled={!editor.pauseWhenIdle}
              length="short"
              onBlur={() => checkOnBlur("idleTime")}
              onChange={(event) => change("idleTime", { ...editor, idleTime: event.target.value })}
              placeholder="30m"
              ref={idleTimeRef}
              value={editor.idleTime}
            />
          )}
        </Field>
      </div>
      <Field
        className="text-sm font-medium"
        controlId="rule-wake-on-request"
        error={errors.get("wakeOnRequest")}
        label="Wake on request"
        layout="inline"
        summary="A request to one of its routes resumes the model and waits until it's ready."
      >
        {(control) => (
          <Switch
            {...control}
            checked={editor.wakeOnRequest}
            onCheckedChange={(wakeOnRequest) =>
              change("wakeOnRequest", { ...editor, wakeOnRequest })
            }
            ref={wakeRef}
          />
        )}
      </Field>
      <Combobox
        closeOnSelect
        label="Models"
        loading={loading || loadingMessageVisible}
        loadingMessageVisible={loadingMessageVisible}
        multiple
        onValueChange={(deploymentIds) => change("deploymentIds", { ...editor, deploymentIds })}
        options={deployments}
        placeholder="Choose deployments"
        value={editor.deploymentIds}
      />
      <ActionButton
        className="w-fit"
        disabled={pending}
        error={pending ? undefined : serverError}
        size="console"
        type="submit"
      >
        {pending ? "Saving…" : editor.view ? "Save" : "Save rule"}
      </ActionButton>
    </form>
  );
}

type RuleField = "deploymentIds" | "idleTime" | "name" | "pauseWhenIdle" | "wakeOnRequest";
