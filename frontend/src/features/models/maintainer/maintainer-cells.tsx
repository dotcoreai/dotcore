import { StarIcon } from "lucide-react";
import type { ReactNode } from "react";

import { Badge, badgeVariants } from "@/components/ui/badge";
import { StatusBadge } from "@/components/ui/status-badge";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { engineKindLabel } from "@/features/models/profiles/model-row";
import {
  type SizingLevelKey,
  sizingLevelLabel,
  sizingLevels,
} from "@/features/models/profiles/sizing-status";
import type { LifecycleTone, StatusProjection } from "@/lib/status-projection";
import { cn } from "@/lib/utils";

import {
  type ClassPath,
  type EngineReleaseSupport,
  type RecommendationEntrySupport,
  type RecommendationListSupport,
  type ReleaseRole,
  type ReleaseSetup,
  type SupportRow,
} from "./catalog-support";

/** A row's place in the work order, or a dash when it needs no work. */
export function RankCell({ row }: { row: SupportRow }) {
  return row.workRank ? (
    <span className="font-mono text-xs text-muted-foreground tabular-nums">{row.workRank}</span>
  ) : (
    <Dash />
  );
}

/** A model and one of its profiles by name; the model leads. */
export function RowNameCell({ row }: { row: { modelName: string; profileName: string } }) {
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

/** A row's or setup's sizing level; the tooltip says on which release and when it was sized. */
export function SizingLevelCell({
  row,
}: {
  row: Pick<SupportRow, "establishedOnVersion" | "level" | "sizingDate">;
}) {
  return row.level === "not-sized" ? (
    <LevelBadge level={row.level} />
  ) : (
    <Tooltip>
      <TooltipTrigger className={cn(tooltipTriggerClass, "rounded-full")}>
        <LevelBadge level={row.level} />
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

/** A Sizing view group's band: the sizing level its rows share, and how many show. */
export function WorkReasonCell({ count, title }: { count: number; title: string }) {
  return (
    <span className="flex items-center gap-2 whitespace-nowrap">
      <span className="text-[12.5px] font-semibold text-foreground">{title}</span>
      <span className="tabular-nums">{count}</span>
    </span>
  );
}

/** The engine release a row runs, whether its configuration pins it, and its engine. */
function EngineReleaseCell({ row }: { row: SupportRow }) {
  return (
    <div>
      <span className="font-mono text-xs">{row.engineReleaseId}</span>
      <Meta items={[engineKindLabel(row.engineLineId), row.pinned && "pinned"]} />
    </div>
  );
}

/** An engine line as the Engines view's band: its name and the sizing work left across its releases. */
export function EngineLineCell({ releases }: { releases: readonly EngineReleaseSupport[] }) {
  const counts = sumLevelCounts(releases);
  return (
    <span className="flex items-center gap-2 whitespace-nowrap">
      <span className="text-[12.5px] font-semibold text-foreground">
        {releases[0]?.engineLineName}
      </span>
      <WorkCounts counts={counts} />
    </span>
  );
}

/**
 * A live engine release as the Engines view's parent row, on one line: version, role, upstream date
 * and how many of the setups that run it are not sized or rough. The tooltip adds its identifier,
 * age and the models that pin it.
 */
export function EngineReleaseRowCell({ release }: { release: EngineReleaseSupport }) {
  const age = release.releasedOn ? ageInDays(release.releasedOn) : undefined;
  return (
    <Tooltip>
      <TooltipTrigger className="flex items-center gap-2.5 rounded-sm text-left whitespace-nowrap outline-none focus-visible:ring-2 focus-visible:ring-ring/50">
        <span className="font-mono text-[12.5px] font-semibold">{release.version}</span>
        <Badge variant="outline">{roleLabels[release.role]}</Badge>
        <span className="text-[12.5px] text-muted-foreground">{release.releasedOn}</span>
        {release.setups.length ? (
          <WorkCounts counts={release.levelCounts} />
        ) : (
          <span className="text-[12.5px] text-muted-foreground">No profiles</span>
        )}
      </TooltipTrigger>
      <TooltipContent className="flex-col items-start gap-0.5 text-left">
        <span>
          {release.engineReleaseId}
          {age !== undefined ? `, ${age} ${age === 1 ? "day" : "days"} old` : ""}
        </span>
        {release.pinnedBy.length ? <span>Pinned by {release.pinnedBy.join(", ")}</span> : null}
      </TooltipContent>
    </Tooltip>
  );
}

/** A setup's model and profile, as a release's child row name. */
export function SetupModelCell({ setup }: { setup: ReleaseSetup }) {
  return <RowNameCell row={setup} />;
}

/** A setup's hardware class, and whether it pins the release; the configuration is in the tooltip. */
export function SetupClassCell({ setup }: { setup: ReleaseSetup }) {
  return (
    <span className="flex items-center gap-1.5 whitespace-nowrap">
      <Tooltip>
        <TooltipTrigger className={tooltipTriggerClass}>{setup.hardwareClassName}</TooltipTrigger>
        <TooltipContent>
          <span className="font-mono">{setup.configurationId}</span>
        </TooltipContent>
      </Tooltip>
      {setup.pinnedHere ? <Badge variant="outline">pinned here</Badge> : null}
    </span>
  );
}

/** A declared recommendation list as the Recommendations view's parent row. */
export function ListCell({ list }: { list: RecommendationListSupport }) {
  return (
    <div className="flex flex-col gap-0.5">
      <span className="font-semibold">{list.hardwareClassName}</span>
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

/** The distinct sizing levels of the rows an entry resolves to. */
export function EntrySizingCell({ entry }: { entry: RecommendationEntrySupport }) {
  const levels = [...new Set(entry.rows.map(({ level }) => level))];
  return levels.length ? (
    <div className="flex flex-col items-start gap-1">
      {levels.map((level) => (
        <LevelBadge key={level} level={level} />
      ))}
    </div>
  ) : (
    <Dash />
  );
}

/**
 * A sizing level as a compact square in its tone, for a grid: a letter for the level, muted when
 * the sizing comes from another place, and starred when recommended. It opens its tooltip on hover
 * and focus.
 */
export function SizingSquare({
  label,
  level,
  muted,
  recommended,
  tooltip,
}: {
  /** The square's accessible name. */
  label: string;
  level: SizingLevelKey;
  muted: boolean;
  recommended: boolean;
  tooltip: ReactNode;
}) {
  return (
    <Tooltip>
      <TooltipTrigger
        aria-label={label}
        className={cn(
          badgeVariants({ variant: levelTones[level] }),
          "relative size-control-xs overflow-visible rounded-sm p-0 text-[11px] font-bold outline-none focus-visible:ring-2 focus-visible:ring-ring/50",
          muted && "opacity-60",
        )}
      >
        {levelLetters[level]}
        {recommended ? (
          <StarIcon
            aria-hidden="true"
            className="absolute -top-1 -right-1 size-2.5! fill-current text-success-foreground"
          />
        ) : null}
      </TooltipTrigger>
      <TooltipContent className="flex-col items-start gap-0.5 text-left">{tooltip}</TooltipContent>
    </Tooltip>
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

function LevelBadge({ level }: { level: SizingLevelKey }) {
  return <StatusBadge status={sizingLevelStatus(level)} />;
}

// How far a sizing is established reads as a status: the weaker, the more it calls for work.
function sizingLevelStatus(level: SizingLevelKey): StatusProjection {
  return { label: sizingLevelLabel(level), tone: levelTones[level] };
}

// How many setups are not sized and rough, the levels that still call for work.
function WorkCounts({ counts }: { counts: Readonly<Record<SizingLevelKey, number>> }) {
  return (
    <span className="text-[12.5px] text-muted-foreground">
      <span className="font-semibold text-foreground">{counts["not-sized"]}</span> not sized ·{" "}
      <span className="font-semibold text-foreground">{counts.rough}</span> rough
    </span>
  );
}

// Where and when a sizing was established.
function establishment({
  establishedOnVersion,
  sizingDate,
}: Pick<SupportRow, "establishedOnVersion" | "sizingDate">): string {
  const release = establishedOnVersion ? `Sized on ${establishedOnVersion}` : "Sized";
  return sizingDate ? `${release} · ${sizingDate}` : release;
}

// The setups of several releases counted by sizing level.
function sumLevelCounts(releases: readonly EngineReleaseSupport[]): Record<SizingLevelKey, number> {
  const counts = Object.fromEntries(sizingLevels.map(({ value }) => [value, 0])) as Record<
    SizingLevelKey,
    number
  >;
  for (const release of releases) {
    for (const { value } of sizingLevels) counts[value] += release.levelCounts[value];
  }
  return counts;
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

const levelTones: Record<SizingLevelKey, LifecycleTone> = {
  fitted: "info",
  "not-sized": "destructive",
  rough: "warning",
};

const levelLetters: Record<SizingLevelKey, string> = {
  fitted: "F",
  "not-sized": "–",
  rough: "R",
};

const roleLabels: Record<ReleaseRole, string> = {
  candidate: "Candidate",
  default: "Default",
  pinned: "Pinned",
};
