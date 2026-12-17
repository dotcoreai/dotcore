import { create } from "@bufbuild/protobuf";
import { render, screen, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import {
  ModelDeploymentSchema,
  OpenAiCompatibleEndpointConfigurationSchema,
  UpstreamModelDesiredConfigurationSchema,
} from "@/gen/dotcore/model/v1/deployment_pb";
import {
  ModelDeploymentStateSchema,
  SharedModelState,
  SharingSiteConnection,
  SharingSiteObservationSchema,
} from "@/gen/dotcore/model/v1/state_pb";

import { FriendModelSource } from "./friend-model-source";

function friendModel(
  observation: Parameters<typeof create<typeof SharingSiteObservationSchema>>[1],
) {
  return create(ModelDeploymentSchema, {
    state: create(ModelDeploymentStateSchema, {
      sharingSite: create(SharingSiteObservationSchema, observation),
    }),
    upstreamDesiredConfiguration: create(UpstreamModelDesiredConfigurationSchema, {
      boundary: { trustDomain: "home" },
      endpoint: create(OpenAiCompatibleEndpointConfigurationSchema, {
        tailcatAddress: "tcp-address-credential",
      }),
      upstreamModelId: "gemma",
    }),
  });
}

/** The rows of the Source section as label to value text. */
function rows() {
  const section = screen.getByRole("region", { name: "Source" });
  return Object.fromEntries(
    within(section)
      .getAllByRole("term")
      .map((term) => [term.textContent, term.nextElementSibling?.textContent]),
  );
}

describe("FriendModelSource", () => {
  it("shows the owner's live facts while connected, and never the address", () => {
    render(
      <FriendModelSource
        deployment={friendModel({
          connection: SharingSiteConnection.CONNECTED,
          contextPerRequest: 32768n,
          imageInput: true,
          sharedModelState: SharedModelState.SLEEPING,
        })}
      />,
    );

    expect(rows()).toEqual({
      Connection: "Connected",
      "Context per request": "32k tokens",
      "Image input": "Yes",
      "Shared by": "home",
      "Shared name": "gemma",
      Source: "Friend's model",
      "Their model": "Asleep, wakes on request",
    });
    expect(document.body).not.toHaveTextContent("tcp-address-credential");
  });

  it("shows a revoked share with no owner facts and a message on the connection", () => {
    render(
      <FriendModelSource
        deployment={friendModel({
          connection: SharingSiteConnection.REVOKED,
          // Stale facts from before the revoke must not show.
          contextPerRequest: 32768n,
          sharedModelState: SharedModelState.READY,
        })}
      />,
    );

    expect(rows()).toMatchObject({
      Connection: "Revoked",
      "Context per request": "—",
      "Image input": "—",
      "Their model": "—",
    });
  });
});
