import { Pause, Pencil, Play, Share2, Trash2 } from "lucide-react";
import type { ReactNode, RefObject } from "react";
import { useRef, useState } from "react";

import type { DeploymentLogOperations } from "@/api/deployment-log-client";
import {
  type InspectorActionError,
  InspectorActions,
} from "@/components/inspector-actions/inspector-actions";
import type { ParameterSecrets } from "@/components/parameters/parameters";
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
import { InspectorShell } from "@/components/ui/inspector-shell";
import { ResourceMarker, ResourceTitle } from "@/components/ui/resource-marker";
import {
  deploymentStatus,
  isPausableModel,
  isResumableModel,
  isTransitioningModelStatus,
  isUnloadableModel,
  localModelSnapshot,
  modelDeploymentPresentationName,
} from "@/domain/model-projection";
import type { ChatTarget, ConnectTarget } from "@/features/chat/chattable-route";
import { useChatAction } from "@/features/chat/use-chat-action";
import type { RouteMention } from "@/features/deployments/panel-mention";
import { deploymentConnectAction } from "@/features/models/deployment-connect-action";
import { type ShareSummary } from "@/features/models/sharing/shares-section";
import { type Model } from "@/gen/dotcore/catalog/v1/model_pb";
import {
  type ModelDeployment,
  ModelDeploymentDesiredState,
} from "@/gen/dotcore/model/v1/deployment_pb";
import { ModelDeploymentStatus } from "@/gen/dotcore/model/v1/state_pb";
import { type ConfiguredExecutionTarget, type Machine } from "@/gen/dotcore/site/v1/service_pb";

import { DeploymentOverview, type RuleMention } from "./deployment-overview";
import { modelInspectorPanelId } from "./model-inspector-panel";
import { ResolvedDeploymentDetails } from "./resolved-deployment-details";

/**
 * The local model deployment panel: its overview and its resolved configuration screen, with
 * Chat or Resume as the primary action, Edit, Pause and Teardown in the menu, and the teardown
 * confirmation. Pausing a deployment that a scheduling rule wakes on request asks first, since the
 * next request resumes it.
 */
