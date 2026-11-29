import { render, screen } from "@testing-library/react";
import { useState } from "react";
import { describe, expect, it } from "vitest";

import { LinkToggle } from "@/components/ui/link-toggle";
import { setupUser } from "@/test/user";

function LinkedName() {
  const [following, setFollowing] = useState(true);
  return (
    <LinkToggle
      following={following}
      onCustomize={() => setFollowing(false)}
      onFollow={() => setFollowing(true)}
      source="the model ID"
    />
  );
}

describe("LinkToggle", () => {
  it("says what the value follows on hover, unlinks on click and relinks on the next", async () => {
    const user = setupUser();
    render(<LinkedName />);

    const toggle = screen.getByRole("button", { name: "Follow the model ID" });
    expect(toggle).toHaveAttribute("aria-pressed", "true");
    await user.hover(toggle);
    expect(await screen.findByText("Follows the model ID. Click to set your own.")).toBeVisible();

    await user.click(toggle);
    expect(toggle).toHaveAttribute("aria-pressed", "false");
    await user.unhover(toggle);
    await user.hover(toggle);
    expect(
      await screen.findByText("Your own value. Click to follow the model ID again."),
    ).toBeVisible();

    await user.click(toggle);
    expect(toggle).toHaveAttribute("aria-pressed", "true");
  });
});
