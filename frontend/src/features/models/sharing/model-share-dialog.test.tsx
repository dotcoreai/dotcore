import { create } from "@bufbuild/protobuf";
import { timestampFromDate } from "@bufbuild/protobuf/wkt";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import type { ComponentProps } from "react";
import { describe, expect, it, vi } from "vitest";

import {
  ListModelSharesResponseSchema,
  ModelShareSchema,
  ModelShareViewSchema,
} from "@/gen/dotcore/access/v1/model_shares_pb";
import { ResourceWatchProvider } from "@/resource-watch/resource-watch-provider";
import { FakeResourceWatch } from "@/test/fake-resource-watch";
import { setupUser } from "@/test/user";

import type { CreatedModelShare } from "./create-model-share";
import { ModelShareDialog, type ShareableModel, type ShareableRoute } from "./model-share-dialog";
import { shareMessage } from "./share-message";

const chat: ShareableRoute = { inferenceRouteId: "route-1", name: "chat" };
const coding: ShareableRoute = { inferenceRouteId: "route-2", name: "coding" };
const gemma: ShareableModel = { id: "deployment-1", name: "Gemma", routes: [chat] };
const qwen: ShareableModel = {
  id: "deployment-2",
  name: "Qwen",
  routes: [{ inferenceRouteId: "route-3", name: "qwen" }],
};
const created: CreatedModelShare = { modelShareId: "share-1", shareString: "dcshare1.secret" };

type DialogProps = ComponentProps<typeof ModelShareDialog>;

/** Renders the dialog over a watch whose shares the test sets, by whether share-1 is added. */
function renderDialog(props: Partial<DialogProps> = {}) {
  const shares = { added: false };
  const watch = new FakeResourceWatch({
    sources: {
      modelShares: () =>
        Promise.resolve(
          create(ListModelSharesResponseSchema, {
            shares: [
              create(ModelShareViewSchema, {
                share: create(ModelShareSchema, {
                  acceptedAt: shares.added ? timestampFromDate(new Date()) : undefined,
                  modelShareId: "share-1",
                  sharedWith: "Alex",
                }),
              }),
            ],
          }),
        ),
    },
  });
  const allProps: DialogProps = {
    models: [gemma],
    onCreate: vi.fn(() => Promise.resolve(created)),
    onOpenChange: vi.fn(),
    open: true,
    ...props,
  };
  const view = render(
    <ResourceWatchProvider client={watch.client()}>
      <ModelShareDialog {...allProps} />
    </ResourceWatchProvider>,
  );
  const rerender = (next: Partial<DialogProps>) =>
    view.rerender(
      <ResourceWatchProvider client={watch.client()}>
        <ModelShareDialog {...allProps} {...next} />
      </ResourceWatchProvider>,
    );

  return { props: allProps, rerender, shares, watch };
}

/** The steps of the dialog as `<status>: <title>`, in order. */
function stepTitles() {
  return within(screen.getByRole("dialog"))
    .getAllByRole("listitem")
    .map((step) => `${step.dataset.status}: ${step.children[1]?.firstElementChild?.textContent}`);
}

function clickOutside(user: ReturnType<typeof setupUser>) {
  return user.click(document.querySelector('[data-slot="dialog-overlay"]')!);
}

async function createFor(user: ReturnType<typeof setupUser>, name: string) {
  await user.type(await screen.findByRole("textbox", { name: "Who is it for" }), name);
  await user.click(screen.getByRole("button", { name: "Create and copy" }));
}

