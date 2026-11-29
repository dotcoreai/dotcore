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
 * A message in a tinted box led by its tone's icon, such as a read that failed, shown in the place
 * of the content it stands for, or a resource's observed failure shown with its data. It is never
 * inserted above or below other content.
 */
function Notice({
  children,
  className,
  tone,
  ...props
}: React.ComponentProps<"p"> & VariantProps<typeof noticeVariants>) {
  const Icon = noticeIcons[tone ?? "info"];

  return (
    <p
      data-slot="notice"
      className={cn(noticeVariants({ tone }), "flex gap-2", className)}
      {...props}
    >
      <Icon aria-hidden="true" className="mt-px size-4 shrink-0" />
      <span className="min-w-0">{children}</span>
    </p>
  );
}

const noticeIcons = {
  destructive: CircleAlertIcon,
  info: InfoIcon,
  warning: TriangleAlertIcon,
} as const;

export { Notice, noticeVariants };
