import { ArrowRightIcon } from "lucide-react";
import type { ReactNode, RefObject } from "react";

import type { ParameterSecrets } from "@/components/parameters/parameters";
import { Button } from "@/components/ui/button";
import { Detail, DetailList } from "@/components/ui/detail-list";
import { InspectorSectionHeader } from "@/components/ui/inspector-section-header";
import { Notice } from "@/components/ui/notice";
import { StatusBadge } from "@/components/ui/status-badge";
import { StepProgress, type StepProgressDetail } from "@/components/ui/step-progress";
import {
  deploymentStatus,
  isModelDesiredStateVisible,
  isTransitioningModelStatus,
  localModelSnapshot,
  modelDeploymentDesiredStateLabel,
  modelDeploymentDesiredStateTone,
  modelStatusMessage,
  projectModelDeploymentStatus,
} from "@/domain/model-projection";
import { placementLabel } from "@/domain/placement";
import type { DeploymentRuleSummary } from "@/domain/scheduling-rules";
import {
  PanelMention,
  type RouteMention,
  RouteMentions,
} from "@/features/deployments/panel-mention";
import {
  sharedContextWarning,
  startedBelowResolvedMessage,
} from "@/features/models/runtime/context-answers";
import { deploymentSpeculativeLabel } from "@/features/models/runtime/deployment-speculative";
import {
  CONTEXT_PER_REQUEST_PARAMETER_ID,
  resolvedEngineParameterValue,
  TOTAL_CONTEXT_PARAMETER_ID,
} from "@/features/models/runtime/engine-parameter-values";
import { DeploymentParametersSection } from "@/features/models/runtime/engine-parameters";
import { deploymentKvCachePrecisionLabel } from "@/features/models/runtime/kv-cache-precision";
import { memoryModeLabel } from "@/features/models/runtime/memory-mode";
import { SharesSection, type ShareSummary } from "@/features/models/sharing/shares-section";
import { type Model } from "@/gen/dotcore/catalog/v1/model_pb";
import {
  type ModelDeployment,
  type ResolvedLocalModelDeploymentSnapshot,
} from "@/gen/dotcore/model/v1/deployment_pb";
import {
  type ModelDeploymentProgress,
  ModelDeploymentStatus,
  ModelDeploymentStep,
  type ModelDeploymentSteps,
} from "@/gen/dotcore/model/v1/state_pb";
import { type ConfiguredExecutionTarget, type Machine } from "@/gen/dotcore/site/v1/service_pb";
import { type FieldMessage } from "@/lib/field-message";
import { formatBytes, formatCompactCount, formatRelativeTime } from "@/lib/format";

/** A scheduling rule the deployment inspector mentions, with the link to its panel. */
export interface RuleMention extends DeploymentRuleSummary {
  href: string;
}

/**
 * The model deployment inspector root. It answers whether the deployment is healthy, how it is
 * configured, what it is and what it uses, then how it serves requests, as a stack of titled
 * sections, keeping the full resolved configuration one click away.
 */
