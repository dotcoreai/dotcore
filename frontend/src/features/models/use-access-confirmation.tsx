import { useContext, useState } from "react";

import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { ConsoleAccessContext } from "@/hooks/console-access-context";

interface Exposure {
  routes: string[];
  friends?: string[];
  upstreams?: string[];
}

/** Asks about the exact routes and destinations in the pending write. Cancelling leaves the editor untouched. */
export function useAccessConfirmation() {
  const openSite = useContext(ConsoleAccessContext) === null;
  const [prompt, setPrompt] = useState<Exposure & { resolve: (accepted: boolean) => void }>();
  const confirmAccess = (exposure: Exposure) =>
    new Promise<boolean>((resolve) => {
      setPrompt({ ...exposure, resolve });
    });
  const finish = (accepted: boolean) => {
    setPrompt(undefined);
    prompt?.resolve(accepted);
  };
  const confirmation = prompt && (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) finish(false);
      }}
    >
      <DialogContent showCloseButton={false}>
        <DialogHeader>
          <DialogTitle>Allow anonymous access?</DialogTitle>
          <DialogDescription className="wrap-anywhere">
            Anyone who can reach this site can use {prompt.routes.join(", ")} without a key.
            {prompt.friends?.length
              ? ` This lets everyone use your friend’s model: ${prompt.friends.join(", ")}.`
              : null}
            {prompt.upstreams?.length
              ? ` Requests to ${prompt.upstreams.join(", ")} may incur charges on your account.`
              : null}
          </DialogDescription>
        </DialogHeader>
        <DialogFooter>
          <Button type="button" variant="outline" onClick={() => finish(false)}>
            Cancel
          </Button>
          <Button type="button" onClick={() => finish(true)}>
            Allow access
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
  return { openSite, confirmAccess, confirmation };
}
