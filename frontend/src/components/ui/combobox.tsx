import { Combobox as ComboboxPrimitive } from "@base-ui/react/combobox";
import { BanIcon, CheckIcon, ChevronDownIcon, XIcon } from "lucide-react";
import * as React from "react";

import { FieldLabelRow } from "@/components/ui/field";
import { useInspectorFloatingLayerRegistration } from "@/components/ui/inspector-shell";
import { ResourceMarker } from "@/components/ui/resource-marker";
import { Status } from "@/components/ui/status";
import { StatusDot } from "@/components/ui/status-badge";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import type { FieldMessage } from "@/lib/field-message";
import type { StatusProjection } from "@/lib/status-projection";
import { cn } from "@/lib/utils";

export type ComboboxOption = {
  id: string;
  label: string;
  disabled?: boolean;
  /**
   * Short text shown beside the label and in the accessible name instead of the ID, for options
   * whose ID is a composite key that isn't meant to be read. Filtering matches it in place of the ID.
   */
  detail?: string;
  /**
   * Stable resource key for a decorative identity marker before the label in the option and its
   * chip. It is excluded from filtering and accessible labels.
   */
  markerColorKey?: string;
  /** Why the option can't be picked: a short tag on the option, with the sentence on hover. */
  reason?: ComboboxOptionReason;
  /** The option's current status, shown beside the option and as a dot on its chip. */
  status?: StatusProjection;
};

/** Why an option can't be picked: a two or three word tag and the full sentence. */
export type ComboboxOptionReason = { tag: string; text: string };

type ComboboxSharedProps = {
  label: string;
  options: readonly ComboboxOption[];
  className?: string;
  disabled?: boolean;
  /** What the field does, shown in a help popover beside the label. */
  help?: string;
  /**
   * Keeps the label for assistive technology only, where the surrounding layout names the field.
   * The message then only describes the input; the caller shows its tag where the name shows.
   */
  hideLabel?: boolean;
  inputRef?: React.Ref<HTMLInputElement>;
  loading?: boolean;
  loadingMessageVisible?: boolean;
  /** An error, warning or note about the value, as a tag in the label row like a field's. */
  message?: FieldMessage;
  onBlur?: React.FocusEventHandler<HTMLInputElement>;
  placeholder?: string;
  /** Work the field waits on, such as reading its options, shown in the input's place. */
  status?: string;
};

type SingleComboboxProps = ComboboxSharedProps & {
  multiple?: false;
  /** Whether a clear button empties the value. On by default; off where a pick is always required. */
  clearable?: boolean;
  /**
   * Whether typing filters the options. A short list reads better as a plain pick list, so callers
   * turn it off there; the field keeps its role and name and still opens on click and keyboard.
   */
  searchable?: boolean;
  value: string | null;
  onValueChange: (value: string | null) => void;
};

type MultipleComboboxProps = ComboboxSharedProps & {
  multiple: true;
  /**
   * Whether picking an option closes the list. Off by default so a list can be built in one open
   * session; on where each pick completes the interaction. Removing a chip never opens the list.
   */
  closeOnSelect?: boolean;
  value: string[];
  onValueChange: (value: string[]) => void;
};

export type ComboboxProps = SingleComboboxProps | MultipleComboboxProps;

function Combobox(props: ComboboxProps) {
  return props.multiple ? <MultipleCombobox {...props} /> : <SingleCombobox {...props} />;
}

