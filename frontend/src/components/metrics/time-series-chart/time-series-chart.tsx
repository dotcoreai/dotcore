import "uplot/dist/uPlot.min.css";

import {
  type KeyboardEvent,
  type ReactNode,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from "react";
import type uPlot from "uplot";

import { cn } from "@/lib/utils";
import { useResourceColors } from "@/theme/resource-color-context";

import {
  buildChartData,
  chartAxisIncrements,
  type ChartColor,
  type ChartData,
  type ChartSeries,
  type ChartUnit,
  formatChartAxisValue,
  formatChartSampleCount,
  formatChartTimeTick,
  formatChartValue,
  formatTime,
  seriesColorValue,
} from "./chart-data";

export interface TimeSeriesChartProps {
  className?: string;
  /** Pixel height of the plot; the width follows the container. */
  height?: number;
  /**
   * When the data source's history begins. Drawn as a marker when it falls inside the chart, so
   * time before it reads as "not recorded" rather than "idle".
   */
  historyStartMs?: number;
  /** Accessible name of the chart, such as "Host memory". */
  label: string;
  /**
   * Makes steps selectable: a click or Enter on a step selects it, again clears it, and Escape
   * clears it. Without it, the plot only reads steps on hover.
   */
  onSelectStep?: (step: number | undefined) => void;
  /** The selected step, highlighted on the plot and read while no step is hovered. */
  selectedStep?: number;
  series: readonly ChartSeries[];
  /** Epoch milliseconds of the first grid step. */
  startMs: number;
  /** Grid steps the time axis spans at least, so a chart without data still spans its window. */
  stepCount?: number;
  stepMs: number;
  /** Shown in the readout line while the chart has no series, such as a loading status. */
  status?: ReactNode;
  unit: ChartUnit;
}

/**
 * A time chart of lines or bars. Missing values stay blank and open buckets use dashed lines or
 * faded bars. Measured series show their range mean and sample count until a bucket is hovered;
 * other series show their latest reading. Hovering reads each series at the selected time. A chart
 * with selectable steps also takes keyboard focus, where the arrow keys move between steps.
 */
export function TimeSeriesChart({
  className,
  height = 144,
  historyStartMs,
  label,
  onSelectStep,
  selectedStep,
  series,
  startMs,
  stepCount,
  stepMs,
  status,
  unit,
}: TimeSeriesChartProps) {
  const containerRef = useRef<HTMLDivElement>(null);
  const plotRef = useRef<uPlot>(null);
  const historyStartRef = useRef(historyStartMs);
  const stepMsRef = useRef(stepMs);
  const selectedRef = useRef(selectedStep);
  const onSelectRef = useRef(onSelectStep);
  const [hoverIndex, setHoverIndex] = useState<number | null>(null);
  const [keyboardFocus, setKeyboardFocus] = useState(false);
  const hintId = useId();
  const selectable = onSelectStep !== undefined;
  const dark = useDarkTheme();
  const { colorOf } = useResourceColors();

  const data = useMemo(
    () => buildChartData(startMs, stepMs, series, stepCount),
    [startMs, stepCount, stepMs, series],
  );
  const dataRef = useRef(data);
  const endMs = startMs + (data.x.length ? data.x.length * stepMs : 0);
  const historyStartVisible =
    historyStartMs !== undefined && historyStartMs > startMs && historyStartMs < endMs;
  // The plot is rebuilt only when its lines change, never for new values.
  // A range longer than a day repeats clock times, so its times carry the date.
  const withDate = data.x.length * stepMs > 24 * 60 * 60 * 1000;
  const structureKey = JSON.stringify(
    series.map(({ color, dashed, id, label, mark }) => ({ color, dashed, id, label, mark })),
  );
  const structure = useMemo(() => JSON.parse(structureKey) as ChartStructure[], [structureKey]);

  useEffect(() => {
    dataRef.current = data;
    stepMsRef.current = stepMs;
    historyStartRef.current = historyStartVisible ? historyStartMs : undefined;
    // Also redraws the history-start marker. A `redraw()` after it would pin the time axis to the
    // previous window, as uPlot re-applies the current x scale over the one new data rescales to.
    plotRef.current?.setData([data.x, ...data.columns]);
  }, [data, historyStartMs, historyStartVisible, stepMs]);

  useEffect(() => {
    onSelectRef.current = onSelectStep;
    if (selectedRef.current === selectedStep) return;

    selectedRef.current = selectedStep;
    plotRef.current?.redraw(false);
  }, [onSelectStep, selectedStep]);

  useEffect(() => {
    const container = containerRef.current;
    if (!container) return;

    let cancelled = false;
    let teardown: (() => void) | undefined;

    // uPlot reads `matchMedia` when it loads, so it is imported only once a chart needs it.
    void import("uplot").then(({ default: uPlot }) => {
      if (cancelled) return;

      const plot = new uPlot(
        chartOptions({
          colors: resolveColors(container, structure, colorOf),
          data: () => dataRef.current,
          height,
          historyStartMs: () => historyStartRef.current,
          onCursor: setHoverIndex,
          selectedStep: () => selectedRef.current,
          paths: uPlot.paths,
          series: structure,
          stepMs: () => stepMsRef.current,
          unit,
          width: container.clientWidth,
        }),
        [dataRef.current.x, ...dataRef.current.columns],
        container,
      );
      plotRef.current = plot;
      const select = () => toggleStep(onSelectRef.current, selectedRef.current, plot.cursor.idx);
      if (selectable) {
        plot.over.style.cursor = "pointer";
        plot.over.addEventListener("click", select);
      }

      const observer =
        typeof ResizeObserver === "undefined"
          ? undefined
          : new ResizeObserver(() => {
              if (container.clientWidth > 0) plot.setSize({ width: container.clientWidth, height });
            });
      observer?.observe(container);

      teardown = () => {
        observer?.disconnect();
        if (selectable) plot.over.removeEventListener("click", select);
        plot.destroy();
        plotRef.current = null;
      };
    });

    return () => {
      cancelled = true;
      teardown?.();
    };
  }, [structure, unit, height, dark, colorOf, selectable]);

  const moveTo = (step: number) => {
    setHoverIndex(step);
    const plot = plotRef.current;
    const x = data.x[step];
    if (plot && x !== undefined) {
      plot.setCursor({ left: plot.valToPos(x, "x"), top: plot.bbox.height / devicePixelRatio / 2 });
    }
  };
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const last = data.x.length - 1;
    if (last < 0) return;

    const from = hoverIndex ?? selectedStep ?? readoutStep(series) ?? last;
    const steps: Record<string, number> = {
      ArrowLeft: Math.max(0, from - 1),
      ArrowRight: Math.min(last, from + 1),
      End: last,
      Home: 0,
    };
    if (event.key in steps) moveTo(steps[event.key]);
    else if (event.key === "Enter" || event.key === " ")
      toggleStep(onSelectStep, selectedStep, from);
    else if (event.key === "Escape" && selectedStep !== undefined) onSelectStep?.(undefined);
    else return;

    event.preventDefault();
  };

  // A hovered step reads first, then the selected one.
  const shownIndex = hoverIndex ?? selectedStep ?? null;
  const readoutIndex = shownIndex ?? readoutStep(series);
  const readoutSeries = series.map((entry) => {
    const { measurements, values } = entry;
    if (measurements) {
      const { range, counts } = measurements;
      return shownIndex === null
        ? { entry, ...range }
        : {
            entry,
            samples: { ...range.samples, count: counts[shownIndex] ?? 0 },
            value: values[shownIndex] ?? null,
          };
    }

    return {
      entry,
      samples: undefined,
      value: readoutIndex === null ? null : (values[readoutIndex] ?? null),
    };
  });
  const readoutScope =
    shownIndex === null
      ? series.some((entry) => entry.measurements)
        ? "Range"
        : undefined
      : formatTime(startMs + shownIndex * stepMs, withDate);

  return (
    <div className={cn("min-w-0", className)} role="group" aria-label={label}>
      <div
        // Read aloud only while the keyboard moves between steps, never on pointer hover.
        aria-live={keyboardFocus ? "polite" : undefined}
        className="mb-1 flex min-h-5 flex-wrap items-baseline gap-x-3 gap-y-0.5 text-xs tabular-nums"
      >
        {readoutScope ? <span className="text-muted-foreground">{readoutScope}</span> : null}
        {readoutSeries.map(({ entry, samples, value }) => (
          <span className="inline-flex items-baseline gap-1.5" key={entry.id}>
            <span
              aria-hidden="true"
              className={cn(
                "size-2 self-center rounded-full",
                typeof entry.color === "string" && swatchClass[entry.color],
              )}
              data-slot="chart-swatch"
              style={
                typeof entry.color === "object"
                  ? { backgroundColor: seriesColorValue(entry.color, colorOf) }
                  : undefined
              }
            />
            <span className="text-muted-foreground">{entry.label}</span>
            <span>{value === null ? "No data" : formatChartValue(unit, value)}</span>
            {samples ? (
              <span className="text-muted-foreground">{formatChartSampleCount(samples)}</span>
            ) : null}
          </span>
        ))}
        {series.length || !status ? null : <span className="text-muted-foreground">{status}</span>}
      </div>
      {selectable ? (
        <>
          {/* The canvas plot has no native control to delegate to, so it handles its own keys. */}
          {/* eslint-disable-next-line jsx-a11y-x/no-noninteractive-element-interactions */}
          <div
            aria-describedby={hintId}
            aria-label={`${label} plot`}
            className="w-full rounded-sm outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
            onBlur={() => {
              setKeyboardFocus(false);
              setHoverIndex(null);
            }}
            onFocus={() => setKeyboardFocus(true)}
            onKeyDown={onKeyDown}
            ref={containerRef}
            role="group"
            style={{ minHeight: height }}
            // The plot is the one control for choosing a step, so it takes focus itself.
            // eslint-disable-next-line jsx-a11y-x/no-noninteractive-tabindex
            tabIndex={0}
          />
          <span className="sr-only" id={hintId}>
            Arrow keys move between intervals; Enter selects one.
          </span>
        </>
      ) : (
        <div
          aria-label={`${label} plot`}
          className="w-full"
          ref={containerRef}
          role="img"
          style={{ minHeight: height }}
        />
      )}
    </div>
  );
}

