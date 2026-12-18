import type { ReactNode } from "react";

import type { DataTableUiDefinition } from "@/components/data-table/data-table";
import { Tags } from "@/components/data-table/data-table-cells";
import { ResourceMarker } from "@/components/ui/resource-marker";
import { StatusBadge } from "@/components/ui/status-badge";
import { requestKindsLabel } from "@/domain/request-kinds";
import { modelInspectorPanelId } from "@/features/models/inspector/model-inspector-panel";
import {
  engineKindLabel,
  type ModelRow,
  type ProfileRow,
  speculativeDefaultMethod,
} from "@/features/models/profiles/model-row";
import {
  type CatalogTableModel,
  type TableModelRow,
} from "@/features/models/profiles/model-table-model";
import {
  ContextValue,
  DeprecatedBadge,
  IntelligenceValue,
  MemoryValue,
  ProfileNameCell,
} from "@/features/models/profiles/profile-cells";
import {
  deprecatedFieldUi,
  profileFieldUi,
  type ProfileStatus,
  runsOnFieldUi,
  sizingFieldUi,
} from "@/features/models/profiles/profile-fields";
import { formatCount } from "@/lib/format";

import {
  type CatalogColumnId,
  catalogPlainViewCodec,
  type CatalogPredicateField,
  catalogRunsOnTableDefinition,
  catalogTableDefinition,
  catalogViewCodec,
} from "./catalog-view-state";

/**
 * The model catalog as a rendered data table: models expanding into their matching profiles, with
 * the model's intelligence score, memory, maximum context and total context metrics, engine and quantization tags, and a
 * placeholder for memory while estimates load.
 */
export const catalogTableUi: DataTableUiDefinition<
  ModelRow,
  ProfileRow,
  CatalogColumnId,
  CatalogPredicateField,
  CatalogTableModel
> = {
  child: {
    id: (profile) => profile.profileId,
    name: (profile) => profile.displayName,
    noun: { one: "profile", other: "profiles" },
  },
  codec: catalogPlainViewCodec,
  columns: {
    engine: {
      cell: (row) => <Tags values={row.engineKinds.map(engineKindLabel)} />,
      childCell: (profile) => <Tags values={profile.engineKinds.map(engineKindLabel)} />,
    },
    // A score belongs to the model: profile rows leave the cell empty, and so does an unscored model.
    intelligence: {
      cell: ({ row }) => <IntelligenceValue score={row.referenceScore} />,
    },
    // A licence belongs to the model: profile rows leave the cell empty, and so does an undeclared one.
    license: {
      cell: ({ row }) => (row.licenseId ? <Tags values={[row.licenseId]} /> : null),
    },
    maximumContext: {
      cell: (row) => <ContextValue context={row.maximumContext} />,
      childCell: (profile) => <ContextValue context={profile.maximumContext} />,
    },
    memory: {
      cell: (row, table) => <MemoryValue memory={row.memory} pending={table.memoryPending} />,
      childCell: (profile, table) => (
        <MemoryValue
          fit={table.showFit ? profile.fit : undefined}
          memory={profile.memory}
          pending={table.memoryPending}
          sizing={profile.sizing?.level}
          unsupported={Boolean(profile.scenarioUnsupported)}
        />
      ),
    },
    model: {
      cell: modelCell,
      childCell: (profile, table) => (
        <ProfileNameCell profile={profile} status={scenarioStatus(profile, table)} />
      ),
    },
    quantization: {
      cell: (row) => <Tags mono values={row.quantizations} />,
      childCell: (profile) => (
        <Tags mono values={profile.quantization ? [profile.quantization] : []} />
      ),
    },
    totalContext: {
      cell: (row) => <ContextValue context={row.totalContext} />,
      childCell: (profile) => <ContextValue context={profile.totalContext} />,
    },
    // A model lists the methods it offers; a profile shows its default method, or "Off".
    speculative: {
      cell: ({ row }) => <Tags values={row.speculativeMethods} />,
      childCell: (profile) => (
        <Tags values={speculativeDefaultMethod(profile.speculativeOptions)} />
      ),
    },
  },
  definition: catalogTableDefinition,
  fields: {
    ...profileFieldUi,
    deprecated: deprecatedFieldUi,
    runsOn: runsOnFieldUi,
    sizing: sizingFieldUi,
  },
  label: "Model catalog",
  noun: { one: "model", other: "models" },
  panelId: modelInspectorPanelId,
};

/**
 * The Catalog table of a site whose read evaluated model execution targets: with Runs on, and a
 * view that starts with its chip.
 */
export const catalogRunsOnTableUi: typeof catalogTableUi = {
  ...catalogTableUi,
  codec: catalogViewCodec,
  definition: catalogRunsOnTableDefinition,
};

function modelCell(row: TableModelRow): ReactNode {
  const { row: model } = row;
  // A model whose profiles filters hide reads "3 of 6 profiles"; removing the filter shows the rest.
  const profiles = row.hiddenChildCount
    ? `${row.children.length} of ${formatCount(model.profileCount, "profile")}`
    : formatCount(model.profileCount, "profile");
  // The roll-up counts the model's profiles the catalog sizes at any level, whatever the filters.
  const sized =
    model.sizedProfileCount === undefined
      ? ""
      : `${model.sizedProfileCount} of ${model.profileCount} sized`;
  return (
    <>
      <div className="flex flex-wrap items-center gap-1.5 text-sm font-semibold">
        <span>
          <ResourceMarker colorKey={model.colorKey} />
          {model.displayName}
        </span>
        {model.runningStatus ? <StatusBadge status={model.runningStatus} /> : null}
        {model.deprecated ? <DeprecatedBadge /> : null}
      </div>
      <div className="mt-0.5 text-xs text-muted-foreground">
        {[
          model.supportsVision ? "Vision" : "",
          requestKindsLabel(model.requestKinds),
          profiles,
          sized,
        ]
          .filter(Boolean)
          .join(" · ")}
      </div>
    </>
  );
}

// Why a profile can't serve the scenario, everywhere or on the selected machine's hardware.
function scenarioStatus(profile: ProfileRow, table: CatalogTableModel): ProfileStatus | undefined {
  if (table.memoryPending) return undefined;

  const text =
    profile.scenarioUnsupported ??
    (table.showFit && profile.fit?.fit === "unsupported" ? profile.fit.reason : undefined);
  return text ? { text, tone: "blocked" } : undefined;
}
