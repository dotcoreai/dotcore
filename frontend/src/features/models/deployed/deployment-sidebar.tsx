import { type RefObject, useCallback, useEffect, useRef, useState } from "react";
import { useLocation } from "react-router-dom";

import { useClients } from "@/api/clients";
import type { InspectorActionError } from "@/components/inspector-actions/inspector-actions";
import { InspectorPlaceholder } from "@/components/ui/inspector-placeholder";
import { localModelSnapshot, modelDeploymentPresentationName } from "@/domain/model-projection";
import { placementMachine } from "@/domain/placement";
import { deploymentRuleSummaries, wakesOnRequest } from "@/domain/scheduling-rules";
import { deploymentChatTarget, deploymentConnectTarget } from "@/features/chat/chattable-route";
import { DeploymentLogViewer } from "@/features/deployment-logs/deployment-log-viewer";
import { DeploymentEditor } from "@/features/deployments/deployment-editor";
import { useSiteMemory } from "@/features/memory/use-site-memory";
import {
  DeploymentModelInspector,
  type DeploymentModelInspectorScreen,
} from "@/features/models/inspector/deployment-model-inspector";
import { modelInspectorPanelId } from "@/features/models/inspector/model-inspector-panel";
import { useSharedModelsPolling } from "@/features/models/polling/models-polling-context";
import { deploymentParameterSecrets } from "@/features/models/runtime/deployment-parameter-secrets";
import { activeShareSummaries } from "@/features/models/sharing/active-shares";
import { createModelShare } from "@/features/models/sharing/create-model-share";
import {
  ModelShareDialog,
  type ShareableRoute,
} from "@/features/models/sharing/model-share-dialog";
import { UpstreamEditInspector } from "@/features/models/upstream/upstream-edit-inspector";
import { UpstreamInspector } from "@/features/models/upstream/upstream-inspector";
import { useAccessConfirmation } from "@/features/models/use-access-confirmation";
import type { InferenceRouteView } from "@/gen/dotcore/inference/v1/routes_pb";
import {
  type ModelDeployment,
  ModelDeploymentDesiredState,
  type ModelDeploymentSecret,
  UpstreamModelSecret,
} from "@/gen/dotcore/model/v1/deployment_pb";
import type { Machine } from "@/gen/dotcore/site/v1/service_pb";
import { usePanelNavigation } from "@/panels/panel-navigation";
import { usePanelPendingNavigation } from "@/panels/panel-navigation-pending";
import { appendPanelHref, appendPanelLocation, type PanelEntry } from "@/panels/panel-stack";
import { panelTitle } from "@/panels/panel-titles";
import { usePublishPanelTitles } from "@/panels/panel-titles-context";
import {
  useWatchedExecutionTargets,
  useWatchedMachines,
  useWatchedModelShares,
  useWatchedRoutes,
  useWatchedSchedulingRules,
} from "@/resource-watch/resource-watch";

import {
  catalogModelHrefForDeployment,
  containingRoutesForDeployment,
  placementMachineHrefForDeployment,
} from "./deployment-links";
import {
  DeploymentMemoryRows,
  DeploymentMetricsProvider,
  DeploymentRequests,
} from "./deployment-metrics";
import {
  type DeploymentSelection,
  isSameSelection,
  useDeploymentMutations,
} from "./use-deployment-mutations";

export interface DeploymentSidebarProps {
  /** The active panel entry; the sidebar shows it when it is a model deployment panel. */
  entry: PanelEntry | undefined;
  /** The element focus moves to when the open deployment disappears, such as the page heading. */
  fallbackFocusRef: RefObject<HTMLElement | null>;
  /** The range label the metric cards start at, such as the range of the hosting page. */
  initialRange?: string;
  /** The element focus returns to when the sidebar closes, set by whatever opened it. */
  openerRef: RefObject<HTMLElement | null>;
}

/**
 * The sidebar of a local or upstream model deployment and its child screens (configuration, logs,
 * edit), with the deployment's pause, resume, teardown and edit actions. Any page hosting model
 * deployment panels mounts it; it follows the panel stack, navigates on the hosting page, and
 * publishes the deployment, machine and route names its back labels read.
 */
