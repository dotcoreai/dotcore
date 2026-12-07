import { describe, expect, it } from "vitest";

import { SizingLevel } from "@/gen/dotcore/model/v1/deployment_pb";

import {
  sizingBadge,
  type SizingLevelKey,
  sizingLevelKey,
  sizingLevelLabel,
  weakestSizing,
} from "./sizing-status";

const levels: SizingLevelKey[] = ["not-sized", "rough", "fitted"];

describe("sizing level", () => {
  it("reads the server's level, and nothing for an unspecified one", () => {
    expect(
      [SizingLevel.NOT_SIZED, SizingLevel.ROUGH, SizingLevel.FITTED].map(sizingLevelKey),
    ).toEqual(levels);
    expect(sizingLevelKey(SizingLevel.UNSPECIFIED)).toBeUndefined();
  });

  it("picks the least established level", () => {
    expect(weakestSizing(["fitted", "rough"])).toBe("rough");
    expect(weakestSizing(["fitted", "not-sized", "rough"])).toBe("not-sized");
    expect(weakestSizing(["fitted", "fitted"])).toBe("fitted");
    expect(weakestSizing([])).toBeUndefined();
  });

  it("badges not sized and rough, and leaves fitted bare", () => {
    expect(levels.map(sizingBadge)).toEqual(["Not sized", "Rough", undefined]);
  });

  it("words a level in full", () => {
    expect(levels.map(sizingLevelLabel)).toEqual(["Not sized", "Rough", "Fitted"]);
  });
});