function SingleCombobox({
  className,
  clearable = true,
  disabled,
  help,
  hideLabel = false,
  inputRef,
  label,
  loading = false,
  loadingMessageVisible = loading,
  message,
  onBlur,
  onValueChange,
  options,
  placeholder,
  searchable = true,
  status,
  value,
}: SingleComboboxProps) {
  const inputId = React.useId();
  const labelId = React.useId();
  const { describedBy, descriptionId, messageId, statusId } = useComboboxDescription({
    help,
    message,
    status,
  });
  const [focused, setFocused] = React.useState(false);
  const registerFloatingLayer = useInspectorFloatingLayerRegistration();

  return (
    <ComboboxPrimitive.Root<string>
      disabled={disabled}
      filter={createOptionFilter(options)}
      itemToStringLabel={createOptionLabel(options)}
      items={options.map((option) => option.id)}
      onOpenChange={registerFloatingLayer}
      onValueChange={onValueChange}
      value={value}
    >
      <div className={cn("grid grid-cols-[minmax(0,1fr)] gap-1.5", className)}>
        <ComboboxLabel
          descriptionId={descriptionId}
          help={help}
          hidden={hideLabel}
          id={labelId}
          inputId={inputId}
          label={label}
          message={message}
          messageId={messageId}
          messageOpen={focused}
        />
        <ComboboxPrimitive.InputGroup
          className="relative flex h-control-md items-center rounded-lg border border-input bg-card pr-1 transition-colors focus-within:border-ring focus-within:ring-3 focus-within:ring-ring/50 dark:bg-input/30"
          onBlur={() => setFocused(false)}
          onFocus={() => setFocused(true)}
        >
          <ComboboxPrimitive.Input
            id={inputId}
            aria-describedby={describedBy || undefined}
            aria-labelledby={labelId}
            aria-invalid={message?.tone === "error" || undefined}
            className={cn(
              "min-w-0 flex-1 bg-transparent px-2.5 py-1 text-sm outline-none pointer-coarse:text-base placeholder:text-muted-foreground disabled:cursor-not-allowed",
              // The status takes the value's place while it shows.
              status && "text-transparent",
            )}
            onBlur={onBlur}
            placeholder={
              status
                ? undefined
                : (placeholder ?? (searchable ? "Search options" : "Select an option"))
            }
            readOnly={!searchable}
            ref={inputRef}
          />
          {status ? <ComboboxStatus id={statusId} status={status} /> : null}
          {clearable ? <ClearButton label={label} /> : null}
          <ComboboxPrimitive.Trigger
            aria-label={`Show ${label} options`}
            className="flex size-control-sm shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-muted disabled:pointer-events-none disabled:opacity-50"
          >
            <ChevronDownIcon />
          </ComboboxPrimitive.Trigger>
        </ComboboxPrimitive.InputGroup>
      </div>
      <ComboboxPopup
        loading={loading}
        loadingMessageVisible={loadingMessageVisible}
        options={options}
        selectedValues={value ? [value] : []}
      />
    </ComboboxPrimitive.Root>
  );
}

function MultipleCombobox({
  className,
  closeOnSelect = false,
  disabled,
  help,
  hideLabel = false,
  inputRef,
  label,
  loading = false,
  loadingMessageVisible = loading,
  message,
  onBlur,
  onValueChange,
  options,
  placeholder = "Search options",
  status,
  value,
}: MultipleComboboxProps) {
  const inputId = React.useId();
  const labelId = React.useId();
  const { describedBy, descriptionId, messageId, statusId } = useComboboxDescription({
    help,
    message,
    status,
  });
  const [focused, setFocused] = React.useState(false);
  const optionLabel = createOptionLabel(options);
  const findOption = (id: string) => options.find((option) => option.id === id);
  const registerFloatingLayer = useInspectorFloatingLayerRegistration();
  const [open, setOpen] = React.useState(false);

  return (
    <ComboboxPrimitive.Root<string, true>
      disabled={disabled}
      filter={createOptionFilter(options)}
      itemToStringLabel={optionLabel}
      items={options.map((option) => option.id)}
      multiple
      onOpenChange={(nextOpen) => {
        setOpen(nextOpen);
        registerFloatingLayer(nextOpen);
      }}
      open={open}
      onValueChange={(next, details) => {
        // Base UI clears every chip on Escape while the popup is closed. A list the user is
        // building should not vanish on a dismissal key, so Escape keeps the selection and reaches
        // the surrounding surface instead.
        if (details.reason === "escape-key") {
          details.allowPropagation();
          return;
        }
        if (closeOnSelect && details.reason === "item-press") {
          setOpen(false);
          registerFloatingLayer(false);
        }
        onValueChange(next);
      }}
      value={value}
    >
      <div className={cn("grid grid-cols-[minmax(0,1fr)] gap-1.5", className)}>
        <ComboboxLabel
          descriptionId={descriptionId}
          help={help}
          hidden={hideLabel}
          id={labelId}
          inputId={inputId}
          label={label}
          message={message}
          messageId={messageId}
          messageOpen={focused}
        />
        <ComboboxPrimitive.InputGroup
          className="relative flex min-h-control-md items-start gap-1 rounded-lg border border-input bg-card p-1 transition-colors focus-within:border-ring focus-within:ring-3 focus-within:ring-ring/50 dark:bg-input/30"
          onBlur={() => setFocused(false)}
          onFocus={() => setFocused(true)}
        >
          {/* Chips and the input wrap as one flow beside the trigger, which stays on the first line.
              The vertical padding centers the first line on the taller trigger. */}
          <div className="flex min-w-0 flex-1 flex-wrap items-center gap-1 py-0.5">
            <ComboboxPrimitive.Chips className="contents">
              {value.map((selectedValue) => (
                <ComboboxPrimitive.Chip
                  key={selectedValue}
                  className="flex items-center gap-1 rounded-md bg-muted py-0.5 pr-1 pl-2 text-sm"
                >
                  <OptionMarker
                    className="mr-0"
                    colorKey={findOption(selectedValue)?.markerColorKey}
                  />
                  {optionLabel(selectedValue)}
                  <OptionStatus status={findOption(selectedValue)?.status} />
                  <ComboboxPrimitive.ChipRemove
                    aria-label={`Remove ${optionLabel(selectedValue)}`}
                    className="relative rounded-sm text-muted-foreground touch-target hover:text-foreground"
                  >
                    <XIcon className="size-3" />
                  </ComboboxPrimitive.ChipRemove>
                </ComboboxPrimitive.Chip>
              ))}
            </ComboboxPrimitive.Chips>
            <ComboboxPrimitive.Input
              id={inputId}
              aria-describedby={describedBy || undefined}
              aria-labelledby={labelId}
              aria-invalid={message?.tone === "error" || undefined}
              // Positioned so it stacks above the last chip's remove tap area.
              className="relative min-w-24 flex-1 bg-transparent px-1.5 py-0.5 text-sm outline-none pointer-coarse:text-base placeholder:text-muted-foreground disabled:cursor-not-allowed"
              onBlur={onBlur}
              onKeyDown={preventImplicitSubmit}
              // Chips already show the selection, so the placeholder would only crowd the input.
              placeholder={value.length || status ? undefined : placeholder}
              ref={inputRef}
            />
          </div>
          {status && !value.length ? <ComboboxStatus id={statusId} status={status} /> : null}
          <ComboboxPrimitive.Trigger
            aria-label={`Show ${label} options`}
            className="flex size-control-sm shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-muted disabled:pointer-events-none disabled:opacity-50"
          >
            <ChevronDownIcon />
          </ComboboxPrimitive.Trigger>
        </ComboboxPrimitive.InputGroup>
      </div>
      <ComboboxPopup
        loading={loading}
        loadingMessageVisible={loadingMessageVisible}
        options={options}
        selectedValues={value}
      />
    </ComboboxPrimitive.Root>
  );
}

