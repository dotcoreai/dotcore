import { type SizingStatusView, sizingStatusView } from "@/features/models/profiles/sizing-status";
import type { HardwareClassResourceEstimate } from "@/gen/dotcore/model/v1/service_pb";

/**
 * The engine releases a configuration can run on one hardware class, as the server answers them
 * with an estimate, and the one it runs when a launch names none.
 */
export interface EngineReleaseChoices {
  /** In the server's order, newest first. */
  choices: readonly EngineReleaseChoice[];
  /** The release the configuration runs when a launch names none. */
  resolvedId: string;
}

/** One engine release a configuration can run, with what an operator needs to pick it. */
export interface EngineReleaseChoice {
  engineReleaseId: string;
  /** UTC calendar date of the upstream commit the release pins, as YYYY-MM-DD. */
  releasedOn: string;
  /** Whether the configuration has no sizing of its own on the class with this release. */
  unsized: boolean;
  version: string;
}

/** Reads the choices of an estimate's hardware class; undefined when it answers none. */
export function engineReleaseChoices(
  estimate: HardwareClassResourceEstimate | undefined,
): EngineReleaseChoices | undefined {
  if (!estimate?.resolvedEngineReleaseId) return undefined;

  return {
    choices: estimate.engineReleaseChoices.map((choice) => ({
      engineReleaseId: choice.engineReleaseId,
      releasedOn: choice.releasedOn,
      unsized: isUnsized(sizingStatusView(choice.sizingStatus)),
      version: choice.engineVersion,
    })),
    resolvedId: estimate.resolvedEngineReleaseId,
  };
}

/** How a picked release reads: its version, then "unsized" where it applies. */
export function engineReleaseChoiceLabel(choice: EngineReleaseChoice): string {
  return choice.unsized ? `${choice.version} · unsized` : choice.version;
}

/** How a release reads in the picker: its version and upstream date, then "unsized" where it applies. */
export function engineReleaseOptionLabel(choice: EngineReleaseChoice): string {
  const release = `${choice.version} · ${choice.releasedOn}`;
  return choice.unsized ? `${release} · unsized` : release;
}

// Carried over sizing and no sizing are both sizing the configuration doesn't have of its own.
function isUnsized(status: SizingStatusView | undefined): boolean {
  return !status || status.level === "not-sized" || status.carriedOver;
}
