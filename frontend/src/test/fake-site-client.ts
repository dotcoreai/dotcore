import type { SiteClient } from "@/api/site-client";

/** Supplies only the site operations a test uses and rejects any unexpected call. */
export function fakeSiteClient(overrides: Partial<SiteClient> = {}): SiteClient {
  return {
    getHuggingFaceTokenStatus: unfaked("getHuggingFaceTokenStatus"),
    listConfiguredExecutionTargets: unfaked("listConfiguredExecutionTargets"),
    updateConsoleSettings: unfaked("updateConsoleSettings"),
    updateHuggingFaceToken: unfaked("updateHuggingFaceToken"),
    ...overrides,
  };
}

function unfaked(method: keyof SiteClient) {
  return () => Promise.reject(new Error(`${method} is not faked in this test`));
}
