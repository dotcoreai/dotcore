import { describe, expect, it } from "vitest";

import { segmentText } from "./memory-text";
import type { MemorySegment } from "./site-memory";

const gib = 1024n ** 3n;

describe("segmentText", () => {
  const base: MemorySegment = {
    bytes: 56n * gib,
    colorKey: "d1",
    deploymentId: "d1",
    machineId: "m1",
    measuredBytes: 0n,
    name: "Model",
    source: "observed",
  };

  it.each([
    ["observed", { source: "observed" as const }, "56 GiB"],
    ["estimated", { source: "estimated" as const }, "56 GiB (estimated)"],
    ["predicted", { source: "predicted" as const }, "56 GiB (predicted)"],
    ["starting claim", { source: "claimed" as const, ready: false }, "56 GiB (starting)"],
    [
      "ready claim, part measured",
      { source: "claimed" as const, ready: true, measuredBytes: 17n * gib + gib / 2n },
      "17.5 GiB used, up to 56 GiB held",
    ],
    [
      "ready claim, nothing measured",
      { source: "claimed" as const, ready: true },
      "up to 56 GiB held",
    ],
  ])("words a %s segment", (_, overrides, text) => {
    expect(segmentText({ ...base, ...overrides })).toBe(text);
  });
});