const swatchClass: Record<ChartColor, string> = {
  "chart-1": "bg-chart-1",
  "chart-2": "bg-chart-2",
  "chart-3": "bg-chart-3",
  "chart-4": "bg-chart-4",
  "chart-5": "bg-chart-5",
  muted: "bg-muted-foreground",
};

const colorVariable: Record<ChartColor, string> = {
  "chart-1": "--chart-1",
  "chart-2": "--chart-2",
  "chart-3": "--chart-3",
  "chart-4": "--chart-4",
  "chart-5": "--chart-5",
  muted: "--muted-foreground",
};

/** The parts of a series that decide how it is drawn, without its values. */
type ChartStructure = Pick<ChartSeries, "color" | "dashed" | "id" | "label" | "mark">;

interface ResolvedColors {
  axis: string;
  grid: string;
  marker: string;
  selection: string;
  series: string[];
}

interface ChartOptionsInput {
  colors: ResolvedColors;
  /** The plot's current data, read on every draw since stacked bar bases change with values. */
  data: () => ChartData;
  height: number;
  historyStartMs: () => number | undefined;
  onCursor: (index: number | null) => void;
  paths: uPlot.Series.PathBuilderFactories;
  selectedStep: () => number | undefined;
  series: readonly ChartStructure[];
  stepMs: () => number;
  unit: ChartUnit;
  width: number;
}

