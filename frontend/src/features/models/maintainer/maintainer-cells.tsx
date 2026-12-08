import { Fragment, type ReactNode } from "react";

import { Badge } from "@/components/ui/badge";
import { StatusBadge } from "@/components/ui/status-badge";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { engineKindLabel } from "@/features/models/profiles/model-row";
import { type SizingLevelKey, sizingLevels } from "@/features/models/profiles/sizing-status";
import type { LifecycleTone, StatusProjection } from "@/lib/status-projection";
import { cn } from "@/lib/utils";

import {
  type ClassPath,
  type EngineReleaseSupport,
  type ModelSupport,
  type RecommendationEntrySupport,
  type RecommendationListSupport,
  type ReleaseRole,
  type ReleaseSetup,
  type SetupStatus,
  type SupportRow,
  type SupportSizing,
  workCounts,
} from "./catalog-support";

/** A row's place in the work order, or a dash when it needs no work. */
export function RankCell({ row }: { row: SupportRow }) {
  return row.workRank ? (
    <span className="font-mono text-xs text-muted-foreground tabular-nums">{row.workRank}</span>
  ) : (
    <Dash />
  );
}

/** The sizing work a row needs next; the Sizing cell names the release a re-check is on. */
export function NextStepCell({ row }: { row: SupportRow }) {
  return row.nextStep === "none" ? (
    <Dash />
  ) : (
    <span className="font-medium">{stepLabels[row.nextStep]}</span>
  );
}

/** A row's configuration and the hardware class it is on. */
export function ConfigurationCell({ row }: { row: SupportRow }) {
  return (
    <div className="min-w-36 whitespace-normal">
      <span className="font-mono text-xs font-semibold">{row.configurationId}</span>
      <span className="block text-xs text-muted-foreground">
        on <ClassName path={row.hardwareClassPath} />
      </span>
    </div>
  );
}

/** A row by name: the model, then its profile. */
export function RowNameCell({ row }: { row: SupportRow }) {
  return (
    <span className="whitespace-normal">
      <span className="font-semibold">{row.modelName}</span>
      <span className="text-muted-foreground"> · </span>
      {row.profileName}
    </span>
  );
}

/** A row's hardware class by its name. */
export function ClassCell({ row }: { row: SupportRow }) {
  return <span className="whitespace-nowrap">{row.hardwareClassName}</span>;
}

/** The engine a row runs; the tooltip gives the release's version and whether it is pinned. */
export function EngineCell({ row }: { row: SupportRow }) {
  return (
    <Tooltip>
      <TooltipTrigger className={tooltipTriggerClass}>{row.engineLineName}</TooltipTrigger>
      <TooltipContent>
        {row.engineLineName} {row.engineVersion}
        {row.pinned ? " · pinned" : ""}
      </TooltipContent>
    </Tooltip>
  );
}

/** A row's sizing level; the tooltip says on which release and when it was sized. */
export function SizingLevelCell({ row }: { row: SupportRow }) {
  return row.sizing.level === "not-sized" ? (
    <LevelBadge sizing={row.sizing} />
  ) : (
    <Tooltip>
      <TooltipTrigger className={cn(tooltipTriggerClass, "rounded-full")}>
        <LevelBadge sizing={row.sizing} />
      </TooltipTrigger>
      <TooltipContent>{establishment(row)}</TooltipContent>
    </Tooltip>
  );
}

/** The lists a row is recommended in, by use case and position. */
export function RecommendedPlacesCell({ row }: { row: SupportRow }) {
  const places = [
    ...new Set(row.recommendedIn.map(({ position, useCase }) => `${useCase} #${position}`)),
  ];
  return places.length ? <span className="whitespace-nowrap">{places.join(", ")}</span> : <Dash />;
}

/** A Sizing view group's band: why its rows need work, and how many show. */
export function WorkReasonCell({ count, title }: { count: number; title: string }) {
  return (
    <span className="flex items-center gap-2 whitespace-nowrap">
      <span className="text-[12.5px] font-semibold text-foreground">{title}</span>
      <span className="tabular-nums">{count}</span>
    </span>
  );
}

/** The engine release a row runs, whether its configuration pins it, and its engine. */
export function EngineReleaseCell({ row }: { row: SupportRow }) {
  return (
    <div>
      <span className="font-mono text-xs">{row.engineReleaseId}</span>
      <Meta items={[engineKindLabel(row.engineLineId), row.pinned && "pinned"]} />
    </div>
  );
}

