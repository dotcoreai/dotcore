import type { RefObject } from "react";

import { Combobox } from "@/components/ui/combobox";
import {
  configuredExecutionTargetOption,
  executionTargetKey,
  executionTargetPresentation,
} from "@/domain/execution-target";
import type { ConfiguredExecutionTarget } from "@/gen/dotcore/site/v1/service_pb";
import type { FieldMessage } from "@/lib/field-message";

import type { DeployMachine } from "./deploy-machine";

export interface MachinePickerProps {
  disabled: boolean;
  /** The field's validation error, which takes the place of `siteMessage`. */
  error?: FieldMessage;
  executionTargets: readonly ConfiguredExecutionTarget[];
  /** The control that takes focus when the field is the first with an error. */
  inputRef: RefObject<HTMLElement | null>;
  /** Whether the first read of the machines is still in flight. */
  loading: boolean;
  /** Whether the picker presents loading, which outlasts the read for a minimum visible time. */
  loadingPresentation: boolean;
  loadingMessageVisible: boolean;
  onBlur: () => void;
  onSelect: (target: ConfiguredExecutionTarget | undefined) => void;
  /** What the field says about the site's machines as a whole, such as none taking deployments. */
  siteMessage?: FieldMessage;
  /** Whether the listed machines reflect the latest successful read. */
  targetsCurrent: boolean;
  /** Why a machine can't run what is deployed, which disables it; undefined when it can. */
  unavailableReason?: (target: ConfiguredExecutionTarget) => string | undefined;
  value: DeployMachine | null | undefined;
}

/**
 * The Machine field of a deploy dialog: a picker of the site's execution targets for one kind of
 * workload, named by machine with the platform beside each. A machine that can't take the
 * deployment is disabled with a short reason tag; the field's error, or what it says about the
 * machines as a whole, shows as a tag in its label row, and loading shows inside the input. It
 * shows even for a single machine, so the field keeps its place while machines load and messages
 * come and go.
 */
export function MachinePicker({
  disabled,
  error,
  executionTargets,
  inputRef,
  loading,
  loadingPresentation,
  loadingMessageVisible,
  onBlur,
  onSelect,
  siteMessage,
  targetsCurrent,
  unavailableReason,
  value,
}: MachinePickerProps) {
  const selectable = (target: ConfiguredExecutionTarget) =>
    executionTargetPresentation(target).deployable && !unavailableReason?.(target);
  const selectedKey = value ? executionTargetKey(value) : "";
  const selectedTarget = executionTargets.find(
    (target) => executionTargetKey(target) === selectedKey,
  );
  const message = error ?? siteMessage;

  return (
    <Combobox
      // With an error the field stays focusable, so the error can take the operator there; its
      // options stay disabled until the machines are current.
      disabled={disabled || ((loading || !targetsCurrent) && !error)}
      inputRef={(element) => {
        inputRef.current = element;
      }}
      label="Machine"
      loading={loadingPresentation}
      loadingMessageVisible={loadingMessageVisible}
      message={message}
      onBlur={onBlur}
      onValueChange={(next) =>
        onSelect(
          executionTargets.find(
            (candidate) => executionTargetKey(candidate) === next && selectable(candidate),
          ),
        )
      }
      options={[...executionTargets].sort(compareTargets).map((target) => {
        const option = configuredExecutionTargetOption(target);
        const runReason = unavailableReason?.(target);
        return {
          detail: option.detail,
          disabled: !targetsCurrent || !selectable(target),
          id: executionTargetKey(target),
          label: option.label,
          reason: option.reason ?? (runReason ? { tag: "Can't run", text: runReason } : undefined),
        };
      })}
      placeholder="Choose a machine…"
      searchable={executionTargets.length >= searchableTargetCount}
      status={loadingPresentation && loadingMessageVisible ? "Loading machines…" : undefined}
      value={selectedTarget ? selectedKey : ""}
    />
  );
}

/** From this many machines up the picker filters as you type; fewer read better as a plain list. */
const searchableTargetCount = 8;

/**
 * Orders targets as the machines list their GPUs: by node name, then the first GPU index the
 * target holds, then target ID. Target IDs are hashes, so they alone give no meaningful order.
 */
function compareTargets(left: ConfiguredExecutionTarget, right: ConfiguredExecutionTarget) {
  const nodeName = (target: ConfiguredExecutionTarget) =>
    target.siteNodeDisplayName || target.siteNodeId;
  return (
    nodeName(left).localeCompare(nodeName(right)) ||
    firstGpuIndex(left) - firstGpuIndex(right) ||
    left.executionTargetId.localeCompare(right.executionTargetId)
  );
}

// The site names a GPU target with the enumeration indices of its GPUs, such as "… · GPU 1" or
// "… · GPUs 0, 1", the only index the console receives; a target without one sorts last.
function firstGpuIndex(target: ConfiguredExecutionTarget): number {
  const match = / · GPUs? (\d+)/.exec(target.displayName);
  return match ? Number(match[1]) : Number.MAX_SAFE_INTEGER;
}
