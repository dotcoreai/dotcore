import { describe, expect, it } from "vitest";

import { SleepingMemberPolicy } from "@/gen/dotcore/inference/v1/routes_pb";
import { fieldError } from "@/lib/field-message";

import {
  MAX_GROUP_MEMBERS,
  MAX_ROUTE_GROUPS,
  type RouteEditorState,
  sleepingPolicyForSave,
  sleepingPolicyFromRoute,
  validateRouteEditor,
} from "./route-draft";

function editor(name: string, groups: string[][]): RouteEditorState {
  return {
    groups: groups.map((deploymentIds, index) => ({ deploymentIds, key: `group-${index}` })),
    name,
    sleepingMemberPolicy: SleepingMemberPolicy.USE_READY,
  };
}

const label = (id: string) => `Label ${id}`;
const invalidName =
  "Use lowercase letters, digits, dashes, and periods, starting with a letter, up to 63 characters.";

describe("route editor validation", () => {
  it("accepts a valid draft", () => {
    expect(validateRouteEditor(editor(" chat-2 ", [["a", "b"], ["c"]]), new Set(), label)).toEqual(
      new Map(),
    );
  });

  it("accepts a name with periods", () => {
    expect(validateRouteEditor(editor("chat.2", [["a"]]), new Set(), label)).toEqual(new Map());
  });

  it.each([
    ["", fieldError("Required", "Route name is required.")],
    ["Chat", fieldError("Invalid name", invalidName)],
    ["chat route", fieldError("Invalid name", invalidName)],
    ["-chat", fieldError("Invalid name", invalidName)],
    [`a${"b".repeat(63)}`, fieldError("Invalid name", invalidName)],
    ["chat_2", fieldError("Invalid name", invalidName)],
    ["taken", fieldError("Name taken", "A route named taken already exists.")],
  ])("rejects the name %j", (name, message) => {
    expect(validateRouteEditor(editor(name, [["a"]]), new Set(["taken"]), label)).toEqual(
      new Map([["name", message]]),
    );
  });

  it("accepts the longest valid name", () => {
    expect(validateRouteEditor(editor(`a${"b".repeat(62)}`, [["a"]]), new Set(), label).size).toBe(
      0,
    );
  });

  it("rejects no groups and more than eight groups", () => {
    expect(validateRouteEditor(editor("chat", []), new Set(), label)).toEqual(
      new Map([["groups", fieldError("Required", "Routes have one to 8 groups.")]]),
    );
    const nine = Array.from({ length: MAX_ROUTE_GROUPS + 1 }, (_, index) => [`d${index}`]);
    expect(validateRouteEditor(editor("chat", nine), new Set(), label).get("groups")).toEqual(
      fieldError("Too many groups", "Routes have one to 8 groups."),
    );
  });

  it("rejects an empty group and a group over 32 members, keyed by group", () => {
    const tooMany = Array.from({ length: MAX_GROUP_MEMBERS + 1 }, (_, index) => `m${index}`);
    expect(validateRouteEditor(editor("chat", [["a"], [], tooMany]), new Set(), label)).toEqual(
      new Map([
        ["group-1-deployment", fieldError("Required", "Choose one to 32 deployments.")],
        ["group-2-deployment", fieldError("Too many", "Choose one to 32 deployments.")],
      ]),
    );
  });

  it("rejects a deployment repeated in a later group on that later group", () => {
    expect(
      validateRouteEditor(
        editor("chat", [
          ["a", "b"],
          ["c", "b"],
        ]),
        new Set(),
        label,
      ),
    ).toEqual(
      new Map([
        ["group-1-deployment", fieldError("Already used", "Label b is already in another group.")],
      ]),
    );
  });

  it("orders errors as the form lays out its fields", () => {
    expect([
      ...validateRouteEditor(editor("", [[], ["a"], ["a"]]), new Set(), label).keys(),
    ]).toEqual(["name", "group-0-deployment", "group-2-deployment"]);
  });
});

describe("sleeping member policy", () => {
  it.each([
    [SleepingMemberPolicy.UNSPECIFIED, SleepingMemberPolicy.USE_READY],
    [SleepingMemberPolicy.USE_READY, SleepingMemberPolicy.USE_READY],
    [SleepingMemberPolicy.WAIT_FOR_WAKE, SleepingMemberPolicy.WAIT_FOR_WAKE],
  ])("reads %s from a stored route as %s", (stored, draft) => {
    expect(sleepingPolicyFromRoute(stored)).toBe(draft);
  });

  it("saves the chosen policy only when there is a fallback group", () => {
    const wait = SleepingMemberPolicy.WAIT_FOR_WAKE;

    expect(
      sleepingPolicyForSave({ ...editor("chat", [["a"], ["b"]]), sleepingMemberPolicy: wait }),
    ).toBe(wait);
    expect(sleepingPolicyForSave({ ...editor("chat", [["a"]]), sleepingMemberPolicy: wait })).toBe(
      SleepingMemberPolicy.USE_READY,
    );
  });
});
