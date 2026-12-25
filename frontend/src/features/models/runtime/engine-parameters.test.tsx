import { create } from "@bufbuild/protobuf";
import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { ParameterVisibility } from "@/gen/dotcore/catalog/v1/parameter_pb";
import {
  ModelDeploymentSchema,
  ResolvedLocalModelDeploymentSnapshotSchema,
} from "@/gen/dotcore/model/v1/deployment_pb";
import { setupUser } from "@/test/user";

import { deploymentParameterSecrets } from "./deployment-parameter-secrets";
import { DeploymentParametersSection } from "./engine-parameters";

const uint = (parameterId: string, displayName: string, visibility: ParameterVisibility) => ({
  parameterId,
  displayName,
  visibility,
  parameterType: {
    case: "unsignedInteger" as const,
    value: { minimum: 1n, maximum: 1000000n, unit: "" },
  },
});

const snapshot = create(ResolvedLocalModelDeploymentSnapshotSchema, {
  engineParameterSchema: {
    parameters: [
      uint("slots", "Slots", ParameterVisibility.BASIC),
      uint("cap", "Expert cap", ParameterVisibility.ADVANCED),
      uint("engine-hidden", "Engine hidden", ParameterVisibility.HIDDEN),
      uint("profile-hidden", "Profile hidden", ParameterVisibility.ADVANCED),
      uint("profile-shown", "Profile shown", ParameterVisibility.HIDDEN),
      {
        parameterId: "key",
        displayName: "API key",
        visibility: ParameterVisibility.ADVANCED,
        parameterType: { case: "secret", value: { minimumLength: 12 } },
      },
      uint("unset", "Unset", ParameterVisibility.BASIC),
    ],
  },
  engineParameterValues: {
    values: [
      { parameterId: "slots", value: { case: "unsignedInteger", value: 4n } },
      { parameterId: "cap", value: { case: "unsignedInteger", value: 900n } },
      { parameterId: "engine-hidden", value: { case: "unsignedInteger", value: 1n } },
      { parameterId: "profile-hidden", value: { case: "unsignedInteger", value: 2n } },
      { parameterId: "profile-shown", value: { case: "unsignedInteger", value: 5n } },
    ],
  },
  profileEngineParameterDefaults: {
    values: [
      { parameterId: "slots", value: { case: "unsignedInteger", value: 4n } },
      { parameterId: "cap", value: { case: "unsignedInteger", value: 800n } },
    ],
  },
  profileEngineParameterVisibilityOverrides: [
    { parameterId: "profile-hidden", visibility: ParameterVisibility.HIDDEN },
    { parameterId: "profile-shown", visibility: ParameterVisibility.BASIC },
  ],
  sizing: { derivedEngineParameterIds: ["cap"] },
});

describe("DeploymentParametersSection", () => {
  it("lists visible parameters in schema order without tags and with a masked secret", async () => {
    const user = setupUser();
    const readSecret = vi.fn(() => Promise.resolve("s3cretvalue-abc"));
    const deployment = create(ModelDeploymentSchema, {
      setSecrets: [{ secret: { case: "engineParameterId", value: "key" } }],
    });
    render(
      <DeploymentParametersSection
        secrets={deploymentParameterSecrets(deployment, readSecret)}
        snapshot={snapshot}
      />,
    );

    const rows = screen
      .getAllByRole("term")
      .map((term) => [term.textContent, term.nextElementSibling?.textContent]);
    expect(rows).toEqual([
      ["Slots", "4"],
      ["Expert cap", "900"],
      ["Profile shown", "5"],
      ["API key", "••••••••"],
    ]);
    expect(readSecret).not.toHaveBeenCalled();

    await user.click(screen.getByRole("button", { name: "Reveal API key" }));
    expect(await screen.findByText("s3cretvalue-abc")).toBeVisible();
    expect(readSecret).toHaveBeenCalledExactlyOnceWith({
      case: "engineParameterId",
      value: "key",
    });
  });
});