/** A row's sizing level, with a re-check on the release it runs when it was sized on another one. */
export function SizingCell({ row }: { row: SupportRow }) {
  return (
    <div className="flex flex-col items-start gap-1 whitespace-normal">
      <LevelBadge sizing={row.sizing} />
      {row.needsRecheck ? (
        <span className="text-xs text-muted-foreground">
          re-check on{" "}
          <span className="inline-block font-mono whitespace-nowrap">{row.engineReleaseId}</span>
        </span>
      ) : null}
    </div>
  );
}

/** When the row's sizing was established, or a dash when it isn't sized. */
export function SizingDateCell({ row }: { row: SupportRow }) {
  return row.sizingDate ? (
    <span className="whitespace-nowrap tabular-nums">{row.sizingDate}</span>
  ) : (
    <Dash />
  );
}

/** Where a row is recommended: each use case and position, grouped by the list's hardware class. */
export function RecommendedCell({ row }: { row: SupportRow }) {
  if (!row.recommendedIn.length) return <Dash />;

  const byClass = new Map<string, { path: ClassPath; places: string[] }>();
  for (const { hardwareClassId, hardwareClassPath, position, useCase } of row.recommendedIn) {
    const listed = byClass.get(hardwareClassId) ?? { path: hardwareClassPath, places: [] };
    listed.places.push(`${useCase} #${position}`);
    byClass.set(hardwareClassId, listed);
  }
  return (
    <div className="flex min-w-32 flex-col gap-1 whitespace-normal">
      {[...byClass].map(([hardwareClassId, { path, places }]) => (
        <div key={hardwareClassId}>
          <span className="block">{places.join(", ")}</span>
          <span className="block text-xs text-muted-foreground">
            on <ClassName path={path} />
          </span>
        </div>
      ))}
    </div>
  );
}

/** An engine line as the Engines view's band: its newest release and how many setups are sized on it. */
export function EngineLineCell({ newest }: { newest: EngineReleaseSupport }) {
  return (
    <span className="flex items-center gap-2 whitespace-nowrap">
      <span className="text-[12.5px] font-semibold text-foreground">{newest.engineLineName}</span>
      <span>
        <span className="font-mono">{newest.version}</span> · {sizedCount(newest)}
      </span>
    </span>
  );
}

/**
 * A live engine release as the Engines view's parent row, on one line: version, role, upstream date
 * and how many of its setups are sized on it. The tooltip adds its identifier, age, the models that
 * pin it and how many setups have each status.
 */
export function EngineReleaseRowCell({ release }: { release: EngineReleaseSupport }) {
  const age = release.releasedOn ? ageInDays(release.releasedOn) : undefined;
  return (
    <Tooltip>
      <TooltipTrigger className="flex items-center gap-2.5 rounded-sm text-left whitespace-nowrap outline-none focus-visible:ring-2 focus-visible:ring-ring/50">
        <span className="font-mono text-[12.5px] font-semibold">{release.version}</span>
        <Badge variant="outline">{roleLabels[release.role]}</Badge>
        <span className="text-[12.5px] text-muted-foreground">{release.releasedOn}</span>
        <span className="text-[12.5px] text-muted-foreground">
          <span className="font-semibold text-foreground">
            {release.statusCounts["on-release"]} of {release.setups.length}
          </span>{" "}
          sized
        </span>
      </TooltipTrigger>
      <TooltipContent className="flex-col items-start gap-0.5 text-left">
        <span>
          {release.engineReleaseId}
          {age !== undefined ? `, ${age} ${age === 1 ? "day" : "days"} old` : ""}
        </span>
        {release.pinnedBy.length ? (
          <span>
            {release.role === "next" ? "Already pinned by" : "Pinned by"}{" "}
            {release.pinnedBy.join(", ")}
          </span>
        ) : null}
        <span>{release.statusCounts["on-release"]} sized</span>
        <span>{release.statusCounts["other-release"]} to re-check</span>
        <span>{release.statusCounts["not-sized"]} not sized</span>
      </TooltipContent>
    </Tooltip>
  );
}

/** A setup's model, as a release's child row name. */
export function SetupModelCell({ setup }: { setup: ReleaseSetup }) {
  return <span className="font-semibold whitespace-nowrap">{setup.modelName}</span>;
}