describe("ModelShareDialog", () => {
  it("shows the three steps and asks who the share is for before creating", async () => {
    renderDialog();

    const dialog = await screen.findByRole("dialog", { name: "Share Gemma" });
    expect(stepTitles()).toEqual([
      "active: Who is it for",
      "todo: Send them the share",
      "todo: They add it",
    ]);
    expect(within(dialog).getByRole("button", { name: "Cancel" })).toBeVisible();

    await waitFor(() =>
      expect(within(dialog).getByRole("textbox", { name: "Who is it for" })).toHaveFocus(),
    );
  });

  it("creates the share for the typed name, copies its message and shows it", async () => {
    const user = setupUser();
    const { props } = renderDialog();

    await createFor(user, "Alex");

    expect(props.onCreate).toHaveBeenCalledExactlyOnceWith("route-1", "Alex");
    expect(await screen.findByLabelText("message")).toHaveTextContent(
      "dotc model share add dcshare1.secret",
    );
    expect(screen.getByLabelText("message")).toHaveTextContent(
      "curl -fsSL https://dotcore.ai/install.sh | sh -s -- --add-share dcshare1.secret",
    );
    expect(stepTitles()).toEqual([
      "done: Shared with Alex",
      "active: Send Alex the share",
      "active: Alex adds it",
    ]);
    expect(screen.getByRole("radio", { name: "Message" })).toBeChecked();
    expect(
      screen.getByText(
        "Alex pastes it into their console, on any page, or gives it to their coding agent.",
      ),
    ).toBeVisible();
    expect(screen.getByRole("button", { name: "Copy message" })).toBeVisible();
    expect(
      screen.getByText("Copied. Shown only once. Send it privately: it works like a password."),
    ).toBeVisible();
    expect(await navigator.clipboard.readText()).toBe(
      shareMessage({ modelName: "Gemma", shareString: "dcshare1.secret" }),
    );
    expect(screen.getByRole("button", { name: "Done" })).toBeVisible();
  });

  it("copies the standalone install command for a new friend", async () => {
    const user = setupUser();
    renderDialog();
    await createFor(user, "Alex");

    await user.click(await screen.findByRole("radio", { name: "New to Dotcore" }));

    const command =
      "curl -fsSL https://dotcore.ai/install.sh | sh -s -- --add-share dcshare1.secret";
    expect(screen.getByText("on Alex's machine")).toBeVisible();
    expect(screen.getByText(command)).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Copy command" }));
    expect(await navigator.clipboard.readText()).toBe(command);
  });

  it("switches to the bare share string for the friend's console", async () => {
    const user = setupUser();
    renderDialog();
    await createFor(user, "Alex");

    await user.click(await screen.findByRole("radio", { name: "Console" }));

    expect(screen.queryByLabelText("message")).not.toBeInTheDocument();
    expect(screen.getByLabelText("share string")).toHaveTextContent("dcshare1.secret");
    expect(screen.getByText(/takes this share string\.$/)).toHaveTextContent(
      "In their console, under Models › Catalog, Add from a friend takes this share string.",
    );
    expect(screen.getByRole("button", { name: "Copy share string" })).toBeVisible();
    expect(
      screen.getByText("Shown only once. Send it privately: it works like a password."),
    ).toBeVisible();
  });

  it("switches to the command the friend runs on their machine", async () => {
    const user = setupUser();
    renderDialog();
    await createFor(user, "Alex");

    await user.click(await screen.findByRole("radio", { name: "Command line" }));

    expect(screen.queryByLabelText("message")).not.toBeInTheDocument();
    expect(screen.getByText("on Alex's machine")).toBeVisible();
    expect(screen.getByText("dotc model share add dcshare1.secret")).toBeVisible();
    expect(screen.getByRole("button", { name: "Copy command" })).toBeVisible();
    expect(
      screen.getByText("Shown only once. Send it privately: it works like a password."),
    ).toBeVisible();
  });

  it("turns the friend's step done once the watch shows the share added", async () => {
    const user = setupUser();
    const { shares, watch } = renderDialog();
    await createFor(user, "Alex");
    await screen.findByLabelText("message");
    await waitFor(() => expect(watch.watchedKinds()).toContain("modelShares"));
    await act(() => watch.tick());
    expect(stepTitles()).toContain("active: Alex adds it");

    shares.added = true;
    await act(() => watch.tick());

    await waitFor(() =>
      expect(stepTitles()).toEqual([
        "done: Shared with Alex",
        "done: Send Alex the share",
        "done: Alex added it",
      ]),
    );
    expect(screen.queryByLabelText("message")).not.toBeInTheDocument();
  });

  it("asks which route to share only when the model has several", async () => {
    const user = setupUser();
    const { props } = renderDialog({ models: [{ ...gemma, routes: [chat, coding] }] });

    await user.selectOptions(await screen.findByRole("combobox", { name: "Route" }), "coding");
    await createFor(user, "Sam");

    await waitFor(() => expect(props.onCreate).toHaveBeenCalledExactlyOnceWith("route-2", "Sam"));
  });

  it("asks which model to share when opened with several, and names it once created", async () => {
    const user = setupUser();
    const { props } = renderDialog({ models: [gemma, qwen] });

    await screen.findByRole("dialog", { name: "Share a model" });
    expect(screen.queryByRole("combobox", { name: "Route" })).not.toBeInTheDocument();
    await user.selectOptions(screen.getByRole("combobox", { name: "Model" }), "Qwen");
    await createFor(user, "Sam");

    await waitFor(() => expect(props.onCreate).toHaveBeenCalledExactlyOnceWith("route-3", "Sam"));
    expect(await screen.findByRole("dialog", { name: "Share Qwen" })).toBeVisible();
  });

  it("shows a refusal on the create button and keeps the form", async () => {
    const user = setupUser();
    renderDialog({
      onCreate: () =>
        Promise.reject(new Error("Share was rejected: the route has an upstream member.")),
    });

    await createFor(user, "Alex");

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Share was rejected: the route has an upstream member.",
    );
    expect(screen.getByRole("textbox", { name: "Who is it for" })).toHaveValue("Alex");
  });

  it("closes on an outside click before the share is created", async () => {
    const user = setupUser();
    const { props } = renderDialog();
    await screen.findByRole("dialog", { name: "Share Gemma" });

    await clickOutside(user);

    expect(props.onOpenChange).toHaveBeenCalledExactlyOnceWith(false);
  });

  it("stays open on an outside click while the share is being created", async () => {
    const user = setupUser();
    const { props } = renderDialog({ onCreate: () => new Promise<CreatedModelShare>(() => {}) });
    await createFor(user, "Alex");

    await clickOutside(user);

    expect(props.onOpenChange).not.toHaveBeenCalled();
  });

  it("closes on an outside click once the friend adds the share", async () => {
    const user = setupUser();
    const { props, shares, watch } = renderDialog();
    await createFor(user, "Alex");
    await waitFor(() => expect(watch.watchedKinds()).toContain("modelShares"));
    shares.added = true;
    await act(() => watch.tick());
    await waitFor(() => expect(stepTitles()).toContain("done: Alex added it"));

    await clickOutside(user);

    expect(props.onOpenChange).toHaveBeenCalledExactlyOnceWith(false);
  });

  it("keeps the share string on Escape or an outside click until the friend adds it", async () => {
    const user = setupUser();
    const { props } = renderDialog();
    await createFor(user, "Alex");
    await screen.findByLabelText("message");

    await user.keyboard("{Escape}");
    await clickOutside(user);
    expect(props.onOpenChange).not.toHaveBeenCalled();
    expect(screen.getByLabelText("message")).toHaveTextContent("dcshare1.secret");

    await user.click(screen.getByRole("button", { name: "Done" }));
    expect(props.onOpenChange).toHaveBeenCalledExactlyOnceWith(false);
  });

  it("submits the first route when the chosen one disappears", async () => {
    const user = setupUser();
    const { props, rerender } = renderDialog({ models: [{ ...gemma, routes: [chat, coding] }] });

    await user.selectOptions(await screen.findByRole("combobox", { name: "Route" }), "coding");
    rerender({
      models: [{ ...gemma, routes: [chat, { inferenceRouteId: "route-4", name: "x" }] }],
    });
    await createFor(user, "Sam");

    await waitFor(() => expect(props.onCreate).toHaveBeenCalledExactlyOnceWith("route-1", "Sam"));
  });

  it("shares with a friend when no name is given", async () => {
    const user = setupUser();
    const { props } = renderDialog();

    await user.type(await screen.findByRole("textbox", { name: "Who is it for" }), "  ");
    await user.click(screen.getByRole("button", { name: "Create and copy" }));

    await waitFor(() =>
      expect(props.onCreate).toHaveBeenCalledExactlyOnceWith("route-1", "A friend"),
    );
    expect(await screen.findByLabelText("message")).toHaveTextContent("dcshare1.secret");
    expect(stepTitles()).toEqual([
      "done: Shared with your friend",
      "active: Send your friend the share",
      "active: Your friend adds it",
    ]);
  });
});
