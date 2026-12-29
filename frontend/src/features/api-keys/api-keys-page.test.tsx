import { create } from "@bufbuild/protobuf";
import { timestampFromDate } from "@bufbuild/protobuf/wkt";
import { Code, ConnectError } from "@connectrpc/connect";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import type { ApiKeyClient } from "@/api/api-key-client";
import { ApiKeysPage } from "@/features/api-keys/api-keys-page";
import { ApiKeysTable } from "@/features/api-keys/api-keys-table";
import {
  type ApiKey,
  ApiKeySchema,
  CreateApiKeyResponseSchema,
  ListApiKeysResponseSchema,
  RevokeApiKeyResponseSchema,
} from "@/gen/dotcore/access/v1/api_keys_pb";
import { productionTiming, setTiming } from "@/lib/timing";
import { useFakeTimersWithWaits } from "@/test/fake-timers";
import { renderWithClients } from "@/test/render-with-clients";
import { setupUser } from "@/test/user";

const fakeSecret = "fixture-only-not-a-real-api-key";
const active = key("active", "Notebook");
const expired = key("expired", "Old evaluation", { expiresAt: stamp("2020-01-01") });
const revoked = key("revoked", "Retired prototype", {
  expiresAt: stamp("2020-01-01"),
  revokedAt: stamp("2020-01-02"),
});

function setup(keys: ApiKey[] = [], firstListError?: ConnectError) {
  const user = setupUser();
  const client = {
    listApiKeys: vi
      .fn<ApiKeyClient["listApiKeys"]>()
      .mockResolvedValue(create(ListApiKeysResponseSchema, { keys })),
    createApiKey: vi.fn<ApiKeyClient["createApiKey"]>(),
    revokeApiKey: vi.fn<ApiKeyClient["revokeApiKey"]>(),
  };
  if (firstListError) client.listApiKeys.mockRejectedValueOnce(firstListError);
  return { user, client, ...renderWithClients(<ApiKeysPage />, { apiKeyClient: client }) };
}