function chartOptions({
  colors,
  data,
  height,
  historyStartMs,
  onCursor,
  paths,
  selectedStep,
  series,
  stepMs,
  unit,
  width,
}: ChartOptionsInput): uPlot.Options {
  const line = (entry: ChartStructure, index: number, overlay: boolean): uPlot.Series => ({
    label: entry.label,
    stroke: colors.series[index],
    width: 1.5,
    dash: overlay || entry.dashed ? [4, 3] : undefined,
    spanGaps: false,
    points: {
      show: false,
      size: 4,
      fill: colors.series[index],
      // A lone point between gaps has no line to draw, so it is shown as a dot.
      filter: (plot, seriesIndex) => isolatedIndexes(plot.data[seriesIndex]),
    },
  });
  const bars = (entry: ChartStructure, index: number, overlay: boolean): uPlot.Series => ({
    label: entry.label,
    stroke: colors.series[index],
    fill: colors.series[index],
    width: 0,
    // Open bars count a bucket that is still filling, so they are faded rather than dashed.
    alpha: overlay ? 0.45 : 1,
    paths: paths.bars?.({
      size: [0.8, Infinity, 1],
      // Stacked bars rise from the total below them rather than from zero.
      disp:
        entry.mark === "stackedBars"
          ? {
              y0: {
                unit: scaleValueUnit,
                values: (_plot, seriesIndex) => data().bases[seriesIndex - 1] ?? [],
              },
              y1: {
                unit: scaleValueUnit,
                values: (_plot, seriesIndex) => data().columns[seriesIndex - 1] ?? [],
              },
            }
          : undefined,
    }),
    points: { show: false },
  });
  const draw = (entry: ChartStructure, index: number, overlay: boolean) =>
    entry.mark === "bars" || entry.mark === "stackedBars"
      ? bars(entry, index, overlay)
      : line(entry, index, overlay);
  const hasBars = series.some((entry) => entry.mark === "bars" || entry.mark === "stackedBars");
  const axisStyle = {
    stroke: colors.axis,
    grid: { stroke: colors.grid, width: 1 },
    ticks: { stroke: colors.grid, width: 1 },
  };

  return {
    width,
    height,
    legend: { show: false },
    cursor: { drag: { x: false, y: false }, points: { size: 6 } },
    scales: {
      x: {
        time: true,
        // Bars are centred on their steps, so the axis spans half a step past each end.
        range: hasBars
          ? (_plot, min, max) => [min - stepMs() / 2000, max + stepMs() / 2000]
          : undefined,
      },
      y: {
        // A ratio is a share of capacity, so its axis always spans the whole of it.
        range: (_plot, _min, max) =>
          unit === "ratio" ? [0, 1] : [0, Number.isFinite(max) && max > 0 ? max * 1.05 : 1],
      },
    },
    axes: [
      {
        ...axisStyle,
        size: 28,
        values: (_plot, splits, _axisIdx, _foundSpace, foundIncr) =>
          splits.map((value) => formatChartTimeTick(value, foundIncr)),
      },
      {
        ...axisStyle,
        incrs: chartAxisIncrements(unit),
        size: 64,
        values: (_plot, splits) => splits.map((value) => formatChartAxisValue(unit, value)),
      },
    ],
    series: [
      {},
      ...series.map((entry, index) => draw(entry, index, false)),
      ...series.map((entry, index) => ({
        ...draw(entry, index, true),
        // Overlay segments continue their series, so only the solid series is named.
        label: `${entry.label} (open)`,
      })),
    ],
    hooks: {
      setCursor: [(plot) => onCursor(plot.cursor.idx ?? null)],
      draw: [
        (plot) => drawHistoryStart(plot, historyStartMs(), colors),
        (plot) => drawSelectedStep(plot, selectedStep(), stepMs(), colors),
      ],
    },
  };
}

