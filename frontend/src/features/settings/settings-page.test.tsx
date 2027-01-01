import { create } from "@bufbuild/protobuf";
import { Code, ConnectError } from "@connectrpc/connect";
import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import type { SiteClient } from "@/api/site-client";
import {
  GetHuggingFaceTokenStatusResponseSchema,
  UpdateHuggingFaceTokenResponseSchema,
} from "@/gen/dotcore/site/v1/service_pb";
import { productionTiming, setTiming } from "@/lib/timing";
import { fakeSiteClient } from "@/test/fake-site-client";
import { useFakeTimersWithWaits } from "@/test/fake-timers";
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
  getHuggingFaceTokenStatus = vi.fn<SiteClient["getHuggingFaceTokenStatus"]>(() =>
    Promise.resolve(readStatus(configured)),
  ),
) {
  const updateHuggingFaceToken = vi.fn(fakeSiteClient().updateHuggingFaceToken);
  const siteClient = fakeSiteClient({ getHuggingFaceTokenStatus, updateHuggingFaceToken });
  const view = renderWithClients(<SettingsPage />, { siteClient });
  return { ...view, getHuggingFaceTokenStatus, updateHuggingFaceToken, user: setupUser() };
}

const tokenField = () => screen.getByLabelText("Hugging Face token");
const confirmButton = (name: string) =>
  within(screen.getByRole("dialog", { name: /Hugging Face token/ })).getByRole("button", { name });
