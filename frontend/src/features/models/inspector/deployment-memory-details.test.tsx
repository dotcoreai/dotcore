import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { render, screen, within } from "@testing-library/react";
import { createRef } from "react";
import { describe, expect, it, vi } from "vitest";

import { snapshot } from "@/features/models/model-test-support";
import {
  ContextOvercommitConsequence,
  DeploymentMemoryModeSchema,
  type ModelDeployment,
  ModelDeploymentSchema,
  ResolvedLocalModelDeploymentSnapshotSchema,
  ResolvedSizingSchema,
  StartedContextAdvisorySchema,
  StartedContextSchema,
} from "@/gen/dotcore/model/v1/deployment_pb";
import { ModelDeploymentStatus } from "@/gen/dotcore/model/v1/state_pb";

import { DeploymentModelInspector } from "./deployment-model-inspector";

const gib = 1024n ** 3n;

describe("deployment memory details", () => {
  it("shows a by-context deployment's mode, estimate and configured contexts", () => {
    renderInspector(
      deployment({
        memoryMode: { mode: { case: "byContext", value: {} } },
        sizing: { acceleratorMemoryBytes: 10n * gib, claimWhileRunning: false },
      }),
    );

    expect(configurationRows()).toEqual([
      ["Memory mode", "By context"],
      ["Memory estimate", "10 GiB"],
      ["Total context", "8k"],
    ]);
  });

  it("shows a full GPU deployment's claim and the context its engine started with", () => {
    renderInspector(
      deployment({
        memoryMode: { mode: { case: "fullGpu", value: {} } },
        sizing: {
          acceleratorMemoryBytes: 56n * gib,
          claimWhileRunning: true,
          wholePoolClaim: true,
        },
        startedContext: { totalContextTokens: 262144n, contextTokensPerRequest: 131072n },
        unsetContext: true,
      }),
    );

    expect(configurationRows()).toEqual([
      ["Memory mode", "Full GPU"],
      ["Memory claim", "56 GiB"],
      ["Total context", "256k"],
      ["Context per request", "128k"],
    ]);
    expect(screen.getByText("56 GiB")).toHaveAttribute(
      "title",
      "Counted against the machine's memory while the deployment runs.",
    );
  });

  it.each([
    ContextOvercommitConsequence.ACTIVE_REQUESTS_FAIL,
    ContextOvercommitConsequence.REQUESTS_RECOMPUTED,
  ])("shows an overcommitted total context without a message (consequence %s)", (consequence) => {
    renderInspector(
      deployment({
        memoryMode: { mode: { case: "fullGpu", value: {} } },
        startedContext: {
          totalContextTokens: 65536n,
          contextTokensPerRequest: 65536n,
          overcommit: { consequence },
        },
        unsetContext: true,
      }),
    );

    const total = totalContextValue();
    expect(total).toHaveTextContent(/^64k$/);
    expect(within(total).queryByRole("button")).toBeNull();
  });

  it("warns of a start below the resolved total context with an icon alone", () => {
    renderInspector(
      deployment({
        memoryMode: { mode: { case: "byContext", value: {} } },
        startedContext: { totalContextTokens: 4096n },
        startedContextAdvisory: { resolvedTotalContextTokens: 8192n },
      }),
    );

    const total = totalContextValue();
    expect(total).toHaveTextContent(/^4k$/);
    expect(
      within(total).getByRole("button", {
        name: "Below resolved: The engine started with 4k total context, below the 8k resolved.",
      }),
    ).toHaveClass("text-warning-foreground");
    // The token count's tooltip stays on the value, so the icon opens its sentence alone.
    expect(total).not.toHaveAttribute("title");
    expect(within(total).getByText("4k")).toHaveAttribute("title", "4,096 tokens");
  });
});

function deployment({
  memoryMode,
  sizing,
  startedContext,
  startedContextAdvisory,
  unsetContext,
}: {
  memoryMode?: MessageInitShape<typeof DeploymentMemoryModeSchema>;
  sizing?: MessageInitShape<typeof ResolvedSizingSchema>;
  startedContext?: MessageInitShape<typeof StartedContextSchema>;
  startedContextAdvisory?: MessageInitShape<typeof StartedContextAdvisorySchema>;
  unsetContext?: boolean;
}): ModelDeployment {
  return create(ModelDeploymentSchema, {
    modelDeploymentId: "deployment-1",
    snapshot: {
      source: {
        case: "local",
        value: create(ResolvedLocalModelDeploymentSnapshotSchema, {
          ...snapshot,
          engineParameterValues: unsetContext ? undefined : snapshot.engineParameterValues,
          memoryMode: memoryMode && create(DeploymentMemoryModeSchema, memoryMode),
          sizing: sizing && create(ResolvedSizingSchema, sizing),
        }),
      },
    },
    startedContext: startedContext && create(StartedContextSchema, startedContext),
    startedContextAdvisory:
      startedContextAdvisory && create(StartedContextAdvisorySchema, startedContextAdvisory),
    state: { status: ModelDeploymentStatus.READY },
  });
}

function renderInspector(value: ModelDeployment) {
  return render(
    <DeploymentModelInspector
      deployment={value}
      onOpenChange={vi.fn()}
      onUnload={vi.fn()}
      open
      openerRef={createRef<HTMLElement>()}
      pending={false}
    />,
  );
}

function configuration() {
  return screen.getByRole("region", { name: "Configuration" });
}

function totalContextValue() {
  return within(configuration()).getByText("Total context").nextElementSibling as HTMLElement;
}

function configurationRows() {
  const list = configuration().querySelector("dl")!;
  const labels = within(list).getAllByRole("term");
  const values = within(list).getAllByRole("definition");
  return labels
    .map((label, index) => [label.textContent, values[index]?.textContent])
    .filter(([label]) =>
      [
        "Memory mode",
        "Memory claim",
        "Memory estimate",
        "Total context",
        "Context per request",
      ].includes(label ?? ""),
    );
}
