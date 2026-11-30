import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { Notice } from "@/components/ui/notice";

describe("Notice", () => {
  it.each([
    ["info", "border-primary/30", "bg-info", "text-primary"],
    ["destructive", "border-destructive/30", "bg-destructive/10", "text-destructive"],
    ["warning", "border-warning-foreground/30", "bg-warning", "text-warning-foreground"],
  ] as const)(
    "renders the %s tone with its border, chip, and ink classes",
    (tone, border, bg, fg) => {
      render(<Notice tone={tone}>Message</Notice>);

      const notice = screen.getByText("Message").closest("[data-slot=notice]");
      expect(notice).toHaveClass(border);
      expect(notice).toHaveClass(bg);
      expect(notice).toHaveClass(fg);
    },
  );

  it("leads every tone with its icon and shares one geometry", () => {
    render(<Notice tone="destructive">Message</Notice>);

    const notice = screen.getByText("Message").closest("[data-slot=notice]");
    expect(notice).toHaveClass("rounded-lg", "px-[15px]", "py-[13px]", "text-[12.5px]", "flex");
    expect(notice?.firstElementChild?.tagName).toBe("svg");
    expect(notice?.firstElementChild).toHaveAttribute("aria-hidden", "true");
  });

  it("defaults to the info tone and forwards arbitrary props", () => {
    render(<Notice role="status">Message</Notice>);

    const notice = screen.getByRole("status");
    expect(notice).toHaveClass("bg-info");
    expect(notice).toHaveTextContent("Message");
  });
});