/** uPlot's bar facet unit for values on the y scale; a const enum, so it cannot be imported. */
const scaleValueUnit = 1 as uPlot.Series.BarsPathBuilderFacetUnit;

/** Shades the unrecorded span before `startMs` and marks its end with a vertical line. */
function drawHistoryStart(plot: uPlot, startMs: number | undefined, colors: ResolvedColors) {
  if (startMs === undefined) return;

  const { ctx, bbox } = plot;
  const left = plot.valToPos(startMs / 1000, "x", true);
  if (left <= bbox.left || left >= bbox.left + bbox.width) return;

  ctx.save();
  ctx.globalAlpha = 0.08;
  ctx.fillStyle = colors.marker;
  ctx.fillRect(bbox.left, bbox.top, left - bbox.left, bbox.height);
  ctx.globalAlpha = 1;
  ctx.strokeStyle = colors.marker;
  ctx.lineWidth = 1;
  ctx.setLineDash([4, 3]);
  ctx.beginPath();
  ctx.moveTo(left, bbox.top);
  ctx.lineTo(left, bbox.top + bbox.height);
  ctx.stroke();
  ctx.restore();
}

/** Selects `step`, or clears the selection when it is already selected or no step is under it. */
function toggleStep(
  onSelect: ((step: number | undefined) => void) | undefined,
  selected: number | undefined,
  step: number | null | undefined,
) {
  onSelect?.(step === null || step === undefined || step === selected ? undefined : step);
}

