import { Radio } from "@base-ui/react/radio";
import { RadioGroup } from "@base-ui/react/radio-group";

import { cn } from "@/lib/utils";

/** One choice of a segmented control: the value it selects, its text, and whether it can be picked. */
interface SegmentedControlOption<Value extends string> {
  /** Draws the option dimmed and ignores it; the caller says why next to the control. */
  disabled?: boolean;
  label: string;
  value: Value;
}

/**
 * A compact single choice among a few short options, drawn as joined segments. It is a radio
 * group: arrow keys move the selection, and the selected option is announced as checked. A
 * disabled control keeps its selection and ignores input; a disabled option is skipped.
 */
function SegmentedControl<Value extends string>({
  "aria-describedby": ariaDescribedBy,
  "aria-label": ariaLabel,
  className,
  disabled,
  id,
  onValueChange,
  options,
  value,
}: {
  /** Ids of the texts that describe the choice, such as a field's message. */
  "aria-describedby"?: string;
  "aria-label": string;
  className?: string;
  disabled?: boolean;
  id?: string;
  onValueChange: (value: Value) => void;
  options: readonly SegmentedControlOption<Value>[];
  value: Value | undefined;
}) {
  return (
    <RadioGroup
      aria-describedby={ariaDescribedBy}
      aria-label={ariaLabel}
      className={cn(
        "inline-flex items-center gap-0.5 rounded-md border border-input bg-card p-0.5",
        className,
      )}
      data-slot="segmented-control"
      disabled={disabled}
      id={id}
      onValueChange={(next) => onValueChange(next as Value)}
      value={value ?? null}
    >
      {options.map((option) => (
        <Radio.Root
          className="inline-flex h-control-xs cursor-pointer items-center rounded-sm px-2 text-xs text-muted-foreground outline-none select-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring/50 data-checked:bg-accent data-checked:font-medium data-checked:text-accent-foreground data-disabled:cursor-not-allowed data-disabled:opacity-50"
          disabled={option.disabled}
          key={option.value}
          value={option.value}
        >
          {option.label}
        </Radio.Root>
      ))}
    </RadioGroup>
  );
}

export { SegmentedControl };
export type { SegmentedControlOption };
