import { describe, expect, it } from "vitest";

import { MetricReduce } from "@/gen/dotcore/metrics/v1/metric_pb";

import { fillMetricGrid, fillMetricStatsGrid } from "./metric-grid";
import { counterPoint, distributionPoint, metricSeries, queryResult } from "./metric-test-support";
import { deploymentRequestCards, requestCardIds, routeRequestCards } from "./request-card-specs";
import type { MetricAnswer } from "./use-metric-watch";

describe("request card specs", () => {
  it("offers the same six cards in the same order for deployments and routes, then a route's wake wait", () => {
    const labels = [
      "Requests",
      "Processed tokens",
      "Generated tokens",
      "Prompt processing",
      "Time to first token",
      "Token generation",
    ];

    expect(deploymentRequestCards("deployment-a").map((card) => card.label)).toEqual(labels);
    expect(routeRequestCards("route-a").map((card) => card.label)).toEqual([
      ...labels,
      "Wake wait",
    ]);
  });

  it("counts attempts and attempt TTFT of a deployment", () => {
    expect(cardQueries(deploymentRequestCards("deployment-a"))).toEqual({
      "generated-tokens": [
        "router.tokens.completion deployment=deployment-a sum",
        "router.attempts deployment=deployment-a,outcome=success sum",
      ],
      "prompt-processing": ["router.attempt.prefill_rate deployment=deployment-a mean"],
      "prompt-tokens": [
        "router.tokens.prompt deployment=deployment-a sum",
        "router.tokens.cached_prompt deployment=deployment-a sum",
      ],
      requests: ["router.attempts deployment=deployment-a sum"],
      "token-generation": ["router.attempt.decode_rate deployment=deployment-a mean"],
      ttft: ["router.attempt.ttft deployment=deployment-a mean"],
    });
  });

  it("counts requests and request TTFT of a route", () => {
    expect(cardQueries(routeRequestCards("route-a"))).toEqual({
      "generated-tokens": [
        "router.tokens.completion route=route-a sum",
        "router.requests outcome=success,route=route-a sum",
      ],
      "prompt-processing": ["router.attempt.prefill_rate route=route-a mean"],
      "prompt-tokens": [
        "router.tokens.prompt route=route-a sum",
        "router.tokens.cached_prompt route=route-a sum",
      ],
      requests: ["router.requests route=route-a sum"],
      "token-generation": ["router.attempt.decode_rate route=route-a mean"],
      ttft: ["router.request.ttft route=route-a mean"],
      "wake-wait": [
        "router.request.wait outcome=admitted,route=route-a p95",
        "router.request.wait outcome=timed_out,route=route-a p95",
      ],
    });
  });

  it("means the wake wait over admitted requests and counts the timed-out ones below", () => {
    const card = routeRequestCards("route-a").find((spec) => spec.id === requestCardIds.wakeWait);
    // Two admitted requests waited 3s in total; three gave up at the wait limit.
    const admitted = waits({ count: 1, sum: 1 }, { count: 1, sum: 2 });
    const timedOut = waits({ count: 2, sum: 60 }, { count: 1, sum: 30 });

    expect(card?.read([admitted, timedOut])).toEqual({
      line: { label: "timed out", unit: "count", value: 3 },
      sparkline: [1, 2],
      value: 1.5,
    });
    expect(card?.read([])).toEqual({
      line: { label: "timed out", unit: "count", value: 0 },
      sparkline: [],
      value: null,
    });
  });

  it("charts prompt tokens as bars with the cached share drawn over them", () => {
    const [, prompt] = deploymentRequestCards("deployment-a");
    const answers = [answer(10, 7), answer(4)];

    expect(
      prompt
        .chart(answers)
        .map(({ color, label, mark, values }) => ({ color, label, mark, values })),
    ).toEqual([
      { color: "chart-1", label: "Processed", mark: "bars", values: [10, 7] },
      { color: "chart-2", label: "Cached", mark: "bars", values: [4, null] },
    ]);
  });

  it("values a split group by the card's own rule: a total or a mean", () => {
    const counter = fillMetricStatsGrid(
      queryResult({
        series: [
          metricSeries({ deployment: "a" }, [
            counterPoint(0, 0, false, 30),
            counterPoint(10, 0, true, 6),
          ]),
        ],
        stepCount: 2,
        stepSeconds: 10,
      }),
    );
    const latency = fillMetricStatsGrid(
      queryResult({
        series: [
          metricSeries({ deployment: "a" }, [
            distributionPoint(0, {}, false, { count: 1, sum: 0.1 }),
            distributionPoint(1, {}, false, { count: 3, sum: 0.9 }),
          ]),
        ],
        stepCount: 2,
      }),
    );
    const cards = deploymentRequestCards("a");
    const card = (id: string) => cards.find((spec) => spec.id === id);

    const requests = card(requestCardIds.requests)!;
    const ttft = card(requestCardIds.ttft)!;
    expect(requests.groupValue?.(counter.series[0], requests.queries[0])).toEqual({ value: 36 });
    expect(ttft.groupValue?.(latency.series[0], ttft.queries[0])).toEqual({
      samples: { count: 4, kind: "attempt" },
      value: 0.25,
    });
  });

  it.each([
    [requestCardIds.tokenGeneration, "attempt"],
    [requestCardIds.promptProcessing, "attempt"],
    [requestCardIds.ttft, "request"],
  ])("charts %s by measured sample, not by bucket or elapsed time", (id, kind) => {
    const card = routeRequestCards("r").find((spec) => spec.id === id)!;
    // Unequal elapsed times would give a different result if the speed were total tokens / time.
    const first = [{ tokens: 10, seconds: 1 }];
    const second = [
      { tokens: 120, seconds: 4 },
      { tokens: 210, seconds: 7 },
      { tokens: 300, seconds: 10 },
    ];
    const rates = (attempts: typeof first) => ({
      count: attempts.length,
      sum: attempts.reduce((sum, { seconds, tokens }) => sum + tokens / seconds, 0),
    });
    const measured = waits(rates(first), rates(second));
    const samples = { count: 4, kind };
    expect(card.read([measured])).toEqual({ samples, sparkline: [10, 30], value: 25 });
    expect(card.chart([measured])).toEqual([
      expect.objectContaining({
        label: "Mean",
        measurements: { counts: [1, 3], range: { samples, value: 25 } },
        values: [10, 30],
      }),
    ]);
    expect(card.groupValue?.(measured.stats!.series[0], card.queries[0])).toEqual({
      samples,
      value: 25,
    });
  });

  it("distinguishes measured zero from an empty distribution bucket and a missing bucket", () => {
    const card = deploymentRequestCards("a").find((spec) => spec.id === requestCardIds.ttft)!;
    const measured = waits({ count: 1, sum: 0 }, { count: 0, sum: 0 }, null);

    expect(card.read([measured])).toEqual({
      samples: { count: 1, kind: "attempt" },
      sparkline: [0, null, null],
      value: 0,
    });
    expect(card.read([])).toEqual({
      samples: { count: 0, kind: "attempt" },
      sparkline: [],
      value: null,
    });
  });

  it("never names prefill or decode in card or chart copy", () => {
    const answers = Array.from({ length: 2 }, () => answer(1));
    const copy = [...deploymentRequestCards("d"), ...routeRequestCards("r")].flatMap((card) => [
      card.label,
      card.read(answers).line?.label ?? "",
      ...card.chart(answers).map((series) => series.label),
    ]);

    expect(copy.filter((text) => /prefill|decode/i.test(text))).toEqual([]);
  });
});

