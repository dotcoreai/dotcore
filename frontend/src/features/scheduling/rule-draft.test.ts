import { create } from "@bufbuild/protobuf";
import { DurationSchema } from "@bufbuild/protobuf/wkt";
import { describe, expect, it } from "vitest";

import {
  SchedulingRuleViewSchema,
  SwapGroupBackgroundWake,
} from "@/gen/dotcore/scheduling/v1/rules_pb";

import {
  membersLeftAsleep,
  newRuleEditor,
  ruleDeclaration,
  ruleEditorFromView,
  type RuleEditorState,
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

/** A swap group that pauses others for background wakes too, whose member `a` sleeps. */
const swapGroup = create(SchedulingRuleViewSchema, {
  members: [{ modelDeploymentId: "a", sleeping: true }, { modelDeploymentId: "b" }],
  rule: {
    displayName: "GPU 1 swap",
    generation: 2n,
    kind: { case: "swapGroup", value: { backgroundWake: SwapGroupBackgroundWake.SWAP } },
    modelDeploymentIds: ["a", "b"],
    schedulingRuleId: "rule-s",
  },
});

/** A new rule's draft once the operator picked the idle kind. */
function newIdleRule(): RuleEditorState {
  return { ...newRuleEditor(), kind: "idle" };
}

describe("rule draft", () => {
  it("starts a new rule with no kind, pausing after 30 minutes and waking on request", () => {
    expect(newRuleEditor()).toEqual({
      backgroundWake: SwapGroupBackgroundWake.UNSPECIFIED,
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
      kind: "idle",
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
      ...newIdleRule(),
      name: " Parked ",
      pauseWhenIdle: false,
    });

    expect(declaration.displayName).toBe("Parked");
    const idle = declaration.kind.case === "idle" ? declaration.kind.value : undefined;
    expect(declaration.kind.case).toBe("idle");
    expect(idle?.pauseAfterIdle).toBeUndefined();
    expect(idle?.wakeOnRequest).toBe(true);
  });

  it("flags each invalid field with its tag in form order", () => {
    const errors = validateRuleEditor(
      { ...newIdleRule(), idleTime: "soon", name: "Night owls" },
      new Set(["Night owls"]),
    );

    expect([...errors].map(([field, message]) => [field, message.tag])).toEqual([
      ["name", "Name taken"],
      ["idleTime", "Invalid time"],
    ]);
    expect(
      [
        ...validateRuleEditor(
          { ...newIdleRule(), name: "x".repeat(129), pauseWhenIdle: false, wakeOnRequest: false },
          new Set(),
        ),
      ].map(([field, message]) => [field, message.tag]),
    ).toEqual([
      ["name", "Too long"],
      ["wakeOnRequest", "Does nothing"],
    ]);
    expect(validateRuleEditor({ ...newIdleRule(), name: "Parked" }, new Set()).size).toBe(0);
  });

  it("names the sleeping members a save leaves paused", () => {
    const editor = ruleEditorFromView(wakingRule);

    expect(membersLeftAsleep(editor)).toEqual([]);
    expect(membersLeftAsleep({ ...editor, deploymentIds: ["b", "c"] })).toEqual(["a"]);
    expect(membersLeftAsleep({ ...editor, wakeOnRequest: false })).toEqual(["a", "c"]);
    expect(membersLeftAsleep({ ...newIdleRule(), deploymentIds: [] })).toEqual([]);
  });

  it("edits a swap group as the server returned it and declares it back unchanged", () => {
    const editor = ruleEditorFromView(swapGroup);

    expect(editor).toMatchObject({
      backgroundWake: SwapGroupBackgroundWake.SWAP,
      deploymentIds: ["a", "b"],
      kind: "swapGroup",
      name: "GPU 1 swap",
    });
    expect(ruleDeclaration(editor)).toEqual({
      displayName: "GPU 1 swap",
      kind: swapGroup.rule!.kind,
      modelDeploymentIds: ["a", "b"],
    });
  });

  it("checks only the name of a swap group, whatever the idle settings hold", () => {
    const draft: RuleEditorState = {
      ...newRuleEditor(),
      idleTime: "soon",
      kind: "swapGroup",
      name: "",
      pauseWhenIdle: false,
      wakeOnRequest: false,
    };

    expect([...validateRuleEditor(draft, new Set())].map(([field]) => field)).toEqual(["name"]);
  });

  it("names the sleeping members a swap group save leaves paused: only those it removes", () => {
    const editor = ruleEditorFromView(swapGroup);

    expect(membersLeftAsleep({ ...editor, wakeOnRequest: false })).toEqual([]);
    expect(membersLeftAsleep({ ...editor, deploymentIds: ["b"] })).toEqual(["a"]);
  });
});
