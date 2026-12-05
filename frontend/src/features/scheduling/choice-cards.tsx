import { Radio } from "@base-ui/react/radio";
import { RadioGroup } from "@base-ui/react/radio-group";
import { type ReactNode, useId } from "react";

/**
 * A card-sized button with a title and a one-line explanation, for picking one path among a few,
 * such as the kind of a new rule.
 */
export function ChoiceButton({
  description,
  onSelect,
  title,
}: {
  description: string;
  onSelect: () => void;
  title: string;
}) {
  const id = useId();

  return (
    <button
      aria-describedby={`${id}-description`}
      aria-labelledby={`${id}-title`}
      className={cardClass}
      onClick={onSelect}
      type="button"
    >
      <ChoiceText description={description} id={id} title={title} />
    </button>
  );
}

/** One option of a choice card group: its value, title, explanation and optional tag. */
export interface ChoiceCardOption<Value extends string> {
  description: string;
  /** A short tag beside the title, such as "Default". */
  tag?: string;
  title: string;
  value: Value;
}

/**
 * A single choice among a few options that each need a sentence, drawn as stacked cards. It is a
 * radio group: arrow keys move the selection, and the checked card is announced and highlighted.
 */
export function ChoiceCardGroup<Value extends string>({
  "aria-describedby": describedBy,
  "aria-label": ariaLabel,
  id,
  onValueChange,
  options,
  value,
}: {
  "aria-describedby"?: string;
  "aria-label": string;
  id?: string;
  onValueChange: (value: Value) => void;
  options: readonly ChoiceCardOption<Value>[];
  value: Value;
}) {
  const baseId = useId();

  return (
    <RadioGroup
      aria-describedby={describedBy}
      aria-label={ariaLabel}
      className="grid gap-2"
      id={id}
      onValueChange={(next) => onValueChange(next)}
      value={value}
    >
      {options.map((option) => {
        const optionId = `${baseId}-${option.value}`;

        return (
          <Radio.Root
            aria-describedby={`${optionId}-description`}
            aria-labelledby={`${optionId}-title`}
            className={cardClass}
            key={option.value}
            value={option.value}
          >
            <ChoiceText description={option.description} id={optionId} title={option.title}>
              {option.tag ? (
                <span className="text-xs font-normal text-muted-foreground">{option.tag}</span>
              ) : null}
            </ChoiceText>
          </Radio.Root>
        );
      })}
    </RadioGroup>
  );
}

const cardClass =
  "grid w-full cursor-pointer gap-0.5 rounded-lg border border-input bg-card px-3 py-2.5 text-left outline-none transition-colors hover:border-primary/60 focus-visible:ring-3 focus-visible:ring-ring/50 data-checked:border-primary data-checked:bg-info";

/** A card's title, with an optional tag after it, over its explanation; `id` prefixes their IDs. */
function ChoiceText({
  children,
  description,
  id,
  title,
}: {
  children?: ReactNode;
  description: string;
  id: string;
  title: string;
}) {
  return (
    <>
      <span className="flex min-w-0 items-center gap-2 text-sm font-medium">
        <span id={`${id}-title`}>{title}</span>
        {children}
      </span>
      <span className="text-xs text-muted-foreground" id={`${id}-description`}>
        {description}
      </span>
    </>
  );
}
