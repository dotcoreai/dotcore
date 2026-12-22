import type { LucideIcon } from "lucide-react";
import { Minimize2 } from "lucide-react";
import { type ReactNode, useId, useState } from "react";
import { useLocation, useNavigate, useSearchParams } from "react-router-dom";

import { useClients } from "@/api/clients";
import { MetricCardGrid } from "@/components/metrics/metric-card/metric-card";
import { Button } from "@/components/ui/button";
import { Notice } from "@/components/ui/notice";
import { PageActions, PageHeader, PageHeaderHeading } from "@/components/ui/page-header";
import { ResourceMarker } from "@/components/ui/resource-marker";
import type { RecentInferenceRequest } from "@/gen/dotcore/metrics/v1/inference_request_pb";

import { CardChartDetail, ReadingCard, ReadingsStoppedTag } from "../card-panel";
import { MetricRangeControl } from "../metric-range-control";
import { requestCardIds } from "../request-card-specs";
import { type MetricCardChart, type MetricCardSpec, useMetricCards } from "../use-metric-cards";
import {
  isFinished,
  openedFromInspector,
  type RecentRequestsScope,
  requestStatsRangeParameter,
  scopeInspectorPath,
} from "./recent-requests";
import { type FinishedInterval, RecentRequestsTable } from "./recent-requests-table";
import { useRecentRequests, useServerNow } from "./use-recent-requests";

/** The name and identity marker of the route or deployment a request stats page shows. */
export interface RequestStatsSubject {
  colorKey: string;
  name: string;
}

/**
 * A route's or a deployment's request stats page: its request cards and the selected card's chart
 * on top, then its requests or attempts in one live table. Charts and table read apart, so either
 * keeps working when the other can't be read. Selecting a chart interval lists only the rows that
 * finished in it. "Show as panel" returns to the inspector the page was opened from, or opens it on
 * the scope's list page. Mount it per scope, so the range, chart and interval start afresh.
 */
export function RequestStatsPage({
  counterpart,
  icon,
  scope,
  specs,
  subject,
}: {
  /** The other side of a row, named; absent before a route row's first dispatch. */
  counterpart: (row: RecentInferenceRequest) => ReactNode | undefined;
  icon: LucideIcon;
  scope: RecentRequestsScope;
  specs: readonly MetricCardSpec[];
  /** The scope's name; absent while unknown, `missing` once it is known not to exist. */
  subject: RequestStatsSubject | "missing" | undefined;
}) {
  if (subject === "missing") {
    return (
      <div className="flex min-w-0 flex-col gap-6">
        <RequestStatsHeader icon={icon} scope={scope} subject={undefined} />
        <Notice tone="destructive">
          This {scope.kind === "route" ? "route" : "model deployment"} no longer exists.
        </Notice>
      </div>
    );
  }

  return (
    <RequestStatsBody
      counterpart={counterpart}
      icon={icon}
      scope={scope}
      specs={specs}
      subject={subject}
    />
  );
}

/**
 * A row's route or deployment by name with its identity marker, or `Removed` once the console's
 * list no longer has it. Nothing shows while the list is first read.
 */
export function RequestCounterpart({
  colorKey,
  name,
  known,
}: {
  colorKey: string;
  /** Whether the list the name comes from has been read. */
  known: boolean;
  name: string | undefined;
}) {
  if (name === undefined) {
    return known ? <span className="text-muted-foreground">Removed</span> : null;
  }

  return (
    <>
      <ResourceMarker colorKey={colorKey} />
      {name}
    </>
  );
}

