import { cva, type VariantProps } from "class-variance-authority";
import { CircleAlertIcon, InfoIcon, TriangleAlertIcon } from "lucide-react";
import type * as React from "react";

import { cn } from "@/lib/utils";

const noticeVariants = cva("rounded-lg border px-[15px] py-[13px] text-[12.5px]", {
  variants: {
    tone: {
      info: "border-primary/30 bg-info text-primary",
      destructive: "border-destructive/30 bg-destructive/10 text-destructive",
      warning: "border-warning-foreground/30 bg-warning text-warning-foreground",
    },
  },
  defaultVariants: {
    tone: "info",
  },
});

/**
 * A message that belongs to no field, in a tinted box. With `icon`, the tone's icon leads the
 * text.
 */
function Notice({
  children,
  className,
  icon = false,
  tone,
  ...props
}: React.ComponentProps<"p"> & VariantProps<typeof noticeVariants> & { icon?: boolean }) {
  const Icon = noticeIcons[tone ?? "info"];

  return (
    <p
      data-slot="notice"
      className={cn(noticeVariants({ tone }), icon && "flex gap-2", className)}
      {...props}
    >
      {icon ? <Icon aria-hidden="true" className="mt-px size-4 shrink-0" /> : null}
      {icon ? <span className="min-w-0">{children}</span> : children}
    </p>
  );
}

const noticeIcons = {
  destructive: CircleAlertIcon,
  info: InfoIcon,
  warning: TriangleAlertIcon,
} as const;

export { Notice, noticeVariants };
