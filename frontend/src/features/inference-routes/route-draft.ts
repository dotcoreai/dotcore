import {
  type InferenceRouteView,
  SleepingMemberPolicy,
} from "@/gen/dotcore/inference/v1/routes_pb";
import { fieldError, type FieldMessage } from "@/lib/field-message";
import { type FieldErrors, toFieldErrors } from "@/lib/form-validation";

/**
 * One fallback group being edited. `key` is a stable draft-only identity, so reordering moves a
 * group's controls with it instead of swapping their contents. Its selection is derived from the
 * member count on save.
 */
export type RouteEditorGroup = { key: string; deploymentIds: string[] };
export type RouteEditorState = {
  route?: InferenceRouteView;
  name: string;
  allowAnonymous?: boolean;
  groups: RouteEditorGroup[];
  /** What a request does when an earlier group's model is asleep; never unspecified in a draft. */
  sleepingMemberPolicy: SleepingMemberPolicy;
};

/** Route names: a lowercase letter, then up to 62 lowercase letters, digits, dashes, or periods. */
const ROUTE_NAME_PATTERN = /^[a-z][a-z0-9.-]{0,62}$/;
export const MAX_ROUTE_GROUPS = 8;

/** The field label of the sleeping member policy, where a route's policy is edited or shown. */
export const sleepingMemberPolicyLabel = "When an earlier model is sleeping";

/** The choice that holds a request until the sleeping model wakes. */
export const waitForWakeTitle = "Wait for it to wake";
export const MAX_GROUP_MEMBERS = 32;

/**
 * Checks a route draft against the route contract before it is saved: name format and uniqueness
 * against the loaded routes, group count, members per group, and no deployment in two groups.
 * Errors are keyed by field (`name`, `groups`, `group-<index>-deployment`) in form order, so the
 * form can show each next to its field and focus the first.
 */
export function validateRouteEditor(
  editor: RouteEditorState,
  takenNames: ReadonlySet<string>,
  deploymentLabel: (id: string) => string,
): FieldErrors {
  const name = editor.name.trim();
  const entries: Array<readonly [string, FieldMessage | undefined]> = [
    ["name", nameError(name, takenNames)],
  ];

  if (editor.groups.length < 1 || editor.groups.length > MAX_ROUTE_GROUPS) {
    entries.push([
      "groups",
      fieldError(
        editor.groups.length < 1 ? "Required" : "Too many groups",
        `Routes have one to ${MAX_ROUTE_GROUPS} groups.`,
      ),
    ]);
  }

  const seen = new Set<string>();
  for (const [index, group] of editor.groups.entries()) {
    const repeated = group.deploymentIds.find((id) => seen.has(id));
    group.deploymentIds.forEach((id) => seen.add(id));
    entries.push([
      `group-${index}-deployment`,
      group.deploymentIds.length < 1 || group.deploymentIds.length > MAX_GROUP_MEMBERS
        ? fieldError(
            group.deploymentIds.length < 1 ? "Required" : "Too many",
            `Choose one to ${MAX_GROUP_MEMBERS} deployments.`,
          )
        : repeated
          ? fieldError("Already used", `${deploymentLabel(repeated)} is already in another group.`)
          : undefined,
    ]);
  }

  return toFieldErrors(entries);
}

/** The policy a draft reads from a stored route: unspecified means use the ready member. */
export function sleepingPolicyFromRoute(policy: SleepingMemberPolicy): SleepingMemberPolicy {
  return policy === SleepingMemberPolicy.WAIT_FOR_WAKE
    ? SleepingMemberPolicy.WAIT_FOR_WAKE
    : SleepingMemberPolicy.USE_READY;
}

/**
 * The policy a save sends. With no fallback group there is no earlier model to wait for, so the
 * route keeps the default whatever the draft last held.
 */
export function sleepingPolicyForSave(editor: RouteEditorState): SleepingMemberPolicy {
  return editor.groups.length > 1 ? editor.sleepingMemberPolicy : SleepingMemberPolicy.USE_READY;
}

/** A new, empty group with a fresh draft identity. */
export function newEditorGroup(deploymentIds: string[] = []): RouteEditorGroup {
  nextGroupKey += 1;
  return { key: `group-${nextGroupKey}`, deploymentIds };
}

function nameError(name: string, takenNames: ReadonlySet<string>): FieldMessage | undefined {
  if (!name) return fieldError("Required", "Route name is required.");
  if (!ROUTE_NAME_PATTERN.test(name)) {
    return fieldError(
      "Invalid name",
      "Use lowercase letters, digits, dashes, and periods, starting with a letter, up to 63 characters.",
    );
  }
  if (takenNames.has(name))
    return fieldError("Name taken", `A route named ${name} already exists.`);
  return undefined;
}

let nextGroupKey = 0;