export function DeploymentOverview({
  catalogModel,
  catalogModelHref,
  containingRoutes,
  deployment,
  executionTargets,
  logOpenerRef,
  memory,
  requests,
  schedulingRules,
  secrets,
  onOpenConfiguration,
  onOpenLogs,
  onShare,
  placementMachine,
  placementMachineHref,
  shares,
  showLogs,
}: {
  catalogModel?: Model;
  catalogModelHref?: string;
  containingRoutes?: readonly RouteMention[];
  deployment: ModelDeployment;
  executionTargets?: readonly ConfiguredExecutionTarget[];
  logOpenerRef?: RefObject<HTMLButtonElement | null>;
  memory?: ReactNode;
  requests?: ReactNode;
  /** The rules targeting the deployment; the section is hidden without any. */
  schedulingRules?: readonly RuleMention[];
  /** The secret engine parameters the deployment holds. */
  secrets?: ParameterSecrets;
  onOpenConfiguration?: () => void;
  onOpenLogs?: () => void;
  /** Opens the share dialog; the section's Share action is hidden without it. */
  onShare?: () => void;
  placementMachine?: Machine;
  placementMachineHref?: string;
  /** The deployment's active shares; the Shares section is hidden when undefined. */
  shares?: readonly ShareSummary[];
  showLogs: boolean;
}) {
  const model = localModelSnapshot(deployment.snapshot);
  const status = deploymentStatus(deployment);
  const state = deployment.state;
  const statusMessage = modelStatusMessage(deployment);
  const transitioning = isTransitioningModelStatus(status);
  const startedAt = state?.startedAt ? formatRelativeTime(state.startedAt) : undefined;
  const updatedAt = state?.updatedAt ? formatRelativeTime(state.updatedAt) : undefined;
  const failure = state?.failure;
  const quantization = model?.modelArtifact?.weightQuantization;
  const totalContext = resolvedEngineParameterValue(
    model?.engineParameterValues,
    TOTAL_CONTEXT_PARAMETER_ID,
  );
  const contextPerRequest = resolvedEngineParameterValue(
    model?.engineParameterValues,
    CONTEXT_PER_REQUEST_PARAMETER_ID,
  );
  const started = deployment.startedContext;
  const startedTotal = started?.totalContextTokens;
  const startedPerRequest = started?.contextTokensPerRequest;
  const advisory = deployment.startedContextAdvisory;
  const totalMessage =
    advisory && startedTotal !== undefined
      ? startedBelowResolvedMessage(startedTotal, advisory.resolvedTotalContextTokens)
      : undefined;
  const memoryMode = memoryModeLabel(model?.memoryMode);
  const sizing = model?.sizing;
  const speculative = model ? deploymentSpeculativeLabel(model, catalogModel) : undefined;
  const kvCachePrecision = model ? deploymentKvCachePrecisionLabel(model, catalogModel) : undefined;
  const devices = state?.observedPlacements.flatMap((placement) => placement.acceleratorDeviceIds);
  const placement = deployment.intent?.placement;
  const placementName = placementLabel(placement, placementMachine, executionTargets);

  return (
    <>
      <section aria-labelledby="deployment-status-heading">
        <InspectorSectionHeader
          action={
            showLogs ? (
              <Button
                onClick={() => onOpenLogs?.()}
                ref={logOpenerRef}
                size="sm"
                type="button"
                variant="link"
              >
                Logs
                <ArrowRightIcon aria-hidden="true" className="size-3.5" />
              </Button>
            ) : undefined
          }
          headingId="deployment-status-heading"
          title="Status"
        />
        <DetailList>
          <Detail
            label="State"
            value={<StatusBadge status={projectModelDeploymentStatus(deployment)} />}
          />
          {isModelDesiredStateVisible(deployment) ? (
            <Detail
              label="Desired"
              value={
                <StatusBadge
                  status={{
                    label: modelDeploymentDesiredStateLabel(deployment.desiredState),
                    tone: modelDeploymentDesiredStateTone(deployment.desiredState),
                  }}
                />
              }
            />
          ) : null}
          {statusMessage ? <Detail label="Message" value={statusMessage} /> : null}
          {!transitioning && startedAt ? (
            <Detail label="Started" title={startedAt.title} value={startedAt.text} />
          ) : null}
          {updatedAt ? (
            <Detail label="Updated" title={updatedAt.title} value={updatedAt.text} />
          ) : null}
          {failure?.code ? <Detail label="Failure code" value={failure.code} /> : null}
        </DetailList>
        {state?.steps?.steps.length ? (
          <DeploymentSteps progress={state.progress} status={state.status} steps={state.steps} />
        ) : null}
        {failure?.message ? (
          <div className="mt-3">
            {/* Notice renders a `p`, so the diagnostics stay inline content rather than block children. */}
            <Notice role="alert" tone="destructive">
              {failure.message}
              {failure.diagnostics.map((diagnostic) => (
                <span className="mt-1.5 block break-words" key={diagnostic}>
                  {diagnostic}
                </span>
              ))}
            </Notice>
          </div>
        ) : null}
      </section>
      {model ? (
        <section aria-labelledby="deployment-configuration-heading">
          <InspectorSectionHeader
            action={
              <Button
                onClick={() => onOpenConfiguration?.()}
                size="sm"
                type="button"
                variant="link"
              >
                View all
                <ArrowRightIcon aria-hidden="true" className="size-3.5" />
              </Button>
            }
            headingId="deployment-configuration-heading"
            title="Configuration"
          />
          <DetailList>
            {quantization ? <Detail label="Quantization" value={quantization} /> : null}
            {memoryMode ? <Detail label="Memory mode" value={memoryMode} /> : null}
            {sizing?.acceleratorMemoryBytes === undefined ? null : (
              <Detail
                label={sizing.wholePoolClaim ? "Memory claim" : "Memory estimate"}
                title={
                  sizing.claimWhileRunning
                    ? "Counted against the machine's memory while the deployment runs."
                    : "Counted against the machine's memory until the deployment is measured."
                }
                value={formatBytes(sizing.acceleratorMemoryBytes)}
              />
            )}
            {(startedTotal ?? totalContext) === undefined ? null : (
              <ContextDetail
                label="Total context"
                message={totalMessage}
                tokens={startedTotal ?? totalContext!}
              />
            )}
            {(startedPerRequest ?? contextPerRequest) === undefined ? null : (
              <ContextDetail
                label="Context per request"
                message={started?.sharedContextContention ? sharedContextWarning : undefined}
                tokens={startedPerRequest ?? contextPerRequest!}
              />
            )}
            {kvCachePrecision ? (
              <Detail label="KV cache precision" value={kvCachePrecision} />
            ) : null}
            {speculative ? <Detail label="Speculative decoding" value={speculative} /> : null}
          </DetailList>
        </section>
      ) : null}
      {model ? <DeploymentParametersSection secrets={secrets} snapshot={model} /> : null}
      <section aria-labelledby="deployment-identity-heading">
        <InspectorSectionHeader headingId="deployment-identity-heading" title="Deployment" />
        <DetailList>
          <Detail label="Deployment ID" value={deployment.modelDeploymentId} />
          <Detail
            label="Model"
            value={<DeploymentModelMention href={catalogModelHref} snapshot={model} />}
          />
          {model ? <Detail label="Profile" value={model.profileId} /> : null}
          <Detail
            label="Placement"
            value={
              placement ? (
                <PanelMention colorKey={placement.siteNodeId} href={placementMachineHref}>
                  {placementName}
                </PanelMention>
              ) : (
                placementName
              )
            }
          />
          {devices?.length ? <Detail label="Devices" value={devices.join(", ")} /> : null}
          <Detail label="Routes" value={<RouteMentions routes={containingRoutes} />} />
        </DetailList>
        {memory}
      </section>
      {schedulingRules?.length ? <SchedulingSection rules={schedulingRules} /> : null}
      {shares ? <SharesSection onShare={onShare} shares={shares} /> : null}
      {requests}
    </>
  );
}