/**
 * Ids for a combobox's help, status and message descriptions, plus the `aria-describedby` that
 * joins the ones currently shown.
 */
function useComboboxDescription({
  help,
  message,
  status,
}: Pick<ComboboxSharedProps, "help" | "message" | "status">) {
  const descriptionId = React.useId();
  const messageId = React.useId();
  const statusId = React.useId();
  const describedBy = [
    help ? descriptionId : undefined,
    status ? statusId : undefined,
    message ? messageId : undefined,
  ]
    .filter(Boolean)
    .join(" ");

  return { describedBy, descriptionId, messageId, statusId };
}

/**
 * Work the field waits on, drawn over the input where its value shows, so it adds no line.
 * Pointer events pass through to the input.
 */
function ComboboxStatus({ id, status }: { id: string; status: string }) {
  return (
    <Status className="pointer-events-none absolute inset-y-0 left-2.5 right-16 text-sm" id={id}>
      <span className="block truncate">{status}</span>
    </Status>
  );
}

/**
 * The field label. The input names itself through `aria-labelledby` rather than `htmlFor` alone:
 * while the popup is open Base UI hides everything outside it and the input from assistive
 * technology, label included, and only a label reference survives that hiding.
 */
function ComboboxLabel({
  descriptionId,
  help,
  hidden,
  id,
  inputId,
  label,
  message,
  messageId,
  messageOpen,
}: {
  descriptionId: string;
  help?: string;
  hidden: boolean;
  id: string;
  inputId: string;
  label: string;
  message?: FieldMessage;
  messageId: string;
  messageOpen: boolean;
}) {
  if (hidden) {
    return (
      <>
        <label className="sr-only" htmlFor={inputId} id={id}>
          {label}
        </label>
        {message ? (
          <span
            className="sr-only"
            id={messageId}
            role={message.tone === "error" ? "alert" : undefined}
          >
            {message.text}
          </span>
        ) : null}
      </>
    );
  }

  return (
    // A field's label row, so the combobox reads and behaves like the fields around it.
    <div className="@container/field">
      <FieldLabelRow
        className="text-sm text-foreground"
        descriptionId={descriptionId}
        help={help}
        htmlFor={inputId}
        label={label}
        labelId={id}
        message={message}
        messageId={messageId}
        messageOpen={messageOpen}
      />
    </div>
  );
}

/**
 * Keeps Enter in a multiple-selection input from submitting its form. Enter toggles options in a
 * list the user is still building, so it never means "done"; Base UI still handles the key.
 */
function preventImplicitSubmit(event: React.KeyboardEvent<HTMLInputElement>) {
  if (event.key === "Enter") event.preventDefault();
}

function ClearButton({ label }: { label: string }) {
  return (
    <ComboboxPrimitive.Clear
      aria-label={`Clear ${label}`}
      className="flex size-control-sm shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-muted hover:text-foreground data-invisible:hidden"
    >
      <XIcon className="size-3.5" />
    </ComboboxPrimitive.Clear>
  );
}

