import type { Duration } from "@bufbuild/protobuf/wkt";

import {
  type IdleRule,
  type SchedulingRule,
  type SchedulingRuleMemberStatus,
  type SchedulingRuleView,
  SwapGroupBackgroundWake,
  type SwapGroupRule,
} from "@/gen/dotcore/scheduling/v1/rules_pb";
import { formatRelativeTime } from "@/lib/format";

/** The idle settings of a rule, or undefined for a rule of another kind. */
export function idleRuleOf(rule: SchedulingRule | undefined): IdleRule | undefined {
  return rule?.kind.case === "idle" ? rule.kind.value : undefined;
}

/** The swap group settings of a rule, or undefined for a rule of another kind. */
export function swapGroupRuleOf(rule: SchedulingRule | undefined): SwapGroupRule | undefined {
  return rule?.kind.case === "swapGroup" ? rule.kind.value : undefined;
}

/** The short name of a rule's kind, such as "Idle". */
export function ruleKindLabel(rule: SchedulingRule): string {
  switch (rule.kind.case) {
    case "idle":
      return "Idle";
    case "swapGroup":
      return "Swap group";
    default:
      return "Unknown";
  }
}

/** Wording for a rule that wakes its paused deployments when a request arrives. */
export const wakesOnRequestLabel = "Wakes on request";

/** The status of a deployment that is paused and wakes when a request arrives. */
export const sleepingLabel = "Sleeping";

/**
 * What a rule does to its models, one phrase per effect. An idle rule says when it pauses them and
 * whether a request wakes them; a swap group says that a request wakes them by pausing other
 * members, and whether a wake no request waits for may pause them too.
 */
export function ruleBehaviorLabels(rule: SchedulingRule): string[] {
  const idle = idleRuleOf(rule);
  if (idle) {
    return [
      idle.pauseAfterIdle
        ? `Pauses after ${formatIdleTime(idle.pauseAfterIdle)} idle`
        : "Never pauses on its own",
      idle.wakeOnRequest ? wakesOnRequestLabel : "Stays paused until resumed",
    ];
  }

  const swapGroup = swapGroupRuleOf(rule);
  if (swapGroup) {
    return [
      wakesOnRequestLabel,
      "Pauses other members to make room",
      ...(swapGroup.backgroundWake === SwapGroupBackgroundWake.SWAP
        ? ["Background wakes may pause others"]
        : []),
    ];
  }

  return [];
}

/** Whether a rule wakes its paused models when a request reaches one of their routes. */
export function ruleWakesOnRequest(rule: SchedulingRule | undefined): boolean {
  return Boolean(idleRuleOf(rule)?.wakeOnRequest || swapGroupRuleOf(rule));
}

/**
 * A member's scheduling state as the server reports it: waking or draining with the requests it
 * holds, sleeping, or when it next pauses. Undefined when the scheduler reports nothing pending.
 */
export function memberScheduleLabel(
  member: SchedulingRuleMemberStatus | undefined,
  now: Date = new Date(),
): string | undefined {
  if (!member) return undefined;
  if (member.waking) {
    return withWaiting("Waking", member);
  }
  if (member.draining) return withWaiting("Draining", member);
  if (member.sleeping) return sleepingLabel;
  if (member.pausesAt) return `Pauses ${formatRelativeTime(member.pausesAt, now).text}`;

  return undefined;
}

/** The rules that target a model deployment, in listed order. */
export function rulesTargeting(
  views: readonly SchedulingRuleView[],
  modelDeploymentId: string,
): SchedulingRuleView[] {
  return views.filter((view) => view.rule?.modelDeploymentIds.includes(modelDeploymentId));
}

/** Whether a rule targeting the model deployment wakes it when a request reaches one of its routes. */
export function wakesOnRequest(
  views: readonly SchedulingRuleView[],
  modelDeploymentId: string,
): boolean {
  return rulesTargeting(views, modelDeploymentId).some((view) => ruleWakesOnRequest(view.rule));
}

/** A rule targeting a model deployment, as the deployment's views word it. */
export interface DeploymentRuleSummary {
  /** What the rule does to its models. */
  behavior: string[];
  name: string;
  /** What the server reports pending for the deployment, such as when it next pauses. */
  next?: string;
  ruleId: string;
}

/**
 * The rules targeting a model deployment, each with its behavior and the deployment's next event.
 * A swap group also names the other members it takes turns with; `deploymentName` names a model
 * deployment by its ID, which shows when it gives none.
 */
