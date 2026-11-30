import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { fieldError, type FieldMessage } from "@/lib/field-message";
import { setTiming, timing } from "@/lib/timing";
import { setupUser } from "@/test/user";

const help = "Requests generated at once; more wait in a queue.";

function ParallelRequestsField({ error }: { error?: FieldMessage }) {
  return (
    <>
      <Field controlId="parallel" error={error} help={help} label="Parallel requests">
        {(control) => <Input {...control} />}
      </Field>
      <button type="button">Elsewhere</button>
    </>
  );
}

function helpButton() {
  return screen.getByRole("button", { name: "About Parallel requests" });
}

function helpPopover() {
  return screen.queryByRole("dialog", { name: "About Parallel requests" });
}

describe("Field", () => {
  it("names the control with its label and describes it with the help while the popover is closed", () => {
    render(<ParallelRequestsField />);

    const input = screen.getByRole("textbox", { name: "Parallel requests" });
    expect(helpPopover()).toBeNull();
    expect(input).toHaveAccessibleDescription(help);
    expect(input).not.toHaveAttribute("aria-invalid");
    expect(screen.getByText(help)).not.toBeVisible();
  });

  it("describes an invalid control with its help, then its error", () => {
    render(<ParallelRequestsField error={fieldError("Not whole", "Enter a whole number.")} />);

    const input = screen.getByRole("textbox", { name: "Parallel requests" });
    expect(input).toHaveAttribute("aria-invalid", "true");
    expect(input).toHaveAccessibleDescription(`${help} Enter a whole number.`);
    expect(screen.getByRole("alert")).toHaveTextContent("Enter a whole number.");
  });

  it("shows facts only in the popover, not in the accessible description", async () => {
    const user = setupUser();
    render(
      <Field
        controlId="parallel"
        facts={<p>Range 1–64 requests</p>}
        help={help}
        label="Parallel requests"
      >
        {(control) => <Input {...control} />}
      </Field>,
    );

    expect(screen.getByRole("textbox", { name: "Parallel requests" })).toHaveAccessibleDescription(
      help,
    );
    await user.click(helpButton());
    expect(
      await screen.findByRole("dialog", { name: "About Parallel requests" }),
    ).toHaveTextContent(`${help}Range 1–64 requests`);
  });

  it("opens the help on hover and closes it when the pointer leaves", async () => {
    const user = setupUser();
    render(<ParallelRequestsField />);

    await user.hover(helpButton());
    expect(
      await screen.findByRole("dialog", { name: "About Parallel requests" }),
    ).toHaveTextContent(help);

    await user.unhover(helpButton());
    await waitFor(() => expect(helpPopover()).toBeNull());
  });

  it("opens the help on keyboard focus, keeps it on Enter and closes it on Tab away", async () => {
    const user = setupUser();
    render(<ParallelRequestsField />);

    await user.tab();
    expect(helpButton()).toHaveFocus();
    expect(
      await screen.findByRole("dialog", { name: "About Parallel requests" }),
    ).toHaveTextContent(help);

    await user.keyboard("{Enter}");
    expect(helpPopover()).not.toBeNull();
    expect(helpButton()).toHaveFocus();

    await user.tab();
    expect(screen.getByRole("textbox", { name: "Parallel requests" })).toHaveFocus();
    await waitFor(() => expect(helpPopover()).toBeNull());
  });

  it("closes the help on the Tab keydown, before focus moves", async () => {
    const user = setupUser();
    render(<ParallelRequestsField />);

    await user.tab();
    expect(await screen.findByRole("dialog", { name: "About Parallel requests" })).toBeVisible();

    // A popup still open when focus moves strands focus; the real race needs a browser.
    fireEvent.keyDown(helpButton(), { key: "Tab" });
    expect(helpPopover()).toBeNull();
    expect(helpButton()).toHaveFocus();
  });

  it("opens the help on click and closes it on Escape", async () => {
    // A hover delay longer than the test keeps the click the only way the help opens.
    setTiming({ ...timing(), tooltipOpenMs: 60_000 });
    const user = setupUser();
    render(<ParallelRequestsField />);

    await user.click(helpButton());
    expect(
      await screen.findByRole("dialog", { name: "About Parallel requests" }),
    ).toHaveTextContent(help);

    await user.keyboard("{Escape}");
    await waitFor(() => expect(helpPopover()).toBeNull());
  });

  it("opens the help on tap and closes it on a tap outside", async () => {
    const user = setupUser();
    render(<ParallelRequestsField />);

    await user.pointer({ keys: "[TouchA]", target: helpButton() });
    expect(
      await screen.findByRole("dialog", { name: "About Parallel requests" }),
    ).toHaveTextContent(help);

    await user.pointer({
      keys: "[TouchA]",
      target: screen.getByRole("button", { name: "Elsewhere" }),
    });
    await waitFor(() => expect(helpPopover()).toBeNull());
  });

  describe("messages", () => {
    const overcommitted = {
      tag: "Requests may fail",
      text: "Total context is below what all requests need.",
      tone: "warning" as const,
    };

    function LabelRowField({ error }: { error?: FieldMessage }) {
      return (
        <>
          <Field
            controlId="total"
            error={error}
            help={help}
            label="Total context"
            message={overcommitted}
            summary="Context memory shared by all requests."
          >
            {(control) => <Input {...control} />}
          </Field>
          <button type="button">Elsewhere</button>
        </>
      );
    }

    it("shows a warning as a tag in the label row, with its sentence as the description", () => {
      const { container } = render(<LabelRowField />);

      const tag = screen.getByRole("button", {
        name: "Requests may fail: Total context is below what all requests need.",
      });
      const labelRow = screen.getByText("Total context", { selector: "label" }).parentElement;
      expect(labelRow).toContainElement(tag);
      expect(tag).toHaveTextContent("Requests may fail");
      expect(screen.getByRole("textbox", { name: "Total context" })).toHaveAccessibleDescription(
        `Context memory shared by all requests. ${help} Total context is below what all requests need.`,
      );
      expect(screen.queryByRole("alert")).toBeNull();
      // Nothing is added under the control: the field holds its label block and control only.
      expect(container.querySelector("[data-slot=field]")?.children).toHaveLength(2);
    });

    it("shows an error in place of the warning, opening its sentence while the control has focus", async () => {
      const user = setupUser();
      render(<LabelRowField error={fieldError("Required", "Total context is required.")} />);

      const input = screen.getByRole("textbox", { name: "Total context" });
      expect(input).toHaveAttribute("aria-invalid", "true");
      expect(screen.getByRole("button", { name: /^Required: / })).toHaveTextContent("Required");
      expect(screen.queryByRole("button", { name: /^Requests may fail/ })).toBeNull();
      expect(screen.getByRole("alert")).toHaveTextContent("Total context is required.");
      expect(screen.queryByRole("dialog")).toBeNull();

      await user.click(input);
      expect(await screen.findByRole("dialog")).toHaveTextContent("Total context is required.");

      await user.click(screen.getByRole("button", { name: "Elsewhere" }));
      await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    });

    it("shows the error's own tag in the label row and nothing under the control", () => {
      const { container } = render(
        <LabelRowField error={fieldError("Out of range", "Total context must be 8k or more.")} />,
      );

      const tag = screen.getByRole("button", {
        name: "Out of range: Total context must be 8k or more.",
      });
      expect(tag).toHaveTextContent("Out of range");
      expect(
        screen.getByText("Total context", { selector: "label" }).parentElement,
      ).toContainElement(tag);
      expect(container.querySelector("[data-slot=field]")?.children).toHaveLength(2);
      expect(container.querySelector("[data-slot=field]")?.lastElementChild).toContainElement(
        screen.getByRole("textbox", { name: "Total context" }),
      );
    });

    it("shows a note in a muted tag that never opens on focus", async () => {
      const user = setupUser();
      render(
        <Field
          controlId="total"
          label="Total context"
          message={{ tag: "8k unused", text: "The engine can't use it.", tone: "note" }}
        >
          {(control) => <Input {...control} />}
        </Field>,
      );

      const tag = screen.getByRole("button", { name: "8k unused: The engine can't use it." });
      expect(tag).toHaveClass("text-muted-foreground");
      await user.click(screen.getByRole("textbox", { name: "Total context" }));
      expect(screen.queryByRole("dialog")).toBeNull();
    });
  });
});