function ComboboxPopup({
  loading,
  loadingMessageVisible,
  options,
  selectedValues,
}: Pick<ComboboxSharedProps, "loading" | "loadingMessageVisible" | "options"> & {
  selectedValues: readonly string[];
}) {
  return (
    <ComboboxPrimitive.Portal>
      <ComboboxPrimitive.Positioner className="z-popup" sideOffset={4}>
        <ComboboxPrimitive.Popup className="max-h-(--available-height) w-(--anchor-width) overflow-auto rounded-lg bg-popover p-1 text-popover-foreground shadow-md ring-1 ring-foreground/10">
          {loading ? (
            loadingMessageVisible ? (
              <Status className="px-2 py-1.5">Loading options…</Status>
            ) : null
          ) : (
            <>
              <ComboboxPrimitive.List>
                {(id: string) => {
                  const option = options.find((candidate) => candidate.id === id);
                  if (!option) return null;

                  const selected = selectedValues.includes(option.id);

                  return (
                    <ComboboxPrimitive.Item
                      key={option.id}
                      aria-label={[
                        option.label,
                        option.detail ?? option.id,
                        option.status?.label,
                        option.reason?.text,
                      ]
                        .filter(Boolean)
                        .join(" ")}
                      aria-selected={selected}
                      disabled={option.disabled}
                      value={option.id}
                      className="group/option flex min-h-menu-row cursor-default items-center gap-2 rounded-md px-2 py-1.5 text-sm outline-none select-none data-highlighted:bg-accent data-highlighted:text-accent-foreground data-disabled:cursor-not-allowed"
                    >
                      {selected ? (
                        <CheckIcon aria-hidden="true" className="size-4" />
                      ) : (
                        <span className="size-4" />
                      )}
                      {/* A disabled option dims its name and facts but keeps its reason readable
                          and hoverable. */}
                      <span className="min-w-1/3 flex-1 wrap-anywhere group-data-disabled/option:opacity-50 sm:truncate">
                        <OptionMarker colorKey={option.markerColorKey} />
                        {option.label}
                      </span>
                      {option.reason ? <OptionReason reason={option.reason} /> : null}
                      {option.status ? (
                        <span className="flex shrink-0 items-center gap-1.5 text-xs text-muted-foreground group-data-disabled/option:opacity-50">
                          <StatusDot status={option.status} />
                          {option.status.label}
                        </span>
                      ) : null}
                      <span className="max-w-[40%] truncate text-xs text-muted-foreground group-data-disabled/option:opacity-50">
                        {option.detail ?? option.id}
                      </span>
                    </ComboboxPrimitive.Item>
                  );
                }}
              </ComboboxPrimitive.List>
              <ComboboxPrimitive.Empty className="px-2 py-1.5 text-sm text-muted-foreground">
                {options.length === 0 ? "No options available." : "No matching options."}
              </ComboboxPrimitive.Empty>
            </>
          )}
        </ComboboxPrimitive.Popup>
      </ComboboxPrimitive.Positioner>
    </ComboboxPrimitive.Portal>
  );
}

/**
 * Why an option can't be picked, as a short tag with the full sentence on hover. The option's
 * accessible name already carries the sentence, so the tag is hidden from assistive technology.
 */
function OptionReason({ reason }: { reason: ComboboxOptionReason }) {
  return (
    <Tooltip>
      <TooltipTrigger
        aria-hidden="true"
        className="flex shrink-0 items-center gap-1 text-xs whitespace-nowrap text-warning-foreground"
        data-slot="option-reason"
        render={<span />}
      >
        <BanIcon aria-hidden="true" className="size-3.5 shrink-0" />
        {reason.tag}
      </TooltipTrigger>
      <TooltipContent>{reason.text}</TooltipContent>
    </Tooltip>
  );
}

/** A selected chip's status: a dot, with its label kept for assistive technology. */
function OptionStatus({ status }: { status?: StatusProjection }) {
  if (!status) return null;

  return (
    <>
      <StatusDot status={status} />
      <span className="sr-only">{status.label}</span>
    </>
  );
}

function OptionMarker({ className, colorKey }: { className?: string; colorKey?: string }) {
  return colorKey ? <ResourceMarker className={className} colorKey={colorKey} /> : null;
}

function createOptionFilter(options: readonly ComboboxOption[]) {
  return (id: string, query: string) => {
    const option = options.find((candidate) => candidate.id === id);
    const normalizedQuery = query.toLocaleLowerCase();
    return (
      option?.label.toLocaleLowerCase().includes(normalizedQuery) ||
      (option?.detail ?? option?.id)?.toLocaleLowerCase().includes(normalizedQuery) ||
      false
    );
  };
}

function createOptionLabel(options: readonly ComboboxOption[]) {
  return (id: string) => options.find((option) => option.id === id)?.label ?? id;
}

export { Combobox };
