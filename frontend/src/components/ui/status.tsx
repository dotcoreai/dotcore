import { LoaderCircle } from "lucide-react";
import type * as React from "react";

import { cn } from "@/lib/utils";

/**
 * Work in progress, such as a read or a check, as a spinner and muted text. It goes where the
 * content it waits for goes, and assistive technology announces it politely.
 */
function Status({ children, className, ...props }: React.ComponentProps<"p">) {
  return (
    <p
      className={cn("flex min-w-0 items-center gap-1.5 text-sm text-muted-foreground", className)}
      data-slot="status"
      role="status"
      {...props}
    >
      <LoaderCircle
        aria-hidden="true"
        className="size-3.5 shrink-0 animate-spin motion-reduce:animate-none"
      />
      <span className="min-w-0">{children}</span>
    </p>
  );
}

export { Status };