export function DeploymentSidebar({
  entry,
  fallbackFocusRef,
  initialRange,
  openerRef,
}: DeploymentSidebarProps) {
  const { metricsClient, modelClient: client, modelShareClient } = useClients();
  const location = useLocation();
  const panelNavigation = usePanelNavigation();
  const [selection, setSelection] = useState<DeploymentSelection>();
  const [shareTarget, setShareTarget] = useState<ShareTarget>();
  const urlSelection = deploymentSelectionFromEntry(entry);
  const editingDeployment = entry?.page === "models" && entry.screen === "edit";
  const viewingLogs = entry?.page === "models" && entry.screen === "logs";
  const deploymentScreen: DeploymentModelInspectorScreen =
    entry?.page === "models" && entry.screen === "configuration" ? "configuration" : "overview";
  const logOpenerRef = useRef<HTMLButtonElement>(null);
  const selectionRef = useRef<DeploymentSelection | undefined>(undefined);
  const shouldRestoreFallbackFocus = useRef(false);
  const {
    applyDeploymentEndpointOverlay,
    applyDeploymentMetadataOverlay,
    applyDeploymentOverlay,
    deploymentsFailed,
    error: pollingError,
    snapshot,
  } = useSharedModelsPolling();
  const {
    clearErrors,
    clearUpstreamError,
    mutationError,
    pause,
    pending,
    resume,
    unload,
    updateMetadata,
    updateUpstream,
    upstreamEditPending,
    upstreamError,
  } = useDeploymentMutations({
    applyDeploymentEndpointOverlay,
    applyDeploymentMetadataOverlay,
    applyDeploymentOverlay,
    client,
    selectionRef,
  });
  const machineList = useWatchedMachines()?.value?.machines;
  // A failed or reconnecting deployment read may leave segments outdated.
  const siteMemory = useSiteMemory(
    snapshot?.runningModels,
    Boolean(pollingError) || deploymentsFailed,
  );

  const closeSelection = useCallback(() => {
    selectionRef.current = undefined;
    clearErrors();
    setSelection(undefined);
    panelNavigation.close();
  }, [clearErrors, panelNavigation]);
  const requestCloseSelection = useCallback(() => {
    panelNavigation.close();
  }, [panelNavigation]);

  useEffect(() => {
    if (!isSameSelection(selectionRef.current, urlSelection)) {
      selectionRef.current = urlSelection;
      clearErrors();
      setSelection(urlSelection);
    }
  }, [clearErrors, urlSelection]);

  const selectionMutationError =
    mutationError && isSameSelection(mutationError.selection, selection)
      ? mutationError
      : undefined;
  // A failed name save started from Edit, so it shows there.
  const selectionError: InspectorActionError | undefined = selectionMutationError && {
    action:
      selectionMutationError.action === "Update metadata" ? "Edit" : selectionMutationError.action,
    message: selectionMutationError.message,
  };

  const routeViews = useWatchedRoutes()?.value?.routes ?? noRouteViews;
  const { openSite, confirmAccess, confirmation } = useAccessConfirmation();

  const selectedDeployment = selection
    ? snapshot?.runningModels.find(
        (deployment) => deployment.modelDeploymentId === selection.modelDeploymentId,
      )
    : undefined;
  // A share dialog that has not started creating its share follows the selection; from then on it
  // stays until Done, so the share string is never lost to a selection change.
  if (
    shareTarget &&
    !shareTarget.creating &&
    urlSelection?.modelDeploymentId !== shareTarget.deploymentId
  ) {
    setShareTarget(undefined);
  }
  usePublishPanelTitles([
    ...(snapshot?.runningModels ?? []).map((deployment) =>
      panelTitle(
        "models",
        "deployment",
        deployment.modelDeploymentId,
        modelDeploymentPresentationName(deployment),
      ),
    ),
    ...(machineList ?? noMachines).map((machine) =>
      panelTitle(
        "machines",
        "machine",
        machine.machineId,
        machine.displayName || machine.machineId,
      ),
    ),
    ...routeViews.flatMap((view) =>
      view.route
        ? [panelTitle("routes", "route", view.route.inferenceRouteId, view.route.name)]
        : [],
    ),
  ]);
  const selectedPlacementMachine = placementMachine(
    machineList,
    selectedDeployment?.intent?.placement?.siteNodeId,
  );
  // Deployments never carry secret values, so each is read when the operator asks to see it.
  const readSecret = async (
    deployment: ModelDeployment,
    secret: ModelDeploymentSecret["secret"],
  ) => {
    const { value } = await client.model.revealModelDeploymentSecret({
      modelDeploymentId: deployment.modelDeploymentId,
      secret: { secret },
    });
    return value;
  };
  const schedulingRules = useWatchedSchedulingRules({
    enabled: selectedDeployment?.snapshot?.source.case === "local",
  })?.value?.rules;
  const watchedShares = useWatchedModelShares({
    enabled: selectedDeployment?.snapshot?.source.case === "local",
  });
  const executionTargets = useWatchedExecutionTargets({
    enabled: Boolean(selectedDeployment?.intent?.placement),
  });

  const selectedNavigationPending =
    editingDeployment && upstreamEditPending
      ? true
      : selection
        ? pending.isPending(selection.modelDeploymentId)
        : false;
  usePanelPendingNavigation(
    selectedNavigationPending,
    "An inspector operation is pending. Inspector navigation is unavailable.",
  );

  useEffect(() => {
    if (!selection || !snapshot) {
      return;
    }

    const deployment = snapshot.runningModels.find(
      (candidate) => candidate.modelDeploymentId === selection.modelDeploymentId,
    );
    if (!deployment) {
      queueMicrotask(() => {
        if (isSameSelection(selectionRef.current, selection)) {
          openerRef.current = fallbackFocusRef.current;
          shouldRestoreFallbackFocus.current = true;
          closeSelection();
        }
      });
    }
  }, [closeSelection, fallbackFocusRef, openerRef, selection, snapshot]);

  useEffect(() => {
    if (!selection && shouldRestoreFallbackFocus.current) {
      fallbackFocusRef.current?.focus();
      shouldRestoreFallbackFocus.current = false;
    }
  }, [fallbackFocusRef, selection]);

  const openChildScreen = (
    deployment: ModelDeployment,
    screen: "configuration" | "edit" | "logs",
  ) =>
    panelNavigation.navigatePanel(
      appendPanelLocation(location, {
        page: "models",
        resourceId: deployment.modelDeploymentId,
        screen,
      }),
    );

  const openRouteConnect = (routeId: string) =>
    panelNavigation.navigatePanel(
      appendPanelLocation(location, { page: "routes", resourceId: routeId, screen: "connect" }),
    );

  const onInspectorOpenChange = (open: boolean) => {
    if (!open) requestCloseSelection();
  };

  return (
    <>
      {confirmation}
      {entry && urlSelection && !selectedDeployment ? (
        <InspectorPlaceholder
          entry={entry}
          error={snapshot ? undefined : pollingError}
          fallbackTitle="Model deployment"
          id={modelInspectorPanelId}
          onBack={() => panelNavigation.back()}
          onOpenChange={onInspectorOpenChange}
          openerRef={openerRef}
        />
      ) : null}

      {selectedDeployment?.snapshot?.source.case === "upstream" && !editingDeployment ? (
        <UpstreamInspector
          deployment={selectedDeployment}
          error={
            selectionError ??
            (upstreamError ? { action: "Edit", message: upstreamError } : undefined)
          }
          initialRange={initialRange}
          metricsClient={metricsClient}
          onBack={() => panelNavigation.back()}
          onEdit={() => {
            clearUpstreamError();
            openChildScreen(selectedDeployment, "edit");
          }}
          onUnload={() => unload(selectedDeployment)}
          connectTarget={deploymentConnectTarget(routeViews, selectedDeployment.modelDeploymentId)}
          onConnect={openRouteConnect}
          chatTarget={deploymentChatTarget(
            routeViews,
            selectedDeployment.modelDeploymentId,
            localModelSnapshot(selectedDeployment.snapshot)?.requestKinds ?? [],
          )}
          containingRoutes={containingRoutesForDeployment(
            routeViews,
            selectedDeployment.modelDeploymentId,
            location,
          )}
          onOpenChange={onInspectorOpenChange}
          open={Boolean(urlSelection)}
          openerRef={openerRef}
          pending={pending.isPending(selectedDeployment.modelDeploymentId)}
        />
      ) : null}

      {selectedDeployment &&
      selectedDeployment.snapshot?.source.case !== "upstream" &&
      !editingDeployment ? (
        <DeploymentMetricsProvider
          active={deploymentScreen === "overview"}
          client={metricsClient}
          deployment={selectedDeployment}
          initialRange={initialRange}
          key={selectedDeployment.modelDeploymentId}
        >
          <DeploymentModelInspector
            catalogModel={snapshot?.availableModels.find(
              (candidate) =>
                candidate.modelId === localModelSnapshot(selectedDeployment.snapshot)?.modelId,
            )}
            executionTargets={executionTargets?.value?.executionTargets}
            catalogModelHref={catalogModelHrefForDeployment(selectedDeployment, location)}
            connectTarget={deploymentConnectTarget(
              routeViews,
              selectedDeployment.modelDeploymentId,
            )}
            onConnect={openRouteConnect}
            chatTarget={deploymentChatTarget(
              routeViews,
              selectedDeployment.modelDeploymentId,
              localModelSnapshot(selectedDeployment.snapshot)?.requestKinds ?? [],
            )}
            containingRoutes={containingRoutesForDeployment(
              routeViews,
              selectedDeployment.modelDeploymentId,
              location,
            )}
            deployment={selectedDeployment}
            error={selectionError}
            floatingLayer={
              viewingLogs && client.logs ? (
                <DeploymentLogViewer
                  colorKey={selectedDeployment.modelDeploymentId}
                  deploymentId={selectedDeployment.modelDeploymentId}
                  name={modelDeploymentPresentationName(selectedDeployment)}
                  onOpenChange={(open) => {
                    if (!open) panelNavigation.back();
                  }}
                  open
                  openerRef={logOpenerRef}
                  operations={client.logs}
                />
              ) : null
            }
            logOpenerRef={logOpenerRef}
            logs={client.logs}
            onBack={() => panelNavigation.back()}
            onOpenChange={onInspectorOpenChange}
            onOpenConfiguration={() => openChildScreen(selectedDeployment, "configuration")}
            onOpenLogs={() => openChildScreen(selectedDeployment, "logs")}
            secrets={deploymentParameterSecrets(selectedDeployment, (secret) =>
              readSecret(selectedDeployment, secret),
            )}
            onPause={() => {
              void pause(selectedDeployment);
            }}
            onResume={() => {
              void resume(selectedDeployment);
            }}
            onEdit={() => openChildScreen(selectedDeployment, "edit")}
            onShare={() =>
              setShareTarget({
                creating: false,
                deploymentId: selectedDeployment.modelDeploymentId,
                modelName: modelDeploymentPresentationName(selectedDeployment),
                routes: containingRoutesForDeployment(
                  routeViews,
                  selectedDeployment.modelDeploymentId,
                  location,
                ),
              })
            }
            onUnload={() => unload(selectedDeployment)}
            open={Boolean(urlSelection)}
            openerRef={openerRef}
            pending={pending.isPending(selectedDeployment.modelDeploymentId)}
            pendingAction={pending.pendingAction(selectedDeployment.modelDeploymentId, [
              "pause",
              "resume",
              "unload",
            ])}
            memory={<DeploymentMemoryRows deployment={selectedDeployment} state={siteMemory} />}
            placementMachine={selectedPlacementMachine}
            requests={<DeploymentRequests />}
            placementMachineHref={placementMachineHrefForDeployment(
              selectedPlacementMachine,
              location,
            )}
            schedulingRules={deploymentRuleSummaries(
              schedulingRules ?? [],
              selectedDeployment.modelDeploymentId,
              undefined,
              (id) => {
                const member = snapshot?.runningModels.find(
                  (deployment) => deployment.modelDeploymentId === id,
                );
                return member && modelDeploymentPresentationName(member);
              },
            ).map((rule) => ({
              ...rule,
              href: appendPanelHref(location, {
                page: "scheduling",
                resourceId: rule.ruleId,
                screen: "rule",
              }),
            }))}
            screen={deploymentScreen}
            shares={activeShareSummaries(
              watchedShares?.value?.shares,
              new Set(
                containingRoutesForDeployment(
                  routeViews,
                  selectedDeployment.modelDeploymentId,
                  location,
                ).map((route) => route.inferenceRouteId),
              ),
              (shareId) =>
                appendPanelHref(location, { page: "shares", resourceId: shareId, screen: "share" }),
            )}
            suspendDismissal={viewingLogs || Boolean(shareTarget)}
            wakesOnRequest={wakesOnRequest(
              schedulingRules ?? [],
              selectedDeployment.modelDeploymentId,
            )}
          />
        </DeploymentMetricsProvider>
      ) : null}
      {shareTarget ? (
        <ModelShareDialog
          models={[
            {
              id: shareTarget.deploymentId,
              name: shareTarget.modelName,
              routes: shareTarget.routes,
            },
          ]}
          onCreate={(routeId, sharedWith) => {
            setShareTarget((target) => target && { ...target, creating: true });
            return createModelShare(modelShareClient, routeId, sharedWith);
          }}
          onOpenChange={(open) => {
            if (!open) setShareTarget(undefined);
          }}
          open
        />
      ) : null}
      {editingDeployment &&
      selectedDeployment &&
      selectedDeployment.snapshot?.source.case !== "upstream" ? (
        <DeploymentEditor
          colorKey={selectedDeployment.modelDeploymentId}
          deploymentId={selectedDeployment.modelDeploymentId}
          metadata={{ displayName: modelDeploymentPresentationName(selectedDeployment) }}
          name={modelDeploymentPresentationName(selectedDeployment)}
          onClose={requestCloseSelection}
          onSaveMetadata={(update) => updateMetadata(selectedDeployment, update)}
          open
          openerRef={openerRef}
          terminal={selectedDeployment.desiredState === ModelDeploymentDesiredState.TEARDOWN}
        />
      ) : null}
      {editingDeployment && selectedDeployment?.snapshot?.source.case === "upstream" ? (
        <UpstreamEditInspector
          confirmingAccess={Boolean(confirmation)}
          key={selectedDeployment.modelDeploymentId}
          deployment={selectedDeployment}
          error={upstreamError}
          onBack={() => {
            clearUpstreamError();
            panelNavigation.back();
          }}
          onOpenChange={(open) => {
            if (!open) requestCloseSelection();
          }}
          metadata={{ displayName: modelDeploymentPresentationName(selectedDeployment) }}
          onReadApiKey={() =>
            readSecret(selectedDeployment, {
              case: "upstream",
              value: UpstreamModelSecret.API_KEY,
            })
          }
          onSaveEndpoint={async (values) => {
            const affected = routeViews.flatMap(({ route }) =>
              route?.enabled &&
              (openSite || route.allowAnonymous) &&
              route.fallbackGroups.some((group) =>
                group.modelDeploymentIds.includes(selectedDeployment.modelDeploymentId),
              )
                ? [route]
                : [],
            );
            if (!affected.length) return updateUpstream(selectedDeployment, values);
            if (
              !(await confirmAccess({
                routes: affected.map((route) => route.name),
                upstreams: [modelDeploymentPresentationName(selectedDeployment)],
              }))
            )
              return false;
            return updateUpstream(
              selectedDeployment,
              values,
              Object.fromEntries(
                affected.map((route) => [route.inferenceRouteId, route.generation]),
              ),
            );
          }}
          onSaveMetadata={(update) => updateMetadata(selectedDeployment, update)}
          open
          openerRef={openerRef}
        />
      ) : null}
    </>
  );
}

/** What the share dialog was opened for, kept apart from the selection so the dialog outlives it. */
interface ShareTarget {
  /** Whether the share is being created or already shown, so the dialog must outlive the selection. */
  creating: boolean;
  deploymentId: string;
  modelName: string;
  routes: readonly ShareableRoute[];
}

const noMachines: readonly Machine[] = [];
const noRouteViews: readonly InferenceRouteView[] = [];

function deploymentSelectionFromEntry(
  entry: PanelEntry | undefined,
): DeploymentSelection | undefined {
  return entry?.page === "models" && entry.resourceId
    ? { modelDeploymentId: entry.resourceId }
    : undefined;
}
