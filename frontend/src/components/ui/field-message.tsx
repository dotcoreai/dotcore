import { CircleAlertIcon, InfoIcon, TriangleAlertIcon } from "lucide-react";

import type { FieldMessage, FieldMessageTone } from "@/components/ui/field-message-model";
import { HintPopover } from "@/components/ui/hint-popover";
import { cn } from "@/lib/utils";

/**
 * A field message as a short tag in its field's label row, with the full sentence on hover, focus
 * and tap. The tag fits in space the label row already has, so a message never moves the layout;
 * in a narrow field only its icon shows. A hidden copy of the sentence carries `id` for the
 * control's accessible description, and an error's copy is announced when it appears.
 */
export function FieldMessageTag({
  id,
  message,
  open = false,
}: {
  id: string;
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
            <span className="truncate @max-[26rem]/field:hidden">{message.tag}</span>
          </>
        }
        triggerClassName={cn("min-w-0 gap-1 text-xs whitespace-nowrap", toneClasses[message.tone])}
      >
        <p>{message.text}</p>
      </HintPopover>
      <span className="sr-only" id={id} role={message.tone === "error" ? "alert" : undefined}>
        {message.text}
      </span>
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
