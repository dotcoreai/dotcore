import { cn } from "@/lib/utils";

interface ActionFeedbackProps {
  /** Ends the note at its parent's right edge, for a control at the edge of a narrow panel. */
  alignEnd?: boolean;
  text: string | undefined;
}

/**
 * A short-lived note floating above a small control, announced to assistive technology. It takes no
 * room in the layout; its parent must be positioned.
 */
export function ActionFeedback({ alignEnd = false, text }: ActionFeedbackProps) {
  if (!text) return null;

  return (
    <span
      className={cn(
        "absolute bottom-full z-10 mb-2 whitespace-nowrap rounded-md bg-foreground px-2 py-1 text-xs text-background shadow-md",
        alignEnd ? "right-0" : "left-1/2 -translate-x-1/2",
      )}
    >
      <span aria-live="polite" role="status">
        {text}
      </span>
    </span>
  );
}
