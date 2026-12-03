import { useEffect, useMemo, useRef } from "react";
import { useLocation, useNavigate } from "react-router-dom";

import { useClients } from "@/api/clients";
import { DataTable } from "@/components/data-table/data-table";
import { buildDataTable } from "@/components/data-table/data-table-model";
import { DataTableToolbar } from "@/components/data-table/data-table-toolbar";
import { useDataTableView } from "@/components/data-table/use-data-table-view";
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
import { InferenceSection } from "@/features/metrics/inference/inference-section";
import { useInferenceMetrics } from "@/features/metrics/inference/use-inference-metrics";
import { MetricRangeControl } from "@/features/metrics/metric-range-control";
import { useSharedModelsPolling } from "@/features/models/polling/models-polling-context";
import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { usePanelNavigation } from "@/panels/panel-navigation";
import {
  activePanel,
  canonicalizePanelLocation,
  panelPagePath,
  selectPanelLocation,
} from "@/panels/panel-stack";
import { useWatchedMachines, useWatchedSchedulingRules } from "@/resource-watch/resource-watch";

import { DeploymentSidebar } from "./deployment-sidebar";
import {
  modelDeploymentRows,
  modelDeploymentTableDefinition,
  modelDeploymentTableUi,
  modelDeploymentViewCodec,
} from "./model-deployment-table";

/**
 * The models page: the site's inference over the page range, by model deployment, then the
 * running model deployments, each opening its sidebar on the page's range.
 */
export function ModelsPage() {
  const { metricsClient } = useClients();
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
    </div>
  );
}

const noDeployments: readonly ModelDeployment[] = [];
