import { create } from "@bufbuild/protobuf";
import { DurationSchema } from "@bufbuild/protobuf/wkt";
import { describe, expect, it } from "vitest";

import { SchedulingRuleViewSchema } from "@/gen/dotcore/scheduling/v1/rules_pb";

import {
  membersLeftAsleep,
  newRuleEditor,
  ruleDeclaration,
  ruleEditorFromView,
  validateRuleEditor,
} from "./rule-draft";

/** A rule waking on request whose members `a` and `c` sleep. */
const wakingRule = create(SchedulingRuleViewSchema, {
  members: [
    { modelDeploymentId: "a", sleeping: true },
    { modelDeploymentId: "b" },
    { modelDeploymentId: "c", sleeping: true },
  ],
  rule: {
    displayName: "Night owls",
    generation: 3n,
    kind: {
      case: "idle",
      value: { pauseAfterIdle: create(DurationSchema, { seconds: 5400n }), wakeOnRequest: true },
    },
    modelDeploymentIds: ["a", "b", "c"],
    schedulingRuleId: "rule-a",
  },
});

describe("rule draft", () => {
  it("starts a new rule pausing after 30 minutes and waking on request", () => {
    expect(newRuleEditor()).toEqual({
      deploymentIds: [],
      idleTime: "30m",
      name: "",
      pauseWhenIdle: true,
      wakeOnRequest: true,
    });
  });

  it("edits a rule as the server returned it and declares it back unchanged", () => {
    const editor = ruleEditorFromView(wakingRule);

    expect(editor).toMatchObject({
      deploymentIds: ["a", "b", "c"],
      idleTime: "1h30m",
      name: "Night owls",
      pauseWhenIdle: true,
      wakeOnRequest: true,
    });
    expect(ruleDeclaration(editor)).toEqual({
      displayName: "Night owls",
      kind: wakingRule.rule!.kind,
      modelDeploymentIds: ["a", "b", "c"],
    });
  });

  it("declares no idle time while pausing is off", () => {
    const declaration = ruleDeclaration({
      ...newRuleEditor(),
      name: " Parked ",
      pauseWhenIdle: false,
    });

    expect(declaration.displayName).toBe("Parked");
    expect(declaration.kind.case).toBe("idle");
    expect(declaration.kind.value?.pauseAfterIdle).toBeUndefined();
    expect(declaration.kind.value?.wakeOnRequest).toBe(true);
  });

  it("flags each invalid field with its tag in form order", () => {
    const errors = validateRuleEditor(
      { ...newRuleEditor(), idleTime: "soon", name: "Night owls" },
      new Set(["Night owls"]),
    );

    expect([...errors].map(([field, message]) => [field, message.tag])).toEqual([
      ["name", "Name taken"],
      ["idleTime", "Invalid time"],
    ]);
    expect(
      [
        ...validateRuleEditor(
          { ...newRuleEditor(), name: "x".repeat(129), pauseWhenIdle: false, wakeOnRequest: false },
          new Set(),
        ),
      ].map(([field, message]) => [field, message.tag]),
    ).toEqual([
      ["name", "Too long"],
      ["wakeOnRequest", "Does nothing"],
    ]);
    expect(validateRuleEditor({ ...newRuleEditor(), name: "Parked" }, new Set()).size).toBe(0);
  });

  it("names the sleeping members a save leaves paused", () => {
    const editor = ruleEditorFromView(wakingRule);

    expect(membersLeftAsleep(editor)).toEqual([]);
    expect(membersLeftAsleep({ ...editor, deploymentIds: ["b", "c"] })).toEqual(["a"]);
    expect(membersLeftAsleep({ ...editor, wakeOnRequest: false })).toEqual(["a", "c"]);
    expect(membersLeftAsleep({ ...newRuleEditor(), deploymentIds: [] })).toEqual([]);
  });
});
