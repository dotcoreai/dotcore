import { render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { ActionButton } from "@/components/ui/action-button";
import { setupUser } from "@/test/user";

const sentence = "Deploy was rejected: the machine is busy. Try again when it finishes.";

function tooltip() {
  return document.querySelector("[data-slot=tooltip-content]");
}

describe("ActionButton", () => {
  it("turns red with an alert icon and describes itself with the sentence while it has an error", () => {
    const { rerender } = render(<ActionButton size="lg">Deploy</ActionButton>);
    const button = screen.getByRole("button", { name: "Deploy" });
    expect(button).not.toHaveAttribute("data-error");
    expect(button).not.toHaveAccessibleDescription();
    expect(button).not.toHaveClass("bg-destructive");
    expect(screen.queryByRole("alert")).toBeNull();

    rerender(
      <ActionButton error={sentence} size="lg">
        Deploy
      </ActionButton>,
    );
    // The same element takes the state, so focus stays on it.
    expect(screen.getByRole("button", { name: "Deploy" })).toBe(button);
    expect(button).toHaveAttribute("data-error");
    expect(button).toHaveClass("bg-destructive", "border-destructive", "h-control-lg");
    expect(button).toHaveAccessibleDescription(sentence);
    // The sentence is announced from a copy that takes no space on the page.
    expect(screen.getByRole("alert")).toHaveTextContent(sentence);
    expect(screen.getByRole("alert")).toHaveClass("sr-only");
  });

  it("keeps its width: the icon's room is margin until the error shows", () => {
    const { rerender } = render(<ActionButton>Deploy</ActionButton>);
    const button = screen.getByRole("button", { name: "Deploy" });
    const content = button.firstElementChild!;
    expect(content).toHaveClass("mx-[11px]");
    expect(content.querySelector("svg")).toBeNull();
    expect(button).toHaveTextContent(/^Deploy$/);

    rerender(<ActionButton error={sentence}>Deploy</ActionButton>);
    expect(content).not.toHaveClass("mx-[11px]");
    expect(content).toHaveClass("gap-1.5");
    expect(content.firstElementChild).toHaveClass("size-4");
    expect(content.firstElementChild).toHaveAttribute("aria-hidden", "true");
    expect(button).toHaveTextContent(/^Deploy$/);
  });

  it("shows the sentence on hover and on keyboard focus", async () => {
    const user = setupUser();
    render(
      <>
        <ActionButton error={sentence}>Deploy</ActionButton>
        <button type="button">Elsewhere</button>
      </>,
    );

    await user.hover(screen.getByRole("button", { name: "Deploy" }));
    await waitFor(() => expect(tooltip()).toHaveTextContent(sentence));
    await user.unhover(screen.getByRole("button", { name: "Deploy" }));
    await waitFor(() => expect(tooltip()).toBeNull());

    await user.tab();
    expect(screen.getByRole("button", { name: "Deploy" })).toHaveFocus();
    await waitFor(() => expect(tooltip()).toHaveTextContent(sentence));
  });

  it("stays focusable and shows its sentence while disabled with an error, without acting", async () => {
    const user = setupUser();
    const onClick = vi.fn();
    render(
      <ActionButton disabled error={sentence} onClick={onClick}>
        Send
      </ActionButton>,
    );
    const button = screen.getByRole("button", { name: "Send" });
    expect(button).toHaveAttribute("aria-disabled", "true");
    expect(button).not.toHaveAttribute("disabled");

    await user.hover(button);
    await waitFor(() => expect(tooltip()).toHaveTextContent(sentence));
    await user.click(button);
    expect(onClick).not.toHaveBeenCalled();

    await user.unhover(button);
    await waitFor(() => expect(tooltip()).toBeNull());
    await user.tab();
    expect(button).toHaveFocus();
    await waitFor(() => expect(tooltip()).toHaveTextContent(sentence));
  });

  it("is natively disabled without an error", () => {
    render(<ActionButton disabled>Send</ActionButton>);
    expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
  });

  it("shows no tooltip without an error", async () => {
    const user = setupUser();
    render(<ActionButton>Deploy</ActionButton>);

    await user.hover(screen.getByRole("button", { name: "Deploy" }));
    await user.tab();
    expect(tooltip()).toBeNull();
  });

  it("still runs its action when pressed, to retry", async () => {
    const user = setupUser();
    const onClick = vi.fn();
    render(
      <ActionButton error={sentence} onClick={onClick}>
        Deploy
      </ActionButton>,
    );

    await user.click(screen.getByRole("button", { name: "Deploy" }));
    expect(onClick).toHaveBeenCalledOnce();
  });
});