/** Each card's queries, as metric, sorted matchers, and how they reduce. */
function cardQueries(cards: ReturnType<typeof routeRequestCards>) {
  return Object.fromEntries(
    cards.map((card) => [
      card.id,
      card.queries.map((query) => {
        const matchers = Object.entries(query.matchers)
          .sort(([a], [b]) => a.localeCompare(b))
          .map(([name, value]) => `${name}=${value}`)
          .join(",");
        const reads =
          query.reduce === MetricReduce.SUM
            ? "sum"
            : (query.percentiles ?? []).map((quantile) => `p${quantile * 100}`).join(",") || "mean";
        return `${query.metric} ${matchers} ${reads}`;
      }),
    ]),
  );
}

/** A distribution answer over two one-second steps, one per sample count and sum. */
function waits(...steps: ({ count: number; sum: number } | null)[]): MetricAnswer {
  const result = queryResult({
    series: [
      metricSeries(
        {},
        steps.flatMap((step, offset) => (step ? [distributionPoint(offset, {}, false, step)] : [])),
      ),
    ],
    stepCount: steps.length,
  });

  return { grid: fillMetricGrid(result), stats: fillMetricStatsGrid(result) };
}

/** A counter answer over two one-second steps, the second one absent when not given. */
function answer(first: number, second?: number): MetricAnswer {
  const result = queryResult({
    series: [
      metricSeries({}, [
        counterPoint(0, first),
        ...(second === undefined ? [] : [counterPoint(1, second)]),
      ]),
    ],
    stepCount: 2,
  });

  return { grid: fillMetricGrid(result), stats: fillMetricStatsGrid(result) };
}
