import { SizingLevel } from "@/gen/dotcore/model/v1/deployment_pb";

/** How far a sizing is established, as the filter and badges name it. */
export type SizingLevelKey = "not-sized" | "rough" | "fitted";

/** A sizing level on one hardware class, with the class's display name. */
export interface ClassSizingLevel {
  displayName: string;
  hardwareClassId: string;
  level: SizingLevelKey;
}

/** The levels in filter order, weakest first, with the values the Sizing filter carries. */
export const sizingLevels: readonly { label: string; value: SizingLevelKey }[] = [
  { label: "Not sized", value: "not-sized" },
  { label: "Rough", value: "rough" },
  { label: "Fitted", value: "fitted" },
];

/** The levels the "Sized only" preset keeps: every level but not sized. */
export const sizedOnlyLevels: readonly SizingLevelKey[] = ["rough", "fitted"];

/** Reads a level the server answers; undefined when it names none. */
export function sizingLevelKey(level: SizingLevel): SizingLevelKey | undefined {
  return levelKeys[level];
}

/** The least established of the levels, for a profile read over several hardware classes. */
export function weakestSizing(levels: readonly SizingLevelKey[]): SizingLevelKey | undefined {
  return sizingLevels.find(({ value }) => levels.includes(value))?.value;
}

/** The badge a profile row shows; none when fitted. */
export function sizingBadge(level: SizingLevelKey): string | undefined {
  return level === "fitted" ? undefined : sizingLevelLabel(level);
}

/** A level as an operator reads it. */
export function sizingLevelLabel(level: SizingLevelKey): string {
  return sizingLevels.find(({ value }) => value === level)?.label ?? level;
}

const levelKeys: Partial<Record<SizingLevel, SizingLevelKey>> = {
  [SizingLevel.NOT_SIZED]: "not-sized",
  [SizingLevel.ROUGH]: "rough",
  [SizingLevel.FITTED]: "fitted",
};
