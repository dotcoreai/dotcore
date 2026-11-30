import { useEffect, useMemo, useRef } from "react";
import { useLocation, useNavigate } from "react-router-dom";

import { useClients } from "@/api/clients";
import { DataTable } from "@/components/data-table/data-table";
import { buildDataTable } from "@/components/data-table/data-table-model";
import { DataTableToolbar } from "@/components/data-table/data-table-toolbar";
import { useDataTableView } from "@/components/data-table/use-data-table-view";
import { AddAction } from "@/components/ui/add-action";
import { EmptyState } from "@/components/ui/empty-state";
import { FieldMessageTag } from "@/components/ui/field-message";
import { Notice } from "@/components/ui/notice";
import {
  PageActions,
  PageHeader,
  PageHeaderHeading,
  PageSectionHeading,
} from "@/components/ui/page-header";
import { RoutesSectionIcon } from "@/components/ui/section-icons";
import { Status } from "@/components/ui/status";
import { InferenceSection } from "@/features/metrics/inference/inference-section";
import { useInferenceMetrics } from "@/features/metrics/inference/use-inference-metrics";
import { MetricRangeControl } from "@/features/metrics/metric-range-control";
import { fieldError } from "@/lib/field-message";
import { canonicalizePanelLocation } from "@/panels/panel-stack";

import { routeRows, routeTableDefinition, routeTableUi, routeViewCodec } from "./route-table";
import { useRouteSidebarHost } from "./use-route-sidebar-host";

/**
 * The routes page: the site's inference over the page range, by route, then the routes as a table
 * with their traffic over the same range, each row opening its sidebar on the page's range.
 */
export function RoutesPage() {
  const { metricsClient } = useClients();
  const location = useLocation();
  const navigate = useNavigate();
  const headingRef = useRef<HTMLHeadingElement>(null);
  const openerRef = useRef<HTMLElement>(null);
  const metrics = useInferenceMetrics(metricsClient, "routes");
  const host = useRouteSidebarHost({
    initialRange: metrics.range?.label,
    openerRef,
    returnFocusRef: headingRef,
  });
  const view = useDataTableView(routeViewCodec);
  const table = buildDataTable(
    routeTableDefinition,
    routeRows(host.routes ?? [], host.deploymentMentions, metrics.rowValues),
    view.state,
  );
  const canonical = useMemo(
    () => canonicalizePanelLocation({ pathname: location.pathname, search: location.search }),
    [location.pathname, location.search],
  );

  useEffect(() => {
    if (!canonical.recovered) return;
    void navigate(canonical, { replace: true });
  }, [canonical, navigate]);

  return (
    <div className="min-w-0">
      <div className="flex w-full flex-col gap-6">
        <PageHeader>
          <PageHeaderHeading icon={RoutesSectionIcon} ref={headingRef} tabIndex={-1}>
            Routes
          </PageHeaderHeading>
          <PageActions>
            <MetricRangeControl label="Routes range" metrics={metrics} />
            <AddAction label="Create route" onClick={host.openCreate} />
          </PageActions>
        </PageHeader>
        <InferenceSection metrics={metrics} />
        <section aria-labelledby="inference-routes-heading" className="flex flex-col gap-4">
          <div className="@container/field flex min-w-0 items-center justify-between gap-2">
            <PageSectionHeading id="inference-routes-heading">Routes</PageSectionHeading>
            {/* The route an action failed on may be gone with its controls, so the section keeps the sentence. */}
            {host.error ? (
              <FieldMessageTag message={fieldError("Not applied", host.error)} />
            ) : null}
          </div>
          {host.loadError ? (
            <Notice role="alert" tone="destructive">
              {host.loadError}
            </Notice>
          ) : host.loadingVisible ? (
            <Status>Loading routes…</Status>
          ) : !host.routes ? null : host.routes.length ? (
            <div className="flex min-w-0 flex-col gap-2">
              <DataTableToolbar
                facets={table.facets}
                onViewChange={view.set}
                ui={routeTableUi}
                view={view.state}
              />
              <DataTable
                onOpenRow={({ row }, opener) => {
                  const selected = host.routes?.find(
                    (candidate) => candidate.route?.inferenceRouteId === row.routeId,
                  );
                  if (selected) host.select(selected, opener);
                }}
                onViewChange={view.set}
                selection={host.selectedRouteId ? { rowId: host.selectedRouteId } : undefined}
                table={table}
                ui={routeTableUi}
                view={view.state}
              />
            </div>
          ) : (
            <EmptyState
              action={<AddAction label="Create route" onClick={host.openCreate} />}
              description="Create a route to give one or more model deployments a single name that clients can call."
              icon={RoutesSectionIcon}
              title="No routes yet"
            />
          )}
        </section>
        {host.sidebar}
      </div>
    </div>
  );
}