export function DeploymentModelInspector({
  catalogModel,
  chatTarget,
  connectTarget,
  catalogModelHref,
  containingRoutes,
  deployment,
  error,
  executionTargets,
  floatingLayer,
  logOpenerRef,
  logs,
  onBack,
  onConnect,
  onOpenConfiguration,
  onOpenLogs,
  onPause,
  onResume,
  onEdit,
  onOpenChange,
  onShare,
  onUnload,
  open,
  openerRef,
  pendingAction,
  memory,
  requests,
  pending,
  placementMachine,
  placementMachineHref,
  screen = "overview",
  suspendDismissal = false,
  schedulingRules,
  secrets,
  shares,
  wakesOnRequest = false,
}: DeploymentModelInspectorProps) {
  const [confirmingTeardown, setConfirmingTeardown] = useState(false);
  const [confirmingPause, setConfirmingPause] = useState(false);
  const cancelPauseRef = useRef<HTMLButtonElement>(null);
  const pauseButtonRef = useRef<HTMLElement>(null);
  const teardownError = error?.action === "Teardown" ? error.message : undefined;
  const cancelTeardownRef = useRef<HTMLButtonElement>(null);
  const teardownButtonRef = useRef<HTMLElement>(null);
  const model = localModelSnapshot(deployment.snapshot);
  const status = deploymentStatus(deployment);
  const actionDisabled = pending || isTransitioningModelStatus(status);
  const pauseDisabled = pending || isPauseConflictingStatus(status);
  const chat = useChatAction(chatTarget);
  const connect = deploymentConnectAction(connectTarget, onConnect, pending);
  const presentationName = modelDeploymentPresentationName(deployment);
  const screenTitle = deploymentScreenTitle(screen);

  return (
    <>
      <InspectorShell
        body={
          <div className="inspector-sections" key={deployment.modelDeploymentId}>
            {screen === "overview" ? (
              <DeploymentOverview
                catalogModel={catalogModel}
                catalogModelHref={catalogModelHref}
                containingRoutes={containingRoutes}
                deployment={deployment}
                executionTargets={executionTargets}
                logOpenerRef={logOpenerRef}
                onOpenConfiguration={onOpenConfiguration}
                memory={memory}
                requests={requests}
                schedulingRules={schedulingRules}
                secrets={secrets}
                onShare={onShare}
                shares={containingRoutes?.length ? shares : undefined}
                onOpenLogs={onOpenLogs}
                placementMachine={placementMachine}
                placementMachineHref={placementMachineHref}
                showLogs={Boolean(logs)}
              />
            ) : null}
            {screen === "configuration" && model ? (
              <ResolvedDeploymentDetails
                customArguments={deployment.customArgumentPreview}
                secrets={secrets}
                snapshot={model}
              />
            ) : null}
          </div>
        }
        floatingLayer={floatingLayer}
        footer={
          <InspectorActions
            // The dialog shows a teardown failure on its own button while it is open.
            error={confirmingTeardown && teardownError ? undefined : error}
            more={[
              {
                disabled:
                  deployment.desiredState === ModelDeploymentDesiredState.TEARDOWN || pending,
                icon: Pencil,
                label: "Edit",
                onSelect: () => onEdit?.(),
              },
              ...(onShare
                ? [
                    {
                      disabled: pending || !containingRoutes?.length,
                      disabledReason: "Share needs a route to the model.",
                      icon: Share2,
                      label: "Share",
                      onSelect: onShare,
                    },
                  ]
                : []),
              ...(isPausableModel(deployment)
                ? [
                    {
                      disabled: pauseDisabled,
                      focusRef: pauseButtonRef,
                      icon: Pause,
                      label: "Pause",
                      onSelect: () => (wakesOnRequest ? setConfirmingPause(true) : onPause?.()),
                      pending: pendingAction === "pause",
                      pendingLabel: "Pausing…",
                    },
                  ]
                : []),
              {
                destructive: true,
                disabled: !isUnloadableModel(deployment) || actionDisabled,
                focusRef: teardownButtonRef,
                icon: Trash2,
                label: "Teardown",
                onSelect: () => setConfirmingTeardown(true),
                pending: pendingAction === "unload" || (pending && !pendingAction),
                pendingLabel: "Tearing down…",
              },
            ]}
            primary={
              isResumableModel(deployment)
                ? {
                    disabled: actionDisabled,
                    icon: Play,
                    label: "Resume",
                    onSelect: () => onResume?.(),
                    pending: pendingAction === "resume",
                    pendingLabel: "Resuming…",
                  }
                : chat && { ...chat, disabled: chat.disabled || pending }
            }
            secondary={connect ? [connect] : []}
          />
        }
        focusKey={`${screen}:${deployment.modelDeploymentId}`}
        id={modelInspectorPanelId}
        navigationDisabledReason={
          pending
            ? "An inspector operation is pending. Inspector navigation is unavailable."
            : undefined
        }
        onBack={onBack}
        onOpenChange={onOpenChange}
        open={open}
        openerRef={openerRef}
        title={
          <ResourceTitle
            colorKey={deployment.modelDeploymentId}
            name={presentationName}
            screen={screenTitle}
          />
        }
        suspendDismissal={confirmingTeardown || confirmingPause || suspendDismissal}
      />
      <Dialog modal onOpenChange={setConfirmingPause} open={confirmingPause}>
        <DialogContent
          aria-describedby="pause-deployment-description"
          finalFocus={pauseButtonRef}
          initialFocus={cancelPauseRef}
          showCloseButton={false}
        >
          <DialogHeader>
            <DialogTitle>Pause {presentationName}?</DialogTitle>
            <DialogDescription id="pause-deployment-description">
              A scheduling rule wakes it on the next request to one of its routes.
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button
              onClick={() => setConfirmingPause(false)}
              ref={cancelPauseRef}
              type="button"
              variant="outline"
            >
              Cancel
            </Button>
            <Button
              onClick={() => {
                setConfirmingPause(false);
                onPause?.();
              }}
              type="button"
            >
              Pause
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
      <Dialog
        open={confirmingTeardown}
        modal
        disablePointerDismissal
        onOpenChange={(nextOpen) => {
          if (pending) return;
          setConfirmingTeardown(nextOpen);
        }}
      >
        <DialogContent
          aria-describedby="teardown-deployment-description"
          finalFocus={teardownButtonRef}
          initialFocus={cancelTeardownRef}
          showCloseButton={false}
        >
          <DialogHeader>
            <DialogTitle>Teardown {presentationName}?</DialogTitle>
            <DialogDescription id="teardown-deployment-description">
              This removes model deployment{" "}
              <ResourceMarker colorKey={deployment.modelDeploymentId} />
              {deployment.modelDeploymentId} and its running workload resources.
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button
              disabled={pending}
              ref={cancelTeardownRef}
              type="button"
              variant="outline"
              onClick={() => setConfirmingTeardown(false)}
            >
              Cancel
            </Button>
            <ActionButton
              disabled={pending}
              error={pending ? undefined : teardownError}
              onClick={() => {
                void onUnload().then((accepted) => {
                  if (accepted) setConfirmingTeardown(false);
                });
              }}
              type="button"
              variant="destructive"
            >
              {pending ? "Tearing down…" : "Teardown"}
            </ActionButton>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );
}