export function deploymentRuleSummaries(
  views: readonly SchedulingRuleView[],
  modelDeploymentId: string,
  now: Date = new Date(),
  deploymentName: (id: string) => string | undefined = () => undefined,
): DeploymentRuleSummary[] {
  return rulesTargeting(views, modelDeploymentId).flatMap((view) => {
    const rule = view.rule;
    if (!rule) return [];

    const others = swapGroupRuleOf(rule)
      ? rule.modelDeploymentIds.filter((id) => id !== modelDeploymentId)
      : [];

    return [
      {
        behavior: [
          ...(others.length
            ? [`Swaps with ${others.map((id) => deploymentName(id) ?? id).join(", ")}`]
            : []),
          ...ruleBehaviorLabels(rule),
        ],
        name: rule.displayName,
        next: memberScheduleLabel(memberOf(view, modelDeploymentId), now),
        ruleId: rule.schedulingRuleId,
      },
    ];
  });
}

/** What the Models list shows of a deployment's scheduling. */
export interface DeploymentScheduleSummary {
  /**
   * What the scheduler is doing to the deployment now, such as "Waking · 2 waiting" or "Draining",
   * while a wake or a drain is in progress.
   */
  activity?: string;
  /** The next event, or the names of the rules targeting the deployment; absent with no rule. */
  text?: string;
}

/**
 * The scheduling of a model deployment for a list row: the wake or drain in progress, then the
 * next pause or the wake-on-request state, else the names of its rules.
 */
export function deploymentScheduleSummary(
  views: readonly SchedulingRuleView[],
  modelDeploymentId: string,
  now: Date = new Date(),
): DeploymentScheduleSummary {
  const targeting = rulesTargeting(views, modelDeploymentId);
  const members = targeting.flatMap((view) => memberOf(view, modelDeploymentId) ?? []);
  const names = targeting.flatMap((view) => view.rule?.displayName ?? []).join(", ");
  const active =
    members.find((member) => member.waking) ?? members.find((member) => member.draining);
  if (active) return { activity: memberScheduleLabel(active, now), text: names || undefined };

  const pausing = members.find((member) => member.pausesAt);
  if (pausing) return { text: memberScheduleLabel(pausing, now) };
  if (members.some((member) => member.sleeping)) return { text: sleepingLabel };

  return { text: names || undefined };
}

/** The members of a rule the server reports sleeping, by model deployment ID, in member order. */
export function sleepingMemberIds(view: SchedulingRuleView | undefined): string[] {
  return (view?.members ?? [])
    .filter((member) => member.sleeping)
    .map((member) => member.modelDeploymentId);
}

/** An idle time for reading, such as "30 min" or "1 h 30 min". */
export function formatIdleTime(duration: Duration): string {
  const parts = durationParts(duration).map(({ count, unit }) => `${count} ${unit}`);

  return parts.length ? parts.join(" ") : "0 s";
}

/** An idle time as the operator types it, such as "30m" or "1h30m". */
export function idleTimeInput(duration: Duration): string {
  return durationParts(duration)
    .map(({ count, unit }) => `${count}${inputUnits[unit]}`)
    .join("");
}

/**
 * Reads an idle time typed as hours, minutes and seconds, such as "30m", "1h30m" or "90s", as a
 * whole number of seconds. Undefined when the text is not one, or is zero.
 */
export function parseIdleTime(text: string): bigint | undefined {
  const match = /^\s*(?:(\d+)\s*h)?\s*(?:(\d+)\s*m)?\s*(?:(\d+)\s*s)?\s*$/i.exec(text);
  if (!match || !text.trim()) return undefined;

  const [hours, minutes, seconds] = match.slice(1).map((part) => BigInt(part ?? 0));
  const total = hours * 3600n + minutes * 60n + seconds;

  return total > 0n ? total : undefined;
}

const inputUnits: Record<string, string> = { h: "h", min: "m", s: "s" };

function durationParts(duration: Duration): { count: bigint; unit: string }[] {
  const seconds = duration.seconds;

  return [
    { count: seconds / 3600n, unit: "h" },
    { count: (seconds % 3600n) / 60n, unit: "min" },
    { count: seconds % 60n, unit: "s" },
  ].filter(({ count }) => count > 0n);
}

function withWaiting(state: string, member: SchedulingRuleMemberStatus): string {
  return member.waitingRequests > 0 ? `${state} · ${member.waitingRequests} waiting` : state;
}

function memberOf(
  view: SchedulingRuleView,
  modelDeploymentId: string,
): SchedulingRuleMemberStatus | undefined {
  return view.members.find((member) => member.modelDeploymentId === modelDeploymentId);
}
