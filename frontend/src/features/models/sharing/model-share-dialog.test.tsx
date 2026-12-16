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

  it("keeps the share string when Escape is pressed on the second screen", async () => {
    const user = setupUser();
    const onOpenChange = vi.fn();
    render(
      <ModelShareDialog
        modelName="Gemma"
        onCreate={() => Promise.resolve("dcshare1.secret")}
        onOpenChange={onOpenChange}
        open
        routes={[chat]}
      />,
    );

    await user.type(await screen.findByRole("textbox", { name: "Who is it for" }), "Alex");
    await user.click(screen.getByRole("button", { name: "Create share" }));
    await screen.findByRole("dialog", { name: "Share string for Alex" });

    await user.keyboard("{Escape}");
    expect(onOpenChange).not.toHaveBeenCalled();
    expect(screen.getByLabelText("Share string")).toHaveTextContent("dcshare1.secret");

    await user.click(screen.getByRole("button", { name: "Done" }));
    expect(onOpenChange).toHaveBeenCalledExactlyOnceWith(false);
  });

  it("submits the first route when the chosen one disappears", async () => {
    const user = setupUser();
    const onCreate = vi.fn(() => Promise.resolve("dcshare1.secret"));
    const props = { modelName: "Gemma", onCreate, onOpenChange: vi.fn(), open: true };
    const { rerender } = render(<ModelShareDialog {...props} routes={[chat, coding]} />);

    await user.selectOptions(await screen.findByRole("combobox", { name: "Route" }), "coding");
    rerender(
      <ModelShareDialog {...props} routes={[chat, { inferenceRouteId: "route-3", name: "x" }]} />,
    );
    await user.type(screen.getByRole("textbox", { name: "Who is it for" }), "Sam");
    await user.click(screen.getByRole("button", { name: "Create share" }));

    await waitFor(() => expect(onCreate).toHaveBeenCalledExactlyOnceWith("route-1", "Sam"));
  });

  describe("who is it for validation", () => {
    const field = () => screen.getByRole("textbox", { name: "Who is it for" });
    // The dialog moves focus to the field after it opens; tabbing before that starts elsewhere.
    const waitForInitialFocus = () => waitFor(() => expect(field()).toHaveFocus());

    it("leaves an untouched field alone when focus passes through it", async () => {
      const user = setupUser();
      renderDialog(vi.fn());

      await waitForInitialFocus();
      await user.tab();
      await user.tab();

      expect(field()).not.toHaveAttribute("aria-invalid", "true");
      expect(screen.queryByText("Required")).not.toBeInTheDocument();
    });

    it("flags an emptied field on blur", async () => {
      const user = setupUser();
      renderDialog(vi.fn());

      await user.type(await screen.findByRole("textbox", { name: "Who is it for" }), "A");
      await user.clear(field());
      await user.tab();

      expect(field()).toHaveAttribute("aria-invalid", "true");
      expect(screen.getByText("Required")).toBeVisible();
    });

    it("keeps Required while only spaces are typed, and clears it once a name is", async () => {
      const user = setupUser();
      renderDialog(vi.fn());

      await user.click(await screen.findByRole("button", { name: "Create share" }));
      expect(screen.getByText("Required")).toBeVisible();

      await user.type(field(), "  ");
      expect(field()).toHaveAttribute("aria-invalid", "true");
      expect(screen.getByText("Required")).toBeVisible();

      await user.type(field(), "Al");
      expect(field()).not.toHaveAttribute("aria-invalid", "true");
      expect(screen.queryByText("Required")).not.toBeInTheDocument();
    });

    it("focuses the field when the share is submitted empty", async () => {
      const user = setupUser();
      const onCreate = vi.fn();
      renderDialog(onCreate);

      await waitForInitialFocus();
      await user.tab();
      await user.click(screen.getByRole("button", { name: "Create share" }));

      expect(onCreate).not.toHaveBeenCalled();
      expect(field()).toHaveFocus();
      expect(field()).toHaveAttribute("aria-invalid", "true");
    });
  });
});
