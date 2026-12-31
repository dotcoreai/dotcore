import { create } from "@bufbuild/protobuf";
import { Code, ConnectError } from "@connectrpc/connect";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import {
  GetHuggingFaceTokenStatusResponseSchema,
  UpdateHuggingFaceTokenResponseSchema,
} from "@/gen/dotcore/site/v1/service_pb";
import { fakeSiteClient } from "@/test/fake-site-client";
import { renderWithClients } from "@/test/render-with-clients";
import { setupUser } from "@/test/user";

import { SettingsPage } from "./settings-page";

const firstToken = "hf_synthetic_console_first";
const secondToken = "hf_synthetic_console_replacement";
const readStatus = (configured: boolean) =>
  create(GetHuggingFaceTokenStatusResponseSchema, { configured });
const updatedStatus = (configured: boolean) =>
  create(UpdateHuggingFaceTokenResponseSchema, { configured });

function renderSettings(
  configured = false,
  getHuggingFaceTokenStatus = vi.fn(() => Promise.resolve(readStatus(configured))),
) {
  const updateHuggingFaceToken = vi.fn(fakeSiteClient().updateHuggingFaceToken);
  const siteClient = fakeSiteClient({ getHuggingFaceTokenStatus, updateHuggingFaceToken });
  const view = renderWithClients(<SettingsPage />, { siteClient });
  return { ...view, getHuggingFaceTokenStatus, updateHuggingFaceToken, user: setupUser() };
}

const tokenField = () => screen.getByLabelText("Hugging Face token");
const confirmButton = (name: string) =>
  within(screen.getByRole("dialog")).getByRole("button", { name });
const requestOptions = { signal: expect.any(AbortSignal) as unknown };

