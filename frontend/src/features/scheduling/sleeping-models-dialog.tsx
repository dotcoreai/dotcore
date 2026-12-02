import type { ReactNode, RefObject } from "react";

import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { ResourceMarker } from "@/components/ui/resource-marker";

/**
 * A confirmation that names the sleeping models an action leaves paused, under its sentence, with
 * Cancel and the action.
 */
export function SleepingModelsDialog({
  actionLabel,
  asleep,
  cancelRef,
  children,
  deploymentName,
  descriptionId,
  destructive = false,
  error,
  finalFocus,
  onConfirm,
  onOpenChange,
  open,
  pending,
  title,
}: {
  actionLabel: string;
  asleep: readonly string[];
  cancelRef: RefObject<HTMLButtonElement | null>;
  children: ReactNode;
  deploymentName: (id: string) => string | undefined;
  descriptionId: string;
  destructive?: boolean;
  error?: string;
  finalFocus?: RefObject<HTMLElement | null>;
  onConfirm: () => void;
  onOpenChange: (open: boolean) => void;
  open: boolean;
  pending: boolean;
  title: string;
}) {
  return (
    <Dialog disablePointerDismissal modal onOpenChange={onOpenChange} open={open}>
      <DialogContent
        aria-describedby={descriptionId}
        finalFocus={finalFocus}
        initialFocus={cancelRef}
        showCloseButton={false}
      >
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription id={descriptionId}>{children}</DialogDescription>
        </DialogHeader>
        {asleep.length ? (
          <ul aria-label="Sleeping models" className="grid gap-1 text-sm font-medium">
            {asleep.map((id) => (
              <li key={id}>
                <ResourceMarker colorKey={id} />
                {deploymentName(id) ?? id}
              </li>
            ))}
          </ul>
        ) : null}
        <DialogFooter>
          <DialogClose
            render={
              <Button disabled={pending} ref={cancelRef} type="button" variant="outline">
                Cancel
              </Button>
            }
          />
          <ActionButton
            disabled={pending}
            error={error}
            onClick={onConfirm}
            type="button"
            variant={destructive ? "destructive" : "default"}
          >
            {actionLabel}
          </ActionButton>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
