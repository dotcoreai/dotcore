import { ArrowDownIcon, ArrowUpIcon, PlusIcon, XIcon } from "lucide-react";
import { type FormEvent, useRef, useState } from "react";

import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
import { ChoiceCardGroup } from "@/components/ui/choice-cards";
import { Combobox, type ComboboxOption } from "@/components/ui/combobox";
import { Field } from "@/components/ui/field";
import { FieldMessageTag } from "@/components/ui/field-message";
import { Input } from "@/components/ui/input";
import { selectionForMemberCount, selectionLabel, tierLabel } from "@/domain/route-projection";
import { RouteAccessField } from "@/features/models/route-access";
import { SleepingMemberPolicy } from "@/gen/dotcore/inference/v1/routes_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import type { FieldMessage } from "@/lib/field-message";
import { type FieldErrors, focusFirstInvalidField, withFieldError } from "@/lib/form-validation";

import {
  MAX_ROUTE_GROUPS,
  newEditorGroup,
  type RouteEditorGroup,
  type RouteEditorState,
  sleepingMemberPolicyLabel,
  validateRouteEditor,
  waitForWakeTitle,
} from "./route-draft";

/**
 * The one form that creates and edits a route: its name, the Primary tier, and any Fallback tiers.
 * A field shows its error as a tag after the operator edits it and leaves it, and rechecks it on
 * every change while the tag shows. Saving checks every field, focuses the first invalid one, and
 * calls `onSave` only for a valid draft. A server error from the last save shows on the Save
 * button. The route's enabled state is not part of the form: new routes are created enabled, and
 * the route details toggle it.
 */
