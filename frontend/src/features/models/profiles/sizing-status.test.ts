import { create } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";

import { SizingLevel, SizingStatusSchema } from "@/gen/dotcore/model/v1/deployment_pb";

import {
  sizingBadge,
  sizingStatusText,
  type SizingStatusView,
  sizingStatusView,
  weakestSizing,
} from "./sizing-status";

const notSized: SizingStatusView = { carriedOver: false, level: "not-sized" };
const rough: SizingStatusView = { carriedOver: false, level: "rough" };
const carried: SizingStatusView = {
  carriedOver: true,
  establishedOnReleaseId: "llama-cpp-2026-11-13",
  level: "fitted",
};
const fitted: SizingStatusView = {
  carriedOver: false,
  establishedOnReleaseId: "llama-cpp-2026-11-26",
  level: "fitted",
};
const validated: SizingStatusView = { carriedOver: false, level: "validated" };

describe("sizing status", () => {
  it("reads the server's answer, and nothing for an unspecified level", () => {
    const answer = (init: Parameters<typeof create<typeof SizingStatusSchema>>[1]) =>
      sizingStatusView(create(SizingStatusSchema, init));

    expect(
      answer({
        carriedOver: true,
        establishedOnEngineReleaseId: "llama-cpp-2026-11-13",
        level: SizingLevel.FITTED,
      }),
    ).toEqual(carried);
    expect(answer({ level: SizingLevel.NOT_SIZED })).toEqual({
      carriedOver: false,
      establishedOnReleaseId: undefined,
      level: "not-sized",
    });
    expect(answer({ level: SizingLevel.UNSPECIFIED })).toBeUndefined();
    expect(sizingStatusView(undefined)).toBeUndefined();
  });

  it("picks the least established status, a carried-over one below its own level", () => {
    expect(weakestSizing([validated, fitted, carried, rough])).toBe(rough);
    expect(weakestSizing([validated, fitted, carried])).toBe(carried);
    expect(weakestSizing([validated, fitted])).toBe(fitted);
    expect(weakestSizing([fitted, notSized, rough])).toBe(notSized);
    expect(weakestSizing([])).toBeUndefined();
  });

  it("badges not sized, rough and carried over, and leaves fitted and validated bare", () => {
    expect([notSized, rough, carried, fitted, validated].map(sizingBadge)).toEqual([
      "Not sized",
      "Rough",
      "Carried over",
      undefined,
      undefined,
    ]);
  });

  it("words a status in full with the release it was established on", () => {
    expect([notSized, rough, carried, fitted, validated].map(sizingStatusText)).toEqual([
      "Not sized",
      "Rough",
      "Fitted on llama-cpp-2026-11-13, carried over",
      "Fitted on llama-cpp-2026-11-26",
      "Validated",
    ]);
  });
});