/** A setup's hardware class, and whether it pins the release; the configuration is in the tooltip. */
export function SetupClassCell({ setup }: { setup: ReleaseSetup }) {
  return (
    <span className="flex items-center gap-1.5 whitespace-nowrap">
      <Tooltip>
        <TooltipTrigger className={tooltipTriggerClass}>
          <ClassName path={setup.hardwareClassPath} />
        </TooltipTrigger>
        <TooltipContent>
          <span className="font-mono">{setup.configurationId}</span>
        </TooltipContent>
      </Tooltip>
      {setup.pinnedHere ? <Badge variant="outline">pinned here</Badge> : null}
    </span>
  );
}

/**
 * A setup's status on the release, and its sizing level unless it is not sized. The status tooltip
 * says where and when the sizing was established.
 */
export function SetupStatusCell({ setup }: { setup: ReleaseSetup }) {
  const level = sizingLevels.find(({ value }) => value === setup.level)?.label.toLowerCase();
  const status = (
    <StatusBadge status={{ label: statusLabels[setup.status], tone: statusTones[setup.status] }} />
  );
  return (
    <span className="flex items-center gap-1.5 whitespace-nowrap">
      {setup.status === "not-sized" ? (
        status
      ) : (
        <Tooltip>
          <TooltipTrigger className={cn(tooltipTriggerClass, "rounded-full")}>
            {status}
          </TooltipTrigger>
          <TooltipContent>{establishment(setup)}</TooltipContent>
        </Tooltip>
      )}
      {setup.status === "not-sized" ? null : <Badge variant="outline">{level}</Badge>}
    </span>
  );
}

/** A catalog model as the Models view's parent row: its name and the sizing work its rows wait on. */
export function ModelCell({ model }: { model: ModelSupport }) {
  return (
    <div className="flex flex-col gap-1">
      <span className="font-semibold">{model.displayName}</span>
      <WorkCounts rows={model.rows} />
    </div>
  );
}

/** A declared recommendation list as the Recommendations view's parent row. */
export function ListCell({ list }: { list: RecommendationListSupport }) {
  return (
    <div className="flex flex-col gap-0.5">
      <span className="font-semibold">
        <ClassName path={list.hardwareClassPath} />
      </span>
      <Meta
        items={[
          list.useCase,
          `${list.entries.length} ${list.entries.length === 1 ? "entry" : "entries"}`,
        ]}
      />
    </div>
  );
}

/** An entry's position in its list. */
export function PositionCell({ entry }: { entry: RecommendationEntrySupport }) {
  return (
    <span className="font-mono text-xs text-muted-foreground tabular-nums">{entry.position}</span>
  );
}

/** An entry's model, as the list's child row name. */
export function EntryModelCell({ entry }: { entry: RecommendationEntrySupport }) {
  return <span className="font-semibold whitespace-normal">{entry.modelName}</span>;
}

/** An entry's profile and its identifier. */
export function EntryProfileCell({ entry }: { entry: RecommendationEntrySupport }) {
  return (
    <div className="whitespace-normal">
      <span>{entry.profileName}</span>
      <span className="block font-mono text-xs text-muted-foreground">{entry.profileId}</span>
    </div>
  );
}

/** The engine releases the entry's rows run, each once, with whether a configuration pins it. */
export function EntryEngineCell({ entry }: { entry: RecommendationEntrySupport }) {
  const releases = new Map(entry.rows.map((row) => [row.engineReleaseId, row]));
  return releases.size ? (
    <div className="flex flex-col gap-1">
      {[...releases.values()].map((row) => (
        <EngineReleaseCell key={row.engineReleaseId} row={row} />
      ))}
    </div>
  ) : (
    <Dash />
  );
}

/** The memory minimums an entry's targets compare, or that it has none. */
export function NeedsCell({ entry }: { entry: RecommendationEntrySupport }) {
  return entry.needs.length ? (
    <div className="flex flex-col gap-0.5 whitespace-nowrap">
      {entry.needs.map((need) => (
        <span key={need}>{need}</span>
      ))}
    </div>
  ) : (
    <span className="text-muted-foreground">None</span>
  );
}

/** The context per request an entry declares, in tokens. */
export function ContextCell({ entry }: { entry: RecommendationEntrySupport }) {
  return entry.contextTokensPerRequest === undefined ? (
    <Dash />
  ) : (
    <span className="tabular-nums">{entry.contextTokensPerRequest.toLocaleString("en-US")}</span>
  );
}

