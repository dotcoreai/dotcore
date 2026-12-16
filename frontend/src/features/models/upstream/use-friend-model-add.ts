import { useRef, useState } from "react";

import type { ModelClient } from "@/api/model-client";
import { describeMutationError } from "@/features/models/model-mutation-errors";

import { acceptDeployment, type AcceptedDeploymentHandlers } from "./accepted-deployment";
import type { FriendModelValues } from "./friend-model-dialog";

/**
 * The state of the add a friend's model dialog: whether it is open, the add in flight and why the
 * last one failed. An accepted add closes the dialog and opens the new deployment's panel.
 */
export function useFriendModelAdd({
  applyOverlay,
  client,
  open: openDeployment,
}: {
  client: ModelClient;
} & Pick<AcceptedDeploymentHandlers, "applyOverlay" | "open">) {
  const [open, setOpen] = useState(false);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string>();
  const pendingRef = useRef(false);

  const add = async (values: FriendModelValues) => {
    if (pendingRef.current) return;
    pendingRef.current = true;
    setPending(true);
    setError(undefined);
    try {
      const response = await client.model.createModelDeployment({
        // An empty route name lets the service name the route after the friend's shared name.
        exposure: values.routeName
          ? { kind: { case: "direct", value: { routeName: values.routeName } } }
          : undefined,
        source: { case: "shared", value: { shareString: values.shareString } },
      });
      setOpen(false);
      acceptDeployment(response.deployment, {
        applyOverlay,
        missingIdMessage: "Add response protocol error: service returned no deployment ID.",
        open: openDeployment,
      });
    } catch (failure) {
      setError(describeMutationError("Add", failure));
    } finally {
      pendingRef.current = false;
      setPending(false);
    }
  };

  const openDialog = () => {
    setError(undefined);
    setOpen(true);
  };

  // A pending add keeps the dialog open.
  const closeDialog = () => {
    if (pendingRef.current) return;
    setOpen(false);
    setError(undefined);
  };

  return { add, closeDialog, error, open, openDialog, pending };
}
