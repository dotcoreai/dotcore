import type { RefObject } from "react";

import { Detail, DetailList } from "@/components/ui/detail-list";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { SecretValue } from "@/components/ui/secret-value";
import { Switch } from "@/components/ui/switch";
import type { FieldMessage } from "@/lib/field-message";
import type { FieldErrors } from "@/lib/form-validation";

import { needsApiKey, type SavedEndpoint, type UpstreamFormValues } from "./upstream-form";

/** The saved endpoint while it is edited, with the key it holds readable on demand. */
export interface EditedEndpoint extends SavedEndpoint {
  readApiKey: () => Promise<string>;
  /** How many times it was saved; a save hides the key revealed before it. */
  saves: number;
}

/**
 * The endpoint fields of an upstream model deployment: base URL, upstream model ID and API key.
 * A base URL over plain HTTP carries a warning tag.
 */
export function UpstreamEndpointFields({
  disabled,
  values,
  onChange,
  saved,
  fieldErrors = new Map(),
  onFieldBlur,
  apiKeyRef,
  baseUrlRef,
  upstreamModelIdRef,
}: {
  disabled?: boolean;
  values: UpstreamFormValues;
  onChange: (values: UpstreamFormValues) => void;
  /** The saved endpoint being edited; absent while deploying a new one. */
  saved?: EditedEndpoint;
  fieldErrors?: FieldErrors;
  onFieldBlur?: (field: "baseUrl" | "upstreamModelId") => void;
  apiKeyRef?: RefObject<HTMLInputElement | null>;
  baseUrlRef?: RefObject<HTMLInputElement | null>;
  upstreamModelIdRef?: RefObject<HTMLInputElement | null>;
}) {
  const set = <K extends keyof UpstreamFormValues>(key: K, value: UpstreamFormValues[K]) =>
    onChange({ ...values, [key]: value });
  return (
    <fieldset className="grid min-w-0 gap-4" disabled={disabled}>
      <Field
        controlId="upstream-base-url"
        error={fieldErrors.get("baseUrl")}
        help="Address of the OpenAI-compatible server that runs the model."
        label="Base URL"
        message={
          values.baseUrl.trim().toLowerCase().startsWith("http://") ? unencryptedWarning : undefined
        }
      >
        {(control) => (
          <Input
            {...control}
            ref={baseUrlRef}
            required
            type="url"
            value={values.baseUrl}
            onBlur={() => onFieldBlur?.("baseUrl")}
            onChange={(e) => set("baseUrl", e.target.value)}
          />
        )}
      </Field>
      <Field
        controlId="upstream-model-id"
        error={fieldErrors.get("upstreamModelId")}
        help="The model name that server expects in requests."
        label="Upstream model ID"
      >
        {(control) => (
          <Input
            {...control}
            ref={upstreamModelIdRef}
            required
            value={values.upstreamModelId}
            onBlur={() => onFieldBlur?.("upstreamModelId")}
            onChange={(e) => set("upstreamModelId", e.target.value)}
          />
        )}
      </Field>
      {saved ? (
        <DetailList>
          <Detail
            label="Current API key"
            value={
              saved.hasApiKey ? (
                <SecretValue key={saved.saves} label="API key" readValue={saved.readApiKey} />
              ) : (
                <span className="text-muted-foreground">Not configured</span>
              )
            }
          />
        </DetailList>
      ) : null}
      <Field controlId="upstream-api-key" error={fieldErrors.get("apiKey")} label="API key">
        {(control) => (
          <Input
            {...control}
            ref={apiKeyRef}
            type="password"
            autoComplete="new-password"
            disabled={values.removeApiKey}
            value={values.apiKey}
            onChange={(e) => set("apiKey", e.target.value)}
            placeholder={apiKeyPlaceholder(values, saved)}
          />
        )}
      </Field>
      {saved?.hasApiKey ? (
        <Field controlId="upstream-remove-api-key" label="Remove the saved key" layout="inline">
          {(control) => (
            <Switch
              {...control}
              checked={values.removeApiKey}
              onCheckedChange={(removeApiKey) => onChange({ ...values, apiKey: "", removeApiKey })}
            />
          )}
        </Field>
      ) : null}
    </fieldset>
  );
}

function apiKeyPlaceholder(values: UpstreamFormValues, saved: SavedEndpoint | undefined): string {
  if (!saved?.hasApiKey || values.removeApiKey) return "Optional";
  return needsApiKey(values, saved)
    ? "Key for this address"
    : "Optional; blank keeps the saved key";
}

const unencryptedWarning: FieldMessage = {
  tag: "Unencrypted",
  text: "This endpoint uses unencrypted HTTP. Requests and credentials can be observed in transit.",
  tone: "warning",
};
