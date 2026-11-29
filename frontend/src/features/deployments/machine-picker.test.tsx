import { create } from "@bufbuild/protobuf";
import { render, screen, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import {
  ConfiguredExecutionTargetSchema,
  ExecutionTargetWorkloadKind,
  NodeObservationState,
} from "@/gen/dotcore/site/v1/service_pb";
import { setupUser } from "@/test/user";

import { machineRequiredError } from "./deploy-machine";
import { MachinePicker, type MachinePickerProps } from "./machine-picker";

describe("MachinePicker with one machine", () => {
  it("shows the only machine, so the field keeps its place", () => {
    renderPicker({ executionTargets: [target()], value: target() });

    expect(screen.getByRole("combobox", { name: "Machine" })).toHaveValue(
      "node / NVIDIA GeForce RTX 5090",
    );
  });

  it("shows the only machine that can't run what is deployed, tagged with why", async () => {
    const user = setupUser();
    const inputRef = { current: null as HTMLElement | null };
    renderPicker({
      executionTargets: [target()],
      inputRef,
      unavailableReason: () => "Needs NVIDIA driver 575 or later (has 560)",
    });

    const picker = screen.getByRole("combobox", { name: "Machine" });
    expect(inputRef.current).toBe(picker);
    await user.click(screen.getByRole("button", { name: "Show Machine options" }));
    const option = await screen.findByRole("option", { name: /^node \/ NVIDIA/ });
    expect(within(option).getByText("Can't run")).toHaveAttribute("data-slot", "option-reason");
    expect(option).toHaveAccessibleName(
      "node / NVIDIA GeForce RTX 5090 linux/amd64 Needs NVIDIA driver 575 or later (has 560)",
    );
    expect(option).toHaveAttribute("aria-disabled", "true");
  });

  it("shows the only machine with its error, so the error has a field to focus", () => {
    renderPicker({ error: machineRequiredError, executionTargets: [target()] });

    expect(screen.getByRole("button", { name: "Required: Choose a machine." })).toBeVisible();
  });
});

describe("MachinePicker with stale machines", () => {
  it("stays focusable with its error while the machines can't be chosen", async () => {
    const user = setupUser();
    renderPicker({
      error: { tag: "Couldn't load", text: "This site can't list its machines.", tone: "error" },
      executionTargets: [target()],
      targetsCurrent: false,
    });

    const picker = screen.getByRole("combobox", { name: "Machine" });
    expect(picker).toBeEnabled();
    picker.focus();
    expect(picker).toHaveFocus();
    await user.click(screen.getByRole("button", { name: "Show Machine options" }));
    expect(await screen.findByRole("option", { name: /^node \/ NVIDIA/ })).toHaveAttribute(
      "aria-disabled",
      "true",
    );
  });

  it("is disabled while the machines can't be chosen and nothing needs fixing", () => {
    renderPicker({ executionTargets: [target()], targetsCurrent: false });

    expect(screen.getByRole("combobox", { name: "Machine" })).toBeDisabled();
  });
});

describe("MachinePicker with several machines", () => {
  const targets = () => [
    target(),
    target({ executionTargetId: "spare", siteNodeId: "gpu2", siteNodeDisplayName: "gpu2" }),
    target({
      connectionState: NodeObservationState.DISCONNECTED,
      executionTargetId: "away",
      siteNodeId: "gpu3",
      siteNodeDisplayName: "gpu3",
    }),
  ];

  it("tags each machine that can't take the deployment with why", async () => {
    const user = setupUser();
    renderPicker({
      executionTargets: targets(),
      unavailableReason: (candidate) =>
        candidate.siteNodeId === "gpu2" ? "Needs NVIDIA driver 575 or later (has 560)" : undefined,
    });

    await user.click(screen.getByRole("button", { name: "Show Machine options" }));
    const away = await screen.findByRole("option", { name: /^gpu3 \/ NVIDIA GeForce RTX 5090/ });
    expect(within(away).getByText("Disconnected")).toHaveAttribute("data-slot", "option-reason");
    expect(away).toHaveAccessibleName(
      "gpu3 / NVIDIA GeForce RTX 5090 linux/amd64 Machine is disconnected.",
    );
    const spare = screen.getByRole("option", { name: /^gpu2 \/ NVIDIA GeForce RTX 5090/ });
    expect(within(spare).getByText("Can't run")).toBeVisible();
    expect(spare).toHaveAttribute("aria-disabled", "true");
    const ready = screen.getByRole("option", {
      name: "node / NVIDIA GeForce RTX 5090 linux/amd64",
    });
    expect(ready.querySelector("[data-slot=option-reason]")).toBeNull();
  });

  it("shows loading machines as a status inside the picker", () => {
    renderPicker({
      executionTargets: targets(),
      loading: true,
      loadingMessageVisible: true,
      loadingPresentation: true,
    });

    const picker = screen.getByRole("combobox", { name: "Machine" });
    expect(screen.getByRole("status")).toHaveTextContent("Loading machines…");
    expect(picker).toHaveAccessibleDescription("Loading machines…");
  });

  it("shows its error as a tag in the Machine label row, before the site's message", async () => {
    const user = setupUser();
    renderPicker({
      error: machineRequiredError,
      executionTargets: targets(),
      siteMessage: { tag: "None available", text: "No machine.", tone: "error" },
    });

    const tag = screen.getByRole("button", { name: "Required: Choose a machine." });
    expect(tag).toHaveTextContent("Required");
    expect(screen.queryByText("None available")).not.toBeInTheDocument();
    const picker = screen.getByRole("combobox", { name: "Machine" });
    expect(picker).toHaveAttribute("aria-invalid", "true");
    expect(picker).toHaveAccessibleDescription("Choose a machine.");

    await user.hover(tag);
    expect(await screen.findByRole("dialog")).toHaveTextContent("Choose a machine.");
  });
});

function renderPicker(props: Partial<MachinePickerProps> = {}) {
  return render(
    <MachinePicker
      disabled={false}
      executionTargets={[]}
      inputRef={{ current: null }}
      loading={false}
      loadingMessageVisible={false}
      loadingPresentation={false}
      onBlur={() => {}}
      onSelect={() => {}}
      targetsCurrent
      value={null}
      {...props}
    />,
  );
}

function target(
  overrides: {
    connectionState?: NodeObservationState;
    executionTargetId?: string;
    siteNodeDisplayName?: string;
    siteNodeId?: string;
  } = {},
) {
  return create(ConfiguredExecutionTargetSchema, {
    displayName: "NVIDIA GeForce RTX 5090",
    executionTargetId: overrides.executionTargetId ?? "pool",
    platformLabel: "linux/amd64",
    siteNodeId: overrides.siteNodeId ?? "node",
    siteNodeDisplayName: overrides.siteNodeDisplayName ?? "node",
    workloadKind: ExecutionTargetWorkloadKind.MODEL,
    siteManager: !overrides.siteNodeId,
    availability: {
      connectionState: overrides.connectionState ?? NodeObservationState.CONNECTED,
      runtimeAvailability: { availability: { case: "available", value: {} } },
    },
  });
}
