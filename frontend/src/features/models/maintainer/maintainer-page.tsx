import { useEffect, useMemo, useState } from "react";
import { Link } from "react-router-dom";

import { useClients } from "@/api/clients";
import { readEngineCatalog } from "@/api/model-client";
import { Notice } from "@/components/ui/notice";
import { PageHeader, PageHeaderHeading } from "@/components/ui/page-header";
import { MaintainerSectionIcon } from "@/components/ui/section-icons";
import { Status } from "@/components/ui/status";
import { EMPTY_ENGINE_CATALOG, type EngineCatalog } from "@/domain/engine-catalog";
import { useSharedModelsPolling } from "@/features/models/polling/models-polling-context";
import { projectModelRows } from "@/features/models/profiles/model-row";
import {
  catalogLocation,
  catalogSizingView,
} from "@/features/models/profiles/profile-availability";
import { defaultMemoryBasis } from "@/features/models/profiles/profile-compatibility";
import {
  allModels,
  useProfileCompatibility,
} from "@/features/models/profiles/use-profile-compatibility";
import { type HardwareClass } from "@/gen/dotcore/catalog/v1/hardware_class_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { useDeveloperSettings } from "@/hooks/use-developer-settings";

import { engineStanding } from "./engine-standing";
import { EngineStandingTable } from "./engine-standing-table";

/**
 * The Maintainer page: what the people who maintain the catalog look at, starting with where each
 * engine release stands. It shows only while the maintainer view preference is on.
 */
export function MaintainerPage() {
  const { maintainerViewEnabled } = useDeveloperSettings();

  return (
    <div className="min-w-0">
      <div className="flex w-full flex-col gap-6">
        <PageHeader>
          <PageHeaderHeading icon={MaintainerSectionIcon}>Maintainer</PageHeaderHeading>
        </PageHeader>
        {maintainerViewEnabled ? (
          <MaintainerContent />
        ) : (
          <Notice role="status">
            The maintainer view is off. Turn on Show maintainer view in{" "}
            <Link className="underline" to="/preferences">
              Preferences
            </Link>
            .
          </Notice>
        )}
      </div>
    </div>
  );
}

function MaintainerContent() {
  const { modelClient: client } = useClients();
  const { error: pollingError, snapshot } = useSharedModelsPolling();
  const loadingFeedbackVisible = useDelayedLoading(!snapshot);
  const [engines, setEngines] = useState<EngineCatalog>();
  const [hardwareClasses, setHardwareClasses] = useState<HardwareClass[]>();
  const readProfileCompatibility = client.model.listModelProfileCompatibility;
  const listProfileCompatibility = useMemo(
    () =>
      readProfileCompatibility
        ? (modelId: string) => readProfileCompatibility(modelId === allModels ? {} : { modelId })
        : undefined,
    [readProfileCompatibility],
  );
  const siteCompatibility = useProfileCompatibility(listProfileCompatibility, allModels, true);

  useEffect(() => {
    void client.catalog
      .listHardwareClasses({})
      .then((response) => setHardwareClasses(response.hardwareClasses))
      .catch(() => setHardwareClasses([]));
  }, [client]);

  useEffect(() => {
    void readEngineCatalog(client.catalog)
      .then(setEngines)
      .catch(() => setEngines(EMPTY_ENGINE_CATALOG));
  }, [client]);

  const standing = useMemo(() => {
    if (!snapshot || !engines) return [];

    const rows = projectModelRows({
      deployments: snapshot.runningModels,
      engineReleaseIds: siteCompatibility.compatibility?.engineReleaseIds,
      engines,
      hardwareClasses: hardwareClasses ?? [],
      estimates: siteCompatibility.estimates.estimates,
      models: snapshot.availableModels,
      sizing: siteCompatibility.compatibility
        ? catalogSizingView(
            siteCompatibility.compatibility,
            siteCompatibility.sizing,
            catalogLocation(undefined, []),
            undefined,
            defaultMemoryBasis,
          )
        : undefined,
    });

    return engineStanding(engines, snapshot.availableModels, rows);
  }, [engines, hardwareClasses, siteCompatibility, snapshot]);

  if (pollingError) {
    return (
      <Notice role="alert" tone="destructive">
        {pollingError}
      </Notice>
    );
  }

  if (!snapshot || !engines || loadingFeedbackVisible) {
    return loadingFeedbackVisible ? <Status>Loading engine releases…</Status> : null;
  }

  return standing.length ? (
    <EngineStandingTable rows={standing} />
  ) : (
    <Notice role="status">No engine releases are available.</Notice>
  );
}
