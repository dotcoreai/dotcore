import type { RefObject } from "react";

import { Field } from "@/components/ui/field";
import { useFieldMessagesInLabelRow } from "@/components/ui/field-message-layout";
import { Input } from "@/components/ui/input";
import { LinkToggle } from "@/components/ui/link-toggle";
import { SegmentedControl, type SegmentedControlOption } from "@/components/ui/segmented-control";
import { cn } from "@/lib/utils";

import type { DeploymentExposureValues } from "./deployment-exposure";

/**
 * The route name field of a Deploy step, with its help popover and the deployment's exposure choice
 * beside its label.
 * While `values.routeName` is undefined the input shows `defaultRouteName` in muted text and
 * follows the deployment name; typing makes it a custom value, and a toggle beside the label shows
 * that state and switches between following and custom. The Direct / Hidden choice sits at the
 * end of the label row, in advanced mode or whenever the deployment is Hidden so basic mode never
 * hides that choice. A Hidden deployment keeps the route name, disabled, without the toggle and
 * with a note that it has no route of its own.
 */
export function DeploymentExposureFields({
  advanced,
  values,
  defaultRouteName,
  onChange,
  onRouteNameBlur,
  routeNameError,
  routeNameRef,
  disabled = false,
}: {
  advanced: boolean;
  values: DeploymentExposureValues;
  defaultRouteName: string;
  onChange: (values: DeploymentExposureValues) => void;
  onRouteNameBlur?: (values: DeploymentExposureValues) => void;
  routeNameError?: string;
  routeNameRef?: RefObject<HTMLInputElement | null>;
  disabled?: boolean;
}) {
  const labelRowMessages = useFieldMessagesInLabelRow();
  const direct = values.exposure === "direct";
  const routeNameDisabled = disabled || !direct;
  const following = values.routeName === undefined;
  const showExposureChoice = advanced || !direct;
  const setExposure = (exposure: DeploymentExposureValues["exposure"]) =>
    onChange({ ...values, exposure });
  const followDeploymentName = () => {
    const next = { ...values, routeName: undefined };
    onChange(next);
    onRouteNameBlur?.(next);
  };
  // Unlinking keeps the shown name as the custom value, so the operator edits it in place.
  const customizeRouteName = () => {
    onChange({ ...values, routeName: defaultRouteName });
    routeNameRef?.current?.focus();
  };
  // An emptied field returns to following instead of submitting an empty route name.
  const handleBlur = () => {
    if (values.routeName !== undefined && !values.routeName.trim()) {
      followDeploymentName();
      return;
    }
    onRouteNameBlur?.(values);
  };

  return (
    <Field
      className="text-sm"
      controlId="deployment-route-name"
      describedBy={direct ? undefined : hiddenNoteId}
      error={routeNameError}
      help="The model name callers send in requests. It follows the deployment name until you change it."
      label="Route name"
      labelAddons={
        <>
          {direct ? (
            <LinkToggle
              disabled={disabled}
              following={following}
              onCustomize={customizeRouteName}
              onFollow={followDeploymentName}
              source="the deployment name"
            />
          ) : null}
          {showExposureChoice ? (
            <SegmentedControl
              aria-label="Exposure"
              // A label-row error tag takes the row's end, so the choice sits before it.
              className={cn(!(routeNameError && labelRowMessages) && "ml-auto")}
              disabled={disabled}
              onValueChange={setExposure}
              options={EXPOSURE_OPTIONS}
              value={values.exposure}
            />
          ) : null}
        </>
      }
    >
      {(control) => (
        <>
          <Input
            {...control}
            className={cn(following && "text-muted-foreground")}
            disabled={routeNameDisabled}
            onBlur={handleBlur}
            onChange={(event) => onChange({ ...values, routeName: event.target.value })}
            ref={routeNameRef}
            required
            value={values.routeName ?? defaultRouteName}
          />
          {direct ? null : (
            <p className="text-sm text-muted-foreground" id={hiddenNoteId}>
              Hidden: no route of its own. Reachable only through other routes.
            </p>
          )}
        </>
      )}
    </Field>
  );
}

const hiddenNoteId = "deployment-route-name-hidden-note";

const EXPOSURE_OPTIONS: readonly SegmentedControlOption<DeploymentExposureValues["exposure"]>[] = [
  { label: "Direct", value: "direct" },
  { label: "Hidden", value: "hidden" },
];
