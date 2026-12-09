import { sizingLevelKey } from "@/features/models/profiles/sizing-status";
import type { SizingStatus } from "@/gen/dotcore/model/v1/deployment_pb";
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
  /** Whether the configuration is not sized on the class with this release. */
  notSized: boolean;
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
      notSized: isNotSized(choice.sizingStatus),
      version: choice.engineVersion,
    })),
    resolvedId: estimate.resolvedEngineReleaseId,
  };
}

/** How a picked release reads: its version, then "not sized" where it applies. */
export function engineReleaseChoiceLabel(choice: EngineReleaseChoice): string {
  return choice.notSized ? `${choice.version} · not sized` : choice.version;
}

/** How a release reads in the picker: its version and upstream date, then "not sized" where it applies. */
export function engineReleaseOptionLabel(choice: EngineReleaseChoice): string {
  const release = `${choice.version} · ${choice.releasedOn}`;
  return choice.notSized ? `${release} · not sized` : release;
}

// A choice the server names no level for reads as not sized.
function isNotSized(status: SizingStatus | undefined): boolean {
  const level = status && sizingLevelKey(status.level);
  return !level || level === "not-sized";
}
