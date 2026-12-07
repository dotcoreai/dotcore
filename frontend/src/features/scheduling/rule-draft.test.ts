import { create } from "@bufbuild/protobuf";
import { DurationSchema } from "@bufbuild/protobuf/wkt";
import { describe, expect, it } from "vitest";

import { SchedulingRuleViewSchema } from "@/gen/dotcore/scheduling/v1/rules_pb";

import {
  effectiveRuleName,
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

/** A swap group whose member `a` sleeps. */
const swapGroup = create(SchedulingRuleViewSchema, {
  members: [{ modelDeploymentId: "a", sleeping: true }, { modelDeploymentId: "b" }],
  rule: {
    displayName: "GPU 1 swap",
    generation: 2n,
    kind: { case: "swapGroup", value: {} },
    modelDeploymentIds: ["a", "b"],
    schedulingRuleId: "rule-s",
  },
});

const noModelName = () => undefined;
const noNames: ReadonlySet<string> = new Set();

/** A new rule's draft once the operator picked the idle kind. */
function newIdleRule(): RuleEditorState {
  return { ...newRuleEditor(), kind: "idle" };
}

describe("rule draft", () => {
  it("starts a new rule with no kind, pausing after 30 minutes and waking on request", () => {
    expect(newRuleEditor()).toEqual({
      deploymentIds: [],
      idleTime: "30m",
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
    expect(ruleDeclaration(editor, noModelName, noNames)).toEqual({
      displayName: "Night owls",
      kind: wakingRule.rule!.kind,
      modelDeploymentIds: ["a", "b", "c"],
    });
  });

  it("declares no idle time while pausing is off", () => {
    const declaration = ruleDeclaration(
      { ...newIdleRule(), name: " Parked ", pauseWhenIdle: false },
      noModelName,
      noNames,
    );

    expect(declaration.displayName).toBe("Parked");
    const idle = declaration.kind.case === "idle" ? declaration.kind.value : undefined;
    expect(declaration.kind.case).toBe("idle");
    expect(idle?.pauseAfterIdle).toBeUndefined();
    expect(idle?.wakeOnRequest).toBe(true);
  });

  it("flags each invalid field with its tag in form order", () => {
    const errors = validateRuleEditor(
      { ...newIdleRule(), idleTime: "soon", name: "Night owls" },
      noModelName,
      new Set(["Night owls"]),
    );

    expect([...errors].map(([field, message]) => [field, message.tag])).toEqual([
      ["idleTime", "Invalid time"],
      ["name", "Name taken"],
    ]);
    expect(
      [
        ...validateRuleEditor(
          { ...newIdleRule(), name: "x".repeat(129), pauseWhenIdle: false, wakeOnRequest: false },
          noModelName,
          noNames,
        ),
      ].map(([field, message]) => [field, message.tag]),
    ).toEqual([
      ["wakeOnRequest", "Does nothing"],
      ["name", "Too long"],
    ]);
    expect(
      validateRuleEditor({ ...newIdleRule(), name: "Parked" }, noModelName, noNames).size,
    ).toBe(0);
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
      deploymentIds: ["a", "b"],
      kind: "swapGroup",
      name: "GPU 1 swap",
    });
    expect(ruleDeclaration(editor, noModelName, noNames)).toEqual({
      displayName: "GPU 1 swap",
      kind: swapGroup.rule!.kind,
      modelDeploymentIds: ["a", "b"],
    });
  });

  describe("effective rule name", () => {
    const names = new Map([
      ["a", "Qwen3 8B (Q4)"],
      ["b", "Gemma"],
      ["c", "Muse"],
      ["d", "Llama"],
      ["e", "Mistral"],
      ["cafe", "Cafe\u0301 \u{20000}\u{20001}"],
      ["long", "x".repeat(300)],
    ]);
    const modelName = (id: string) => names.get(id);
    const draft = (kind: "idle" | "swapGroup", deploymentIds: string[]): RuleEditorState => ({
      ...newRuleEditor(),
      deploymentIds,
      kind,
    });

    it.each<[string, RuleEditorState, string[], string]>([
      ["no kind yet", newRuleEditor(), [], ""],
      ["idle with no model", draft("idle", []), [], "idle"],
      ["swap group with no model", draft("swapGroup", []), [], "swap"],
      ["one model", draft("swapGroup", ["b"]), [], "swap-gemma"],
      ["slugged words", draft("idle", ["a", "b"]), [], "idle-qwen3-8b-q4-gemma"],
      ["three models", draft("swapGroup", ["c", "a", "b"]), [], "swap-muse-qwen3-8b-q4-and-1-more"],
      [
        "five models",
        draft("swapGroup", ["c", "a", "b", "d", "e"]),
        [],
        "swap-muse-qwen3-8b-q4-and-3-more",
      ],
      ["unknown model alone", draft("idle", ["unknown"]), [], "idle-and-1-more"],
      [
        "unknown model counted as more",
        draft("swapGroup", ["unknown", "b", "c"]),
        [],
        "swap-gemma-muse-and-1-more",
      ],
      ["taken names", draft("idle", ["b"]), ["idle-gemma", "idle-gemma-2"], "idle-gemma-3"],
      [
        "combining marks and astral letters kept",
        draft("idle", ["cafe"]),
        [],
        "idle-cafe\u0301-\u{20000}\u{20001}",
      ],
    ])("suggests %s", (_case, editor, taken, expected) => {
      expect(effectiveRuleName(editor, modelName, new Set(taken))).toBe(expected);
    });

    it("caps a model name on code points and the whole name within the limit", () => {
      const astral = effectiveRuleName(draft("idle", ["x"]), () => "\u{20000}".repeat(60), noNames);
      const long = effectiveRuleName(
        draft("swapGroup", ["long", "long", "long"]),
        modelName,
        noNames,
      );

      expect(astral).toBe(`idle-${"\u{20000}".repeat(40)}`);
      expect([...long].length).toBeLessThanOrEqual(128);
    });

    it("keeps a typed name and an existing rule's name whatever the models are", () => {
      const typed = { ...draft("idle", ["b"]), name: "Mine" };
      const existing = { ...ruleEditorFromView(wakingRule), deploymentIds: ["b"] };

      expect(effectiveRuleName(typed, modelName, noNames)).toBe("Mine");
      expect(effectiveRuleName(existing, modelName, noNames)).toBe("Night owls");
    });

    it("follows the models and the taken names as they change", () => {
      const following = draft("idle", ["b"]);

      expect(effectiveRuleName(following, () => undefined, noNames)).toBe("idle-and-1-more");
      expect(effectiveRuleName(following, modelName, noNames)).toBe("idle-gemma");
      expect(effectiveRuleName(following, modelName, new Set(["idle-gemma"]))).toBe("idle-gemma-2");
      expect(ruleDeclaration(following, modelName, noNames).displayName).toBe("idle-gemma");
      expect(validateRuleEditor(following, modelName, new Set(["idle-gemma"])).size).toBe(0);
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

    expect([...validateRuleEditor(draft, noModelName, noNames)].map(([field]) => field)).toEqual([
      "name",
    ]);
  });

  it("names the sleeping members a swap group save leaves paused: only those it removes", () => {
    const editor = ruleEditorFromView(swapGroup);

    expect(membersLeftAsleep({ ...editor, wakeOnRequest: false })).toEqual([]);
    expect(membersLeftAsleep({ ...editor, deploymentIds: ["b"] })).toEqual(["a"]);
  });
});
