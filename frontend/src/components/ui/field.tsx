import { CircleQuestionMark } from "lucide-react";
import { type ReactNode, useState } from "react";

import { FieldMessageTag } from "@/components/ui/field-message";
import { HintPopover } from "@/components/ui/hint-popover";
import type { FieldMessage } from "@/lib/field-message";
import { cn } from "@/lib/utils";

/** Props a field hands its control, so the label, help and message all point at it. */
interface FieldControlProps {
  "aria-describedby": string | undefined;
  "aria-invalid": "true" | undefined;
  id: string;
}

interface FieldProps {
  /** Renders the control from the props it must carry. */
  children: (control: FieldControlProps) => ReactNode;
  className?: string;
  /** Element ID of the control; the description and message IDs derive from it. */
  controlId: string;
  /** IDs of other elements describing the control, read after the help and before the message. */
  describedBy?: string;
  /** A validation error; it takes the place of `message`. */
  error?: FieldMessage;
  /** Facts about the value, such as its range and unit, shown only in the popover. */
  facts?: ReactNode;
  /** One line telling a newcomer what the field does, shown under the label. */
  summary?: string;
  /** What the field does and the facts that bound it, shown in the help popover. */
  help?: ReactNode;
  label: string;
  /** Small controls and facts after the label and its help, such as a link toggle. */
  labelAddons?: ReactNode;
  /** A control at the label row's end, after the message, so a message appearing never moves it. */
  labelEnd?: ReactNode;
  /** `inline` puts a compact control, such as a switch, before the label. */
  layout?: "inline" | "stacked";
  /** A warning or note about the value. */
  message?: FieldMessage;
}

/**
 * One form field: its label with an optional help popover, the control, and a message about its
 * value. The message shows as a tag at the end of the label row, so it never moves the layout.
 * Help stays out of the layout; the control keeps it as its accessible description whether or not
 * the popover is open. While its control has focus, an error tag opens its sentence.
 */
function Field({
  children,
  className,
  controlId,
  describedBy,
  error,
  facts,
  help,
  label,
  labelAddons,
  labelEnd,
  layout = "stacked",
  message,
  summary,
}: FieldProps) {
  const [controlFocused, setControlFocused] = useState(false);
  const descriptionId = `${controlId}-description`;
  const summaryId = `${controlId}-summary`;
  const messageId = `${controlId}-message`;
  const shownMessage = error ?? message;
  const control = children({
    "aria-describedby":
      [
        summary ? summaryId : "",
        help ? descriptionId : "",
        describedBy ?? "",
        shownMessage ? messageId : "",
      ]
        .filter(Boolean)
        .join(" ") || undefined,
    "aria-invalid": error ? "true" : undefined,
    id: controlId,
  });
  const heading = (
    <div className="grid min-w-0 gap-0.5">
      <FieldLabelRow
        addons={labelAddons}
        descriptionId={descriptionId}
        end={labelEnd}
        facts={facts}
        help={help}
        htmlFor={controlId}
        label={label}
        message={shownMessage}
        messageId={messageId}
        messageOpen={controlFocused}
      />
      {summary ? (
        <p className="text-xs text-muted-foreground" id={summaryId}>
          {summary}
        </p>
      ) : null}
    </div>
  );
  const focusedControl = (
    <div
      className="contents"
      onBlur={() => setControlFocused(false)}
      onFocus={() => setControlFocused(true)}
    >
      {control}
    </div>
  );

  return (
    <div className={cn("@container/field grid gap-1", className)} data-slot="field">
      {layout === "inline" ? (
        <div className="flex items-start gap-3">
          {focusedControl}
          {heading}
        </div>
      ) : (
        <>
          {heading}
          {focusedControl}
        </>
      )}
    </div>
  );
}

/**
 * A field's label row: the label, its help, small addons, and the field's message as a tag at the
 * row's end, before an optional end control. The row never wraps, so a tag appearing moves nothing.
 * While `messageOpen` holds, an error tag opens its sentence.
 */
function FieldLabelRow({
  addons,
  className,
  descriptionId,
  end,
  facts,
  help,
  htmlFor,
  label,
  labelClassName,
  labelId,
  message,
  messageId,
  messageOpen = false,
}: {
  addons?: ReactNode;
  className?: string;
  descriptionId: string;
  end?: ReactNode;
  facts?: ReactNode;
  help?: ReactNode;
  htmlFor: string;
  label: string;
  labelClassName?: string;
  labelId?: string;
  message?: FieldMessage;
  messageId: string;
  messageOpen?: boolean;
}) {
  return (
    <div className={cn("flex min-w-0 items-center gap-1.5", className)}>
      <label className={cn("truncate", labelClassName)} htmlFor={htmlFor} id={labelId}>
        {label}
      </label>
      {help || facts ? (
        <FieldHelp descriptionId={descriptionId} facts={facts} label={label}>
          {help}
        </FieldHelp>
      ) : null}
      {addons}
      {message || end ? (
        <span className="ml-auto flex min-w-0 shrink items-center justify-end gap-1.5 pl-1">
          {message ? (
            <FieldMessageTag
              id={messageId}
              message={message}
              open={messageOpen && message.tone === "error"}
            />
          ) : null}
          {end ? <span className="flex shrink-0">{end}</span> : null}
        </span>
      ) : null}
    </div>
  );
}

/**
 * The `?` button beside a field label and its help popover. It opens on hover, keyboard focus,
 * click and tap. Because the popover unmounts while closed, a hidden copy of the help carries
 * `descriptionId` for the control's `aria-describedby`.
 */
function FieldHelp({
  children,
  descriptionId,
  facts,
  label,
}: {
  children?: ReactNode;
  descriptionId: string;
  /** Facts shown after the help in the popover but left out of the accessible description. */
  facts?: ReactNode;
  label: string;
}) {
  return (
    <>
      <HintPopover
        ariaLabel={`About ${label}`}
        trigger={<CircleQuestionMark aria-hidden="true" className="size-3.5" />}
        triggerClassName="text-muted-foreground hover:text-foreground data-popup-open:text-foreground"
      >
        {children}
        {facts ? <div className="text-muted-foreground">{facts}</div> : null}
      </HintPopover>
      {children ? (
        <div hidden id={descriptionId}>
          {children}
        </div>
      ) : null}
    </>
  );
}

export { Field, FieldHelp, FieldLabelRow };
export type { FieldControlProps, FieldProps };