describe("site token settings", () => {
  it("distinguishes a pending or failed read from an unset token and lets the operator retry", async () => {
    let rejectRead!: (reason: unknown) => void;
    const getHuggingFaceTokenStatus = vi.fn(
      () =>
        new Promise<ReturnType<typeof readStatus>>((_, reject) => {
          rejectRead = reject;
        }),
    );
    const { user } = renderSettings(false, getHuggingFaceTokenStatus);
    expect(await screen.findByText("Loading token status…")).toBeVisible();
    expect(screen.queryByText("Not configured")).not.toBeInTheDocument();

    rejectRead(new ConnectError(firstToken, Code.Unavailable));
    expect(await screen.findByText(/Could not load token status/)).toBeVisible();
    expect(screen.queryByText("Not configured")).not.toBeInTheDocument();
    expect(document.body).not.toHaveTextContent(firstToken);

    getHuggingFaceTokenStatus.mockResolvedValueOnce(readStatus(false));
    await user.click(screen.getByRole("button", { name: "Try again" }));
    expect(await screen.findByText("Not configured")).toBeVisible();
  });

  it("adds and replaces a token with the exact submitted value without revealing or storing it", async () => {
    const { getHuggingFaceTokenStatus, updateHuggingFaceToken, user } = renderSettings();
    const store = vi.spyOn(Storage.prototype, "setItem");
    const url = window.location.href;
    await user.click(await screen.findByRole("button", { name: "Add token" }));
    expect(tokenField()).toHaveAttribute("type", "password");
    expect(tokenField()).toHaveValue("");
    await user.type(tokenField(), firstToken);
    getHuggingFaceTokenStatus.mockResolvedValue(readStatus(true));
    updateHuggingFaceToken.mockResolvedValue(updatedStatus(true));
    await user.click(confirmButton("Save token"));

    expect(updateHuggingFaceToken).toHaveBeenNthCalledWith(
      1,
      {
        operation: { case: "set", value: firstToken },
      },
      requestOptions,
    );
    expect(await screen.findByText("Configured")).toBeVisible();
    expect(getHuggingFaceTokenStatus).toHaveBeenCalledTimes(2);
    await user.click(await screen.findByRole("button", { name: "Replace token" }));
    expect(tokenField()).toHaveValue("");
    expect(
      screen.queryByRole("button", { name: /reveal|show token|copy token/i }),
    ).not.toBeInTheDocument();
    await user.type(tokenField(), secondToken);
    await user.click(confirmButton("Save token"));

    expect(updateHuggingFaceToken).toHaveBeenNthCalledWith(
      2,
      {
        operation: { case: "set", value: secondToken },
      },
      requestOptions,
    );
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    expect(getHuggingFaceTokenStatus).toHaveBeenCalledTimes(3);
    for (const token of [firstToken, secondToken]) {
      expect(document.body).not.toHaveTextContent(token);
      expect(JSON.stringify(store.mock.calls)).not.toContain(token);
    }
    expect(window.location.href).toBe(url);
  });

  it("ignores blank submissions and clears a cancelled draft", async () => {
    const { updateHuggingFaceToken, user } = renderSettings();
    await user.click(await screen.findByRole("button", { name: "Add token" }));
    await user.type(tokenField(), "  ");
    await user.click(confirmButton("Save token"));
    expect(tokenField()).toHaveAccessibleDescription("Enter a Hugging Face token.");
    expect(tokenField()).toHaveFocus();
    expect(updateHuggingFaceToken).not.toHaveBeenCalled();

    await user.type(tokenField(), firstToken);
    await user.click(confirmButton("Cancel"));
    await user.click(await screen.findByRole("button", { name: "Add token" }));
    expect(tokenField()).toHaveValue("");
    expect(updateHuggingFaceToken).not.toHaveBeenCalled();
  });

  it("removes a token only after confirmation and ignores duplicate submissions in flight", async () => {
    const { getHuggingFaceTokenStatus, updateHuggingFaceToken, user } = renderSettings(true);
    const opener = await screen.findByRole("button", { name: "Remove token" });
    await user.click(opener);
    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveAccessibleDescription(/machine.*defaults.*does not revoke/i);
    await user.click(confirmButton("Cancel"));
    expect(updateHuggingFaceToken).not.toHaveBeenCalled();
    expect(opener).toHaveFocus();

    let finish!: (response: ReturnType<typeof updatedStatus>) => void;
    updateHuggingFaceToken.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    );
    await user.click(opener);
    const form = confirmButton("Remove token").closest("form")!;
    fireEvent.submit(form);
    fireEvent.submit(form);
    expect(updateHuggingFaceToken).toHaveBeenCalledExactlyOnceWith(
      {
        operation: { case: "remove", value: {} },
      },
      requestOptions,
    );
    getHuggingFaceTokenStatus.mockResolvedValueOnce(readStatus(false));
    finish(updatedStatus(false));

    expect(await screen.findByText("Not configured")).toBeVisible();
    expect(screen.queryByRole("button", { name: "Remove token" })).not.toBeInTheDocument();
    expect(getHuggingFaceTokenStatus).toHaveBeenCalledTimes(2);
  });

  it("marks invalid input without showing the server error or assuming the token changed", async () => {
    const { getHuggingFaceTokenStatus, updateHuggingFaceToken, user } = renderSettings();
    updateHuggingFaceToken.mockRejectedValueOnce(
      new ConnectError(firstToken, Code.InvalidArgument),
    );
    await user.click(await screen.findByRole("button", { name: "Add token" }));
    await user.type(tokenField(), firstToken);
    await user.click(confirmButton("Save token"));

    await waitFor(() => expect(tokenField()).toHaveAttribute("aria-invalid", "true"));
    expect(tokenField()).toHaveAccessibleDescription("Check the token and try again.");
    expect(document.body).not.toHaveTextContent(firstToken);
    expect(getHuggingFaceTokenStatus).toHaveBeenCalledTimes(1);
  });

  it.each([
    [
      new Headers(),
      "Could not confirm the token change. Check the current status before trying again.",
    ],
    [
      new Headers({ "dotcore-hugging-face-token-persistence": "failed" }),
      "The token change took effect but may not survive a restart.",
    ],
  ])(
    "refreshes status after an uncertain update and distinguishes persistence failures (%s)",
    async (metadata, message) => {
      const { getHuggingFaceTokenStatus, updateHuggingFaceToken, user } = renderSettings();
      updateHuggingFaceToken.mockRejectedValueOnce(
        new ConnectError(firstToken, Code.Unavailable, metadata),
      );
      await user.click(await screen.findByRole("button", { name: "Add token" }));
      await user.type(tokenField(), firstToken);
      getHuggingFaceTokenStatus.mockResolvedValueOnce(readStatus(true));
      await user.click(confirmButton("Save token"));

      const replace = await screen.findByRole("button", { name: "Replace token" });
      expect(replace).toHaveAccessibleDescription(message);
      expect(screen.getByText("Configured")).toBeVisible();
      expect(document.body).not.toHaveTextContent(firstToken);
      expect(getHuggingFaceTokenStatus).toHaveBeenCalledTimes(2);
    },
  );

  it("keeps the durability warning visible if the confirmed removal leaves no remove button", async () => {
    const { getHuggingFaceTokenStatus, updateHuggingFaceToken, user } = renderSettings(true);
    updateHuggingFaceToken.mockRejectedValueOnce(
      new ConnectError("Write failed", Code.Unavailable, {
        "dotcore-hugging-face-token-persistence": "failed",
      }),
    );
    getHuggingFaceTokenStatus.mockResolvedValueOnce(readStatus(false));
    await user.click(await screen.findByRole("button", { name: "Remove token" }));
    await user.click(confirmButton("Remove token"));

    const add = await screen.findByRole("button", { name: "Add token" });
    expect(add).toHaveAccessibleDescription(
      "The token change took effect but may not survive a restart.",
    );
    expect(screen.getByText("Not configured")).toBeVisible();
    expect(screen.queryByRole("button", { name: "Remove token" })).not.toBeInTheDocument();
  });
});
