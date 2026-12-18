import { Share2 } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { useLocation, useNavigate } from "react-router-dom";

import { useClients } from "@/api/clients";
import { DataTable } from "@/components/data-table/data-table";
import { buildDataTable } from "@/components/data-table/data-table-model";
import { DataTableToolbar } from "@/components/data-table/data-table-toolbar";
import { useDataTableView } from "@/components/data-table/use-data-table-view";
import {
  ActionsMenu,
  type InspectorAction,
} from "@/components/inspector-actions/inspector-actions";
import { DeployActionIcon } from "@/components/ui/action-icons";
import { AddAction } from "@/components/ui/add-action";
import { EmptyState } from "@/components/ui/empty-state";
import { Notice } from "@/components/ui/notice";
import {
  PageActions,
  PageHeader,
  PageHeaderHeading,
  PageSectionHeading,
} from "@/components/ui/page-header";
import { ModelsSectionIcon } from "@/components/ui/section-icons";
import { Status } from "@/components/ui/status";
import { localModelSnapshot } from "@/domain/model-projection";
import { useChatOpener } from "@/features/chat/chat-opener";
import { deploymentChatTarget, deploymentConnectTarget } from "@/features/chat/chattable-route";
import { chatAction } from "@/features/chat/use-chat-action";
import { InferenceSection } from "@/features/metrics/inference/inference-section";
import { useInferenceMetrics } from "@/features/metrics/inference/use-inference-metrics";
import { MetricRangeControl } from "@/features/metrics/metric-range-control";
import { deploymentConnectAction } from "@/features/models/deployment-connect-action";
import { useSharedModelsPolling } from "@/features/models/polling/models-polling-context";
import { createModelShare } from "@/features/models/sharing/create-model-share";
import {
  ModelShareDialog,
  type ShareableModel,
} from "@/features/models/sharing/model-share-dialog";
import { shareableModelsOf } from "@/features/models/sharing/shareable-models";
import type { InferenceRouteView } from "@/gen/dotcore/inference/v1/routes_pb";
import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { usePanelNavigation } from "@/panels/panel-navigation";
import {
  activePanel,
  appendPanelLocation,
  canonicalizePanelLocation,
  panelPagePath,
  selectPanelLocation,
} from "@/panels/panel-stack";
import {
  useWatchedMachines,
  useWatchedModelDeployments,
  useWatchedRoutes,
  useWatchedSchedulingRules,
} from "@/resource-watch/resource-watch";

import { DeploymentSidebar } from "./deployment-sidebar";
import {
  modelDeploymentRows,
  modelDeploymentTableDefinition,
  modelDeploymentTableUi,
  modelDeploymentViewCodec,
} from "./model-deployment-table";

/**
 * The models page: the site's inference over the page range, by model deployment, then the
 * running model deployments, each opening its sidebar on the page's range. Each row has a menu of
 * shortcuts to what its sidebar offers: chat, connect and, for a model on the site's own machines,
 * share.
 */
