import { CircleAlertIcon, Ellipsis, LoaderCircle, type LucideIcon } from "lucide-react";
import { cloneElement, type ReactElement, type ReactNode, type RefObject, useId } from "react";

import { actionErrorClasses } from "@/components/ui/action-button";
import { Button, buttonVariants } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { cn } from "@/lib/utils";

/**
 * One inspector action: a label with its icon that either runs a handler or opens an external
 * link. Destructive actions ask for confirmation before acting, so their label gains a trailing
 * ellipsis. While pending, the pending label replaces the label. An action whose last run failed
 * carries the sentence in `error`: its button turns red with an alert icon in place of its own, and
 * shows the sentence on hover and focus and as its accessible description. An action in the menu
 * turns the menu's button red instead.
 */
export type InspectorAction = {
  destructive?: boolean;
  disabled?: boolean;
  error?: string;
  /**
   * Why the action is disabled. A disabled button opens it in a popup on hover, focus or tap; a
   * disabled menu item shows it under its label.
   */
  disabledReason?: string;
  /**
   * Receives the element that keeps focus for this action: its own button, or the more-actions
   * trigger when the action sits in the menu. Confirmation dialogs return focus there.
   */
  focusRef?: RefObject<HTMLElement | null>;
  icon: LucideIcon;
  label: string;
  pending?: boolean;
  pendingLabel?: string;
} & ({ href: string; onSelect?: never } | { href?: never; onSelect: () => void });

/** The last failed action of an inspector, by the label of the action that started it. */
export interface InspectorActionError {
  action: string;
  message: string;
}

/**
 * The action row of an inspector footer: at most one filled primary action, visible outline
 * secondary actions, and a "More actions" menu for the less used ones. A menu never holds a single
 * action, which then stays a button, and destructive menu actions go last behind a divider. A
 * failed action's `error` shows on the action with its label, or, when that action is no longer
 * offered, on the menu's button, so the sentence never disappears with the action.
 */
export function InspectorActions({
  error,
  more = [],
  primary,
  secondary = [],
}: {
  error?: InspectorActionError;
  more?: InspectorAction[];
  primary?: InspectorAction;
  secondary?: InspectorAction[];
}) {
  const reasonIdPrefix = useId();
  const all = [...(primary ? [primary] : []), ...secondary, ...more];
  const offered = error && all.some((action) => action.label === error.action);
  const withError = (action: InspectorAction): InspectorAction =>
    offered && action.label === error.action ? { ...action, error: error.message } : action;
  const menu = more.length > 1 ? more.map(withError) : [];
  // An action that is gone leaves its sentence on the menu, else on the first button.
  const orphanError = error && !offered ? error.message : undefined;
  const buttons: { action: InspectorAction; primary: boolean }[] = [
    ...(primary ? [{ action: withError(primary), primary: true }] : []),
    ...[...secondary, ...(more.length === 1 ? more : [])].map((action) => ({
      action: withError(action),
      primary: false,
    })),
  ];
  if (orphanError && !menu.length && buttons[0]) {
    buttons[0] = { ...buttons[0], action: { ...buttons[0].action, error: orphanError } };
  }

  return (
    <>
      {buttons.map(({ action, primary }, index) => (
        <ActionButton
          action={action}
          key={action.label}
          primary={primary}
          reasonId={`${reasonIdPrefix}-${index}`}
        />
      ))}
      {menu.length > 0 ? <ActionsMenu actions={menu} error={orphanError} /> : null}
    </>
  );
}

function ActionButton({
  action,
  primary,
  reasonId,
}: {
  action: InspectorAction;
  primary: boolean;
  reasonId: string;
}) {
  const variant = action.destructive ? "destructive" : primary ? "default" : "outline";
  const content = <ActionContent action={action} />;

  if (action.href !== undefined) {
    return (
      <a
        className={buttonVariants({ size: "console", variant })}
        href={action.href}
        ref={(node) => assignFocusRefs([action], node)}
        rel="noreferrer"
        target="_blank"
      >
        {content}
      </a>
    );
  }

  if (action.disabled && action.disabledReason && !action.pending) {
    return (
      <BlockedActionButton action={action} reasonId={reasonId} variant={variant}>
        {content}
      </BlockedActionButton>
    );
  }

  return (
    <ErrorTip
      error={action.error}
      id={`${reasonId}-error`}
      render={
        <Button
          className={cn(action.error && actionErrorClasses)}
          disabled={action.disabled || action.pending}
          onClick={action.onSelect}
          ref={(node) => assignFocusRefs([action], node)}
          size="console"
          type="button"
          variant={variant}
        />
      }
    >
      {content}
    </ErrorTip>
  );
}

/**
 * Gives a button the sentence of its last failed action: on hover and focus, and as its accessible
 * description, announced once when it appears. The button keeps its place and size; only its color
 * and icon change.
 */
function ErrorTip({
  children,
  error,
  id,
  render,
}: {
  children: ReactNode;
  error?: string;
  id: string;
  render: ReactElement<Record<string, unknown>>;
}) {
  return (
    <>
      <Tooltip disabled={!error}>
        <TooltipTrigger
          render={cloneElement(render, {
            "aria-describedby": error ? id : undefined,
            "data-error": error ? "" : undefined,
          })}
        >
          {children}
        </TooltipTrigger>
        {error ? <TooltipContent side="top">{error}</TooltipContent> : null}
      </Tooltip>
      {error ? (
        // Out of the layout; announced when the error appears.
        <span className="sr-only" id={id} role="alert">
          {error}
        </span>
      ) : null}
    </>
  );
}

