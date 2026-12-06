import { ChevronLeft } from "lucide-react";
import { type FormEvent, useRef, useState } from "react";

import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
import { ChoiceButton, ChoiceCardGroup } from "@/components/ui/choice-cards";
import { Combobox, type ComboboxOption } from "@/components/ui/combobox";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import { SwapGroupBackgroundWake } from "@/gen/dotcore/scheduling/v1/rules_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import type { FieldMessage } from "@/lib/field-message";
import { type FieldErrors, focusFirstInvalidField, withFieldError } from "@/lib/form-validation";

import { type RuleEditorState, type RuleKind, validateRuleEditor } from "./rule-draft";

/**
 * The one form that creates and edits a rule of a chosen kind: its name, the models it targets,
 * and the kind's settings. An idle rule sets when it pauses its models and whether a request wakes
 * them; a swap group sets whether a wake no request waits for may pause other members. A field shows
 * its error as a tag after the operator edits it and leaves it, and rechecks it on every change
 * while the tag shows. Saving checks every field, focuses the first invalid one, and calls `onSave`
 * only for a valid draft. A server error from the last save shows on the Save button. While a rule
 * is created, `onChangeKind` offers going back to the kind choice.
 */
export function RuleEditor({
  deployments,
  editor,
  errors,
  loading = false,
  onChange,
  onChangeKind,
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
  onChangeKind?: () => void;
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
      {onChangeKind ? (
        <Button
          className="w-fit px-0"
          onClick={onChangeKind}
          size="xs"
          type="button"
          variant="link"
        >
          <ChevronLeft aria-hidden="true" />
          Change kind
        </Button>
      ) : null}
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
      {editor.kind === "idle" ? (
        <>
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
                  onChange={(event) =>
                    change("idleTime", { ...editor, idleTime: event.target.value })
                  }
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
        </>
      ) : null}
      <Combobox
        closeOnSelect
        help={
          editor.kind === "swapGroup"
            ? "A request for a sleeping model pauses running models that share its memory, then wakes it."
            : undefined
        }
        label="Models"
        loading={loading || loadingMessageVisible}
        loadingMessageVisible={loadingMessageVisible}
        multiple
        onValueChange={(deploymentIds) => change("deploymentIds", { ...editor, deploymentIds })}
        options={deployments}
        placeholder="Choose deployments"
        value={editor.deploymentIds}
      />
      {editor.kind === "swapGroup" ? (
        <Field
          className="gap-1.5 text-sm font-medium"
          controlId="rule-background-wake"
          label="Background wake"
          summary="When another model already answered a request, this decides whether the sleeping model still wakes."
        >
          {(control) => (
            <ChoiceCardGroup
              aria-describedby={control["aria-describedby"]}
              aria-label="Background wake"
              id={control.id}
              onValueChange={(backgroundWake) =>
                change("backgroundWake", {
                  ...editor,
                  backgroundWake: backgroundWakeValues[backgroundWake],
                })
              }
              options={backgroundWakeOptions}
              value={backgroundWakeKey(editor.backgroundWake)}
            />
          )}
        </Field>
      ) : null}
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

/**
 * The first step of a new rule: a card per kind, each with what the rule does. Picking one opens
 * the form for that kind.
 */
export function RuleKindStep({ onPick }: { onPick: (kind: RuleKind) => void }) {
  return (
    <div aria-label="Rule kind" className="grid gap-2" role="group">
      <ChoiceButton
        description="Pauses models that have had no requests for a while, and wakes them when one arrives."
        onSelect={() => onPick("idle")}
        title="Idle rule"
      />
      <ChoiceButton
        description="Lets models share memory: waking one pauses others in the group to make room."
        onSelect={() => onPick("swapGroup")}
        title="Swap group"
      />
    </div>
  );
}

type RuleField =
  "backgroundWake" | "deploymentIds" | "idleTime" | "name" | "pauseWhenIdle" | "wakeOnRequest";

type BackgroundWakeKey = "fits" | "swap";

const backgroundWakeValues: Record<BackgroundWakeKey, SwapGroupBackgroundWake> = {
  fits: SwapGroupBackgroundWake.UNSPECIFIED,
  swap: SwapGroupBackgroundWake.SWAP,
};

const backgroundWakeOptions = [
  {
    description: "Wakes only if it fits without pausing anyone.",
    tag: "Default",
    title: "Only when it fits",
    value: "fits",
  },
  {
    description: "Wakes even if running members must pause to make room.",
    title: "May pause other members",
    value: "swap",
  },
] as const;

function backgroundWakeKey(backgroundWake: SwapGroupBackgroundWake): BackgroundWakeKey {
  return backgroundWake === SwapGroupBackgroundWake.SWAP ? "swap" : "fits";
}
