import { createElement } from "react";
import { Outlet } from "react-router-dom";

import { ConsolePageErrorBoundary, ConsoleRootErrorBoundary } from "@/app/console-error-page";
import { ConsoleLayout } from "@/app/console-layout";
import { ApiKeysPage } from "@/features/api-keys/api-keys-page";
import { AppCatalogPage } from "@/features/applications/app-catalog-page";
import { ApplicationsPage } from "@/features/applications/applications-page";
import { ApplicationsSection } from "@/features/applications/applications-section";
import { ChatPage } from "@/features/chat/chat-page";
import { ConsoleRootRedirect } from "@/features/get-started/console-root-redirect";
import { GetStartedPage } from "@/features/get-started/get-started-page";
import { RouteRequestStatsPage } from "@/features/inference-routes/route-request-stats-page";
import { RoutesPage } from "@/features/inference-routes/routes-page";
import { MachinesPage } from "@/features/machines/machines-page";
import { ModelCatalogPage } from "@/features/models/catalog/model-catalog-page";
import { DeploymentRequestStatsPage } from "@/features/models/deployed/deployment-request-stats-page";
import { ModelsPage } from "@/features/models/deployed/models-page";
import { CoverageView } from "@/features/models/maintainer/maintainer-grid";
import { MaintainerPage } from "@/features/models/maintainer/maintainer-page";
import {
  EnginesView,
  RecommendationsView,
  SizingWorkView,
} from "@/features/models/maintainer/maintainer-views";
import { SharesPage } from "@/features/models/sharing/shares-page";
import { OverviewPage } from "@/features/overview/overview-page";
import { PreferencesPage } from "@/features/preferences/preferences-page";
import { SchedulingPage } from "@/features/scheduling/scheduling-page";
import { SettingsPage } from "@/features/settings/settings-page";

/** The console's route table: the console layout around every feature page. */
export const routes = [
  {
    element: createElement(ConsoleLayout),
    ErrorBoundary: ConsoleRootErrorBoundary,
    children: [
      {
        element: createElement(Outlet),
        ErrorBoundary: ConsolePageErrorBoundary,
        children: [
          {
            path: "/",
            element: createElement(ConsoleRootRedirect),
          },
          {
            path: "/overview",
            element: createElement(OverviewPage),
          },
          {
            path: "/get-started",
            element: createElement(GetStartedPage),
          },
          {
            path: "/models",
            children: [
              {
                index: true,
                element: createElement(ModelsPage),
              },
              {
                path: "scheduling",
                element: createElement(SchedulingPage),
              },
              {
                path: "shares",
                element: createElement(SharesPage),
              },
              {
                path: "catalog",
                element: createElement(ModelCatalogPage),
              },
              {
                path: ":modelDeploymentId/requests",
                element: createElement(DeploymentRequestStatsPage),
              },
              {
                path: "maintainer",
                element: createElement(MaintainerPage),
                children: [
                  {
                    index: true,
                    element: createElement(SizingWorkView),
                  },
                  {
                    path: "engines",
                    element: createElement(EnginesView),
                  },
                  {
                    path: "recommendations",
                    element: createElement(RecommendationsView),
                  },
                  {
                    path: "coverage",
                    element: createElement(CoverageView),
                  },
                ],
              },
            ],
          },
          {
            path: "/routes",
            element: createElement(RoutesPage),
          },
          {
            path: "/routes/:inferenceRouteId/requests",
            element: createElement(RouteRequestStatsPage),
          },
          {
            path: "/chat",
            element: createElement(ChatPage),
          },
          {
            path: "/machines",
            element: createElement(MachinesPage),
          },
          {
            path: "/preferences",
            element: createElement(PreferencesPage),
          },
          {
            path: "/settings",
            element: createElement(SettingsPage),
          },
          {
            path: "/api-keys",
            element: createElement(ApiKeysPage),
          },
          {
            path: "/apps",
            element: createElement(ApplicationsSection),
            children: [
              {
                index: true,
                element: createElement(ApplicationsPage),
              },
              {
                path: "catalog",
                element: createElement(AppCatalogPage),
              },
            ],
          },
        ],
      },
    ],
  },
];
