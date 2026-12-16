import { Share2 } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { useLocation, useNavigate } from "react-router-dom";

import { useClients } from "@/api/clients";
import { DataTable } from "@/components/data-table/data-table";
import { buildDataTable } from "@/components/data-table/data-table-model";
import { DataTableToolbar } from "@/components/data-table/data-table-toolbar";
import { useDataTableView } from "@/components/data-table/use-data-table-view";
import { AddAction } from "@/components/ui/add-action";
import { EmptyState } from "@/components/ui/empty-state";
import { Notice } from "@/components/ui/notice";
import {
  PageActions,
  PageHeader,
  PageHeaderHeading,
  PageSectionHeading,
} from "@/components/ui/page-header";
import { ModelsSectionIcon, SharesSectionIcon } from "@/components/ui/section-icons";
import { Status } from "@/components/ui/status";
import { modelDeploymentPresentationName } from "@/domain/model-projection";
import type { InferenceRouteView } from "@/gen/dotcore/inference/v1/routes_pb";
import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";
import { canonicalizePanelLocation } from "@/panels/panel-stack";
import { useWatchedModelDeployments, useWatchedRoutes } from "@/resource-watch/resource-watch";

import { createModelShare } from "./create-model-share";
import { ModelShareDialog, type ShareableModel } from "./model-share-dialog";
import { shareRows, shareTableDefinition, shareTableUi, shareViewCodec } from "./share-table";
import { useShareSidebarHost } from "./use-share-sidebar-host";

/**
 * The Shares page: the site's model shares as a table, each row opening the share's sidebar, where
 * it is revoked. Share a model opens the share dialog with a pick of the models a route reaches.
 */
export function SharesPage() {
  const { modelShareClient } = useClients();
  const location = useLocation();
  const navigate = useNavigate();
  const openerRef = useRef<HTMLElement>(null);
  const host = useShareSidebarHost({ openerRef });
  const view = useDataTableView(shareViewCodec);
  const table = buildDataTable(
    shareTableDefinition,
    shareRows(host.shares ?? [], host.routeNames),
    view.state,
  );
  const [sharing, setSharing] = useState(false);
  const deployments = useWatchedModelDeployments()?.value?.deployments;
  const routes = useWatchedRoutes()?.value?.routes;
  const shareableModels = shareableModelsOf(deployments ?? [], routes ?? []);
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
          <PageHeaderHeading icon={SharesSectionIcon} tabIndex={-1}>
            Shares
          </PageHeaderHeading>
          {shareableModels.length ? (
            <PageActions>
              <AddAction icon={Share2} label="Share a model" onClick={() => setSharing(true)} />
            </PageActions>
          ) : null}
        </PageHeader>
        <section aria-labelledby="shares-heading" className="flex flex-col gap-4">
          <PageSectionHeading id="shares-heading">Model shares</PageSectionHeading>
          {host.loadError ? (
            <Notice role="alert" tone="destructive">
              {host.loadError}
            </Notice>
          ) : host.loadingVisible ? (
            <Status>Loading shares…</Status>
          ) : !host.shares ? null : host.shares.length ? (
            <div className="flex min-w-0 flex-col gap-2">
              <DataTableToolbar
                facets={table.facets}
                onViewChange={view.set}
                ui={shareTableUi}
                view={view.state}
              />
              <DataTable
                onOpenRow={({ row }, opener) => host.select(row.shareId, opener)}
                onViewChange={view.set}
                selection={host.selectedShareId ? { rowId: host.selectedShareId } : undefined}
                table={table}
                ui={shareTableUi}
                view={view.state}
              />
            </div>
          ) : (
            <EmptyState
              action={<AddAction icon={ModelsSectionIcon} label="Go to models" to="/models" />}
              description="Open a model on the Models page and choose Share to let a friend's site use it."
              icon={SharesSectionIcon}
              title="No shares yet"
            />
          )}
        </section>
        {host.sidebar}
      </div>
      {sharing ? (
        <ModelShareDialog
          models={shareableModels}
          onCreate={(routeId, sharedWith) =>
            createModelShare(modelShareClient, routeId, sharedWith)
          }
          onOpenChange={(open) => {
            if (!open) setSharing(false);
          }}
          open
        />
      ) : null}
    </div>
  );
}

/** The local model deployments a route reaches, each with those routes, as the dialog offers them. */
function shareableModelsOf(
  deployments: readonly ModelDeployment[],
  routes: readonly InferenceRouteView[],
): ShareableModel[] {
  return deployments.flatMap((deployment) => {
    if (deployment.snapshot?.source.case !== "local") return [];

    const reaching = routes.flatMap((view) =>
      view.route?.fallbackGroups.some((group) =>
        group.modelDeploymentIds.includes(deployment.modelDeploymentId),
      )
        ? [{ inferenceRouteId: view.route.inferenceRouteId, name: view.route.name }]
        : [],
    );
    return reaching.length
      ? [
          {
            id: deployment.modelDeploymentId,
            name: modelDeploymentPresentationName(deployment),
            routes: reaching,
          },
        ]
      : [];
  });
}