export function RouteEditor({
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
  editor: RouteEditorState;
  errors: FieldErrors;
  loading?: boolean;
  onChange: (editor: RouteEditorState) => void;
  onErrors: (errors: FieldErrors) => void;
  onSave: () => void;
  pending?: boolean;
  serverError?: string;
  takenNames: ReadonlySet<string>;
}) {
  const nameRef = useRef<HTMLInputElement>(null);
  const deploymentRefs = useRef<Map<string, HTMLInputElement | null>>(new Map());
  const loadingMessageVisible = useDelayedLoading(loading);
  // Keyed by field name and by tier key, so a tier's edits move with it when tiers are reordered.
  const dirty = useDirtyFields<string>(true);
  const routeId = editor.route?.route?.inferenceRouteId;
  const [shownRouteId, setShownRouteId] = useState(routeId);
  if (shownRouteId !== routeId) {
    setShownRouteId(routeId);
    dirty.reset();
  }
  const nameError = errors.get("name");
  const groupsError = errors.get("groups");

  const validate = (draft: RouteEditorState) =>
    validateRouteEditor(
      draft,
      takenNames,
      (id) => deployments.find((option) => option.id === id)?.label ?? id,
    );

  // A change can fix or break other fields, such as a deployment moving between tiers, so every
  // field that shows an error is checked again. `shown` names those fields in the draft's terms.
  const recheckShown = (draft: RouteEditorState, shown: Iterable<string> = errors.keys()) => {
    if (!errors.size) return;

    const validation = validate(draft);
    const next = new Map<string, FieldMessage>();
    for (const field of shown) {
      const message = validation.get(field);
      if (message) next.set(field, message);
    }
    onErrors(next);
  };

  const checkOnBlur = (field: string, dirtyKey = field) => {
    if (!dirty.isDirty(dirtyKey)) return;
    onErrors(withFieldError(errors, field, validate(editor).get(field)));
  };

  const change = (dirtyKey: string, draft: RouteEditorState) => {
    dirty.markDirty(dirtyKey);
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
        new Map([["name", nameRef.current], ...deploymentRefs.current]),
      );
      return;
    }

    onSave();
  };

  // Reordering, adding and removing tiers shift which field holds which error, so a shown tier
  // error follows its tier to its new position, and goes with a removed one.
  const updateGroups = (groups: RouteEditorGroup[]) => {
    const draft = { ...editor, groups };
    const shown = [...errors.keys()].flatMap((field) => {
      const index = editor.groups.findIndex((_, current) => field === tierField(current));
      if (index < 0) return [field];
      const moved = groups.findIndex((group) => group.key === editor.groups[index].key);
      return moved < 0 ? [] : [tierField(moved)];
    });
    onChange(draft);
    recheckShown(draft, shown);
  };

  return (
    <form
      aria-label={editor.route ? "Edit route" : "Create route"}
      className="grid gap-4"
      noValidate
      onSubmit={submit}
    >
      <Field
        className="gap-1.5 text-sm font-medium"
        controlId="route-name"
        error={nameError}
        label="Route name"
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
      <RouteAccessField
        disabled={pending}
        allowAnonymous={editor.allowAnonymous}
        onChange={(allowAnonymous) => change("access", { ...editor, allowAnonymous })}
      />
      <div>
        {editor.groups.map((group, index) => (
          <RouteEditorTier
            deployments={deployments}
            error={errors.get(tierField(index))}
            group={group}
            groupCount={editor.groups.length}
            index={index}
            inputRef={(control) => {
              deploymentRefs.current.set(tierField(index), control);
            }}
            key={group.key}
            loading={loading || loadingMessageVisible}
            loadingMessageVisible={loadingMessageVisible}
            onBlur={() => checkOnBlur(tierField(index), group.key)}
            onMembersChange={(deploymentIds) =>
              change(group.key, {
                ...editor,
                groups: editor.groups.map((current, currentIndex) =>
                  currentIndex === index ? { ...current, deploymentIds } : current,
                ),
              })
            }
            onMove={(offset) => updateGroups(moveGroup(editor.groups, index, offset))}
            onRemove={() => updateGroups(editor.groups.filter((_, current) => current !== index))}
          />
        ))}
      </div>
      <div className="@container/field flex min-w-0 items-center gap-3">
        <Button
          className="w-fit"
          disabled={editor.groups.length >= MAX_ROUTE_GROUPS}
          onClick={() => updateGroups([...editor.groups, newEditorGroup()])}
          size="console"
          type="button"
          variant="outline"
        >
          <PlusIcon aria-hidden="true" data-icon="inline-start" />
          Add fallback
        </Button>
        {groupsError ? <FieldMessageTag id="route-groups-error" message={groupsError} /> : null}
      </div>
      {editor.groups.length > 1 ? (
        <Field
          className="gap-1.5 text-sm font-medium"
          controlId="route-sleeping-policy"
          label={sleepingMemberPolicyLabel}
        >
          {(control) => (
            <ChoiceCardGroup
              aria-describedby={control["aria-describedby"]}
              aria-label={sleepingMemberPolicyLabel}
              id={control.id}
              onValueChange={(key) =>
                change("sleepingMemberPolicy", {
                  ...editor,
                  sleepingMemberPolicy: sleepingPolicies[key],
                })
              }
              options={sleepingPolicyOptions}
              value={sleepingPolicyKey(editor.sleepingMemberPolicy)}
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
        {pending ? "Saving…" : editor.route ? "Save" : "Save route"}
      </ActionButton>
    </form>
  );
}

/**
 * One tier of the editor: its tier name and mode, compact move and remove controls, and the
 * deployment picker for its members. Tiers after the first hang from a thin connector, matching the
 * route inspector's flow.
 */
function RouteEditorTier({
  deployments,
  error,
  group,
  groupCount,
  index,
  inputRef,
  loading,
  loadingMessageVisible,
  onBlur,
  onMembersChange,
  onMove,
  onRemove,
}: {
  deployments: readonly ComboboxOption[];
  error?: FieldMessage;
  group: RouteEditorGroup;
  groupCount: number;
  index: number;
  inputRef: (control: HTMLInputElement | null) => void;
  loading: boolean;
  loadingMessageVisible: boolean;
  onBlur: () => void;
  onMembersChange: (deploymentIds: string[]) => void;
  onMove: (offset: -1 | 1) => void;
  onRemove: () => void;
}) {
  // Visible labels carry no numbers; controls still need a name that tells two fallbacks apart.
  const name = index === 0 ? "Primary" : `Fallback ${index}`;
  const headingId = `route-tier-${group.key}-heading`;
  const memberCount = group.deploymentIds.length;

  return (
    <>
      {index > 0 ? <div aria-hidden="true" className="ml-5 h-3 w-px bg-border" /> : null}
      <div
        aria-labelledby={headingId}
        className="overflow-hidden rounded-lg border border-border bg-card"
        role="group"
      >
        <div className="flex min-h-10 items-center justify-between gap-2 border-b border-border py-1 pr-1.5 pl-3">
          <span className="text-sm font-semibold" id={headingId}>
            {tierLabel(index)}
            {memberCount > 0 ? (
              <>
                {" "}
                <span className="text-xs font-normal text-muted-foreground">
                  · {selectionLabel(selectionForMemberCount(memberCount))}
                </span>
              </>
            ) : null}
          </span>
          {/* The tier's heading names its picker on screen, so the picker's message shows here,
              in the room the heading leaves; its word truncates there instead of collapsing to
              the icon. */}
          {error ? (
            <span className="ml-auto flex min-w-0 flex-1 justify-end">
              <FieldMessageTag message={error} />
            </span>
          ) : null}
          <div className="flex gap-0.5 pointer-coarse:gap-2">
            <Button
              aria-label={`Move ${name} up`}
              disabled={index === 0}
              onClick={() => onMove(-1)}
              size="icon-sm"
              type="button"
              variant="ghost"
            >
              <ArrowUpIcon aria-hidden="true" />
            </Button>
            <Button
              aria-label={`Move ${name} down`}
              disabled={index === groupCount - 1}
              onClick={() => onMove(1)}
              size="icon-sm"
              type="button"
              variant="ghost"
            >
              <ArrowDownIcon aria-hidden="true" />
            </Button>
            <Button
              aria-label={`Remove ${name}`}
              disabled={groupCount <= 1}
              onClick={onRemove}
              size="icon-sm"
              type="button"
              variant="ghost"
            >
              <XIcon aria-hidden="true" />
            </Button>
          </div>
        </div>
        <div className="grid gap-1.5 p-3">
          <Combobox
            closeOnSelect
            hideLabel
            inputRef={inputRef}
            label={`${name} deployments`}
            loading={loading}
            loadingMessageVisible={loadingMessageVisible}
            message={error}
            multiple
            onBlur={onBlur}
            onValueChange={onMembersChange}
            options={deployments}
            placeholder="Choose deployments"
            value={group.deploymentIds}
          />
        </div>
      </div>
    </>
  );
}

const sleepingPolicyOptions = [
  {
    description: "A ready fallback answers at once while the sleeping model wakes.",
    tag: "Default",
    title: "Use the next ready one",
    value: "ready",
  },
  {
    description:
      "The request waits for the sleeping model. A fallback answers only if it fails to wake or the wait runs out.",
    title: waitForWakeTitle,
    value: "wait",
  },
] as const;

type SleepingPolicyKey = "ready" | "wait";

// The one mapping between the choice keys and the policies they stand for. The choice cards
// are written from it and read through `sleepingPolicyKey`.
const sleepingPolicies: Record<SleepingPolicyKey, SleepingMemberPolicy> = {
  ready: SleepingMemberPolicy.USE_READY,
  wait: SleepingMemberPolicy.WAIT_FOR_WAKE,
};

// A policy the table doesn't name, such as unspecified, reads as the default "ready" choice.
function sleepingPolicyKey(policy: SleepingMemberPolicy): SleepingPolicyKey {
  const keys = Object.keys(sleepingPolicies) as SleepingPolicyKey[];
  return keys.find((key) => sleepingPolicies[key] === policy) ?? "ready";
}

function moveGroup(groups: RouteEditorGroup[], index: number, offset: -1 | 1): RouteEditorGroup[] {
  const next = index + offset;
  if (next < 0 || next >= groups.length) return groups;

  const moved = [...groups];
  [moved[index], moved[next]] = [moved[next], moved[index]];
  return moved;
}

// The validation field of the tier at `index`, which names its deployment picker.
function tierField(index: number): string {
  return `group-${index}-deployment`;
}