async function openCreate(user: ReturnType<typeof setupUser>) {
  await waitFor(() => expect(screen.getByRole("button", { name: "Create API key" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Create API key" }));
  return within(screen.getByRole("dialog", { name: "Create API key" }));
}

function key(apiKeyId: string, name: string, rest: Partial<ApiKey> = {}): ApiKey {
  return create(ApiKeySchema, { apiKeyId, name, createdAt: stamp("2019-01-01"), ...rest });
}

function stamp(date: string) {
  return timestampFromDate(new Date(`${date}T10:00:00Z`));
}

function row(name: string) {
  return within(screen.getByRole("row", { name: new RegExp(name) }));
}

describe("API keys page", () => {
  it("lists metadata and confirms revocation for unrevoked keys", async () => {
    const { client, user } = setup([active, expired, revoked]);
    await screen.findByText(active.name);
    expect(row(active.name).getByText("Active")).toBeVisible();
    expect(row(active.name).getByText("Never")).toBeVisible();
    expect(row(active.name).getByText("No expiry")).toBeVisible();
    expect(row(expired.name).getByText("Expired")).toBeVisible();
    expect(row(revoked.name).getByText("Revoked")).toBeVisible();
    expect(
      row(expired.name).getByRole("button", { name: "Actions for Old evaluation" }),
    ).toBeEnabled();
    expect(row(revoked.name).queryByRole("button")).not.toBeInTheDocument();

    const opener = row(active.name).getByRole("button", { name: "Actions for Notebook" });
    await user.click(opener);
    await user.click(await screen.findByRole("menuitem", { name: "Revoke…" }));
    const confirmation = within(screen.getByRole("dialog", { name: /revoke.*notebook/i }));
    const cancel = confirmation.getByRole("button", { name: "Cancel" });
    await waitFor(() => expect(cancel).toHaveFocus());
    await user.click(cancel);
    await waitFor(() => expect(opener).toHaveFocus());
    expect(client.revokeApiKey).not.toHaveBeenCalled();

    client.revokeApiKey.mockRejectedValueOnce(
      new ConnectError("fixture unavailable", Code.Unavailable),
    );
    client.revokeApiKey.mockResolvedValueOnce(
      create(RevokeApiKeyResponseSchema, { key: { ...active, revokedAt: stamp("2020-01-02") } }),
    );
    await user.click(opener);
    await user.click(await screen.findByRole("menuitem", { name: "Revoke…" }));
    const retryDialog = within(await screen.findByRole("dialog", { name: /revoke.*notebook/i }));
    await user.click(retryDialog.getByRole("button", { name: "Revoke key" }));
    expect(await retryDialog.findByRole("alert")).toHaveTextContent("Could not confirm revocation");
    expect(screen.getByText("Active")).toBeInTheDocument();
    await user.click(retryDialog.getByRole("button", { name: "Revoke key" }));
    await waitFor(() => expect(row(active.name).getByText("Revoked")).toBeVisible());
    expect(client.revokeApiKey).toHaveBeenCalledWith(
      { apiKeyId: active.apiKeyId },
      expect.anything(),
    );
    expect(row(active.name).queryByRole("button")).not.toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent("Revoked Notebook.");
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Create API key" })).toHaveFocus(),
    );
  });

  it("still offers revocation for an expired key", async () => {
    const user = setupUser();
    const onRevoke = vi.fn();
    render(<ApiKeysTable keys={[expired]} onRevoke={onRevoke} />);

    const button = row(expired.name).getByRole("button", { name: "Actions for Old evaluation" });
    await user.click(button);
    await user.click(await screen.findByRole("menuitem", { name: "Revoke…" }));
    expect(onRevoke).toHaveBeenCalledExactlyOnceWith(expired, button);
  });

  it("refreshes expiry at the deadline and on tab return", () => {
    setTiming(productionTiming);
    useFakeTimersWithWaits();
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    const soon = key("soon", "Trial", { expiresAt: timestampFromDate(new Date(Date.now() + 500)) });
    const later = key("later", "Backup", { expiresAt: stamp("2091-07-16") });
    const { unmount } = render(<ApiKeysTable keys={[soon, later, revoked]} onRevoke={vi.fn()} />);

    act(() => {
      vi.advanceTimersByTime(499);
    });
    expect(row(soon.name).getByText("Active")).toBeVisible();
    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(row(soon.name).getByText("Expired")).toBeVisible();
    expect(row(later.name).getByText("Active")).toBeVisible();
    expect(vi.getTimerCount()).toBe(1);

    visibility.mockReturnValue("hidden");
    fireEvent(document, new Event("visibilitychange"));
    expect(vi.getTimerCount()).toBe(0);
    vi.setSystemTime(new Date("2092-01-01"));
    visibility.mockReturnValue("visible");
    fireEvent(document, new Event("visibilitychange"));
    expect(row(later.name).getByText("Expired")).toBeVisible();
    expect(vi.getTimerCount()).toBe(0);
    expect(row(later.name).getByRole("button", { name: "Actions for Backup" })).toBeEnabled();

    vi.setSystemTime(new Date("2091-01-01"));
    fireEvent(document, new Event("visibilitychange"));
    expect(row(later.name).getByText("Active")).toBeVisible();
    expect(vi.getTimerCount()).toBe(1);
    unmount();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("creates with an expiry, copies the exact secret, and removes it on Escape", async () => {
    setTiming(productionTiming);
    useFakeTimersWithWaits();
    const { client, user } = setup();
    const dialog = await openCreate(user);
    const clipboard = vi.spyOn(navigator.clipboard, "writeText");
    const storage = vi.spyOn(Storage.prototype, "setItem");
    const future = "2091-07-16";
    const expiresAt = timestampFromDate(new Date(`${future}T00:00:00`));
    client.createApiKey.mockResolvedValueOnce(
      create(CreateApiKeyResponseSchema, {
        key: key("created", "Studio", { expiresAt }),
        secret: fakeSecret,
      }),
    );

    await user.type(dialog.getByRole("textbox", { name: "Name" }), " Studio ");
    fireEvent.change(dialog.getByLabelText(/expires on/i), { target: { value: future } });
    await user.click(dialog.getByRole("button", { name: "Create key" }));
    expect(client.createApiKey).toHaveBeenCalledExactlyOnceWith(
      { name: "Studio", expiresAt },
      expect.anything(),
    );
    const disclosure = within(await screen.findByRole("dialog", { name: "API key created" }));
    expect(disclosure.getByText(fakeSecret)).toBeVisible();
    await user.click(disclosure.getByRole("button", { name: "Copy API key" }));
    expect(await disclosure.findByRole("status")).toHaveTextContent("Copied to clipboard");
    expect(clipboard).toHaveBeenCalledExactlyOnceWith(fakeSecret);
    expect(storage).not.toHaveBeenCalled();

    await user.keyboard("{Escape}");
    expect(screen.queryByText(fakeSecret)).not.toBeInTheDocument();
    expect(row("Studio").getByText("Active")).toBeVisible();
    const fresh = await openCreate(user);
    expect(fresh.getByRole("textbox", { name: "Name" })).toHaveValue("");
    expect(screen.queryByText(fakeSecret)).not.toBeInTheDocument();
  });

  it("validates both fields before creating and leaves expiry optional", async () => {
    const { client, user } = setup();
    const dialog = await openCreate(user);
    const name = dialog.getByRole("textbox", { name: "Name" });
    const expiry = dialog.getByLabelText(/expires on/i);
    fireEvent.change(expiry, { target: { value: "2001-01-01" } });
    await user.click(dialog.getByRole("button", { name: "Create key" }));
    expect(name).toHaveFocus();
    expect(name).toHaveAttribute("aria-invalid", "true");
    expect(expiry).toHaveAttribute("aria-invalid", "true");
    expect(client.createApiKey).not.toHaveBeenCalled();

    await user.type(name, "Notebook");
    fireEvent.change(expiry, { target: { value: "" } });
    client.createApiKey.mockRejectedValueOnce(
      new ConnectError("fixture duplicate", Code.AlreadyExists),
    );
    await user.click(dialog.getByRole("button", { name: "Create key" }));
    expect(client.createApiKey).toHaveBeenCalledExactlyOnceWith(
      { name: "Notebook", expiresAt: undefined },
      expect.anything(),
    );
    expect(await dialog.findByText("Name in use")).toBeVisible();
    expect(screen.queryByRole("dialog", { name: "API key created" })).not.toBeInTheDocument();
  });

  it("retries a failed list without treating it as empty", async () => {
    const { client, user } = setup([], new ConnectError("fixture offline", Code.Unavailable));
    expect(await screen.findByRole("alert")).toHaveTextContent("Could not load API keys");
    expect(screen.queryByText("No API keys yet")).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Try again" }));
    expect(screen.getByRole("heading", { name: "API keys" })).toHaveFocus();
    expect(await screen.findByText("No API keys yet")).toBeVisible();
    expect(client.listApiKeys).toHaveBeenCalledTimes(2);
  });

  it("aborts an outstanding create when the page leaves and discards a late response", async () => {
    const { client, user, unmount } = setup();
    type Response = Awaited<ReturnType<ApiKeyClient["createApiKey"]>>;
    let deliver!: (value: Response) => void;
    const response = new Promise<Response>((resolve) => {
      deliver = resolve;
    });
    client.createApiKey.mockReturnValueOnce(response);
    const dialog = await openCreate(user);
    await user.type(dialog.getByRole("textbox", { name: "Name" }), "Left page");
    await user.click(dialog.getByRole("button", { name: "Create key" }));
    const signal = client.createApiKey.mock.calls[0]?.[1]?.signal;
    expect(signal?.aborted).toBe(false);

    unmount();
    expect(signal?.aborted).toBe(true);
    await act(async () => {
      deliver(
        create(CreateApiKeyResponseSchema, { key: key("late", "Left page"), secret: fakeSecret }),
      );
      await response;
    });
    expect(screen.queryByText(fakeSecret)).not.toBeInTheDocument();
  });
});