/** The page of a scope that exists: its header with the range, the charts and the table. */
function RequestStatsBody({
  counterpart,
  icon,
  scope,
  specs,
  subject,
}: {
  counterpart: (row: RecentInferenceRequest) => ReactNode | undefined;
  icon: LucideIcon;
  scope: RecentRequestsScope;
  specs: readonly MetricCardSpec[];
  subject: RequestStatsSubject | undefined;
}) {
  const { metricsClient } = useClients();
  const [searchParams, setSearchParams] = useSearchParams();
  const location = useLocation();
  const locationState: unknown = location.state;
  const metrics = useMetricCards(metricsClient, specs, {
    initialRange: searchParams.get(requestStatsRangeParameter) ?? undefined,
    initialSelected: requestCardIds.ttft,
  });
  const read = useRecentRequests(metricsClient, scope);
  const rows = read.requests?.rows;
  const serverNowMs = useServerNow(
    read.requests?.clockOffsetMs ?? 0,
    read.connection === "live" && Boolean(rows?.some((row) => !isFinished(row))),
  );
  const [selected, setSelected] = useState<FinishedInterval>();
  const chart = metrics.chart;
  const selectedStep = chart && selected ? stepOf(chart, selected) : undefined;
  // An interval the chart no longer shows, at another range or past its window, filters nothing.
  const interval = selectedStep === undefined ? undefined : selected;
  const trendsId = useId();

  const setRange = (label: string) => {
    setSelected(undefined);
    metrics.setRange(label);
    setSearchParams(
      (params) => {
        const next = new URLSearchParams(params);
        next.set(requestStatsRangeParameter, label);
        return next;
      },
      { replace: true, state: locationState },
    );
  };
  const selectStep = (step: number | undefined) => {
    if (!chart || step === undefined) {
      setSelected(undefined);
      return;
    }

    const startMs = chart.startMs + step * chart.stepMs;
    setSelected({ endMs: startMs + chart.stepMs, startMs });
  };

  return (
    <div className="flex min-w-0 flex-col gap-6">
      <RequestStatsHeader icon={icon} scope={scope} subject={subject}>
        {metrics.failed ? <ReadingsStoppedTag subject="Request" /> : null}
        <MetricRangeControl
          label="Request stats range"
          metrics={{ range: metrics.range, ranges: metrics.ranges, setRange }}
        />
      </RequestStatsHeader>
      <section aria-labelledby={trendsId} className="flex flex-col gap-3">
        <h2 className="sr-only" id={trendsId}>
          Trends
        </h2>
        {metrics.unavailable ? (
          <Notice tone="destructive">Request metrics could not be read.</Notice>
        ) : (
          <>
            <MetricCardGrid
              className={
                specs.length > 6
                  ? "sm:grid-cols-4 2xl:grid-cols-7"
                  : "sm:grid-cols-3 xl:grid-cols-6"
              }
              columns={2}
              onSelectedChange={metrics.setSelected}
              selected={metrics.selected}
            >
              {metrics.cards.map((card) => (
                <ReadingCard card={card} key={card.id} sparkline />
              ))}
            </MetricCardGrid>
            {chart ? (
              <CardChartDetail
                chart={chart}
                height={160}
                onSelectStep={selectStep}
                selectedStep={selectedStep}
              />
            ) : null}
          </>
        )}
      </section>
      <RecentRequestsTable
        counterpart={counterpart}
        interval={interval}
        onClearInterval={() => setSelected(undefined)}
        read={read}
        scope={scope}
        serverNowMs={serverNowMs}
      />
    </div>
  );
}

/**
 * The page heading with the scope's name below it, then the given controls and "Show as panel",
 * which returns to the inspector the page was opened from, or opens it on the scope's list page.
 */
function RequestStatsHeader({
  children,
  icon,
  scope,
  subject,
}: {
  children?: ReactNode;
  icon: LucideIcon;
  scope: RecentRequestsScope;
  subject: RequestStatsSubject | undefined;
}) {
  const location = useLocation();
  const navigate = useNavigate();

  const showAsPanel = () => {
    if (openedFromInspector(location.state)) void navigate(-1);
    else void navigate(scopeInspectorPath(scope), { replace: true });
  };

  return (
    <PageHeader className="items-start">
      <div className="flex min-w-0 flex-col gap-1.5">
        <PageHeaderHeading icon={icon}>Request stats</PageHeaderHeading>
        <p className="min-h-5 truncate text-sm font-medium">
          {subject ? (
            <>
              <ResourceMarker colorKey={subject.colorKey} />
              {subject.name}
            </>
          ) : null}
        </p>
      </div>
      <PageActions>
        {children}
        <Button onClick={showAsPanel} size="console" type="button" variant="ghost">
          <Minimize2 data-icon="inline-start" />
          <span className="max-sm:sr-only">Show as panel</span>
        </Button>
      </PageActions>
    </PageHeader>
  );
}

/** The chart step of an interval, when the chart shows it at the same step. */
function stepOf(chart: MetricCardChart, interval: FinishedInterval): number | undefined {
  if (interval.endMs - interval.startMs !== chart.stepMs) return undefined;

  const step = (interval.startMs - chart.startMs) / chart.stepMs;
  return Number.isInteger(step) && step >= 0 && step < chart.stepCount ? step : undefined;
}
