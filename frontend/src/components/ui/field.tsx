import { CircleQuestionMark } from "lucide-react";
import { type ReactNode, useState } from "react";

import { FieldError } from "@/components/ui/field-error";
import { FieldMessageTag } from "@/components/ui/field-message";
import { LabelRowMessages, useFieldMessagesInLabelRow } from "@/components/ui/field-message-layout";
import { errorMessage, type FieldMessage } from "@/components/ui/field-message-model";
import { HintPopover } from "@/components/ui/hint-popover";
import { cn } from "@/lib/utils";

/** Props a field hands its control, so the label, help and error all point at it. */
interface FieldControlProps {
  "aria-describedby": string | undefined;
  "aria-invalid": "true" | undefined;
  id: string;
}

interface FieldProps {
  /** Renders the control from the props it must carry. */
  children: (control: FieldControlProps) => ReactNode;
  className?: string;
  /** Element ID of the control; the description and error IDs derive from it. */
  controlId: string;
  /** IDs of other elements describing the control, read after the help and before the error. */
  describedBy?: string;
  /** A validation error, as its sentence or a full message; it takes the place of `message`. */
  error?: FieldMessage | string;
  /** Facts about the value, such as its range and unit, shown only in the popover. */
  facts?: ReactNode;
  /** One line telling a newcomer what the field does, shown under the label. */
  summary?: string;
  /** What the field does and the facts that bound it, shown in the help popover. */
  help?: ReactNode;
  label: string;
  /** Small controls and facts after the label and its help, such as a link toggle. */
  labelAddons?: ReactNode;
  /** `inline` puts a compact control, such as a switch, before the label. */
  layout?: "inline" | "stacked";
  /** A warning or note about the value, shown as a tag in the label row. */
  message?: FieldMessage;
}

/**
 * Puts every field message inside it, errors included, as a tag in its field's label row, so a
 * message never moves the layout. Outside it, an error shows under its control.
 */
function FieldMessagesInLabelRow({ children }: { children: ReactNode }) {
  return <LabelRowMessages.Provider value={true}>{children}</LabelRowMessages.Provider>;
}

/**
 * One form field: its label with an optional help popover, the control, and a message about its
 * value. Help stays out of the layout; the control keeps it as its accessible description whether
 * or not the popover is open. While its control has focus, an error tag opens its sentence.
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
  layout = "stacked",
  message,
  summary,
}: FieldProps) {
  const labelRowMessages = useFieldMessagesInLabelRow();
  const [controlFocused, setControlFocused] = useState(false);
  const descriptionId = `${controlId}-description`;
  const summaryId = `${controlId}-summary`;
  const errorId = `${controlId}-error`;
  const errorShown = typeof error === "string" ? (error ? errorMessage(error) : undefined) : error;
  // TODO: drop the error under the control once field messages roll out console-wide; until then
  // only the deploy dialogs put errors in the label row.
  const shownMessage = errorShown && !labelRowMessages ? undefined : (errorShown ?? message);
  const messageId = shownMessage || errorShown ? errorId : "";
  const control = children({
    "aria-describedby":
      [summary ? summaryId : "", help ? descriptionId : "", describedBy ?? "", messageId]
        .filter(Boolean)
        .join(" ") || undefined,
    "aria-invalid": errorShown ? "true" : undefined,
    id: controlId,
  });
  const heading = (
    <div className="grid min-w-0 gap-0.5">
      {/* The label row never wraps, so a tag appearing at its end moves nothing. */}
      <div className="flex min-w-0 items-center gap-1.5">
        <label className="truncate" htmlFor={controlId}>
          {label}
        </label>
        {help || facts ? (
          <FieldHelp descriptionId={descriptionId} facts={facts} label={label}>
            {help}
          </FieldHelp>
        ) : null}
        {labelAddons}
        {shownMessage ? (
          <span className="ml-auto flex min-w-0 shrink justify-end pl-1">
            <FieldMessageTag
              id={errorId}
              message={shownMessage}
              open={controlFocused && shownMessage.tone === "error"}
            />
          </span>
        ) : null}
      </div>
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
      {errorShown && !labelRowMessages ? (
        <FieldError id={errorId}>{errorShown.text}</FieldError>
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

export { Field, FieldHelp, FieldMessagesInLabelRow };
export type { FieldControlProps, FieldProps };
