import { create } from "@bufbuild/protobuf";
import { DurationSchema, TimestampSchema } from "@bufbuild/protobuf/wkt";
import { describe, expect, it } from "vitest";

import {
  SchedulingRuleMemberStatusSchema,
  SchedulingRuleSchema,
  SchedulingRuleViewSchema,
  SwapGroupBackgroundWake,
} from "@/gen/dotcore/scheduling/v1/rules_pb";

import {
  deploymentRuleSummaries,
  deploymentScheduleSummary,
  formatIdleTime,
  idleTimeInput,
  memberScheduleLabel,
  parseIdleTime,
  ruleBehaviorLabels,
  ruleKindLabel,
  sleepingMemberIds,
  wakesOnRequest,
} from "./scheduling-rules";

function idleRule(id: string, members: string[], pauseSeconds?: bigint, wake = true) {
  return create(SchedulingRuleSchema, {
    displayName: id,
    generation: 1n,
    kind: {
      case: "idle",
      value: {
        pauseAfterIdle:
          pauseSeconds === undefined
            ? undefined
            : create(DurationSchema, { seconds: pauseSeconds }),
        wakeOnRequest: wake,
      },
    },
    modelDeploymentIds: members,
    schedulingRuleId: id,
  });
}

function swapGroup(
  id: string,
  members: string[],
  backgroundWake = SwapGroupBackgroundWake.UNSPECIFIED,
) {
  return create(SchedulingRuleSchema, {
    displayName: id,
    generation: 1n,
    kind: { case: "swapGroup", value: { backgroundWake } },
    modelDeploymentIds: members,
    schedulingRuleId: id,
  });
}

