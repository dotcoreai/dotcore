import { Maximize2 } from "lucide-react";
import { Link } from "react-router-dom";

import type { MetricsClient } from "@/api/metrics-client";
import { MetricCardGrid } from "@/components/metrics/metric-card/metric-card";
import { buttonVariants } from "@/components/ui/button";
import { InspectorSectionHeader } from "@/components/ui/inspector-section-header";
import { Notice } from "@/components/ui/notice";
import { SegmentedControl } from "@/components/ui/segmented-control";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";

import { CardChartDetail, ReadingCard, ReadingsStoppedTag } from "./card-panel";
import { type RecentRequestsScope, requestStatsLink } from "./recent-requests/recent-requests";
import { type MetricCards, type MetricCardSpec, useMetricCards } from "./use-metric-cards";

/**
 * The `Requests` inspector section of a subject that has no other metric in its sidebar: it reads
 * its cards itself and shows them. Mount it per subject, so the range and the selected card start
 * afresh for each one.
 */
export function RequestCards({
  client,
  expand,
  headingId,
  initialRange,
  paused,
  specs,
}: {
  client: MetricsClient;
  /** The subject whose request stats page the section opens. */
  expand?: RecentRequestsScope;
  headingId: string;
  /** The range label the cards start at, such as the range of the page the sidebar opened from. */
  initialRange?: string;
  /** Pauses the cards, such as for a sidebar hidden behind another view. */
  paused?: boolean;
  specs: readonly MetricCardSpec[];
}) {
  const metrics = useMetricCards(client, specs, { initialRange, paused });

  return <RequestCardsSection expand={expand} headingId={headingId} metrics={metrics} />;
}

/**
 * The `Requests` section for cards read by the caller: the range picker in the header, the cards in
 * three columns without sparklines, and the selected card's chart below them. The cards show from
 * the start, empty until values are read, so the section keeps its size. With `expand`, an icon
 * beside the range picker opens the subject's request stats page at the same range.
 */
export function RequestCardsSection({
  expand,
  headingId,
  metrics,
}: {
  expand?: RecentRequestsScope;
  headingId: string;
  metrics: MetricCards;
}) {
  const { chart, ranges } = metrics;

  return (
    <section aria-labelledby={headingId}>
      <InspectorSectionHeader
        action={
          ranges.length > 1 || metrics.failed || expand ? (
            <div className="flex min-w-0 items-center gap-3">
              {metrics.failed ? <ReadingsStoppedTag subject="Request" /> : null}
              {expand ? <OpenRequestStats range={metrics.range?.label} scope={expand} /> : null}
              {ranges.length > 1 ? (
                <SegmentedControl
                  aria-label="Requests range"
                  onValueChange={metrics.setRange}
                  options={ranges.map((range) => ({ label: range.label, value: range.label }))}
                  value={metrics.range?.label}
                />
              ) : null}
            </div>
          ) : undefined
        }
        headingId={headingId}
        title="Requests"
      />
      {metrics.unavailable ? (
        <Notice className="mt-3" tone="destructive">
          Requests could not be read.
        </Notice>
      ) : (
        <div className="mt-3 flex flex-col gap-3">
          <MetricCardGrid onSelectedChange={metrics.setSelected} selected={metrics.selected}>
            {metrics.cards.map((card) => (
              <ReadingCard card={card} key={card.id} wrapLine />
            ))}
          </MetricCardGrid>
          {chart ? <CardChartDetail chart={chart} height={120} /> : null}
        </div>
      )}
    </section>
  );
}

/**
 * The quiet icon link opening a subject's request stats page, the same expand icon the chat panel
 * opens its page with. The page it opens knows it came from this inspector, so it can return here.
 */
function OpenRequestStats({ range, scope }: { range?: string; scope: RecentRequestsScope }) {
  const label = "Open request stats";
  const link = requestStatsLink(scope, range);

  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Link
            aria-label={label}
            className={buttonVariants({ size: "icon-sm", variant: "ghost" })}
            state={link.state}
            to={link.to}
          />
        }
      >
        <Maximize2 aria-hidden="true" />
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}
