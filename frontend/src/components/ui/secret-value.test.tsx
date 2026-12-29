import { render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { SecretValue } from "@/components/ui/secret-value";
import * as clipboard from "@/lib/clipboard";
import { productionTiming, setTiming } from "@/lib/timing";
import { useFakeTimersWithWaits } from "@/test/fake-timers";
import { setupUser } from "@/test/user";

const SECRET = "hunter2-sentinel";

describe("SecretValue", () => {
  const readValue = vi.fn<() => Promise<string>>();
  const writeClipboard = vi.fn<typeof clipboard.writeClipboard>();

  beforeEach(() => {
    readValue.mockReset().mockResolvedValue(SECRET);
    writeClipboard.mockReset().mockResolvedValue(undefined);
    vi.spyOn(clipboard, "writeClipboard").mockImplementation(writeClipboard);
  });

  it("reads the value only when revealed and drops it when hidden", async () => {
    const user = setupUser();
    const { container } = render(<SecretValue label="Password" readValue={readValue} />);

    expect(readValue).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Reveal Password" })).toBeVisible();
    expect(screen.getByRole("button", { name: "Copy Password" })).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Reveal Password" }));
    expect(await screen.findByText(SECRET)).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Hide Password" }));
    expect(container).toHaveTextContent("••••••••");
    expect(container.innerHTML).not.toContain(SECRET);

    await user.click(screen.getByRole("button", { name: "Reveal Password" }));
    expect(await screen.findByText(SECRET)).toBeVisible();
    expect(readValue).toHaveBeenCalledTimes(2);
  });

  it("stays masked and says so when the value can't be read", async () => {
    setTiming(productionTiming);
    useFakeTimersWithWaits();
    const user = setupUser();
    readValue.mockRejectedValue(new Error("manager stopped"));
    render(<SecretValue label="Password" readValue={readValue} />);

    await user.click(screen.getByRole("button", { name: "Reveal Password" }));

    expect(await screen.findByRole("status")).toHaveTextContent(
      "Could not reveal Password. Try again.",
    );
    expect(screen.getByText("••••••••")).toBeVisible();
    expect(screen.getByRole("button", { name: "Reveal Password" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
  });

  it("copies the value without revealing it", async () => {
    const user = setupUser();
    const { container } = render(<SecretValue label="Password" readValue={readValue} />);

    await user.click(screen.getByRole("button", { name: "Copy Password" }));

    expect(writeClipboard).toHaveBeenCalledExactlyOnceWith(SECRET);
    expect(container).toHaveTextContent("••••••••");
    expect(container.innerHTML).not.toContain(SECRET);
    expect(screen.getByRole("button", { name: "Reveal Password" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
  });
});