describe("scheduling rules", () => {
  it.each([
    ["30m", 1800n],
    ["1h30m", 5400n],
    ["90s", 90n],
    ["2h 5m 10s", 7510n],
    ["45M", 2700n],
  ])("reads the idle time %s as %d seconds", (text, seconds) => {
    expect(parseIdleTime(text)).toBe(seconds);
  });

  it.each(["", "30", "0m", "0h0m", "1.5h", "-5m", "1d", "m"])(
    "refuses %j as an idle time",
    (text) => {
      expect(parseIdleTime(text)).toBeUndefined();
    },
  );

  it("shows an idle time for reading and as the operator types it", () => {
    const duration = create(DurationSchema, { seconds: 5410n });

    expect(formatIdleTime(duration)).toBe("1 h 30 min 10 s");
    expect(idleTimeInput(duration)).toBe("1h30m10s");
    expect(formatIdleTime(create(DurationSchema, { seconds: 1800n }))).toBe("30 min");
  });

  it("describes when a rule pauses and whether it wakes", () => {
    expect(ruleBehaviorLabels(idleRule("a", [], 1800n, true))).toEqual([
      "Pauses after 30 min idle",
      "Wakes on request",
    ]);
    expect(ruleBehaviorLabels(idleRule("b", [], undefined, true))).toEqual([
      "Never pauses on its own",
      "Wakes on request",
    ]);
    expect(ruleBehaviorLabels(idleRule("c", [], 300n, false))).toEqual([
      "Pauses after 5 min idle",
      "Stays paused until resumed",
    ]);
  });

  it("words a member's state from what the server reports", () => {
    const now = new Date("2026-12-02T10:00:00Z");
    const member = (init: Parameters<typeof create<typeof SchedulingRuleMemberStatusSchema>>[1]) =>
      create(SchedulingRuleMemberStatusSchema, { modelDeploymentId: "a", ...init });

    expect(memberScheduleLabel(member({ waking: true, waitingRequests: 2 }), now)).toBe(
      "Waking · 2 waiting",
    );
    expect(memberScheduleLabel(member({ waking: true }), now)).toBe("Waking");
    expect(memberScheduleLabel(member({ sleeping: true }), now)).toBe("Sleeping");
    expect(
      memberScheduleLabel(
        member({
          pausesAt: create(TimestampSchema, {
            seconds: BigInt(Date.parse("2026-12-02T10:18:00Z") / 1000),
          }),
        }),
        now,
      ),
    ).toBe("Pauses in 18 minutes");
    expect(memberScheduleLabel(member({}), now)).toBeUndefined();
  });

  it("finds whether a rule wakes a deployment and which members sleep", () => {
    const views = [
      create(SchedulingRuleViewSchema, {
        members: [
          { modelDeploymentId: "a", sleeping: true },
          { modelDeploymentId: "b" },
          { modelDeploymentId: "c", sleeping: true },
        ],
        rule: idleRule("wakes", ["a", "b", "c"], 60n, true),
      }),
      create(SchedulingRuleViewSchema, { rule: idleRule("pauses", ["d"], 60n, false) }),
    ];

    expect(wakesOnRequest(views, "b")).toBe(true);
    expect(wakesOnRequest(views, "d")).toBe(false);
    expect(wakesOnRequest(views, "e")).toBe(false);
    expect(sleepingMemberIds(views[0])).toEqual(["a", "c"]);
  });

  it("summarizes a deployment's rules and its list row from the server's member state", () => {
    const now = new Date("2026-12-02T10:00:00Z");
    const pausesAt = create(TimestampSchema, {
      seconds: BigInt(Date.parse("2026-12-02T10:18:00Z") / 1000),
    });
    const views = [
      create(SchedulingRuleViewSchema, {
        members: [{ modelDeploymentId: "a", pausesAt }],
        rule: idleRule("Night owls", ["a", "b", "c"], 1800n, true),
      }),
      create(SchedulingRuleViewSchema, { rule: idleRule("Weekend", ["a"], 60n, false) }),
    ];

    expect(deploymentRuleSummaries(views, "a", now)).toEqual([
      {
        behavior: ["Pauses after 30 min idle", "Wakes on request"],
        name: "Night owls",
        next: "Pauses in 18 minutes",
        ruleId: "Night owls",
      },
      {
        behavior: ["Pauses after 1 min idle", "Stays paused until resumed"],
        name: "Weekend",
        next: undefined,
        ruleId: "Weekend",
      },
    ]);
    expect(deploymentScheduleSummary(views, "a", now)).toEqual({ text: "Pauses in 18 minutes" });
    expect(deploymentScheduleSummary(views, "b", now)).toEqual({ text: "Night owls" });
    expect(deploymentScheduleSummary(views, "z", now)).toEqual({});
  });

  it("names each kind and describes what a swap group does", () => {
    expect(ruleKindLabel(idleRule("a", []))).toBe("Idle");
    expect(ruleKindLabel(swapGroup("s", []))).toBe("Swap group");
    expect(ruleBehaviorLabels(swapGroup("s", []))).toEqual([
      "Wakes on request",
      "Pauses other members to make room",
    ]);
    expect(ruleBehaviorLabels(swapGroup("t", [], SwapGroupBackgroundWake.SWAP))).toEqual([
      "Wakes on request",
      "Pauses other members to make room",
      "Background wakes may pause others",
    ]);
  });

  it("words a draining member with the requests it holds", () => {
    const member = (init: Parameters<typeof create<typeof SchedulingRuleMemberStatusSchema>>[1]) =>
      create(SchedulingRuleMemberStatusSchema, { modelDeploymentId: "a", ...init });

    expect(memberScheduleLabel(member({ draining: true }))).toBe("Draining");
    expect(memberScheduleLabel(member({ draining: true, waitingRequests: 1 }))).toBe(
      "Draining · 1 waiting",
    );
  });

  it("summarizes a swap group member: its partners, its wake and its drain", () => {
    const now = new Date("2026-12-02T10:00:00Z");
    const pausesAt = create(TimestampSchema, {
      seconds: BigInt(Date.parse("2026-12-02T10:18:00Z") / 1000),
    });
    const names = new Map([
      ["a", "Gemma"],
      ["b", "Qwen"],
    ]);
    const views = [
      create(SchedulingRuleViewSchema, {
        members: [{ modelDeploymentId: "a", pausesAt }],
        rule: idleRule("Night owls", ["a"], 1800n, true),
      }),
      create(SchedulingRuleViewSchema, {
        members: [
          { draining: true, modelDeploymentId: "a" },
          { modelDeploymentId: "b", sleeping: true },
          { modelDeploymentId: "c", waitingRequests: 2, waking: true },
        ],
        rule: swapGroup("GPU 1 swap", ["a", "b", "c"]),
      }),
    ];

    expect(deploymentRuleSummaries(views, "a", now, (id) => names.get(id))).toEqual([
      {
        behavior: ["Pauses after 30 min idle", "Wakes on request"],
        name: "Night owls",
        next: "Pauses in 18 minutes",
        ruleId: "Night owls",
      },
      {
        behavior: ["Swaps with Qwen, c", "Wakes on request", "Pauses other members to make room"],
        name: "GPU 1 swap",
        next: "Draining",
        ruleId: "GPU 1 swap",
      },
    ]);
    expect(deploymentRuleSummaries(views, "b", now, (id) => names.get(id))).toEqual([
      {
        behavior: ["Swaps with Gemma, c", "Wakes on request", "Pauses other members to make room"],
        name: "GPU 1 swap",
        next: "Sleeping",
        ruleId: "GPU 1 swap",
      },
    ]);
    expect(deploymentScheduleSummary(views, "a", now)).toEqual({
      activity: "Draining",
      text: "Night owls, GPU 1 swap",
    });
    expect(deploymentScheduleSummary(views, "b", now)).toEqual({ text: "Sleeping" });
    expect(deploymentScheduleSummary(views, "c", now)).toEqual({
      activity: "Waking · 2 waiting",
      text: "GPU 1 swap",
    });
    expect(wakesOnRequest(views, "b")).toBe(true);
    expect(sleepingMemberIds(views[1])).toEqual(["b"]);
  });
});
