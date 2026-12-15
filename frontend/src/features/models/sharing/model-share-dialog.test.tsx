import { render, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { setupUser } from "@/test/user";

import { ModelShareDialog, type ShareableRoute } from "./model-share-dialog";

const chat: ShareableRoute = { inferenceRouteId: "route-1", name: "chat" };
const coding: ShareableRoute = { inferenceRouteId: "route-2", name: "coding" };

function renderDialog(
  onCreate: (routeId: string, sharedWith: string) => Promise<string>,
  routes = [chat],
) {
  render(
    <ModelShareDialog
      modelName="Gemma"
      onCreate={onCreate}
      onOpenChange={vi.fn()}
      open
      routes={routes}
    />,
  );
}

describe("ModelShareDialog", () => {
  it("states the wake rule up front and asks who the share is for before creating", async () => {
    const user = setupUser();
    const onCreate = vi.fn(() => Promise.resolve("dcshare1.secret"));
    renderDialog(onCreate);

    const dialog = await screen.findByRole("dialog", { name: "Share Gemma" });
    expect(dialog).toHaveTextContent(
      "Their requests wake the model like any other request, and can pause models that take turns with it in a swap group.",
    );

    await user.click(within(dialog).getByRole("button", { name: "Create share" }));
    expect(onCreate).not.toHaveBeenCalled();
    expect(within(dialog).getByRole("textbox", { name: "Who is it for" })).toHaveFocus();
  });

  it("creates the share for the typed name and shows its string once", async () => {
    const user = setupUser();
    const onCreate = vi.fn(() => Promise.resolve("dcshare1.secret"));
    renderDialog(onCreate);

    await user.type(await screen.findByRole("textbox", { name: "Who is it for" }), "  Alex ");
    await user.click(screen.getByRole("button", { name: "Create share" }));

    expect(onCreate).toHaveBeenCalledExactlyOnceWith("route-1", "Alex");
    expect(await screen.findByRole("dialog", { name: "Share string for Alex" })).toBeVisible();
    expect(screen.getByLabelText("Share string")).toHaveTextContent("dcshare1.secret");
    expect(screen.getByRole("button", { name: "Copy share string" })).toBeVisible();
    expect(screen.queryByRole("button", { name: "Close" })).not.toBeInTheDocument();
  });

  it("asks which route to share only when the model has several", async () => {
    const user = setupUser();
    const onCreate = vi.fn(() => Promise.resolve("dcshare1.secret"));
    renderDialog(onCreate, [chat, coding]);

    await user.selectOptions(await screen.findByRole("combobox", { name: "Route" }), "coding");
    await user.type(screen.getByRole("textbox", { name: "Who is it for" }), "Sam");
    await user.click(screen.getByRole("button", { name: "Create share" }));

    await waitFor(() => expect(onCreate).toHaveBeenCalledExactlyOnceWith("route-2", "Sam"));
  });

  it("shows a refusal on the Create share button and keeps the form", async () => {
    const user = setupUser();
    const onCreate = vi.fn(() =>
      Promise.reject(new Error("Share was rejected: the route has an upstream member.")),
    );
    renderDialog(onCreate);

    await user.type(await screen.findByRole("textbox", { name: "Who is it for" }), "Alex");
    await user.click(screen.getByRole("button", { name: "Create share" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Share was rejected: the route has an upstream member.",
    );
    expect(screen.getByRole("textbox", { name: "Who is it for" })).toHaveValue("Alex");
  });
});
