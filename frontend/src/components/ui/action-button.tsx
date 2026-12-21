import type { Button as ButtonPrimitive } from "@base-ui/react/button";
import type { VariantProps } from "class-variance-authority";
import { CircleAlertIcon } from "lucide-react";
import { useId } from "react";

import { Button, type buttonVariants } from "@/components/ui/button";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { cn } from "@/lib/utils";

type ActionButtonProps = ButtonPrimitive.Props &
  VariantProps<typeof buttonVariants> & {
    /** Why the button's last action failed, as a full sentence; the button shows it until cleared. */
    error?: string;
  };

/**
 * The colors of a button whose last action failed, for every variant and both color schemes.
 * Shared by the buttons that show a failed action without being an `ActionButton`.
 */
export const actionErrorClasses =
  "border-destructive bg-destructive text-background hover:bg-destructive/85 hover:text-background dark:border-destructive dark:bg-destructive dark:hover:bg-destructive/85";

/**
 * A button whose action can fail, such as Deploy or Save. With `error`, it turns red with an alert
 * icon before its label, shows the sentence on hover and focus, keeps it as its accessible
 * description and announces it when it appears. Pressing it runs the action again. Its width
 * always holds the icon, so the error appearing moves nothing around it. A disabled button with an
 * error stays focusable and hoverable, so its sentence can still be read, but doesn't act.
 */
export function ActionButton({
  children,
  className,
  disabled,
  error,
  ...props
}: ActionButtonProps) {
  const errorId = useId();

  return (
    <>
      <Tooltip disabled={!error}>
        <TooltipTrigger
          render={
            <Button
              aria-describedby={error ? errorId : undefined}
              className={cn(
                error && actionErrorClasses,
                error && disabled && "cursor-not-allowed opacity-50",
                className,
              )}
              data-error={error ? "" : undefined}
              disabled={disabled}
              focusableWhenDisabled={Boolean(error)}
              {...props}
            />
          }
        >
          {/* The icon and its gap take 22px; without them the label keeps 11px on each side, so the
              width stays the same and the label stays centered. */}
          <span className={cn("inline-flex items-center gap-1.5", !error && "mx-[11px]")}>
            {error ? <CircleAlertIcon aria-hidden="true" className="size-4" /> : null}
            {children}
          </span>
        </TooltipTrigger>
        {error ? (
          <TooltipContent className="motion-reduce:animate-none!" side="top">
            {error}
          </TooltipContent>
        ) : null}
      </Tooltip>
      {error ? (
        // Out of the layout; announced when the error appears.
        <span className="sr-only" id={errorId} role="alert">
          {error}
        </span>
      ) : null}
    </>
  );
}
