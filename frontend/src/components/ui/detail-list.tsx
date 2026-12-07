import type { ReactNode } from "react";

import { FieldMessageTag } from "@/components/ui/field-message";
import type { FieldMessage } from "@/lib/field-message";
import { cn } from "@/lib/utils";

interface DetailProps {
  label: string;
  /** A message about the value, as an icon before it, so it never moves the layout. */
  message?: FieldMessage;
  title?: string;
  value: ReactNode;
}

interface DetailListProps {
  children: ReactNode;
  /** Adjusts the grid, such as its columns or the value alignment. */
  className?: string;
}

/**
 * A label/value definition list, laid out as a two-column grid with the label on the left and the
 * value right-aligned. Composes with any number of `Detail` rows.
 */
function DetailList({ children, className }: DetailListProps) {
  return (
    <dl
      className={cn(
        "mt-3 grid grid-cols-[minmax(100px,1fr)_minmax(130px,1.4fr)] gap-x-3.5 gap-y-2",
        className,
      )}
    >
      {children}
    </dl>
  );
}

/** One label/value row within a `DetailList`. `message` marks the value with an icon; `title` sets a tooltip on the value, e.g. a full timestamp behind a relative-time value. */
function Detail({ label, message, title, value }: DetailProps) {
  return (
    <>
      <dt className="text-xs text-muted-foreground">{label}</dt>
      {/* A title on the whole cell would open beside the message's own popover. */}
      <dd
        className="break-words text-right text-[12.5px] font-medium"
        title={message ? undefined : title}
      >
        {message ? (
          <span className="flex items-center justify-end gap-2">
            <FieldMessageTag iconOnly message={message} />
            <span title={title}>{value}</span>
          </span>
        ) : (
          value
        )}
      </dd>
    </>
  );
}

export { Detail, DetailList };
export type { DetailListProps, DetailProps };