/**
 * A disabled button that explains itself. It stays focusable and tappable, unlike a natively
 * disabled button, so hovering, focusing or tapping it opens a popup with the reason, which touch
 * and keyboard operators cannot get from a tooltip. A failed last run turns it red and puts its
 * sentence before the reason.
 */
function BlockedActionButton({
  action,
  children,
  reasonId,
  variant,
}: {
  action: InspectorAction;
  children: ReactNode;
  reasonId: string;
  variant: "default" | "destructive" | "outline";
}) {
  return (
    <Popover>
      <PopoverTrigger
        aria-describedby={reasonId}
        aria-disabled="true"
        data-error={action.error ? "" : undefined}
        openOnHover
        ref={(node) => assignFocusRefs([action], node)}
        render={
          <Button
            className={cn("cursor-not-allowed opacity-50", action.error && actionErrorClasses)}
            size="console"
            type="button"
            variant={variant}
          />
        }
      >
        {children}
      </PopoverTrigger>
      <PopoverContent className="flex w-auto max-w-xs flex-col gap-1 text-xs" side="top">
        {action.error ? <p>{action.error}</p> : null}
        <p>{action.disabledReason}</p>
      </PopoverContent>
      <span className="sr-only" id={reasonId}>
        {action.error ? `${action.error} ` : null}
        {action.disabledReason}
      </span>
    </Popover>
  );
}

/**
 * A menu of actions behind an ellipsis button, destructive ones last. An inspector's footer names
 * it "More actions" and opens it upward; a table row names it after the row and opens it downward
 * from a quieter button.
 */
export function ActionsMenu({
  actions,
  error: menuError,
  label = "More actions",
  row = false,
}: {
  actions: InspectorAction[];
  /** The sentence of a failed action the menu no longer offers. */
  error?: string;
  label?: string;
  /** The menu of a table row, which stays part of the page under an open panel. */
  row?: boolean;
}) {
  const regular = actions.filter((action) => !action.destructive);
  const destructive = actions.filter((action) => action.destructive);
  const pending = actions.some((action) => action.pending);
  const error = actions.find((action) => action.error)?.error ?? menuError;
  const errorId = useId();

  return (
    <DropdownMenu>
      <ErrorTip
        error={error}
        id={errorId}
        render={
          <DropdownMenuTrigger
            aria-busy={pending || undefined}
            aria-label={label}
            data-panel-navigation={row ? "" : undefined}
            disabled={pending}
            ref={(node) => assignFocusRefs(actions, node)}
            render={
              <Button
                className={cn(!row && "px-2", error && actionErrorClasses)}
                size={row ? "icon-sm" : "console"}
                type="button"
                variant={row ? "ghost" : "outline"}
              />
            }
          />
        }
      >
        {pending ? (
          <LoaderCircle aria-hidden="true" className="animate-spin motion-reduce:animate-none" />
        ) : error ? (
          <CircleAlertIcon aria-hidden="true" />
        ) : (
          <Ellipsis aria-hidden="true" />
        )}
      </ErrorTip>
      <DropdownMenuContent
        align="end"
        className="w-auto min-w-40"
        data-panel-navigation={row ? "" : undefined}
        side={row ? "bottom" : "top"}
      >
        {regular.map((action) => (
          <ActionMenuItem action={action} key={action.label} />
        ))}
        {regular.length > 0 && destructive.length > 0 ? <DropdownMenuSeparator /> : null}
        {destructive.map((action) => (
          <ActionMenuItem action={action} key={action.label} />
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

function ActionMenuItem({ action }: { action: InspectorAction }) {
  const reasonId = useId();
  const reason = action.disabled ? action.disabledReason : undefined;
  const label = actionLabel(action);
  const Icon = action.error ? CircleAlertIcon : action.icon;

  return (
    // The label names the item on its own; a failure or a disabled reason describes it instead of
    // joining it.
    <DropdownMenuItem
      aria-describedby={reason || action.error ? reasonId : undefined}
      className={cn(action.error && "text-destructive")}
      data-error={action.error ? "" : undefined}
      aria-label={label}
      disabled={action.disabled || action.pending}
      onClick={action.onSelect}
      render={
        action.href !== undefined ? (
          // The menu item renders its content inside the anchor.
          // eslint-disable-next-line jsx-a11y-x/anchor-has-content
          <a href={action.href} rel="noreferrer" target="_blank" />
        ) : undefined
      }
      variant={action.destructive ? "destructive" : "default"}
    >
      {/* The item centers this group, so the icon tracks the label's first line at any row height. */}
      <span className="flex min-w-0 items-start gap-1.5">
        <Icon aria-hidden="true" className="mt-0.5" />
        <span className="flex min-w-0 flex-col">
          <span>{label}</span>
          {action.error || reason ? (
            <span className="max-w-72 text-xs text-muted-foreground" id={reasonId}>
              {[action.error, reason].filter(Boolean).join(" ")}
            </span>
          ) : null}
        </span>
      </span>
    </DropdownMenuItem>
  );
}

function ActionContent({ action }: { action: InspectorAction }) {
  const Icon = action.error ? CircleAlertIcon : action.icon;

  return (
    <>
      <Icon aria-hidden="true" data-icon="inline-start" />
      {actionLabel(action)}
    </>
  );
}

function actionLabel(action: InspectorAction): string {
  if (action.pending && action.pendingLabel) return action.pendingLabel;
  return action.destructive ? `${action.label}…` : action.label;
}

function assignFocusRefs(actions: InspectorAction[], node: HTMLElement | null) {
  for (const action of actions) {
    if (action.focusRef) action.focusRef.current = node;
  }
}
