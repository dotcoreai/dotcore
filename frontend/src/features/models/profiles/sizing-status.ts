import { SizingLevel, type SizingStatus } from "@/gen/dotcore/model/v1/deployment_pb";

/** How far a sizing is established, as the filter and badges name it. */
export type SizingLevelKey = "not-sized" | "rough" | "fitted" | "validated";

/**
 * How well the catalog sizes a configuration on one hardware class, as the server answers it: the
 * level, the engine release the sizing was established on, and whether it is reused on another
 * release unchecked.
 */
export interface SizingStatusView {
  carriedOver: boolean;
  /** The release the sizing was established on; absent when not sized or the evidence names none. */
  establishedOnReleaseId?: string;
  level: SizingLevelKey;
}

/** A sizing status on one hardware class, with the class's display name. */
export interface ClassSizingStatus {
  displayName: string;
  hardwareClassId: string;
  status: SizingStatusView;
}

/** The levels in filter order, weakest first, with the values the Sizing filter carries. */
export const sizingLevels: readonly { label: string; value: SizingLevelKey }[] = [
  { label: "Not sized", value: "not-sized" },
  { label: "Rough", value: "rough" },
  { label: "Fitted", value: "fitted" },
  { label: "Validated", value: "validated" },
];

/** The levels the "Sized only" preset keeps: every level but not sized. */
export const sizedOnlyLevels: readonly SizingLevelKey[] = ["rough", "fitted", "validated"];

/** Reads the server's answer; undefined when it names no level. */
export function sizingStatusView(status: SizingStatus | undefined): SizingStatusView | undefined {
  const level = status && sizingLevelKey(status.level);
  if (!status || !level) return undefined;

  return {
    carriedOver: status.carriedOver,
    establishedOnReleaseId: status.establishedOnEngineReleaseId || undefined,
    level,
  };
}

/** Reads a level the server answers; undefined when it names none. */
export function sizingLevelKey(level: SizingLevel): SizingLevelKey | undefined {
  return levelKeys[level];
}

/**
 * The least established of the statuses, for a profile read over several hardware classes: a
 * sizing reused on another release ranks below the same level established on this one.
 */
export function weakestSizing(statuses: readonly SizingStatusView[]): SizingStatusView | undefined {
  return [...statuses].sort((left, right) => rank(left) - rank(right))[0];
}

/** The badge a profile row shows: "Not sized", "Rough" or "Carried over"; none when fitted or validated. */
export function sizingBadge(status: SizingStatusView): string | undefined {
  if (status.level === "not-sized") return "Not sized";
  if (status.level === "rough") return "Rough";
  return status.carriedOver ? "Carried over" : undefined;
}

/** A status in full, such as "Fitted on llama-cpp-2026-11-26" or "Validated, carried over". */
export function sizingStatusText(status: SizingStatusView): string {
  const label = sizingLevels.find(({ value }) => value === status.level)?.label ?? status.level;
  if (status.level === "not-sized") return label;

  const established = status.establishedOnReleaseId ? ` on ${status.establishedOnReleaseId}` : "";
  return `${label}${established}${status.carriedOver ? ", carried over" : ""}`;
}

const levelKeys: Partial<Record<SizingLevel, SizingLevelKey>> = {
  [SizingLevel.NOT_SIZED]: "not-sized",
  [SizingLevel.ROUGH]: "rough",
  [SizingLevel.FITTED]: "fitted",
  [SizingLevel.VALIDATED]: "validated",
};

function rank({ carriedOver, level }: SizingStatusView): number {
  if (level === "not-sized") return 0;
  if (level === "rough") return 1;
  if (carriedOver) return 2;
  return level === "fitted" ? 3 : 4;
}
