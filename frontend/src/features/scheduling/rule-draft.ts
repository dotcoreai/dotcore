import { create } from "@bufbuild/protobuf";
import { DurationSchema } from "@bufbuild/protobuf/wkt";

import {
  idleRuleOf,
  idleTimeInput,
  parseIdleTime,
  ruleWakesOnRequest,
  sleepingMemberIds,
  swapGroupRuleOf,
} from "@/domain/scheduling-rules";
import {
  IdleRuleSchema,
  type SchedulingRule,
  type SchedulingRuleView,
  SwapGroupBackgroundWake,
  SwapGroupRuleSchema,
} from "@/gen/dotcore/scheduling/v1/rules_pb";
import { fieldError, type FieldMessage } from "@/lib/field-message";
import { type FieldErrors, toFieldErrors } from "@/lib/form-validation";

/** The kinds of rule the editor declares, named as the protobuf `kind` cases. */
export type RuleKind = "idle" | "swapGroup";

/**
 * A scheduling rule being created or edited: its kind, name and the model deployments it targets,
 * with the settings of each kind. An idle rule says when it pauses its models and whether a request
 * wakes them; a swap group says whether a wake no request waits for may pause other members. The
 * kind is unset until the operator picks one for a new rule, and never changes for an existing
 * one. `view` is the rule being edited, absent while creating one.
 */
export interface RuleEditorState {
  backgroundWake: SwapGroupBackgroundWake;
  deploymentIds: string[];
  /** The idle time as typed, kept while pausing is off so turning it back on restores it. */
  idleTime: string;
  kind?: RuleKind;
  name: string;
  pauseWhenIdle: boolean;
  view?: SchedulingRuleView;
  wakeOnRequest: boolean;
}

/** The parts of a create or replace request the editor decides. */
export type RuleDeclaration = Pick<SchedulingRule, "displayName" | "kind" | "modelDeploymentIds">;

/**
 * A new rule's draft, with no kind or models yet: an idle rule pauses after 30 minutes idle and wakes
 * on request, and a swap group wakes in the background only when the member fits.
 */
export function newRuleEditor(): RuleEditorState {
  return {
    backgroundWake: SwapGroupBackgroundWake.UNSPECIFIED,
    deploymentIds: [],
    idleTime: defaultIdleTime,
    name: "",
    pauseWhenIdle: true,
    wakeOnRequest: true,
  };
}

/** The draft of an existing rule, as the server last returned it. */
export function ruleEditorFromView(view: SchedulingRuleView): RuleEditorState {
  const rule = view.rule!;
  const idle = idleRuleOf(rule);

  return {
    backgroundWake: swapGroupRuleOf(rule)?.backgroundWake ?? SwapGroupBackgroundWake.UNSPECIFIED,
    deploymentIds: [...rule.modelDeploymentIds],
    idleTime: idle?.pauseAfterIdle ? idleTimeInput(idle.pauseAfterIdle) : defaultIdleTime,
    kind: rule.kind.case,
    name: rule.displayName,
    pauseWhenIdle: Boolean(idle?.pauseAfterIdle),
    view,
    wakeOnRequest: idle?.wakeOnRequest ?? false,
  };
}

/**
 * Checks a draft before it is saved: a name that is set, free of control characters, at most 128
 * characters and not used by another rule; and for an idle rule, an idle time while pausing is on
 * and a rule that pauses, wakes, or both. Errors are keyed by field (`name`, `idleTime`,
 * `wakeOnRequest`) in form order.
 */
export function validateRuleEditor(
  editor: RuleEditorState,
  takenNames: ReadonlySet<string>,
): FieldErrors {
  const idle = editor.kind === "idle";

  return toFieldErrors([
    ["name", nameError(editor.name.trim(), takenNames)],
    [
      "idleTime",
      idle && editor.pauseWhenIdle && parseIdleTime(editor.idleTime) === undefined
        ? fieldError(
            editor.idleTime.trim() ? "Invalid time" : "Required",
            "Enter hours, minutes or seconds above zero, such as 30m or 1h30m.",
          )
        : undefined,
    ],
    [
      "wakeOnRequest",
      idle && !editor.pauseWhenIdle && !editor.wakeOnRequest
        ? fieldError("Does nothing", "Turn on pausing, waking, or both.")
        : undefined,
    ],
  ]);
}

/** The rule a valid draft of a chosen kind declares, as the create and replace requests carry it. */
export function ruleDeclaration(editor: RuleEditorState): RuleDeclaration {
  return {
    displayName: editor.name.trim(),
    kind: editor.kind === "swapGroup" ? swapGroupKind(editor) : idleKind(editor),
    modelDeploymentIds: editor.deploymentIds,
  };
}

/**
 * The sleeping members that saving the draft leaves paused for good: those it removes, or all of
 * them when an idle rule stops waking on request. Empty while creating a rule or when the rule never
 * woke them.
 */
export function membersLeftAsleep(editor: RuleEditorState): string[] {
  if (!ruleWakesOnRequest(editor.view?.rule)) return [];

  const stillWakes = editor.kind === "swapGroup" || editor.wakeOnRequest;
  return sleepingMemberIds(editor.view).filter(
    (id) => !stillWakes || !editor.deploymentIds.includes(id),
  );
}

const defaultIdleTime = "30m";
const maxNameLength = 128;

function idleKind(editor: RuleEditorState): RuleDeclaration["kind"] {
  const seconds = editor.pauseWhenIdle ? parseIdleTime(editor.idleTime) : undefined;

  return {
    case: "idle",
    value: create(IdleRuleSchema, {
      pauseAfterIdle: seconds === undefined ? undefined : create(DurationSchema, { seconds }),
      wakeOnRequest: editor.wakeOnRequest,
    }),
  };
}

function swapGroupKind(editor: RuleEditorState): RuleDeclaration["kind"] {
  return {
    case: "swapGroup",
    value: create(SwapGroupRuleSchema, { backgroundWake: editor.backgroundWake }),
  };
}

function nameError(name: string, takenNames: ReadonlySet<string>): FieldMessage | undefined {
  if (!name) return fieldError("Required", "Rule name is required.");
  // Control characters would break the name's single line wherever it shows.
  // eslint-disable-next-line no-control-regex
  if (/[\u0000-\u001f\u007f]/.test(name)) {
    return fieldError("Invalid name", "Use a name without control characters.");
  }
  if ([...name].length > maxNameLength) {
    return fieldError("Too long", `Use at most ${maxNameLength} characters.`);
  }
  if (takenNames.has(name)) return fieldError("Name taken", `A rule named ${name} already exists.`);

  return undefined;
}
