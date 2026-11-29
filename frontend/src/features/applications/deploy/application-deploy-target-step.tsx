import type { RefObject } from "react";

import { DeploymentStepHeading } from "@/features/deployments/deployment-form-layout";
import { ExecutionTargetSummary } from "@/features/deployments/execution-target-presentation";
import { MachinePicker } from "@/features/deployments/machine-picker";
import type { ConfiguredExecutionTarget } from "@/gen/dotcore/site/v1/service_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import type { FieldMessage } from "@/lib/field-message";

interface ApplicationDeployTargetStepProps {
  disabled: boolean;
  error?: FieldMessage;
  /** The site's application execution targets, deployable or not. */
  executionTargets: readonly ConfiguredExecutionTarget[];
  inputRef: RefObject<HTMLElement | null>;
  /** Whether the first read of the machines is still in flight. */
  loading: boolean;
  onBlur: () => void;
  onSelect: (target: ConfiguredExecutionTarget | undefined) => void;
  selectedExecutionTarget?: ConfiguredExecutionTarget;
  /** What the Machine field says when the site's machines leave nothing to choose. */
  siteMessage?: FieldMessage;
  /** Whether the machine list is current; choices wait for it. */
  targetsCurrent: boolean;
}

/**
 * The Machine step of the application deploy dialog: the machine the deployment runs on, with the
 * reason a machine can't take it, and the chosen machine's facts.
 */
export function ApplicationDeployTargetStep({
  disabled,
  error,
  executionTargets,
  inputRef,
  loading,
  onBlur,
  onSelect,
  selectedExecutionTarget,
  siteMessage,
  targetsCurrent,
}: ApplicationDeployTargetStepProps) {
  const loadingVisible = useDelayedLoading(loading);

  return (
    <div className="grid gap-4">
      <DeploymentStepHeading>Machine</DeploymentStepHeading>
      <MachinePicker
        disabled={disabled}
        error={error}
        executionTargets={executionTargets}
        inputRef={inputRef}
        loading={loading}
        loadingMessageVisible={loadingVisible}
        loadingPresentation={loading || loadingVisible}
        onBlur={onBlur}
        onSelect={onSelect}
        siteMessage={siteMessage}
        targetsCurrent={targetsCurrent}
        value={selectedExecutionTarget}
      />
      {selectedExecutionTarget ? <ExecutionTargetSummary target={selectedExecutionTarget} /> : null}
    </div>
  );
}
