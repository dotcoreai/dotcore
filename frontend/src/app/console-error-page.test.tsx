import { render, screen } from "@testing-library/react";
import type { ReactNode } from "react";
import { createMemoryRouter, Outlet, RouterProvider } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  AppErrorBoundary,
  ConsolePageErrorBoundary,
  ConsoleRootErrorBoundary,
} from "@/app/console-error-page";
import { ConsoleLayout } from "@/app/console-layout";
import * as clipboard from "@/lib/clipboard";
import * as pageReload from "@/lib/reload-page";
import { productionTiming, setTiming } from "@/lib/timing";
import { FakeConsoleSettings } from "@/test/fake-console-settings";
import { renderWithClients } from "@/test/render-with-clients";
import { setupUser } from "@/test/user";
import { ThemeProvider } from "@/theme/theme-provider";

class FakeStorage {
  values = new Map<string, string>();

  getItem(key: string) {
    return this.values.get(key) ?? null;
  }

  removeItem(key: string) {
    this.values.delete(key);
  }

  setItem(key: string, value: string) {
    this.values.set(key, value);
  }
}

function ThrowingPage(): ReactNode {
  throw new Error("page exploded");
}

function ThrowingRoot(): ReactNode {
  throw new Error("shell exploded");
}

function renderConsoleAt(initialEntry: string) {
  const router = createMemoryRouter(
    [
      {
        element: <ConsoleLayout eventTarget={new EventTarget()} storage={new FakeStorage()} />,
        ErrorBoundary: ConsoleRootErrorBoundary,
        children: [
          {
            element: <Outlet />,
            ErrorBoundary: ConsolePageErrorBoundary,
            children: [
              { path: "/overview", element: <p>Overview content</p> },
              { path: "/", element: <p>Home content</p> },
              { path: "/boom", element: <ThrowingPage /> },
            ],
          },
        ],
      },
    ],
    { initialEntries: [initialEntry] },
  );

  renderWithClients(
    <ThemeProvider document={document} eventTarget={new EventTarget()} storage={new FakeStorage()}>
      <RouterProvider router={router} />
    </ThemeProvider>,
    { resourceWatchClient: new FakeConsoleSettings().resourceWatchClient() },
  );

  return { router };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("console error page", () => {
  it("keeps the console shell around a page error and collapses its details", async () => {
    const user = setupUser();
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => undefined);
    renderConsoleAt("/boom");

    const heading = await screen.findByRole("heading", {
      level: 1,
      name: "This page couldn't be shown",
    });
    expect(heading).toBeVisible();
    expect(screen.getByRole("banner")).toHaveTextContent("dotcore");
    expect(screen.getByRole("main")).toContainElement(heading);
    expect(screen.getByRole("link", { name: "Overview" })).toBeVisible();
    expect(screen.queryByText(/Unexpected Application Error/)).not.toBeInTheDocument();
    expect(screen.queryByText(/Hey developer/)).not.toBeInTheDocument();
    expect(consoleError).toHaveBeenCalled();

    const summary = screen.getByText("Error details");
    const details = summary.closest("details");
    expect(details).not.toHaveAttribute("open");

    await user.click(summary);

    expect(details).toHaveAttribute("open");
    const detailsText = details?.querySelector("pre")?.textContent ?? "";
    expect(detailsText).toContain("page exploded");
    expect(detailsText).toContain("Address: /boom");
    expect(detailsText).toContain("ThrowingPage");
  });

  it("clears the page error when a sidebar destination opens", async () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    const user = setupUser();
    renderConsoleAt("/boom");

    await screen.findByRole("heading", { level: 1, name: "This page couldn't be shown" });
    await user.click(screen.getByRole("link", { name: "Overview" }));

    expect(await screen.findByText("Overview content")).toBeVisible();
    expect(
      screen.queryByRole("heading", { level: 1, name: "This page couldn't be shown" }),
    ).not.toBeInTheDocument();
  });

  it("returns to the console home from Back to home", async () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    const user = setupUser();
    renderConsoleAt("/boom");

    await user.click(await screen.findByRole("link", { name: "Back to home" }));

    expect(await screen.findByText("Home content")).toBeVisible();
    expect(
      screen.queryByRole("heading", { level: 1, name: "This page couldn't be shown" }),
    ).not.toBeInTheDocument();
  });

  it("copies the exact error details and shows copy feedback", async () => {
    setTiming(productionTiming);
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    const writeClipboard = vi.fn<typeof clipboard.writeClipboard>().mockResolvedValue(undefined);
    vi.spyOn(clipboard, "writeClipboard").mockImplementation(writeClipboard);
    const user = setupUser();
    renderConsoleAt("/boom");

    await user.click(await screen.findByText("Error details"));
    const detailsText = document.querySelector("pre")?.textContent ?? "";
    expect(detailsText).toContain("page exploded");
    expect(detailsText).toContain("Address: /boom");

    await user.click(screen.getByRole("button", { name: "Copy error details" }));

    expect(writeClipboard).toHaveBeenCalledExactlyOnceWith(detailsText);
    expect(await screen.findByRole("status")).toHaveTextContent("Copied to clipboard");
  });

  it("reloads the document from Reload page", async () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    const reloadPage = vi.fn();
    vi.spyOn(pageReload, "reloadPage").mockImplementation(reloadPage);
    const user = setupUser();
    renderConsoleAt("/boom");

    await user.click(await screen.findByRole("button", { name: "Reload page" }));

    expect(reloadPage).toHaveBeenCalledOnce();
  });

  it("shows the standalone error page when the root route fails", async () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    const router = createMemoryRouter(
      [
        {
          path: "/",
          element: <ThrowingRoot />,
          ErrorBoundary: ConsoleRootErrorBoundary,
        },
      ],
      { initialEntries: ["/"] },
    );
    renderWithClients(
      <ThemeProvider
        document={document}
        eventTarget={new EventTarget()}
        storage={window.localStorage}
      >
        <RouterProvider router={router} />
      </ThemeProvider>,
    );

    const heading = await screen.findByRole("heading", {
      level: 1,
      name: "This page couldn't be shown",
    });
    expect(heading).toBeVisible();
    expect(screen.getByRole("banner")).toHaveTextContent("dotcore");
    expect(screen.getByRole("main")).toContainElement(heading);
    expect(screen.getByRole("button", { name: "Reload page" })).toBeVisible();
    expect(screen.getByRole("link", { name: "Back to home" })).toHaveAttribute("href", "/");
    expect(screen.getByText("Error details")).toBeInTheDocument();
  });

  it("shows the standalone error page when a provider outside the router fails", () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    render(
      <AppErrorBoundary>
        <ThrowingRoot />
      </AppErrorBoundary>,
    );

    expect(
      screen.getByRole("heading", { level: 1, name: "This page couldn't be shown" }),
    ).toBeVisible();
    expect(screen.getByRole("banner")).toHaveTextContent("dotcore");
    expect(screen.getByRole("button", { name: "Reload page" })).toBeVisible();
    expect(screen.getByRole("link", { name: "Back to home" })).toHaveAttribute("href", "/");
    expect(screen.queryByRole("link", { name: "Overview" })).not.toBeInTheDocument();
  });
});
