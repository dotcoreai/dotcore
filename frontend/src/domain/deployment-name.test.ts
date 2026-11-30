import { describe, expect, it } from "vitest";

import { fieldError } from "@/lib/field-message";

import { normalizeDeploymentName, validateDeploymentName } from "./deployment-name";

describe("deployment names", () => {
  it("trims accepted names and preserves internal Unicode and punctuation", () => {
    expect(normalizeDeploymentName("  Café / GPU  ")).toBe("Café / GPU");
    expect(validateDeploymentName("  Café / GPU  ")).toBeUndefined();
  });

  it("rejects blank, control-character, and overlong names", () => {
    expect(validateDeploymentName(" \t ")).toEqual(
      fieldError("Required", "Deployment name is required."),
    );
    expect(validateDeploymentName("valid\nname")).toEqual(
      fieldError("Invalid characters", "Deployment name cannot contain control characters."),
    );
    expect(validateDeploymentName("a".repeat(129))).toEqual(
      fieldError("Too long", "Deployment name must be 128 characters or fewer."),
    );
  });
});