/** The distinct sizings of the rows an entry resolves to, with the re-check each one needs. */
export function EntrySizingCell({ entry }: { entry: RecommendationEntrySupport }) {
  const sizings = new Map(
    entry.rows.map(({ sizing }) => [`${sizing.level}/${sizing.onOtherRelease}`, sizing]),
  );
  return sizings.size ? (
    <div className="flex flex-col items-start gap-1">
      {[...sizings].map(([key, sizing]) => (
        <div className="flex items-center gap-1.5 whitespace-nowrap" key={key}>
          <LevelBadge sizing={sizing} />
          {sizing.onOtherRelease ? (
            <span className="text-xs text-muted-foreground">re-check</span>
          ) : null}
        </div>
      ))}
    </div>
  ) : (
    <Dash />
  );
}

/**
 * A class filter value indented under its wider classes, named by what it adds to them. Screen
 * readers get its full name.
 */
export function ClassMenuValue({ label, path }: { label: string; path: ClassPath }) {
  return (
    <>
      <span aria-hidden="true" style={{ paddingLeft: `${(path.length - 1) * 0.875}rem` }}>
        {path.at(-1)}
      </span>
      <span className="sr-only">{label}</span>
    </>
  );
}

// A hardware class after its wider classes, which read muted.
function ClassName({ path }: { path: ClassPath }) {
  return (
    <>
      {path.slice(0, -1).map((name) => (
        <span className="text-muted-foreground" key={name}>
          {name} ›{" "}
        </span>
      ))}
      <span className="text-foreground">{path.at(-1)}</span>
    </>
  );
}

function LevelBadge({ sizing }: { sizing: SupportSizing }) {
  return <StatusBadge status={sizingLevelStatus(sizing.level)} />;
}

// How far a sizing is established reads as a status: the weaker, the more it calls for work.
function sizingLevelStatus(level: SizingLevelKey): StatusProjection {
  return {
    label: sizingLevels.find(({ value }) => value === level)?.label ?? level,
    tone: levelTones[level],
  };
}

// Where and when a sizing was established.
function establishment({
  establishedOnVersion,
  sizingDate,
}: Pick<ReleaseSetup, "establishedOnVersion" | "sizingDate">): string {
  const release = establishedOnVersion ? `Sized on ${establishedOnVersion}` : "Sized";
  return sizingDate ? `${release} · ${sizingDate}` : release;
}

// How many of a release's setups are sized on it, out of all it lists.
function sizedCount(release: EngineReleaseSupport): string {
  return `${release.statusCounts["on-release"]} of ${release.setups.length} sized`;
}

// How many rows wait on each step, over every row whatever the filters show.
function WorkCounts({ rows }: { rows: readonly SupportRow[] }) {
  const counts = workCounts(rows);
  return (
    <Meta
      items={
        counts.length
          ? counts.map(({ count, label, step }) => (
              <Fragment key={step}>
                <span className="font-semibold text-foreground">{count}</span> {label}
              </Fragment>
            ))
          : ["Nothing to do"]
      }
    />
  );
}

// Facts on one line, separated by dots; empty ones are left out.
function Meta({ items }: { items: readonly ReactNode[] }) {
  const shown = items.filter((item) => item !== false && item !== "" && item != null);
  return (
    <span className="flex flex-wrap gap-x-1.5 text-xs text-muted-foreground">
      {shown.map((item, index) => (
        <span
          className={cn(index < shown.length - 1 && "after:ml-1.5 after:content-['·']")}
          key={index}
        >
          {item}
        </span>
      ))}
    </span>
  );
}

function Dash() {
  return <span className="text-muted-foreground">—</span>;
}

function ageInDays(date: string): number | undefined {
  const time = Date.parse(date);
  return Number.isNaN(time) ? undefined : Math.max(0, Math.floor((Date.now() - time) / dayMs));
}

const dayMs = 86_400_000;

const tooltipTriggerClass =
  "rounded-sm text-left outline-none focus-visible:ring-2 focus-visible:ring-ring/50";

const stepLabels = {
  fit: "Fit",
  recheck: "Re-check",
  size: "Size",
} as const;

const levelTones: Record<SizingLevelKey, LifecycleTone> = {
  fitted: "info",
  "not-sized": "destructive",
  rough: "warning",
};

const roleLabels: Record<ReleaseRole, string> = {
  default: "Default",
  next: "Next",
  pinned: "Pinned",
};

const statusLabels: Record<SetupStatus, string> = {
  "not-sized": "Not sized",
  "on-release": "Sized",
  "other-release": "Re-check",
};

const statusTones: Record<SetupStatus, LifecycleTone> = {
  "not-sized": "destructive",
  "on-release": "success",
  "other-release": "warning",
};
