import { describe, expect, it } from "vitest";

import { fieldError } from "@/lib/field-message";

import { deriveUpstreamDeploymentName, validateUpstreamBaseUrl } from "./upstream-form";

describe("upstream deployment value derivation", () => {
  it("limits a derived deployment name to 128 Unicode characters", () => {
    expect(deriveUpstreamDeploymentName(`  ${"🙂".repeat(140)}  `)).toBe("🙂".repeat(128));
  });
});

describe("validateUpstreamBaseUrl", () => {
  it.each([
    ["https://api.example.com/v1", undefined],
    ["http://localhost:8080/v1", undefined],
    ["ftp://api.example.com", fieldError("Not HTTP", "Base URL must use HTTP or HTTPS.")],
    ["https:///v1", fieldError("Missing host", "Base URL must include a host.")],
    [
      "https://user:secret@api.example.com",
      fieldError("Has credentials", "Base URL must not include credentials."),
    ], // trufflehog:ignore
    [
      "https://api.example.com/v1?region=one",
      fieldError("Has query", "Base URL must not include a query."),
    ],
    [
      "https://api.example.com/v1#models",
      fieldError("Has fragment", "Base URL must not include a fragment."),
    ],
    ["not a url", fieldError("Invalid URL", "Enter a valid Base URL.")],
    ["", fieldError("Required", "Base URL is required.")],
  ])("validates %j", (value, expected) => {
    expect(validateUpstreamBaseUrl(value)).toEqual(expected);
  });
});
