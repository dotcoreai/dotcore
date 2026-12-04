import type { ReactNode, RefObject } from "react";

import { RangeFact } from "@/components/parameters/parameters";
import { Field } from "@/components/ui/field";
import type { ParameterDefinition } from "@/gen/dotcore/catalog/v1/parameter_pb";
import type { FieldMessage } from "@/lib/field-message";
import { isSizeUnit } from "@/lib/format";

import { SizeInput, type SizeRange } from "./size-input";

interface SizeFieldProps {
  /** Whether the range ends at the field's answered bound, which the last chip then offers. */
  bounded?: boolean;
  disabled?: boolean;
  /** The value an empty box stands for, for an optional parameter resolution fills in. */
  emptyValue?: number;
  /** The placeholder of an empty box no value stands for, such as when the engine decides it. */
  emptyText?: string;
  /** A named value offered as a last chip, such as the total a value is capped at. */
  equals?: { label: string; value: number };
  error?: FieldMessage;
  /** Whether the value follows other values until the operator sets it. */
  following?: boolean;
  /** What the parameter does, shown in the help popover. */
  help?: string;
  input: string;
  inputRefs: RefObject<Map<string, HTMLElement | null>>;
  /** Small controls beside the label, such as a link toggle. */
  labelAddons?: ReactNode;
  /** A warning or note about the value, shown as a tag in the label row. */
  message?: FieldMessage;
  onBlur: (parameter: ParameterDefinition) => void;
  /** Receives each change, and whether it is settled rather than typing in progress. */
  onChange: (parameter: ParameterDefinition, input: string, settled: boolean) => void;
  /** An unsigned-integer parameter in tokens or a byte unit; its schema range bounds the box. */
  parameter: ParameterDefinition;
  /**
   * The values the slider and size chips span, such as up to the field's bound; without it, only
   * the box shows.
   */
  range?: SizeRange;
  /** The range the slider is drawn over, shared with sibling fields so they line up. */
  sliderRange?: SizeRange;
  /** One line telling a newcomer what the parameter does, shown under the label. */
  summary?: string;
  /** `warning` draws the slider's filled part soft amber, such as while overcommitted. */
  tone?: "warning";
}

/**
 * Edits a size engine parameter, a context size or a memory size, with the shared size input,
 * under its name and a help popover holding the description, the parameter's schema range and its
 * unit. The box owns validation and focus.
 */
export function SizeField({
  bounded,
  disabled = false,
  emptyText,
  emptyValue,
  equals,
  error,
  following,
  help,
  input,
  inputRefs,
  labelAddons,
  message,
  onBlur,
  onChange,
  parameter,
  range,
  sliderRange,
  summary,
  tone,
}: SizeFieldProps) {
  if (parameter.parameterType.case !== "unsignedInteger") return null;

  const { maximum, minimum, unit } = parameter.parameterType.value;
  if (!isSizeUnit(unit)) return null;

  const inputId = `engine-parameter-${parameter.parameterId}`;
  return (
    <Field
      className="min-w-0 gap-2"
      controlId={inputId}
      error={error}
      facts={<RangeFact maximum={maximum} minimum={minimum} unit={unit} />}
      help={help}
      label={parameter.displayName}
      labelAddons={labelAddons}
      message={message}
      summary={summary}
    >
      {(control) => (
        <SizeInput
          bounded={bounded}
          describedBy={control["aria-describedby"]}
          disabled={disabled}
          emptyText={emptyText}
          emptyValue={emptyValue}
          equals={equals}
          following={following}
          id={control.id}
          inputRef={(element) => {
            inputRefs.current.set(parameter.parameterId, element);
          }}
          invalid={Boolean(error)}
          label={parameter.displayName}
          onBlur={() => onBlur(parameter)}
          onChange={(value, settled) => onChange(parameter, value, settled)}
          range={range}
          sliderRange={sliderRange}
          tone={tone}
          unit={unit}
          value={input}
        />
      )}
    </Field>
  );
}
