import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useLocation, useNavigate } from "react-router-dom";

import { useClients } from "@/api/clients";
import { DataTable } from "@/components/data-table/data-table";
import { buildDataTable } from "@/components/data-table/data-table-model";
import { DataTableToolbar } from "@/components/data-table/data-table-toolbar";
import { useDataTableView } from "@/components/data-table/use-data-table-view";
import type { InspectorActionError } from "@/components/inspector-actions/inspector-actions";
import { DeployActionIcon } from "@/components/ui/action-icons";
import { AddAction } from "@/components/ui/add-action";
import { EmptyState } from "@/components/ui/empty-state";
import { FieldMessageTag } from "@/components/ui/field-message";
import { InspectorPlaceholder } from "@/components/ui/inspector-placeholder";
import { Notice } from "@/components/ui/notice";
import {
  PageActions,
  PageHeader,
  PageHeaderHeading,
  PageSectionHeading,
} from "@/components/ui/page-header";
import { AppsSectionIcon } from "@/components/ui/section-icons";
import { Status } from "@/components/ui/status";
import { applicationDeploymentPresentationName } from "@/domain/application-deployment-name";
import { placementMachine } from "@/domain/placement";
import { DeploymentApplicationInspector } from "@/features/applications/application-inspector";
import { applicationInspectorPanelId } from "@/features/applications/application-inspector-panel";
import { DeploymentLogViewer } from "@/features/deployment-logs/deployment-log-viewer";
import { DeploymentEditor } from "@/features/deployments/deployment-editor";
import {
  type ApplicationDeployment,
  ApplicationDeploymentDesiredState,
} from "@/gen/dotcore/application/v1/deployment_pb";
import type { Application } from "@/gen/dotcore/catalog/v1/application_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { usePanelNavigation } from "@/panels/panel-navigation";
import { usePanelPendingNavigation } from "@/panels/panel-navigation-pending";
import {
  activePanel,
  appendPanel,
  appendPanelHref,
  canonicalizePanelLocation,
  type PanelEntry,
  type PanelLocation,
  panelPagePath,
  selectPanel,
} from "@/panels/panel-stack";
import { panelTitle } from "@/panels/panel-titles";
import { usePublishPanelTitles } from "@/panels/panel-titles-context";

import { projectApplicationDeploymentRows } from "./application-deployment-row";
import {
  applicationDeploymentTableDefinition,
  applicationDeploymentTableUi,
  applicationDeploymentViewCodec,
} from "./application-deployment-table";
import { useSharedApplicationsPolling } from "./applications-polling-context";
import {
  type ApplicationInspectorSelection,
  isSameSelection,
  useApplicationDeploymentMutations,
} from "./use-application-deployment-mutations";
import { useApplicationResources } from "./use-application-resources";

