import { useEffect, useState } from "react";
import { Link, NavLink, Outlet } from "react-router-dom";

import { useClients } from "@/api/clients";
import { readEngineCatalog } from "@/api/model-client";
import { Notice } from "@/components/ui/notice";
import { PageHeader, PageHeaderHeading } from "@/components/ui/page-header";
import { MaintainerSectionIcon } from "@/components/ui/section-icons";
import { Status } from "@/components/ui/status";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { useDeveloperSettings } from "@/hooks/use-developer-settings";
import { cn } from "@/lib/utils";

import { type CatalogSupport, projectCatalogSupport } from "./catalog-support";

/**
 * The Maintainer page: what the people who maintain the catalog look at, one view per tab, each
 * drawing the catalog's support answer. It shows only while the maintainer view preference is on.
 */
export function MaintainerPage() {
  const { maintainerViewEnabled } = useDeveloperSettings();

  return (
    <div className="min-w-0">
      <div className="flex w-full flex-col gap-4">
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
  const [support, setSupport] = useState<CatalogSupport>();
  const [error, setError] = useState<string>();
  const loadingFeedbackVisible = useDelayedLoading(!support && !error);

  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    void Promise.all([
      client.model.listCatalogSupport({}, { signal }),
      readEngineCatalog(client.catalog, signal),
      client.catalog.listHardwareClasses({}, { signal }),
      client.catalog.listModels({}, { signal }),
    ])
      .then(([answer, engines, { hardwareClasses, parentHardwareClassIds }, { models }]) =>
        setSupport(
          projectCatalogSupport({
            engines,
            hardwareClasses,
            models,
            parentHardwareClassIds,
            support: answer,
          }),
        ),
      )
      .catch((reason: unknown) => {
        if (!signal.aborted) {
          setError(
            `Couldn't read the catalog: ${reason instanceof Error ? reason.message : String(reason)}`,
          );
        }
      });
    return () => controller.abort();
  }, [client]);

  return (
    <>
      <nav aria-label="Maintainer views" className="flex gap-0.5 border-b border-border">
        {maintainerTabs.map(({ label, path }) => (
          <NavLink
            className={({ isActive }) =>
              cn(
                "-mb-px border-b-2 border-transparent px-2 pt-2 pb-2.5 text-[13.5px] whitespace-nowrap text-muted-foreground sm:px-3 hover:text-foreground focus-visible:rounded-sm",
                isActive && "border-primary font-semibold text-foreground",
              )
            }
            end
            key={path}
            to={path}
          >
            {label}
          </NavLink>
        ))}
      </nav>
      {error ? (
        <Notice role="alert" tone="destructive">
          {error}
        </Notice>
      ) : support ? (
        <Outlet context={support} />
      ) : loadingFeedbackVisible ? (
        <Status>Loading the catalog…</Status>
      ) : null}
    </>
  );
}

// The views in tab order, by their path under the page.
const maintainerTabs: readonly { label: string; path: string }[] = [
  { label: "Sizing", path: "/models/maintainer" },
  { label: "Engines", path: "/models/maintainer/engines" },
  { label: "Recommendations", path: "/models/maintainer/recommendations" },
  { label: "Coverage", path: "/models/maintainer/coverage" },
];