const requestOptions = expect.objectContaining({
  signal: expect.any(AbortSignal) as unknown,
}) as unknown;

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

  it.each([
    { action: "Replace" as const, confirm: "Save token", configured: true },
    { action: "Remove" as const, confirm: "Remove token", configured: false },
  ])("recovers from a stalled $action and ignores a late reply", async (scenario) => {
    useFakeTimersWithWaits();
    setTiming(productionTiming);
    const { getHuggingFaceTokenStatus, updateHuggingFaceToken, user } = renderSettings(true);
    let finish!: (response: ReturnType<typeof updatedStatus>) => void;
    updateHuggingFaceToken.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    );
    await user.click(await screen.findByRole("button", { name: `${scenario.action} token` }));
    if (scenario.action === "Replace") await user.type(tokenField(), secondToken);
    getHuggingFaceTokenStatus.mockResolvedValueOnce(readStatus(scenario.configured));
    await user.click(confirmButton(scenario.confirm));
    expect(confirmButton("Cancel")).toBeDisabled();

    const options = updateHuggingFaceToken.mock.calls[0]?.[1];
    const deadline = productionTiming.siteTokenRequestTimeoutMs;
    expect(options?.timeoutMs).toBe(deadline);
    expect(options?.signal?.aborted).toBe(false);
    await act(() => vi.advanceTimersByTimeAsync(deadline));

    const action = await screen.findByRole("button", {
      name: scenario.configured ? "Replace token" : "Add token",
    });
    expect(action).toBeEnabled();
    expect(options?.signal?.aborted).toBe(true);
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(screen.getByText(scenario.configured ? "Configured" : "Not configured")).toBeVisible();
    const guidance =
      scenario.action === "Replace"
        ? "Could not confirm the replacement. Enter the token you want to use and save it again."
        : "Could not confirm the token change. Check the current status before trying again.";
    expect(action).toHaveAccessibleDescription(guidance);

    await act(() => Promise.resolve(finish(updatedStatus(!scenario.configured))));
    expect(action).toHaveAccessibleDescription(guidance);
    expect(screen.getByText(scenario.configured ? "Configured" : "Not configured")).toBeVisible();
    expect(updateHuggingFaceToken).toHaveBeenCalledTimes(1);
    expect(getHuggingFaceTokenStatus).toHaveBeenCalledTimes(2);
    await user.click(action);
    expect(tokenField()).toHaveValue("");
  });

  it("lets the operator retry a stalled status refresh without retrying the mutation", async () => {
    useFakeTimersWithWaits();
    setTiming(productionTiming);
    const { getHuggingFaceTokenStatus, updateHuggingFaceToken, user } = renderSettings(true);
    getHuggingFaceTokenStatus.mockImplementationOnce(() => new Promise(() => {}));
    updateHuggingFaceToken.mockRejectedValueOnce(new ConnectError("Lost reply", Code.Unavailable));
    await user.click(await screen.findByRole("button", { name: "Remove token" }));
    await user.click(confirmButton("Remove token"));
    await waitFor(() => expect(getHuggingFaceTokenStatus).toHaveBeenCalledTimes(2));
    const deadline = productionTiming.siteTokenRequestTimeoutMs;
    const readOptions = getHuggingFaceTokenStatus.mock.calls[1]?.[1];
    expect(readOptions?.timeoutMs).toBe(deadline);
    await act(() => vi.advanceTimersByTimeAsync(deadline));

    expect(readOptions?.signal?.aborted).toBe(true);
    expect(screen.getByText("Could not load token status.")).toBeVisible();
    getHuggingFaceTokenStatus.mockResolvedValueOnce(readStatus(false));
    const retry = screen.getByRole("button", { name: "Try again" });
    expect(retry).toHaveAccessibleDescription(/could not confirm the token change/i);
    await user.click(retry);
    expect(await screen.findByText("Not configured")).toBeVisible();
    expect(updateHuggingFaceToken).toHaveBeenCalledTimes(1);
    expect(getHuggingFaceTokenStatus).toHaveBeenCalledTimes(3);
  });

  it("aborts a pending mutation without refreshing after unmount or a late failure", async () => {
    useFakeTimersWithWaits();
    setTiming(productionTiming);
    const { getHuggingFaceTokenStatus, updateHuggingFaceToken, unmount, user } = renderSettings();
    let fail!: (reason: unknown) => void;
    updateHuggingFaceToken.mockImplementationOnce(
      () =>
        new Promise((_, reject) => {
          fail = reject;
        }),
    );
    await user.click(await screen.findByRole("button", { name: "Add token" }));
    await user.type(tokenField(), firstToken);
    await user.click(confirmButton("Save token"));
    const signal = updateHuggingFaceToken.mock.calls[0]?.[1]?.signal;
    expect(signal?.aborted).toBe(false);
    unmount();
    expect(signal?.aborted).toBe(true);
    await act(() => vi.advanceTimersByTimeAsync(productionTiming.siteTokenRequestTimeoutMs));
    await act(() => Promise.resolve(fail(new ConnectError(firstToken, Code.Unavailable))));
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(getHuggingFaceTokenStatus).toHaveBeenCalledTimes(1);
    expect(updateHuggingFaceToken).toHaveBeenCalledTimes(1);
  });

  it("retains the durability warning through an invalid retry and cancellation until a successful update", async () => {
    const { getHuggingFaceTokenStatus, updateHuggingFaceToken, user } = renderSettings(true);
    updateHuggingFaceToken
      .mockRejectedValueOnce(
        new ConnectError("Write failed", Code.Unavailable, {
          "dotcore-hugging-face-token-persistence": "failed",
        }),
      )
      .mockRejectedValueOnce(new ConnectError(secondToken, Code.InvalidArgument))
      .mockRejectedValueOnce(new ConnectError("Lost reply", Code.Unavailable))
      .mockResolvedValueOnce(updatedStatus(true));
    const replace = () => screen.findByRole("button", { name: "Replace token" });
    const save = async (token: string) => {
      await user.click(await replace());
      await user.type(tokenField(), token);
      await user.click(confirmButton("Save token"));
    };

    await save(firstToken);
    const warning = "The token change took effect but may not survive a restart.";
    expect(await replace()).toHaveAccessibleDescription(warning);
    await save(secondToken);
    expect(tokenField()).toHaveAccessibleDescription("Check the token and try again.");
    await user.click(confirmButton("Cancel"));
    expect(await replace()).toHaveAccessibleDescription(warning);
    expect(getHuggingFaceTokenStatus).toHaveBeenCalledTimes(2);

    await save(secondToken);
    expect(await replace()).toHaveAccessibleDescription(
      "Could not confirm the replacement. Enter the token you want to use and save it again. " +
        "An earlier token change took effect but may not survive a restart.",
    );
    await save(secondToken);
    expect(await replace()).not.toHaveAccessibleDescription();
    expect(getHuggingFaceTokenStatus).toHaveBeenCalledTimes(4);
  });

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
