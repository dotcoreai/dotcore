import { create } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";

import {
  ModelDeploymentSchema,
  OpenAiCompatibleEndpointConfigurationSchema,
  UpstreamModelDesiredConfigurationSchema,
} from "@/gen/dotcore/model/v1/deployment_pb";
import {
  SharedModelState,
  SharingSiteConnection,
  SharingSiteObservationSchema,
} from "@/gen/dotcore/model/v1/state_pb";

import { friendConnectionView, isFriendModel, sharedModelStateLabel } from "./friend-model";

describe("friend models", () => {
  it("tells a friend's model from a URL upstream by its tailcat address", () => {
    const upstream = (endpoint: { baseUrl?: string; tailcatAddress?: string }) =>
      create(ModelDeploymentSchema, {
        upstreamDesiredConfiguration: create(UpstreamModelDesiredConfigurationSchema, {
          endpoint: create(OpenAiCompatibleEndpointConfigurationSchema, endpoint),
        }),
      });

    expect(isFriendModel(upstream({ tailcatAddress: "tc1.address" }))).toBe(true);
    expect(isFriendModel(upstream({ baseUrl: "https://example.test/v1" }))).toBe(false);
    expect(isFriendModel(create(ModelDeploymentSchema))).toBe(false);
  });

  it.each([
    [SharingSiteConnection.UNSPECIFIED, "Checking", undefined],
    [SharingSiteConnection.CONNECTING, "Connecting", undefined],
    [SharingSiteConnection.OFFLINE, "Offline", "warning"],
    [SharingSiteConnection.REVOKED, "Revoked", "error"],
    [SharingSiteConnection.VERSION_MISMATCH, "Update needed", "warning"],
    [SharingSiteConnection.FAILED, "Failed", "error"],
    [SharingSiteConnection.CONNECTED, "Connected", undefined],
  ])("reads connection %s as %s", (connection, label, messageTone) => {
    const view = friendConnectionView(create(SharingSiteObservationSchema, { connection }));

    expect(view.label).toBe(label);
    expect(view.message?.tone).toBe(messageTone);
  });

  it("reads no observation as not checked yet", () => {
    expect(friendConnectionView(undefined)).toEqual({ label: "Checking" });
  });

  it("words the owner's model states and leaves an unknown one out", () => {
    expect(
      [
        SharedModelState.READY,
        SharedModelState.SLEEPING,
        SharedModelState.STARTING,
        SharedModelState.UNAVAILABLE,
        SharedModelState.UNSPECIFIED,
      ].map(sharedModelStateLabel),
    ).toEqual(["Ready", "Asleep, wakes on request", "Starting", "Unavailable", undefined]);
  });
});
