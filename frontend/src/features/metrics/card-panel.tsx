import { MetricCard, MetricCardDetail } from "@/components/metrics/metric-card/metric-card";
import { Sparkline } from "@/components/metrics/sparkline/sparkline";
import {
  formatChartSampleCount,
  formatChartValue,
  formatChartValueParts,
} from "@/components/metrics/time-series-chart/chart-data";
import { TimeSeriesChart } from "@/components/metrics/time-series-chart/time-series-chart";
import { FieldMessageTag } from "@/components/ui/field-message";

import type {
  MetricCard as MetricCardModel,
  MetricCardChart,
  MetricCardLine,
  MetricCardUnit,
  MetricCardValue,
} from "./use-metric-cards";

/**
 * One card of a card panel as a toggle: its label, value and unit, the line below, and, when asked,
 * a sparkline of its per-step values. Mount it inside a `MetricCardGrid`.
 */
export function ReadingCard({
  card,
  sparkline = false,
  wrapLine = false,
}: {
  card: MetricCardModel;
  sparkline?: boolean;
  wrapLine?: boolean;
}) {
  const { reading } = card;
  const value = reading?.value;
  const parts =
    value === null || value === undefined ? undefined : formatCardValue(card.unit, value);

  return (
    <MetricCard
      id={card.id}
      label={card.label}
      line={readingLine(reading)}
      pending={reading === undefined}
      sparkline={
        sparkline ? <Sparkline values={reading?.sparkline ?? []} variant={card.mark} /> : undefined
      }
      unit={parts?.unit}
      value={parts?.value ?? "—"}
      wrapLine={wrapLine}
    />
  );
}

/** A measured performance value and its sample count in a table cell. */
export function MeasuredCell({
  reading,
  unit,
}: {
  reading: MetricCardValue | undefined;
  unit: "seconds" | "tokensPerSecond";
}) {
  const value = reading?.value;
  return (
    <div className="tabular-nums">
      {value === null || value === undefined ? (
        <span className="text-muted-foreground">—</span>
      ) : (
        formatChartValue(unit, value)
      )}{" "}
      <span className="block min-h-lh text-xs text-muted-foreground">
        {reading?.samples ? formatChartSampleCount(reading.samples) : undefined}
      </span>
    </div>
  );
}

/** A way to break the selected card's chart down, offered next to the whole subject. */
export interface CardChartSplit {
  /** The accessible name of the split switch. */
  label: string;
  onChange: (splitId: string | undefined) => void;
  options: readonly { label: string; value: string }[];
  /** The chosen split; one not offered here charts the whole subject. */
  value: string | undefined;
}

/**
 * The selected card's chart below its cards, titled after the card, with a switch between the
 * whole subject ("Total") and the offered splits when given. With `onSelectStep`, the chart's steps
 * are selectable.
 */
export function CardChartDetail({
  chart,
  height,
  onSelectStep,
  selectedStep,
  split,
}: {
  chart: MetricCardChart;
  height: number;
  onSelectStep?: (step: number | undefined) => void;
  selectedStep?: number;
  split?: CardChartSplit;
}) {
  const offered = split?.options.some((option) => option.value === split.value);

  return (
    <MetricCardDetail
      onSplitChange={
        split
          ? (choice: string) => split.onChange(choice === total ? undefined : choice)
          : undefined
      }
      split={offered ? split?.value : total}
      splitLabel={split?.label}
      splitOptions={split ? [{ label: "Total", value: total }, ...split.options] : undefined}
      title={chart.title}
    >
      <TimeSeriesChart
        height={height}
        historyStartMs={chart.historyStartMs}
        label={`${chart.title} history`}
        onSelectStep={onSelectStep}
        selectedStep={selectedStep}
        series={chart.series}
        startMs={chart.startMs}
        stepCount={chart.stepCount}
        stepMs={chart.stepMs}
        unit={chart.unit}
      />
    </MetricCardDetail>
  );
}

/**
 * The "Out of date" tag for readings that stopped updating while the last ones stay in view. It
 * goes in a section heading's row, in room the row already has, so it never moves the layout.
 */
export function ReadingsStoppedTag({
  subject,
}: {
  /** What the readings are of, such as "Request". */ subject: string;
}) {
  return (
    <FieldMessageTag
      message={{
        tag: "Out of date",
        text: `${subject} readings stopped updating; showing the last values read.`,
        tone: "warning",
      }}
    />
  );
}

/** The split value standing for the whole subject. */
const total = "total";

/** The supporting reading below a card's value, with its history boundary when partial. */
function readingLine(reading: MetricCardModel["reading"]): string | undefined {
  if (!reading) return undefined;
  const { historyStartMs, line, samples } = reading;
  if (line) return formatLine(line);

  const count = samples && formatChartSampleCount(samples);
  if (historyStartMs === undefined) return count;

  const since = `since ${new Date(historyStartMs).toLocaleTimeString([], { hour: "2-digit", hourCycle: "h23", minute: "2-digit" })}`;
  return count ? `${count} · ${since}` : since;
}

/** A line such as "42% cached" or "10 per request"; empty when there is nothing to relate it to. */
function formatLine(line: MetricCardLine): string | undefined {
  if (line.value === null) return undefined;
  const { unit, value } = formatCardValue(line.unit, line.value);

  return line.unit === "ratio" ? `${value}${unit ?? ""} ${line.label}` : `${value} ${line.label}`;
}

/**
 * A card value as its number and unit, such as "850" and "ms". Counts are compact (1.24K) to fit a
 * narrow card.
 */
function formatCardValue(unit: MetricCardUnit, value: number): { unit?: string; value: string } {
  if (unit === "count") return { value: compactCount.format(value) };

  return formatChartValueParts(unit, value);
}

const compactCount = new Intl.NumberFormat(undefined, {
  maximumSignificantDigits: 3,
  notation: "compact",
});