/** The rules targeting the deployment, read-only: what each does and the next event. */
function SchedulingSection({ rules }: { rules: readonly RuleMention[] }) {
  return (
    <section aria-labelledby="deployment-scheduling-heading">
      <InspectorSectionHeader headingId="deployment-scheduling-heading" title="Scheduling" />
      {rules.map((rule) => (
        <DetailList key={rule.ruleId}>
          <Detail
            label="Rule"
            value={
              <PanelMention colorKey={rule.ruleId} href={rule.href}>
                {rule.name}
              </PanelMention>
            }
          />
          <Detail
            label="Behavior"
            value={rule.behavior.map((line) => (
              <span className="block" key={line}>
                {line}
              </span>
            ))}
          />
          {rule.next ? <Detail label="Next" value={rule.next} /> : null}
        </DetailList>
      ))}
    </section>
  );
}

/**
 * The step bar of a starting deployment. The artifact checking and download steps also show the
 * artifacts' byte progress: bytes downloaded while downloading, bytes verified while loading, with
 * a percentage once the total size is known.
 */
export function DeploymentSteps({
  className = "mt-3",
  progress,
  status,
  steps,
}: {
  className?: string;
  progress: ModelDeploymentProgress | undefined;
  status: ModelDeploymentStatus;
  steps: ModelDeploymentSteps;
}) {
  const current = steps.steps[steps.current];
  const artifactStep =
    current === ModelDeploymentStep.CHECKING_ARTIFACTS ||
    current === ModelDeploymentStep.DOWNLOADING_ARTIFACTS;

  return (
    <StepProgress
      className={className}
      current={steps.current}
      currentProgress={artifactStep && progress ? artifactProgress(progress, status) : undefined}
      steps={steps.steps.map(modelStepLabel)}
    />
  );
}

function artifactProgress(
  progress: ModelDeploymentProgress,
  status: ModelDeploymentStatus,
): StepProgressDetail {
  const { completed, percent, total } = progress;
  const verb = status === ModelDeploymentStatus.LOADING ? "verified" : "downloaded";
  if (total === undefined || percent === undefined) {
    return { text: `${formatBytes(completed)} ${verb}` };
  }

  return {
    percent,
    text: `${formatBytes(completed)} / ${formatBytes(total)} ${verb} · ${percent}%`,
  };
}

function modelStepLabel(step: ModelDeploymentStep): string {
  switch (step) {
    case ModelDeploymentStep.CHECKING_ARTIFACTS:
      return "Checking artifacts";
    case ModelDeploymentStep.DOWNLOADING_ARTIFACTS:
      return "Downloading artifacts";
    case ModelDeploymentStep.PREPARING_ENGINE:
      return "Preparing engine";
    case ModelDeploymentStep.STARTING:
      return "Starting";
    case ModelDeploymentStep.LOADING_MODEL:
      return "Loading model";
    default:
      return "Starting";
  }
}

function DeploymentModelMention({
  href,
  snapshot,
}: {
  href?: string;
  snapshot: ResolvedLocalModelDeploymentSnapshot | undefined;
}) {
  if (!snapshot) return <>Unavailable</>;

  return (
    <PanelMention colorKey={snapshot.modelId} href={href}>
      {snapshot.modelDisplayName}
    </PanelMention>
  );
}

/** A context detail showing the compact token count, with the exact count on hover. */
function ContextDetail({
  label,
  message,
  tokens,
}: {
  label: string;
  message?: FieldMessage;
  tokens: bigint;
}) {
  return (
    <Detail
      label={label}
      message={message}
      title={`${tokens.toLocaleString("en-US")} tokens`}
      value={formatCompactCount(Number(tokens))}
    />
  );
}
