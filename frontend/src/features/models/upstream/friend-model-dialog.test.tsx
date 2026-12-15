import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { setupUser } from "@/test/user";

import { FriendModelDialog } from "./friend-model-dialog";

function renderDialog(props: Partial<Parameters<typeof FriendModelDialog>[0]> = {}) {
  const onSubmit = vi.fn();
  render(
    <FriendModelDialog
      existingRouteNames={["chat"]}
      onOpenChange={vi.fn()}
      onSubmit={onSubmit}
      open
      {...props}
    />,
  );
  return onSubmit;
}

describe("FriendModelDialog", () => {
  it("requires the share string and submits nothing without it", async () => {
    const user = setupUser();
    const onSubmit = renderDialog();

    await user.click(await screen.findByRole("button", { name: "Add model" }));

    expect(onSubmit).not.toHaveBeenCalled();
    expect(screen.getByLabelText("Share string")).toHaveFocus();
    expect(screen.getByLabelText("Share string")).toBeInvalid();
  });

  it("submits the trimmed share string with an empty route name for the friend's name", async () => {
    const user = setupUser();
    const onSubmit = renderDialog();

    await user.type(await screen.findByLabelText("Share string"), " dcshare1.abc ");
    await user.click(screen.getByRole("button", { name: "Add model" }));

    expect(onSubmit).toHaveBeenCalledExactlyOnceWith({
      routeName: "",
      shareString: "dcshare1.abc",
    });
  });

  it("checks a typed route name against the site's routes", async () => {
    const user = setupUser();
    const onSubmit = renderDialog();

    await user.type(await screen.findByLabelText("Share string"), "dcshare1.abc");
    await user.type(screen.getByLabelText("Route name"), "chat");
    await user.click(screen.getByRole("button", { name: "Add model" }));

    expect(onSubmit).not.toHaveBeenCalled();
    expect(screen.getByLabelText("Route name")).toBeInvalid();
    expect(screen.getByLabelText("Route name")).toHaveFocus();
  });

  it("shows a failed add on the button", async () => {
    renderDialog({ error: "Add may not have completed: their site is offline." });
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Add may not have completed: their site is offline.",
    );
  });

  it("locks the form while connecting", async () => {
    renderDialog({ pending: true });

    expect(await screen.findByRole("button", { name: "Connecting…" })).toBeDisabled();
    expect(screen.getByLabelText("Share string")).toBeDisabled();
  });
});
