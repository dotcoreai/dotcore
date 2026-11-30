import { useId } from "react";

import { FieldMessageTag } from "@/components/ui/field-message";
import { SegmentedControl } from "@/components/ui/segmented-control";
import { Status } from "@/components/ui/status";
import { DeploymentStepHeading } from "@/features/deployments/deployment-form-layout";
import { MachinePicker, type MachinePickerProps } from "@/features/deployments/machine-picker";
import { hiddenByFitNote } from "@/features/models/profiles/profile-availability";
import type { MemoryBasis } from "@/features/models/profiles/profile-compatibility";
import { ProfileTable, type ProfileTableProps } from "@/features/models/profiles/profile-table";
import type { ProfileValueColumnId } from "@/features/models/profiles/profile-table-model";
import type { FieldMessage } from "@/lib/field-message";

/**
 * The deploy dialog's Model & machine step: the machine to run on, then the model's profiles as a
 * selectable table showing each one's weights and how much context per request it fits, with the memory basis they are judged on in its toolbar. The Profile label row
 * carries the profile's error, or says when the site's compatibility or the opening context
 * couldn't be checked, or that a profile change resets runtime settings.
 */
export function ModelDeployMachineStep({
  basis,
  compatibilityCheck,
  error,
  onBasisChange,
  resetsRuntime,
  sizingFailed,
  table,
  target,
}: ModelDeployMachineStepProps) {
  const profileHeadingId = useId();
  const uncheckedWarnings = [
    compatibilityCheck === "failed" ? compatibilityUncheckedWarning : undefined,
    sizingFailed ? sizingFailedWarning : undefined,
  ].filter((warning) => warning !== undefined);
  // One tag holds both warnings when the same failed read leaves the profiles unchecked and the
  // context unsized.
  const profileMessage =
    error ??
    (uncheckedWarnings.length
      ? {
          ...uncheckedWarnings[0],
          text: uncheckedWarnings.map((warning) => warning.text).join(" "),
        }
      : resetsRuntime
        ? resetsRuntimeNote
        : undefined);

  return (
    <div className="grid gap-5">
      <DeploymentStepHeading>Model &amp; machine</DeploymentStepHeading>
      <MachinePicker {...target} />
      <section aria-labelledby={profileHeadingId} className="grid min-w-0 gap-1.5">
        {/* Reads like the Machine field's label row, so the step's two choices look alike. */}
        <div className="@container/field flex min-h-5 min-w-0 items-center gap-1.5 text-sm">
          <h3 className="truncate" id={profileHeadingId}>
            Profile
          </h3>
          {profileMessage ? (
            <span className="ml-auto flex min-w-0 shrink justify-end pl-1">
              <FieldMessageTag id={`${profileHeadingId}-message`} message={profileMessage} />
            </span>
          ) : compatibilityCheck === "checking" ? (
            <Status className="ml-auto text-xs">Checking profiles…</Status>
          ) : null}
        </div>
        <ProfileTable
          {...table}
          columns={machineStepColumns}
          controls={
            onBasisChange ? (
              <SegmentedControl
                aria-label="Memory"
                onValueChange={onBasisChange}
                options={basisOptions}
                value={basis}
              />
            ) : undefined
          }
          defaultColumns={machineStepDefaultColumns}
          footnote={hiddenByFitNote}
        />
      </section>
    </div>
  );
}

export interface ModelDeployMachineStepProps {
  basis: MemoryBasis;
  /** Where the read of which profiles run on the site stands, while it can't judge them yet. */
  compatibilityCheck?: "checking" | "failed";
  /** The profile's error. */
  error?: FieldMessage;
  /** Changes the memory basis; without it, such as before compatibility is known, none shows. */
  onBasisChange?: (basis: MemoryBasis) => void;
  /** Whether the operator has runtime settings that a profile change resets. */
  resetsRuntime: boolean;
  /** Whether the opening context couldn't be sized, so the launch starts from profile defaults. */
  sizingFailed: boolean;
  table: Omit<ProfileTableProps, "columns" | "defaultColumns" | "footnote">;
  target: MachinePickerProps;
}

const compatibilityUncheckedWarning: FieldMessage = {
  tag: "Not checked",
  text: "Couldn't check which profiles can run on this site.",
  tone: "warning",
};

const sizingFailedWarning: FieldMessage = {
  tag: "Not sized",
  text: "Couldn't size this context, so other settings start from the profile defaults.",
  tone: "warning",
};

const resetsRuntimeNote: FieldMessage = {
  tag: "Resets settings",
  text: "Changing the profile resets runtime settings to its defaults.",
  tone: "note",
};

const basisOptions = [
  { label: "Free now", value: "free" },
  { label: "Total", value: "total" },
] as const satisfies readonly { label: string; value: MemoryBasis }[];

// The table offers these columns; intelligence belongs to the model, and the maximum context to
// the View menu.
const machineStepColumns: readonly ProfileValueColumnId[] = [
  "weights",
  "memory",
  "fitsPerRequest",
  "maximumContext",
  "intelligence",
];

const machineStepDefaultColumns: readonly ProfileValueColumnId[] = [
  "weights",
  "memory",
  "fitsPerRequest",
];
