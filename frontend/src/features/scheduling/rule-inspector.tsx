import { Pencil, Trash2 } from "lucide-react";
import type { RefObject } from "react";

import { InspectorActions } from "@/components/inspector-actions/inspector-actions";
import { Detail, DetailList } from "@/components/ui/detail-list";
import { InspectorRow, InspectorRowList } from "@/components/ui/inspector-row";
import { InspectorSectionHeader } from "@/components/ui/inspector-section-header";
import { StatusText } from "@/components/ui/status-badge";
import {
  formatIdleTime,
  idleRuleOf,
  memberScheduleLabel,
  ruleKindLabel,
  ruleWakesOnRequest,
  swapGroupRuleOf,
} from "@/domain/scheduling-rules";
import { PanelMention } from "@/features/deployments/panel-mention";
import {
  type SchedulingRuleView,
  SwapGroupBackgroundWake,
} from "@/gen/dotcore/scheduling/v1/rules_pb";
import type { StatusProjection } from "@/lib/status-projection";

/**
 * The rule details action bar: Edit as a visible action and Delete beside it. While an action is
 * saving, both are unavailable. `deleteFocusRef` receives the element the delete confirmation
 * returns focus to.
 */
export function RuleInspectorActions({
  deleteFocusRef,
  onDelete,
  onEdit,
  pending = false,
}: {
  deleteFocusRef?: RefObject<HTMLElement | null>;
  onDelete: () => void;
  onEdit: () => void;
  pending?: boolean;
}) {
  return (
    <InspectorActions
      more={[
        {
          destructive: true,
          disabled: pending,
          focusRef: deleteFocusRef,
          icon: Trash2,
          label: "Delete",
          onSelect: onDelete,
        },
      ]}
      secondary={[{ disabled: pending, icon: Pencil, label: "Edit", onSelect: onEdit }]}
    />
  );
}

/**
 * One model deployment the console knows: its identity-marker color key, its name, the link to its
 * panel, the machine it runs on, and its status.
 */
export interface RuleMemberMention {
  colorKey: string;
  href?: string;
  machineName?: string;
  name: string;
  status: StatusProjection;
}

/**
 * A rule's settings, its models with what the scheduler reports for each, and its identity. A swap
 * group names each model's machine, since models on one machine are the ones that pause each other.
 * A model of a rule that wakes on request but in no route says it never wakes, since no request can
 * reach it. `routedDeploymentIds` is undefined until routes are read, and then hints nothing.
 */
export function RuleDetails({
  deploymentMentions,
  routedDeploymentIds,
  view,
}: {
  deploymentMentions: ReadonlyMap<string, RuleMemberMention>;
  routedDeploymentIds?: ReadonlySet<string>;
  view: SchedulingRuleView;
}) {
  const rule = view.rule!;
  const idle = idleRuleOf(rule);
  const swapGroup = swapGroupRuleOf(rule);
  const wakes = ruleWakesOnRequest(rule);

  return (
    <div className="inspector-sections" data-testid="rule-inspector">
      <section aria-labelledby="rule-behavior-heading">
        <InspectorSectionHeader headingId="rule-behavior-heading" title="Behavior" />
        <DetailList>
          {swapGroup ? null : (
            <Detail
              label="Pause when idle"
              value={
                idle?.pauseAfterIdle ? `After ${formatIdleTime(idle.pauseAfterIdle)}` : "Never"
              }
            />
          )}
          <Detail label="Wake on request" value={wakes ? "Yes" : "No"} />
          {swapGroup ? (
            <Detail
              label="Background wake"
              value={
                swapGroup.backgroundWake === SwapGroupBackgroundWake.SWAP
                  ? "May pause other members"
                  : "Only when it fits"
              }
            />
          ) : null}
        </DetailList>
      </section>
      <section aria-labelledby="rule-models-heading">
        <InspectorSectionHeader headingId="rule-models-heading" title="Models" />
        {rule.modelDeploymentIds.length ? (
          <InspectorRowList ariaLabel="Rule models">
            {rule.modelDeploymentIds.map((id) => {
              const mention = deploymentMentions.get(id);
              const schedule = memberScheduleLabel(
                view.members.find((member) => member.modelDeploymentId === id),
              );

              const unrouted = wakes && routedDeploymentIds && !routedDeploymentIds.has(id);
              const description = [
                swapGroup ? mention?.machineName : undefined,
                unrouted ? "In no route, so it never wakes" : undefined,
              ]
                .filter(Boolean)
                .join(" · ");

              return (
                <InspectorRow
                  description={description || undefined}
                  key={id}
                  label={
                    mention ? (
                      <PanelMention colorKey={mention.colorKey} href={mention.href}>
                        {mention.name}
                      </PanelMention>
                    ) : (
                      id
                    )
                  }
                  trailing={
                    schedule ? (
                      <span className="text-xs font-normal text-muted-foreground">{schedule}</span>
                    ) : mention ? (
                      <StatusText status={mention.status} />
                    ) : undefined
                  }
                />
              );
            })}
          </InspectorRowList>
        ) : (
          <p className="mt-3 text-[12.5px] text-muted-foreground">No models.</p>
        )}
      </section>
      <section aria-labelledby="rule-details-heading">
        <InspectorSectionHeader headingId="rule-details-heading" title="Details" />
        <DetailList>
          <Detail label="Kind" value={ruleKindLabel(rule)} />
          <Detail label="Rule ID" value={rule.schedulingRuleId} />
        </DetailList>
      </section>
    </div>
  );
}
