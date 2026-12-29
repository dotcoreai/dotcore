import { useState } from "react";

import type { ModelClient } from "@/api/model-client";
import { deploymentExposure } from "@/features/models/deployment-exposure";
import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";

import { acceptDeployment, type AcceptedDeploymentHandlers } from "./accepted-deployment";
import type { AddedFriendModel, FriendModelValues, OpenedFriendModel } from "./friend-model";

/**
 * The add a friend's model dialog's link to the model service: whether the dialog is open, the
 * check of a share string, the add, and showing the added model, with its panel or without.
 */
export function useFriendModelAdd({
  applyOverlay,
  client,
  open: openDeployment,
}: {
  client: ModelClient;
} & Pick<AcceptedDeploymentHandlers, "applyOverlay" | "open">) {
  const [open, setOpen] = useState(false);

  const check = (shareString: string) => client.model.checkSharedModel({ shareString });

  const add = async (values: FriendModelValues): Promise<AddedFriendModel> => {
    const response = await client.model.createModelDeployment({
      exposure: deploymentExposure({ exposure: "direct", ...values }, values.routeName),
      source: { case: "shared", value: { shareString: values.shareString } },
    });
    if (!response.deployment) {
      throw new Error("Add response protocol error: service returned no deployment.");
    }
    return { alreadyAdded: response.alreadyAdded, deployment: response.deployment };
  };

  const openAdded = (opened: OpenedFriendModel) => {
    setOpen(false);
    // A model added before is already shown by the live watch, so it gets no "just added" overlay.
    if (opened.kind === "existing") {
      openDeployment(opened.modelDeploymentId);
      return;
    }

    acceptDeployment(opened.deployment, {
      applyOverlay,
      missingIdMessage: "Add response protocol error: service returned no deployment ID.",
      open: openDeployment,
    });
  };

  const showAdded = (deployment: ModelDeployment) => {
    setOpen(false);
    applyOverlay(deployment);
  };

  return {
    add,
    check,
    closeDialog: () => setOpen(false),
    open,
    openAdded,
    openDialog: () => setOpen(true),
    showAdded,
  };
}