export function ApplicationsPage() {
  const { applicationClient: client, metricsClient } = useClients();
  const location = useLocation();
  const navigate = useNavigate();
  const panelNavigation = usePanelNavigation();
  const [selection, setSelection] = useState<ApplicationInspectorSelection>();
  const view = useDataTableView(applicationDeploymentViewCodec);
  const canonical = useMemo(
    () => canonicalizePanelLocation({ pathname: location.pathname, search: location.search }),
    [location.pathname, location.search],
  );
  const urlEntry = activePanel(canonical.search);
  const urlSelection = applicationSelectionFromEntry(urlEntry);
  const viewingLogs = urlEntry?.page === "apps" && urlEntry.screen === "logs";
  const editingDeployment = urlEntry?.page === "apps" && urlEntry.screen === "edit";
  const openerRef = useRef<HTMLElement | null>(null);
  const logOpenerRef = useRef<HTMLButtonElement>(null);
  const headingRef = useRef<HTMLHeadingElement>(null);
  const selectionRef = useRef<ApplicationInspectorSelection | undefined>(undefined);
  const pendingSelectionRef = useRef<ApplicationInspectorSelection | undefined>(undefined);
  const shouldRestoreHeadingFocus = useRef(false);
  const { applyDeploymentMetadataOverlay, applyDeploymentOverlay, snapshot, statuses } =
    useSharedApplicationsPolling();
  const { clearErrors, mutationError, pause, pending, remove, resume, updateMetadata } =
    useApplicationDeploymentMutations({
      applyDeploymentMetadataOverlay,
      applyDeploymentOverlay,
      client,
      selectionRef,
    });
  const closeSelection = useCallback(() => {
    pendingSelectionRef.current = undefined;
    selectionRef.current = undefined;
    clearErrors();
    setSelection(undefined);
    panelNavigation.close();
  }, [clearErrors, panelNavigation]);
  const requestCloseSelection = useCallback(() => {
    panelNavigation.close();
  }, [panelNavigation]);
  useEffect(() => {
    if (canonical.recovered || (urlEntry && !urlSelection)) {
      // The shown view wins over the one the location was read with; another page takes none.
      void navigate(
        canonical.pathname === location.pathname
          ? {
              ...canonical,
              search: applicationDeploymentViewCodec.apply(canonical.search, view.state),
            }
          : canonical,
        { replace: true },
      );
      return;
    }

    if (pendingSelectionRef.current) {
      if (isSameSelection(pendingSelectionRef.current, urlSelection)) {
        pendingSelectionRef.current = undefined;
      } else {
        return;
      }
    }

    if (!isSameSelection(selectionRef.current, urlSelection)) {
      selectionRef.current = urlSelection;
      clearErrors();
      setSelection(urlSelection);
    }
  }, [canonical, clearErrors, location.pathname, navigate, urlEntry, urlSelection, view.state]);

  const deployments = snapshot?.deployments ?? noDeployments;
  const resources = useApplicationResources(metricsClient, deployments.length > 0);
  const deploymentRows = useMemo(
    () =>
      snapshot
        ? projectApplicationDeploymentRows(snapshot.deployments, {
            machines: snapshot.machines,
            resources,
          })
        : [],
    [resources, snapshot],
  );
  const deploymentTable = useMemo(
    () => buildDataTable(applicationDeploymentTableDefinition, deploymentRows, view.state),
    [deploymentRows, view.state],
  );
  const loadingFeedbackVisible = useDelayedLoading(!snapshot);
  const initialLoadFailed = Boolean(
    statuses.catalog.error || statuses.deployments.error || statuses.executionTargets.error,
  );
  // A failed name save started from Edit, so it shows there.
  const selectionError: InspectorActionError | undefined =
    mutationError && isSameSelection(mutationError.selection, selection)
      ? {
          action: mutationError.action === "Update metadata" ? "Edit" : mutationError.action,
          message: mutationError.message,
        }
      : undefined;

  const selectedDeployment = selection
    ? snapshot?.deployments.find(
        (deployment) => deployment.applicationDeploymentId === selection.applicationDeploymentId,
      )
    : undefined;
  usePublishPanelTitles([
    ...(snapshot?.deployments ?? []).map((deployment) =>
      panelTitle(
        "apps",
        "deployment",
        deployment.applicationDeploymentId,
        applicationDeploymentPresentationName(deployment),
      ),
    ),
    ...(snapshot?.catalogApplications ?? []).map((application) =>
      panelTitle("app-catalog", "catalog", application.applicationId, application.displayName),
    ),
    ...(snapshot?.machines ?? []).map((machine) =>
      panelTitle(
        "machines",
        "machine",
        machine.machineId,
        machine.displayName || machine.machineId,
      ),
    ),
  ]);
  const selectedNavigationPending = selection
    ? pending.isPending(selection.applicationDeploymentId)
    : false;
  usePanelPendingNavigation(
    selectedNavigationPending,
    "An inspector operation is pending. Inspector navigation is unavailable.",
  );
  const selectedPlacementMachine = placementMachine(
    snapshot?.machines,
    selectedDeployment?.placement?.siteNodeId,
  );
  const executionTargets = statuses.executionTargets.hasData
    ? snapshot?.executionTargets
    : undefined;

  useEffect(() => {
    // Only loaded deployments can show the deployment is gone; a failed first read keeps the panel.
    if (!selection || !snapshot || !statuses.deployments.hasData) {
      return;
    }

    const deployment = snapshot.deployments.find(
      (candidate) => candidate.applicationDeploymentId === selection.applicationDeploymentId,
    );
    if (!deployment) {
      queueMicrotask(() => {
        if (isSameSelection(selectionRef.current, selection)) {
          openerRef.current = headingRef.current;
          shouldRestoreHeadingFocus.current = true;
          closeSelection();
        }
      });
    }
  }, [closeSelection, selection, snapshot, statuses.deployments.hasData]);

  useEffect(() => {
    if (!selection && shouldRestoreHeadingFocus.current) {
      headingRef.current?.focus();
      shouldRestoreHeadingFocus.current = false;
    }
  }, [selection]);

  const select = (nextSelection: ApplicationInspectorSelection, opener: HTMLElement) => {
    openerRef.current = opener;
    pendingSelectionRef.current = nextSelection;
    selectionRef.current = nextSelection;
    clearErrors();
    setSelection(nextSelection);
    panelNavigation.navigatePanel({
      pathname: "/apps",
      search: selectPanel(location.search, applicationSelectionEntry(nextSelection)),
    });
  };

  const onInspectorOpenChange = (open: boolean) => {
    if (!open) {
      requestCloseSelection();
    }
  };

  return (
    <div className="min-w-0">
      <div className="flex w-full flex-col gap-6">
        <PageHeader>
          <PageHeaderHeading icon={AppsSectionIcon} ref={headingRef} tabIndex={-1}>
            Apps
          </PageHeaderHeading>
          <PageActions>
            <AddAction icon={DeployActionIcon} label="Deploy" to={panelPagePath("app-catalog")} />
          </PageActions>
        </PageHeader>
        {loadingFeedbackVisible && !initialLoadFailed ? <Status>Loading apps…</Status> : null}

        {snapshot && (!loadingFeedbackVisible || initialLoadFailed) ? (
          <>
            <section
              aria-labelledby="installed-applications-heading"
              className="flex flex-col gap-4"
            >
              <div className="@container/field flex min-w-0 items-center gap-2">
                <PageSectionHeading id="installed-applications-heading">
                  Installed
                </PageSectionHeading>
                {/* The last deployments stay while a refresh fails; the tag is in the heading's row. */}
                {statuses.deployments.error && statuses.deployments.hasData ? (
                  <FieldMessageTag
                    message={{
                      tag: "Out of date",
                      text: statuses.deployments.error,
                      tone: "warning",
                    }}
                  />
                ) : null}
              </div>
              {statuses.deployments.error && !statuses.deployments.hasData ? (
                <Notice aria-label="Installed status" role="alert" tone="destructive">
                  {statuses.deployments.error}
                </Notice>
              ) : snapshot.deployments.length ? (
                <div className="flex min-w-0 flex-col gap-2">
                  <DataTableToolbar
                    facets={deploymentTable.facets}
                    onViewChange={view.set}
                    ui={applicationDeploymentTableUi}
                    view={view.state}
                  />
                  <DataTable
                    onOpenRow={({ row }, opener) =>
                      select({ applicationDeploymentId: row.deploymentId }, opener)
                    }
                    onViewChange={view.set}
                    selection={selection ? { rowId: selection.applicationDeploymentId } : undefined}
                    table={deploymentTable}
                    ui={applicationDeploymentTableUi}
                    view={view.state}
                  />
                </div>
              ) : (
                <EmptyState
                  action={
                    <AddAction
                      icon={DeployActionIcon}
                      label="Deploy"
                      to={panelPagePath("app-catalog")}
                    />
                  }
                  description="Deploy an application from the catalog to run it on your site."
                  icon={AppsSectionIcon}
                  title="No applications deployed"
                />
              )}
            </section>
          </>
        ) : null}

        {urlEntry && urlSelection && !selectedDeployment ? (
          <InspectorPlaceholder
            entry={urlEntry}
            error={statuses.deployments.hasData ? undefined : statuses.deployments.error}
            fallbackTitle="Application deployment"
            id={applicationInspectorPanelId}
            onBack={() => panelNavigation.back()}
            onOpenChange={onInspectorOpenChange}
            openerRef={openerRef}
          />
        ) : null}

        {selection && selectedDeployment && !editingDeployment ? (
          <DeploymentApplicationInspector
            executionTargets={executionTargets}
            onBack={() => panelNavigation.back()}
            applicationHref={catalogApplicationHref(
              selectedDeployment,
              snapshot?.catalogApplications,
              location,
            )}
            deployment={selectedDeployment}
            error={selectionError}
            floatingLayer={
              viewingLogs && client.logs ? (
                <DeploymentLogViewer
                  colorKey={selectedDeployment.applicationDeploymentId}
                  deploymentId={selectedDeployment.applicationDeploymentId}
                  name={applicationDeploymentPresentationName(selectedDeployment)}
                  onOpenChange={(open) => {
                    if (!open) panelNavigation.back();
                  }}
                  open
                  openerRef={logOpenerRef}
                  operations={client.logs}
                />
              ) : null
            }
            inferenceRouteHref={
              selectedDeployment.selectedInferenceRoute
                ? appendPanelHref(location, {
                    page: "routes",
                    resourceId: selectedDeployment.selectedInferenceRoute.inferenceRouteId,
                    screen: "route",
                  })
                : undefined
            }
            logOpenerRef={logOpenerRef}
            logs={client.logs}
            onOpenLogs={() =>
              panelNavigation.navigatePanel({
                pathname: "/apps",
                search: selectPanel(location.search, {
                  page: "apps",
                  resourceId: selectedDeployment.applicationDeploymentId,
                  screen: "logs",
                }),
              })
            }
            onPause={() => void pause(selectedDeployment)}
            onEdit={() =>
              panelNavigation.navigatePanel({
                pathname: "/apps",
                search: appendPanel(location.search, {
                  page: "apps",
                  resourceId: selectedDeployment.applicationDeploymentId,
                  screen: "edit",
                }),
              })
            }
            onOpenChange={onInspectorOpenChange}
            onRemove={() => void remove(selectedDeployment)}
            secrets={{
              readValue: async (parameterId) => {
                const { value } = await client.application.revealApplicationDeploymentSecret({
                  applicationDeploymentId: selectedDeployment.applicationDeploymentId,
                  parameterId,
                });
                return value;
              },
              setIds: new Set(selectedDeployment.setSecretParameterIds),
            }}
            onResume={() => void resume(selectedDeployment)}
            open={Boolean(urlSelection)}
            openerRef={openerRef}
            pending={pending.isPending(selectedDeployment.applicationDeploymentId)}
            placementMachine={selectedPlacementMachine}
            placementMachineHref={
              selectedPlacementMachine
                ? appendPanelHref(location, {
                    page: "machines",
                    resourceId: selectedPlacementMachine.machineId,
                    screen: "machine",
                  })
                : undefined
            }
            pendingAction={pending.pendingAction(selectedDeployment.applicationDeploymentId, [
              "pause",
              "resume",
              "remove",
            ])}
            suspendDismissal={viewingLogs}
          />
        ) : null}
        {selection && selectedDeployment && editingDeployment ? (
          <DeploymentEditor
            colorKey={selectedDeployment.applicationDeploymentId}
            deploymentId={selectedDeployment.applicationDeploymentId}
            metadata={{ displayName: applicationDeploymentPresentationName(selectedDeployment) }}
            name={applicationDeploymentPresentationName(selectedDeployment)}
            onClose={requestCloseSelection}
            onSaveMetadata={(update) => updateMetadata(selectedDeployment, update)}
            open
            openerRef={openerRef}
            terminal={
              selectedDeployment.desiredState === ApplicationDeploymentDesiredState.TEARDOWN
            }
          />
        ) : null}
      </div>
    </div>
  );
}

const noDeployments: readonly ApplicationDeployment[] = [];

function applicationSelectionFromEntry(
  entry: PanelEntry | undefined,
): ApplicationInspectorSelection | undefined {
  if (!entry || entry.page !== "apps" || !entry.resourceId) return undefined;
  return { applicationDeploymentId: entry.resourceId };
}

function applicationSelectionEntry(selection: ApplicationInspectorSelection): PanelEntry {
  return { page: "apps", resourceId: selection.applicationDeploymentId, screen: "deployment" };
}

/**
 * Destination of a deployment's catalog application mention, pushed above the deployment panel on
 * the Catalog page. There is none once the Catalog no longer lists the application.
 */
function catalogApplicationHref(
  deployment: ApplicationDeployment,
  catalogApplications: readonly Application[] | undefined,
  location: PanelLocation,
): string | undefined {
  const applicationId = deployment.snapshot?.applicationId;
  const listed = catalogApplications?.some(
    (application) => application.applicationId === applicationId,
  );
  if (!applicationId || !listed) return undefined;

  return appendPanelHref(location, {
    page: "app-catalog",
    resourceId: applicationId,
    screen: "catalog",
  });
}
