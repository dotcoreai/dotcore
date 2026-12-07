import { CircleAlertIcon, InfoIcon, TriangleAlertIcon } from "lucide-react";

import { HintPopover } from "@/components/ui/hint-popover";
import type { FieldMessage, FieldMessageTone } from "@/lib/field-message";
import { cn } from "@/lib/utils";

/**
 * A field message as a short tag in its field's label row, with the full sentence on hover, focus
 * and tap. The tag fits in space the row already has, so a message never moves the layout. It
 * can be its icon alone, and otherwise collapses to it inside a narrow `Field` or a stretching
 * `@container/field` row; heading rows mark no container, so the word shows and truncates. With
 * `id`, a hidden copy of the sentence describes the control, and an error's copy is announced when
 * it appears.
 */
export function FieldMessageTag({
  iconOnly = false,
  id,
  message,
  open = false,
}: {
  /** Leaves the tag's words to the accessible name, where a label would crowd the view. */
  iconOnly?: boolean;
  /** Omitted where another element, such as a combobox, already describes the control. */
  id?: string;
  message: FieldMessage;
  /** Opens the sentence, such as while the field with an error has focus. */
  open?: boolean;
}) {
  const Icon = toneIcons[message.tone];

  return (
    <>
      <HintPopover
        ariaLabel={`${message.tag}: ${message.text}`}
        forceOpen={open}
        trigger={
          <>
            <Icon aria-hidden="true" className="size-3.5 shrink-0" />
            {iconOnly ? null : (
              <span className="truncate @max-[26rem]/field:hidden">{message.tag}</span>
            )}
          </>
        }
        triggerClassName={cn("min-w-0 gap-1 text-xs whitespace-nowrap", toneClasses[message.tone])}
      >
        <p>{message.text}</p>
      </HintPopover>
      {id ? (
        <span className="sr-only" id={id} role={message.tone === "error" ? "alert" : undefined}>
          {message.text}
        </span>
      ) : null}
    </>
  );
}

const toneIcons = {
  error: CircleAlertIcon,
  note: InfoIcon,
  warning: TriangleAlertIcon,
} as const;

const toneClasses: Record<FieldMessageTone, string> = {
  error: "text-destructive",
  note: "text-muted-foreground hover:text-foreground",
  warning: "text-warning-foreground",
};
