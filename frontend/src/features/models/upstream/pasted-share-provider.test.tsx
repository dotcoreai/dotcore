import { fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter, useLocation } from "react-router-dom";
import { describe, expect, it } from "vitest";

import { usePastedShare } from "./pasted-share";
import { PastedShareProvider } from "./pasted-share-provider";

function Probe() {
  const { clear, shareString } = usePastedShare();
  const { pathname } = useLocation();

  return (
    <>
      <output aria-label="share">{shareString ?? "none"}</output>
      <output aria-label="path">{pathname}</output>
      <input aria-label="Search" />
      <button onClick={clear} type="button">
        Clear
      </button>
    </>
  );
}

function renderProvider() {
  render(
    <MemoryRouter initialEntries={["/machines"]}>
      <PastedShareProvider>
        <Probe />
      </PastedShareProvider>
    </MemoryRouter>,
  );
}

function paste(target: Element, text: string) {
  return fireEvent.paste(target, { clipboardData: { getData: () => text } });
}

describe("PastedShareProvider", () => {
  it("takes a share string pasted on the page to the catalog, and forgets it when cleared", () => {
    renderProvider();

    const handled = !paste(document.body, " dcshare1.abc\n");

    expect(handled).toBe(true);
    expect(screen.getByLabelText("share")).toHaveTextContent("dcshare1.abc");
    expect(screen.getByLabelText("path")).toHaveTextContent("/models/catalog");

    fireEvent.click(screen.getByRole("button", { name: "Clear" }));
    expect(screen.getByLabelText("share")).toHaveTextContent("none");
  });

  it("takes the share string out of a pasted message", () => {
    renderProvider();

    paste(
      document.body,
      "Add my model by running\ndotc model share add dcshare1.abc\nKeep it private.",
    );

    expect(screen.getByLabelText("share")).toHaveTextContent(/^dcshare1\.abc$/);
    expect(screen.getByLabelText("path")).toHaveTextContent("/models/catalog");
  });

  it("leaves other text and a paste into a field alone", () => {
    renderProvider();

    paste(document.body, "hello dcshare");
    paste(screen.getByLabelText("Search"), "dcshare1.abc");

    expect(screen.getByLabelText("share")).toHaveTextContent("none");
    expect(screen.getByLabelText("path")).toHaveTextContent("/machines");
  });

  it("leaves a paste alone while a dialog is open", () => {
    renderProvider();
    const dialog = document.createElement("div");
    dialog.dataset.slot = "dialog-content";
    document.body.append(dialog);

    paste(document.body, "dcshare1.abc");
    dialog.remove();

    expect(screen.getByLabelText("share")).toHaveTextContent("none");
  });
});
