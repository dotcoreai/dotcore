import { type RefObject, useEffect, useRef, useState } from "react";

import type { ApiKeyClient } from "@/api/api-key-client";
import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import type { ApiKey } from "@/gen/dotcore/access/v1/api_keys_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";

/** Confirms permanent revocation and gives the list only the returned metadata. */
export function RevokeApiKeyDialog({
  client,
  fallbackFocus,
  keyToRevoke,
  onClose,
  open,
  onRevoke,
  opener,
}: {
  client: ApiKeyClient;
  fallbackFocus: RefObject<HTMLButtonElement | null>;
  keyToRevoke?: ApiKey;
  onClose: () => void;
  open: boolean;
  onRevoke: (key: ApiKey) => void;
  opener: RefObject<HTMLButtonElement | null>;
}) {
  const cancel = useRef<HTMLButtonElement>(null);
  const request = useRef<AbortController | null>(null);
  const [failure, setFailure] = useState<string>();
  const [pending, setPending] = useState(false);
  const showingPending = useDelayedLoading(pending);

  useEffect(() => () => request.current?.abort(), []);

  const close = () => {
    if (request.current) return;
    setFailure(undefined);
    onClose();
  };

  const revoke = async () => {
    if (!open || request.current || !keyToRevoke) return;
    const controller = new AbortController();
    request.current = controller;
    setPending(true);
    setFailure(undefined);
    try {
      const { key } = await client.revokeApiKey(
        { apiKeyId: keyToRevoke.apiKeyId },
        { signal: controller.signal },
      );
      if (controller.signal.aborted) return;
      if (!key?.revokedAt) {
        setFailure(revocationFailure);
        return;
      }
      onRevoke(key);
    } catch {
      if (!controller.signal.aborted) setFailure(revocationFailure);
    } finally {
      request.current = null;
      if (!controller.signal.aborted) setPending(false);
    }
  };

  return (
    <Dialog
      disablePointerDismissal
      onOpenChange={(next) => {
        if (!next) close();
      }}
      open={open}
    >
      <DialogContent
        className="motion-reduce:animate-none!"
        finalFocus={() => (opener.current?.isConnected ? opener.current : fallbackFocus.current)}
        initialFocus={cancel}
        overlayClassName="motion-reduce:animate-none!"
        showCloseButton={false}
      >
        <DialogHeader>
          <DialogTitle className="wrap-anywhere">Revoke “{keyToRevoke?.name}”?</DialogTitle>
          <DialogDescription>
            Revoking is permanent. Calls using this key will fail, and any responses still streaming
            will end.
          </DialogDescription>
        </DialogHeader>
        <DialogFooter>
          <Button disabled={pending} onClick={close} ref={cancel} type="button" variant="outline">
            Cancel
          </Button>
          <ActionButton
            disabled={pending}
            error={failure}
            onClick={() => void revoke()}
            type="button"
            variant="destructive"
          >
            {showingPending ? "Revoking…" : "Revoke key"}
          </ActionButton>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

const revocationFailure = "Could not confirm revocation. Try again.";
