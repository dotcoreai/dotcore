import { resolveOrigin } from "@/api/runtime-config";

export const testManagementOrigin = "http://127.0.0.1:50051";

export function resolveManagementOrigin(
  configuredOrigin: string | undefined,
  options: { allowTestFallback?: boolean; allowViteFallback?: boolean } = {},
): string {
  return resolveOrigin("managementOrigin", configuredOrigin, testManagementOrigin, options);
}

/** The management origin configured for the console. */
export function consoleManagementOrigin(): string {
  return resolveManagementOrigin(import.meta.env.VITE_DOTCORE_MANAGEMENT_ORIGIN, {
    allowTestFallback: import.meta.env.MODE === "test",
    allowViteFallback: import.meta.env.DEV || import.meta.env.MODE === "test",
  });
}
