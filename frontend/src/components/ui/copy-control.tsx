import { CopyIcon } from "lucide-react";
import type { ReactNode } from "react";

import { ActionFeedback } from "@/components/ui/action-feedback";
import { Button } from "@/components/ui/button";
import { useActionFeedback } from "@/hooks/use-action-feedback";
import { writeClipboard } from "@/lib/clipboard";
import { cn } from "@/lib/utils";

type CopyControlProps = {
  label: string;
  value: string;
};

type CodeCopyControlProps = CopyControlProps & {
  /** Restyles the button, such as for a dark code pane. */
  className?: string;
};

type InlineCopyControlProps = CopyControlProps & {
  children: ReactNode;
  className?: string;
};

type IconCopyControlProps = {
  label: string;
  readValue: () => Promise<string>;
};

/**
 * Makes an inline value and its copy affordance one accessible, clickable control.
 * Its content remains ordinary text, so browser selection and context-menu copy behavior are preserved.
 */
function InlineCopyControl({ children, className, label, value }: InlineCopyControlProps) {
  const { copy, feedback } = useCopyFeedback(() => value);

  return (
    <span className={cn("relative inline-flex", className)}>
      <ActionFeedback text={feedback} />
      {/* Inline values stack in rows about 0.5rem apart, so the tap area stops at the gap rather
          than covering the neighbouring value. */}
      <Button
        aria-label={`Copy ${label}`}
        className="relative h-auto min-h-0 cursor-pointer gap-1 p-0 text-inherit font-inherit select-text touch-target after:max-h-[calc(100%+0.5rem)]"
        onClick={() => void copy()}
        title={`Copy ${label}`}
        type="button"
        variant="link"
      >
        {children}
        <CopyIcon aria-hidden="true" className="size-3.5" />
      </Button>
    </span>
  );
}

/**
 * Provides the separate copy action used beside a code example without turning the code itself into
 * a button, preserving code selection and context-menu copy behavior.
 */
function CodeCopyControl({ className, label, value }: CodeCopyControlProps) {
  const { copy, feedback } = useCopyFeedback(() => value);

  return (
    <span className="relative inline-flex">
      <ActionFeedback text={feedback} />
      <Button
        aria-label={`Copy ${label}`}
        className={cn("cursor-pointer", className)}
        onClick={() => void copy()}
        size="sm"
        title={`Copy ${label}`}
        type="button"
        variant="outline"
      >
        <CopyIcon aria-hidden="true" />
        Copy
      </Button>
    </span>
  );
}

/** An icon-only copy button for a value read only when copied, such as a secret. */
function IconCopyControl({ label, readValue }: IconCopyControlProps) {
  const { copy, feedback } = useCopyFeedback(readValue);

  return (
    <span className="relative inline-flex">
      <ActionFeedback alignEnd text={feedback} />
      <Button
        aria-label={`Copy ${label}`}
        className="cursor-pointer"
        onClick={() => void copy()}
        size="icon-xs"
        title={`Copy ${label}`}
        type="button"
        variant="ghost"
      >
        <CopyIcon aria-hidden="true" />
      </Button>
    </span>
  );
}

function useCopyFeedback(readValue: () => Promise<string> | string) {
  const { feedback, showFeedback } = useActionFeedback();

  const copy = async () => {
    try {
      await writeClipboard(await readValue());
      showFeedback("Copied to clipboard");
    } catch {
      showFeedback("Could not copy to clipboard. Try again.");
    }
  };

  return { copy, feedback };
}

export { CodeCopyControl, IconCopyControl, InlineCopyControl };
