import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { Status } from "@/components/ui/status";

describe("Status", () => {
  it("announces its text politely, after a spinner that respects reduced motion", () => {
    render(<Status>Checking which profiles can run…</Status>);

    const status = screen.getByRole("status");
    expect(status).toHaveTextContent("Checking which profiles can run…");
    expect(status).toHaveClass("text-muted-foreground");
    const spinner = status.querySelector("svg");
    expect(spinner).toHaveAttribute("aria-hidden", "true");
    expect(spinner).toHaveClass("animate-spin", "motion-reduce:animate-none");
  });

  it("forwards its id so a control can reference it as its description", () => {
    render(<Status id="targets-status">Loading machines…</Status>);

    expect(screen.getByRole("status")).toHaveAttribute("id", "targets-status");
  });
});
