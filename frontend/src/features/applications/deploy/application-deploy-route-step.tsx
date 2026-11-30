import type { RefObject } from "react";

import { Combobox, type ComboboxOption } from "@/components/ui/combobox";
import { projectRouteHealth } from "@/domain/route-projection";
import {
  DeploymentForm,
  DeploymentStepHeading,
} from "@/features/deployments/deployment-form-layout";
import type { InferenceRouteView } from "@/gen/dotcore/inference/v1/routes_pb";
import { fieldError, type FieldMessage } from "@/lib/field-message";

interface ApplicationDeployRouteStepProps {
  disabled: boolean;
  error?: FieldMessage;
  /** Why the routes couldn't be read, while choices wait for a fresh read. */
  loadError?: string;
  onChange: (routeId: string) => void;
  routeRef: RefObject<HTMLInputElement | null>;
  /** The routes the application can link to. */
  routes: readonly InferenceRouteView[];
  /** Whether the route view is current; choices wait for it. */
  routesCurrent: boolean;
  /** The linked route's current view; absent when no route is linked or the route was removed. */
  selectedRoute?: InferenceRouteView;
  selectedRouteId: string;
}

/**
 * The Inference route step of the application deploy dialog, shown when the application takes a
 * route: an optional link to one of the site's chat routes, each listed with its health. The field
 * warns when the linked route serves nothing right now, and says when the routes couldn't be read.
 */
export function ApplicationDeployRouteStep({
  disabled,
  error,
  loadError,
  onChange,
  routeRef,
  routes,
  routesCurrent,
  selectedRoute,
  selectedRouteId,
}: ApplicationDeployRouteStepProps) {
  const options: ComboboxOption[] = routes.flatMap((view) =>
    view.route
      ? [
          {
            detail: projectRouteHealth(view).status.attention ?? "",
            id: view.route.inferenceRouteId,
            label: view.route.name,
            status: projectRouteHealth(view).status,
          },
        ]
      : [],
  );
  if (selectedRouteId && !selectedRoute)
    options.push({ detail: "", disabled: true, id: selectedRouteId, label: "Removed route" });

  return (
    <DeploymentForm>
      <DeploymentStepHeading>Inference route</DeploymentStepHeading>
      <Combobox
        disabled={!routesCurrent || disabled}
        help="Optional. A linked route passes its current name to the application. Without one, the application still reaches the inference API."
        inputRef={routeRef}
        label="Inference route"
        message={
          error ??
          (loadError
            ? fieldError("Couldn't load", loadError)
            : selectedRoute
              ? routeServingWarning(selectedRoute)
              : undefined)
        }
        onValueChange={(routeId) => onChange(routeId ?? "")}
        options={options}
        placeholder="No inference route"
        searchable={false}
        status={!routesCurrent && !loadError ? "Loading routes…" : undefined}
        value={selectedRouteId || null}
      />
    </DeploymentForm>
  );
}

/** Warns that a linked route serving nothing still deploys, and that its requests fail until it serves. */
function routeServingWarning(view: InferenceRouteView): FieldMessage | undefined {
  if (!view.route?.enabled)
    return {
      tag: "Route disabled",
      text: "This route is disabled. The application deploys with the link, but its inference requests fail until the route is enabled.",
      tone: "warning",
    };
  if (!view.availability?.available)
    return {
      tag: "Not serving",
      text: "No model serves this route right now. The application deploys with the link, but its inference requests fail until a route member is ready.",
      tone: "warning",
    };
  return undefined;
}
