import { type ComponentProps, type ReactNode, useRef, useState } from "react";
import { flushSync } from "react-dom";

import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { timing } from "@/lib/timing";
import { cn } from "@/lib/utils";

interface HintPopoverProps {
  /** The trigger's accessible name, which also names the popover. */
  ariaLabel: string;
  /** What the popover holds. */
  children: ReactNode;
  contentProps?: Pick<ComponentProps<typeof PopoverContent>, "align" | "className" | "side">;
  /** Opens the popover whatever the pointer and focus do, such as while its field has focus. */
  forceOpen?: boolean;
  /** A press pins a preview open until it is dismissed. */
  pinOnPress?: boolean;
  /** What the trigger shows, such as an icon and a short tag. */
  trigger: ReactNode;
  triggerClassName?: string;
}

/**
 * A small trigger beside a label and the popover explaining it. It opens on hover, keyboard
 * focus, click and tap, so the explanation stays out of the layout until asked for.
 */
export function HintPopover({
  ariaLabel,
  children,
  contentProps,
  forceOpen = false,
  pinOnPress = false,
  trigger,
  triggerClassName,
}: HintPopoverProps) {
  const [open, setOpen] = useState(false);
  // Focus opens are tracked so that a press on a trigger that focus already opened keeps the
  // popover open, and so that blurring the trigger closes only what focus opened.
  const openedByFocus = useRef(false);
  const pointerDown = useRef(false);
  const pinned = useRef(false);

  const setOpenAndForgetFocus = (nextOpen: boolean) => {
    openedByFocus.current = false;
    setOpen(nextOpen);
  };

  return (
    <Popover
      onOpenChange={(nextOpen, details) => {
        if (pinOnPress && details.reason === "trigger-press") {
          // Toggle whether the preview is pinned, not whether hover or focus already opened it.
          pinned.current = !pinned.current;
          if (nextOpen !== pinned.current) details.cancel();
          setOpenAndForgetFocus(pinned.current);
          return;
        }
        if (pinned.current && details.reason === "trigger-hover") {
          details.cancel();
          return;
        }
        if (!nextOpen) pinned.current = false;
        // A press on a trigger that keyboard focus opened keeps the popover open instead of
        // toggling it shut.
        if (!nextOpen && openedByFocus.current && details.reason === "trigger-press") {
          openedByFocus.current = false;
          return;
        }
        setOpenAndForgetFocus(nextOpen);
      }}
      open={open || forceOpen}
    >
      <PopoverTrigger
        aria-label={ariaLabel}
        className={cn(
          "relative inline-flex touch-target items-center justify-center rounded-full outline-none focus-visible:ring-2 focus-visible:ring-ring/50",
          triggerClassName,
        )}
        delay={timing().tooltipOpenMs}
        onBlur={() => {
          pointerDown.current = false;
          if (openedByFocus.current) setOpenAndForgetFocus(false);
        }}
        onKeyDown={(event) => {
          // Closing before focus moves removes the popup and its focus guards, so Tab reaches the
          // next control instead of landing in a popup that the blur then unmounts.
          if (event.key === "Tab" && open) {
            pinned.current = false;
            flushSync(() => setOpenAndForgetFocus(false));
          }
        }}
        onFocus={() => {
          // A pointer press focuses the button too; its click opens the popover instead.
          if (pointerDown.current || open) return;
          openedByFocus.current = true;
          setOpen(true);
        }}
        onPointerCancel={() => {
          pointerDown.current = false;
        }}
        onPointerDown={() => {
          pointerDown.current = true;
        }}
        onPointerUp={() => {
          pointerDown.current = false;
        }}
        openOnHover
        type="button"
      >
        {trigger}
      </PopoverTrigger>
      <PopoverContent
        align={contentProps?.align ?? "start"}
        aria-label={ariaLabel}
        className={cn("w-auto max-w-xs gap-1.5 text-xs", contentProps?.className)}
        collisionPadding={16}
        finalFocus={false}
        initialFocus={false}
        side={contentProps?.side ?? "top"}
      >
        {children}
      </PopoverContent>
    </Popover>
  );
}
