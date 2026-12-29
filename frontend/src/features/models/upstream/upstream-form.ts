import { create } from "@bufbuild/protobuf";

import { UPSTREAM_MODEL_NAME } from "@/domain/upstream-presentation";
import type { DeploymentExposureValues } from "@/features/models/deployment-exposure";
import {
  type ModelDeployment,
  OpenAiCompatibleEndpointConfigurationSchema,
  UpstreamModelDesiredConfigurationSchema,
  UpstreamModelInputCapabilitiesSchema,
  UpstreamModelSecret,
} from "@/gen/dotcore/model/v1/deployment_pb";
import { fieldError, type FieldMessage } from "@/lib/field-message";

export interface UpstreamFormValues extends DeploymentExposureValues {
  name?: string;
  upstreamModelId: string;
  baseUrl: string;
  apiKey: string;
  /** Whether saving removes the saved API key instead of keeping it. */
  removeApiKey: boolean;
  // These values are intentionally not exposed by the minimal endpoint form.
  supportsText: boolean;
  supportsImage: boolean;
  locality: number;
  trustDomain: string;
  dataEgressClass: number;
  allowInsecureHttp: boolean;
}

export function deriveUpstreamDeploymentName(value: string): string {
  return [...value.trim()].slice(0, 128).join("");
}

export function validateUpstreamBaseUrl(value: string): FieldMessage | undefined {
  const baseUrl = value.trim();
  if (!baseUrl) return fieldError("Required", "Base URL is required.");
  if (/^https?:\/\/(?:\/|$)/i.test(baseUrl))
    return fieldError("Missing host", "Base URL must include a host.");

  let url: URL;
  try {
    url = new URL(baseUrl);
  } catch {
    return fieldError("Invalid URL", "Enter a valid Base URL.");
  }

  if (url.protocol !== "http:" && url.protocol !== "https:")
    return fieldError("Not HTTP", "Base URL must use HTTP or HTTPS.");
  if (!url.hostname) return fieldError("Missing host", "Base URL must include a host.");
  if (url.username || url.password)
    return fieldError("Has credentials", "Base URL must not include credentials.");
  if (url.search) return fieldError("Has query", "Base URL must not include a query.");
  if (url.hash) return fieldError("Has fragment", "Base URL must not include a fragment.");
  return undefined;
}

export function validateModelId(value: string): FieldMessage | undefined {
  return value.trim() ? undefined : fieldError("Required", "Upstream model ID is required.");
}

/** The endpoint an edit starts from, as the form needs to know it. */
export interface SavedEndpoint {
  baseUrl: string;
  hasApiKey: boolean;
}

/** Whether an upstream deployment holds an API key, which it names without carrying it. */
export function hasSavedApiKey(deployment: ModelDeployment): boolean {
  return deployment.setSecrets.some(
    ({ secret }) => secret.case === "upstream" && secret.value === UpstreamModelSecret.API_KEY,
  );
}

/**
 * Whether an edit needs its own API key: the saved one is only for the scheme, host and port it was
 * saved with. An invalid base URL answers false; its own field explains it.
 */
export function needsApiKey(values: UpstreamFormValues, saved: SavedEndpoint): boolean {
  if (!saved.hasApiKey || values.apiKey.trim() || values.removeApiKey) return false;
  if (!URL.canParse(values.baseUrl) || !URL.canParse(saved.baseUrl)) return false;
  return new URL(values.baseUrl).origin !== new URL(saved.baseUrl).origin;
}

export function defaultUpstreamForm(deployment?: ModelDeployment): UpstreamFormValues {
  const config = deployment?.upstreamDesiredConfiguration;
  return {
    exposure: "direct",
    name: deployment?.modelDeploymentName ?? UPSTREAM_MODEL_NAME,
    upstreamModelId: config?.upstreamModelId ?? "",
    baseUrl: config?.endpoint?.baseUrl ?? "",
    // Deployments never carry the saved key. A blank edit keeps it.
    apiKey: "",
    removeApiKey: false,
    supportsText: config?.inputCapabilities?.supportsText ?? true,
    supportsImage: config?.inputCapabilities?.supportsImage ?? false,
    locality: config?.boundary?.locality ?? 1,
    trustDomain: config?.boundary?.trustDomain ?? "",
    dataEgressClass: config?.boundary?.dataEgressClass ?? 1,
    allowInsecureHttp: config?.endpoint?.allowInsecureHttp ?? false,
  };
}

export function toUpstreamConfiguration(values: UpstreamFormValues) {
  const baseUrl = values.baseUrl.trim();
  return create(UpstreamModelDesiredConfigurationSchema, {
    upstreamModelId: values.upstreamModelId.trim(),
    apiKey: values.apiKey,
    inputCapabilities: create(UpstreamModelInputCapabilitiesSchema, {
      supportsText: values.supportsText,
      supportsImage: values.supportsImage,
    }),
    endpoint: create(OpenAiCompatibleEndpointConfigurationSchema, {
      baseUrl,
      allowInsecureHttp: baseUrl.toLowerCase().startsWith("http://"),
    }),
    boundary: {
      locality: values.locality,
      trustDomain: values.trustDomain.trim() || upstreamTrustDomain(baseUrl),
      dataEgressClass: values.dataEgressClass,
    },
  });
}

function upstreamTrustDomain(baseUrl: string): string {
  try {
    return new URL(baseUrl).hostname;
  } catch {
    return "";
  }
}
