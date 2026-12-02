import { useEffect, useMemo, useRef } from "react";
import { useLocation, useNavigate } from "react-router-dom";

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
import { SchedulingSectionIcon } from "@/components/ui/section-icons";
import { Status } from "@/components/ui/status";
import { canonicalizePanelLocation } from "@/panels/panel-stack";

import { ruleRows, ruleTableDefinition, ruleTableUi, ruleViewCodec } from "./rule-table";
import { useRuleSidebarHost } from "./use-rule-sidebar-host";

/**
 * The Scheduling page: the site's scheduling rules as a table, each row opening the rule's sidebar,
 * where rules are created, edited and deleted.
 */
export function SchedulingPage() {
  const location = useLocation();
  const navigate = useNavigate();
  const headingRef = useRef<HTMLHeadingElement>(null);
  const openerRef = useRef<HTMLElement>(null);
  const host = useRuleSidebarHost({ openerRef, returnFocusRef: headingRef });
  const view = useDataTableView(ruleViewCodec);
  const table = buildDataTable(
    ruleTableDefinition,
    ruleRows(host.rules ?? [], host.deploymentName),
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
          <PageHeaderHeading icon={SchedulingSectionIcon} ref={headingRef} tabIndex={-1}>
            Scheduling
          </PageHeaderHeading>
          <PageActions>
            <AddAction label="New rule" onClick={host.openCreate} />
          </PageActions>
        </PageHeader>
        <section aria-labelledby="scheduling-rules-heading" className="flex flex-col gap-4">
          <PageSectionHeading id="scheduling-rules-heading">Rules</PageSectionHeading>
          {host.loadError ? (
            <Notice role="alert" tone="destructive">
              {host.loadError}
            </Notice>
          ) : host.loadingVisible ? (
            <Status>Loading rules…</Status>
          ) : !host.rules ? null : host.rules.length ? (
            <div className="flex min-w-0 flex-col gap-2">
              <DataTableToolbar
                facets={table.facets}
                onViewChange={view.set}
                ui={ruleTableUi}
                view={view.state}
              />
              <DataTable
                onOpenRow={({ row }, opener) => {
                  const selected = host.rules?.find(
                    (candidate) => candidate.rule?.schedulingRuleId === row.ruleId,
                  );
                  if (selected) host.select(selected, opener);
                }}
                onViewChange={view.set}
                selection={host.selectedRuleId ? { rowId: host.selectedRuleId } : undefined}
                table={table}
                ui={ruleTableUi}
                view={view.state}
              />
            </div>
          ) : (
            <EmptyState
              action={<AddAction label="New rule" onClick={host.openCreate} />}
              description="Pause models when they're idle and wake them when a request arrives."
              icon={SchedulingSectionIcon}
              title="No rules yet"
            />
          )}
        </section>
        {host.sidebar}
      </div>
    </div>
  );
}