/** Shades the selected step's bucket, centred on its point, and outlines its edges. */
function drawSelectedStep(
  plot: uPlot,
  step: number | undefined,
  stepMs: number,
  colors: ResolvedColors,
) {
  const x = step === undefined ? undefined : plot.data[0]?.[step];
  if (x === undefined) return;

  const { ctx, bbox } = plot;
  const half = stepMs / 2000;
  const left = Math.max(bbox.left, plot.valToPos(x - half, "x", true));
  const right = Math.min(bbox.left + bbox.width, plot.valToPos(x + half, "x", true));
  if (right <= left) return;

  ctx.save();
  ctx.globalAlpha = 0.15;
  ctx.fillStyle = colors.selection;
  ctx.fillRect(left, bbox.top, right - left, bbox.height);
  ctx.globalAlpha = 1;
  ctx.strokeStyle = colors.selection;
  ctx.lineWidth = 1;
  ctx.setLineDash([3, 3]);
  ctx.strokeRect(left, bbox.top, right - left, bbox.height);
  ctx.restore();
}

function isolatedIndexes(column: ArrayLike<number | null | undefined>): number[] | null {
  const indexes: number[] = [];
  for (let index = 0; index < column.length; index += 1) {
    if (column[index] == null) continue;
    if (column[index - 1] == null && column[index + 1] == null) indexes.push(index);
  }
  return indexes.length ? indexes : null;
}

function resolveColors(
  container: HTMLElement,
  series: readonly ChartStructure[],
  colorOf: (key: string) => string,
): ResolvedColors {
  const style = getComputedStyle(container);
  const token = (name: string) => style.getPropertyValue(name).trim() || "currentColor";
  // A canvas cannot resolve custom properties, so tokens are read from the computed style.
  const seriesColors = series.map((entry) =>
    typeof entry.color === "object"
      ? seriesColorValue(entry.color, colorOf)
      : token(colorVariable[entry.color]),
  );

  return {
    axis: token("--muted-foreground"),
    grid: token("--border"),
    marker: token("--muted-foreground"),
    selection: token("--primary"),
    series: seriesColors,
  };
}

/** Whether the document is in the dark theme; canvas colors are re-resolved when it flips. */
function useDarkTheme(): boolean {
  const [dark, setDark] = useState(() => document.documentElement.classList.contains("dark"));

  useEffect(() => {
    const observer = new MutationObserver(() =>
      setDark(document.documentElement.classList.contains("dark")),
    );
    observer.observe(document.documentElement, { attributeFilter: ["class"], attributes: true });
    return () => observer.disconnect();
  }, []);

  return dark;
}

/**
 * The grid step the idle readout reads: the newest step where some series has a value and no
 * series is provisional, so a step still filling in from some sources is never read as the
 * current value. Falls back to the newest step with a value when none has closed, or null when
 * every series is empty.
 */
function readoutStep(series: readonly ChartSeries[]): number | null {
  const length = series.reduce((longest, entry) => Math.max(longest, entry.values.length), 0);
  let newestWithValue: number | null = null;
  for (let index = length - 1; index >= 0; index -= 1) {
    if (!series.some((entry) => entry.values[index] != null)) continue;
    if (!series.some((entry) => entry.provisional?.[index])) return index;
    newestWithValue ??= index;
  }
  return newestWithValue;
}