export type DeploymentModelInspectorScreen = "overview" | "configuration";

interface DeploymentModelInspectorProps {
  catalogModelHref?: string;
  /** The deployment's catalog model, which names its speculative options; undefined until read. */
  catalogModel?: Model;
  /** Where the Chat action takes the operator; computed from the routes listing the deployment. */
  chatTarget?: ChatTarget;
  /** Where the Connect action takes the operator; computed from the routes listing the deployment. */
  connectTarget?: ConnectTarget;
  /** Opens the connect page of the target route. */
  onConnect?: (routeId: string) => void;
  containingRoutes?: readonly RouteMention[];
  deployment: ModelDeployment;
  /** The last failed action, shown on that action; a teardown failure also shows in its dialog. */
  error?: InspectorActionError;
  /** The site's configured execution targets, undefined until read; they name the placement. */
  executionTargets?: readonly ConfiguredExecutionTarget[];
  floatingLayer?: ReactNode;
  logOpenerRef?: RefObject<HTMLButtonElement | null>;
  /** The deployment's memory row, shown in its Deployment section, supplied by the page that reads the site's memory. */
  memory?: ReactNode;
  /** The deployment's Requests section, supplied by the page that reads metrics. */
  requests?: ReactNode;
  logs?: DeploymentLogOperations;
  onBack?: () => void;
  onOpenChange: (open: boolean) => void;
  onOpenConfiguration?: () => void;
  onOpenLogs?: () => void;
  onPause?: () => void;
  onResume?: () => void;
  /** The secret engine parameters the deployment holds; none are shown when absent. */
  secrets?: ParameterSecrets;
  onEdit?: () => void;
  /** Opens the share dialog for the model's routes; absent hides the Share action. */
  onShare?: () => void;
  onUnload: () => Promise<boolean>;
  open: boolean;
  openerRef: RefObject<HTMLElement | null>;
  pendingAction?: "pause" | "resume" | "unload";
  pending: boolean;
  /** The machine the deployment is placed on, when the site lists it. */
  placementMachine?: Machine;
  /** Link to the placement machine's inspector, when the site lists that machine. */
  placementMachineHref?: string;
  screen?: DeploymentModelInspectorScreen;
  suspendDismissal?: boolean;
  /** Whether a scheduling rule wakes the deployment on request, so pausing asks first. */
  /** The rules targeting the deployment, shown read-only on the overview. */
  schedulingRules?: readonly RuleMention[];
  /** The deployment's active shares, shown on the overview; hidden when undefined. */
  shares?: readonly ShareSummary[];
  wakesOnRequest?: boolean;
}

function deploymentScreenTitle(screen: DeploymentModelInspectorScreen): string | undefined {
  if (screen === "configuration") return "Configuration";
  return undefined;
}

function isPauseConflictingStatus(state: ModelDeploymentStatus): boolean {
  return (
    state === ModelDeploymentStatus.UNLOADING ||
    state === ModelDeploymentStatus.PAUSING ||
    state === ModelDeploymentStatus.PAUSED
  );
}