export function ModelsPage() {
  const { metricsClient, modelShareClient } = useClients();
  const [sharing, setSharing] = useState<ShareableModel>();
  const openChat = useChatOpener();
  const routes = useWatchedRoutes()?.value?.routes ?? noRoutes;
  const shareableModels = shareableModelsOf(
    useWatchedModelDeployments()?.value?.deployments ?? [],
    routes,
  );
  const location = useLocation();
  const navigate = useNavigate();
  const panelNavigation = usePanelNavigation();
  const canonical = useMemo(
    () => canonicalizePanelLocation({ pathname: location.pathname, search: location.search }),
    [location.pathname, location.search],
  );
  const urlEntry = activePanel(canonical.search);
  const selectedDeploymentId = urlEntry?.page === "models" ? urlEntry.resourceId : undefined;
  const { error: pollingError, snapshot } = useSharedModelsPolling();
  const loadingFeedbackVisible = useDelayedLoading(!snapshot);
  const metrics = useInferenceMetrics(metricsClient, "deployments");
  const machines = useWatchedMachines()?.value?.machines;
  const schedulingRules = useWatchedSchedulingRules()?.value?.rules;
  const runningModels = snapshot?.runningModels ?? noDeployments;
  const view = useDataTableView(modelDeploymentViewCodec);
  const deploymentRows = modelDeploymentRows(runningModels, {
    machines,
    schedulingRules,
    trafficOf: metrics.rowValues,
  });
  // Rows read the traffic of the latest metrics, so they are built on every render.
  const deploymentTable = buildDataTable(
    modelDeploymentTableDefinition,
    deploymentRows,
    view.state,
  );
  const openerRef = useRef<HTMLElement | null>(null);
  const headingRef = useRef<HTMLHeadingElement>(null);

  useEffect(() => {
    if (canonical.recovered || (urlEntry && !selectedDeploymentId)) {
      void navigate(canonical, { replace: true });
    }
  }, [canonical, navigate, selectedDeploymentId, urlEntry]);

  const shortcuts = (deploymentId: string): InspectorAction[] => {
    const deployment = runningModels.find(
      (candidate) => candidate.modelDeploymentId === deploymentId,
    );
    const model = shareableModels.find((shareable) => shareable.id === deploymentId);
    const chat = chatAction(
      openChat,
      deploymentChatTarget(
        routes,
        deploymentId,
        localModelSnapshot(deployment?.snapshot)?.requestKinds ?? [],
      ),
    );
    const connect = deploymentConnectAction(
      deploymentConnectTarget(routes, deploymentId),
      // The connect screen opens over the deployment's panel, as it does from that panel.
      (routeId) =>
        panelNavigation.navigatePanel(
          appendPanelLocation(
            selectPanelLocation(location, {
              page: "models",
              resourceId: deploymentId,
              screen: "deployment",
            }),
            { page: "routes", resourceId: routeId, screen: "connect" },
          ),
        ),
      false,
    );

    return [
      ...(chat ? [chat] : []),
      ...(connect ? [connect] : []),
      ...(deployment?.snapshot?.source.case === "local"
        ? [
            {
              disabled: !model,
              disabledReason: "Share needs a route to the model.",
              icon: Share2,
              label: "Share",
              onSelect: () => setSharing(model),
            },
          ]
        : []),
    ];
  };

  const select = (modelDeploymentId: string, opener: HTMLElement) => {
    openerRef.current = opener;
    panelNavigation.navigatePanel(
      selectPanelLocation(location, {
        page: "models",
        resourceId: modelDeploymentId,
        screen: "deployment",
      }),
    );
  };

  return (
    <div className="min-w-0">
      <div className="flex w-full flex-col gap-6">
        <PageHeader>
          <PageHeaderHeading icon={ModelsSectionIcon} ref={headingRef} tabIndex={-1}>
            Models
          </PageHeaderHeading>
          <PageActions>
            <MetricRangeControl label="Models range" metrics={metrics} />
            <AddAction icon={DeployActionIcon} label="Deploy" to={panelPagePath("model-catalog")} />
          </PageActions>
        </PageHeader>

        <InferenceSection metrics={metrics} />

        {loadingFeedbackVisible && !pollingError ? <Status>Loading models…</Status> : null}

        {pollingError ? (
          <Notice role="alert" tone="destructive">
            {pollingError}
          </Notice>
        ) : null}

        {snapshot && !loadingFeedbackVisible ? (
          <section aria-labelledby="running-models-heading" className="flex flex-col gap-4">
            <div>
              <PageSectionHeading id="running-models-heading">Running</PageSectionHeading>
            </div>
            {snapshot.runningModels.length > 0 ? (
              <div className="flex min-w-0 flex-col gap-2">
                <DataTableToolbar
                  facets={deploymentTable.facets}
                  onViewChange={view.set}
                  ui={modelDeploymentTableUi}
                  view={view.state}
                />
                <DataTable
                  onOpenRow={({ row }, opener) => select(row.deploymentId, opener)}
                  onViewChange={view.set}
                  rowActions={({ row }) => (
                    <ActionsMenu
                      actions={shortcuts(row.deploymentId)}
                      label={`Actions for ${row.accessibleName}`}
                      row
                    />
                  )}
                  selection={selectedDeploymentId ? { rowId: selectedDeploymentId } : undefined}
                  table={deploymentTable}
                  ui={modelDeploymentTableUi}
                  view={view.state}
                />
              </div>
            ) : (
              <EmptyState
                action={
                  <AddAction
                    icon={DeployActionIcon}
                    label="Deploy"
                    to={panelPagePath("model-catalog")}
                  />
                }
                description="Deploy a model from the catalog to start serving it on one of your machines."
                icon={ModelsSectionIcon}
                title="No models running"
              />
            )}
          </section>
        ) : null}

        <DeploymentSidebar
          entry={urlEntry}
          fallbackFocusRef={headingRef}
          initialRange={metrics.range?.label}
          openerRef={openerRef}
        />
      </div>
      {sharing ? (
        <ModelShareDialog
          models={[sharing]}
          onCreate={(routeId, sharedWith) =>
            createModelShare(modelShareClient, routeId, sharedWith)
          }
          onOpenChange={(open) => {
            if (!open) setSharing(undefined);
          }}
          open
        />
      ) : null}
    </div>
  );
}

const noDeployments: readonly ModelDeployment[] = [];
const noRoutes: readonly InferenceRouteView[] = [];
