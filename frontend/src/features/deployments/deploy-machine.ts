import { executionTargetKey, executionTargetPresentation } from "@/domain/execution-target";
import type {
  ConfiguredExecutionTarget,
  ExecutionTargetWorkloadKind,
} from "@/gen/dotcore/site/v1/service_pb";
import { fieldError, type FieldMessage } from "@/lib/field-message";

/** The machine a deploy dialog sends its deployment to: one execution target of one node. */
export interface DeployMachine {
  executionTargetId: string;
  siteNodeId: string;
}

/** Where the chosen machine stands when Deploy checks it against fresh site state. */
export type DeployMachineCheck = "available" | "unavailable" | "unchecked";

/**
 * Reads the site's execution targets again right before a deploy and reports whether the chosen
 * one still takes deployments of `workloadKind`. A read that fails leaves it unchecked, so the
 * dialog keeps the choice and lets the operator retry.
 */
export async function checkDeployMachine(
  refresh: () => Promise<ConfiguredExecutionTarget[] | undefined>,
  machine: DeployMachine,
  workloadKind: ExecutionTargetWorkloadKind,
): Promise<DeployMachineCheck> {
  const targets = await refresh();
  if (!targets) return "unchecked";

  const key = executionTargetKey(machine);
  const target = targets.find(
    (candidate) => candidate.workloadKind === workloadKind && executionTargetKey(candidate) === key,
  );
  return target && executionTargetPresentation(target).deployable ? "available" : "unavailable";
}

/** The Machine field's error when no machine is chosen. */
export const machineRequiredError = fieldError("Required", "Choose a machine.");

/** The Machine field's error for a chosen machine that can no longer take the deployment. */
export function machineUnavailableError(machineName: string): FieldMessage {
  return fieldError(
    "Unavailable",
    `${machineName} can no longer take this deployment. Choose another machine.`,
  );
}

/** The deploy error when the chosen machine couldn't be checked before deploying. */
export const machineUncheckedMessage =
  "Couldn't check the machine before deploying. Deploy again to retry.";

/**
 * What the Machine field says about the site's machines as a whole, when they leave nothing to
 * choose: a failed read, no machine for this kind of workload, or none that takes deployments now.
 */
export function machineSiteError({
  deployableCount,
  kind,
  loadError,
  targetCount,
}: {
  deployableCount: number;
  /** What the machines would run, such as "models", for the sentence naming none. */
  kind: string;
  loadError?: string;
  targetCount: number;
}): FieldMessage | undefined {
  if (loadError) return fieldError("Couldn't load", loadError);
  if (!targetCount)
    return fieldError(
      "No machine",
      `No machine can run ${kind} yet. Add one on the Machines page.`,
    );
  if (!deployableCount)
    return fieldError("None available", "No machine can take deployments right now.");
  return undefined;
}
