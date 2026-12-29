import { create } from "@bufbuild/protobuf";
import { Code, ConnectError } from "@connectrpc/connect";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { ModelDeploymentSchema } from "@/gen/dotcore/model/v1/deployment_pb";
import {
  AlreadyAddedSharedModelSchema,
  type CheckSharedModelResponse,
  CheckSharedModelResponseSchema,
} from "@/gen/dotcore/model/v1/service_pb";
import * as clipboard from "@/lib/clipboard";
import { productionTiming, setTiming } from "@/lib/timing";
import { useFakeTimersWithWaits } from "@/test/fake-timers";
import { setupUser } from "@/test/user";

import { FriendModelDialog } from "./friend-model-dialog";

const ASK_MESSAGE =
  "Can you share a model with me on Dotcore? In your console, go to Models › Shares, click Share a model, and send me the share string it gives you.";

const offer = create(CheckSharedModelResponseSchema, {
  proposedRouteName: "gemma-2",
  sharedBy: "sam",
  sharedName: "gemma",
});

const alreadyAdded = create(AlreadyAddedSharedModelSchema, {
  modelDeploymentId: "friend-gemma",
  routeName: "gemma",
});

const added = create(ModelDeploymentSchema, { modelDeploymentId: "friend-gemma" });

const revoked = new ConnectError(
  "Upstream endpoint preflight failed: The share was revoked; request URL: the sharing site's model list; HTTP status: 403",
  Code.FailedPrecondition,
);

const writeClipboard = vi.fn<typeof clipboard.writeClipboard>();
beforeEach(() => {
  writeClipboard.mockReset().mockResolvedValue(undefined);
  vi.spyOn(clipboard, "writeClipboard").mockImplementation(writeClipboard);
});

function clickOutside(user: ReturnType<typeof setupUser>) {
  return user.click(document.querySelector('[data-slot="dialog-overlay"]')!);
}

function renderDialog(props: Partial<Parameters<typeof FriendModelDialog>[0]> = {}) {
  const handlers = {
    add: vi.fn(() => Promise.resolve({ deployment: added })),
    check: vi.fn(() => Promise.resolve(offer)),
    onOpenChange: vi.fn(),
    onOpenModel: vi.fn(),
    ...props,
  };
  render(<FriendModelDialog existingRouteNames={["chat"]} {...handlers} />);
  return handlers;
}

function steps() {
  return within(screen.getByRole("dialog"))
    .getAllByRole("listitem")
    .map((step) => [
      step.dataset.status,
      step.firstElementChild?.nextElementSibling?.firstElementChild?.textContent,
    ]);
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, reject, resolve };
}

describe("FriendModelDialog", () => {
  it("asks before extending a friend's grant to anonymous callers", async () => {
    const user = setupUser();
    const { add } = renderDialog();
    await user.click(await screen.findByLabelText("Share string"));
    await user.paste("dcshare1.abc");
    await user.click(await screen.findByRole("switch", { name: "Require API key" }));
    await user.click(screen.getByRole("button", { name: "Add model" }));
    const prompt = await screen.findByRole("dialog", { name: "Allow anonymous access?" });
    expect(prompt).toHaveTextContent(offer.sharedName);
    expect(add).not.toHaveBeenCalled();
    await user.click(within(prompt).getByRole("button", { name: "Allow access" }));
    expect(add).toHaveBeenCalledExactlyOnceWith({
      routeName: offer.proposedRouteName,
      shareString: "dcshare1.abc",
      allowAnonymous: true,
      confirmAnonymousUpstream: true,
    });
  });
  it("closes on an outside click", async () => {
    const user = setupUser();
    const { onOpenChange } = renderDialog();
    await screen.findByLabelText("Share string");

    await clickOutside(user);

    expect(onOpenChange).toHaveBeenCalledExactlyOnceWith(false);
  });

  it("stays open on an outside click while the model is being added", async () => {
    const user = setupUser();
    const add = vi.fn(() => new Promise<{ deployment: typeof added }>(() => {}));
    const { onOpenChange } = renderDialog({ add });
    await user.click(await screen.findByLabelText("Share string"));
    await user.paste("dcshare1.abc");
    await user.click(await screen.findByRole("button", { name: "Add model" }));
    expect(add).toHaveBeenCalledOnce();

    await clickOutside(user);

    expect(onOpenChange).not.toHaveBeenCalled();
  });

  it("opens on a message to ask a friend, ready to copy", async () => {
    const user = setupUser();
    renderDialog();

    expect(await screen.findByText(ASK_MESSAGE)).toBeVisible();
    expect(steps()).toEqual([
      ["active", "Paste the share string"],
      ["todo", "Add it to your site"],
      ["todo", "Use it"],
    ]);
    await waitFor(() => expect(screen.getByLabelText("Share string")).toHaveFocus());

    await user.click(screen.getByRole("button", { name: "Copy message" }));
    expect(writeClipboard).toHaveBeenCalledExactlyOnceWith(ASK_MESSAGE);
  });

  it("checks a pasted share string at once, adds it under the proposed name and opens it", async () => {
    const user = setupUser();
    const { add, check, onOpenModel } = renderDialog();

    await user.click(await screen.findByLabelText("Share string"));
    await user.paste(" dcshare1.abc ");

    const name = await screen.findByLabelText("Name");
    expect(check).toHaveBeenCalledExactlyOnceWith("dcshare1.abc");
    expect(name).toHaveValue("gemma-2");
    expect(name).toHaveFocus();
    expect(steps()).toEqual([
      ["done", "gemma"],
      ["active", "Add it to your site"],
      ["todo", "Use it"],
    ]);

    await user.clear(name);
    await user.type(name, "friend-gemma");
    await user.click(screen.getByRole("button", { name: "Add model" }));

    expect(await screen.findByRole("button", { name: "Open model" })).toHaveFocus();
    expect(add).toHaveBeenCalledExactlyOnceWith({
      routeName: "friend-gemma",
      shareString: "dcshare1.abc",
    });
    expect(steps()).toEqual([
      ["done", "gemma"],
      ["done", "Added as friend-gemma"],
      ["active", "Use it"],
    ]);
    expect(screen.queryByRole("button", { name: "Cancel" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Chat with it" })).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Open model" }));
    expect(onOpenModel).toHaveBeenCalledExactlyOnceWith({ deployment: added, kind: "added" });
  });

  it("ends a share already added on Close and Open model, focused, opening the earlier model", async () => {
    const user = setupUser();
    const { add, onOpenModel } = renderDialog({
      check: vi.fn(() =>
        Promise.resolve(
          create(CheckSharedModelResponseSchema, {
            ...offer,
            alreadyAdded,
            proposedRouteName: undefined,
          }),
        ),
      ),
    });

    await user.click(await screen.findByLabelText("Share string"));
    await user.paste("dcshare1.abc");

    expect(await screen.findByRole("button", { name: "Open model" })).toHaveFocus();
    expect(steps()).toEqual([
      ["done", "gemma"],
      ["done", "Already added as gemma"],
      ["active", "Use it"],
    ]);
    expect(screen.getAllByRole("button", { name: "Close" })).toHaveLength(2);
    expect(screen.queryByRole("button", { name: "Cancel" })).not.toBeInTheDocument();
    expect(screen.queryByLabelText("Name")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Add model" })).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Open model" }));
    expect(onOpenModel).toHaveBeenCalledExactlyOnceWith({
      kind: "existing",
      modelDeploymentId: "friend-gemma",
    });
    expect(add).not.toHaveBeenCalled();
  });

  it("reports a share already added with no route without a route name", async () => {
    const user = setupUser();
    renderDialog({
      check: vi.fn(() =>
        Promise.resolve(
          create(CheckSharedModelResponseSchema, {
            ...offer,
            alreadyAdded: create(AlreadyAddedSharedModelSchema, {
              modelDeploymentId: "friend-gemma",
            }),
          }),
        ),
      ),
    });

    await user.click(await screen.findByLabelText("Share string"));
    await user.paste("dcshare1.abc");

    await waitFor(() => expect(steps()[1]).toEqual(["done", "Already added"]));
  });

  it("reports a share added since the check as already added under its route", async () => {
    const user = setupUser();
    const { add, onOpenModel } = renderDialog({
      add: vi.fn(() => Promise.resolve({ alreadyAdded, deployment: added })),
    });

    await user.click(await screen.findByLabelText("Share string"));
    await user.paste("dcshare1.abc");
    await user.click(await screen.findByRole("button", { name: "Add model" }));

    expect(await screen.findByRole("button", { name: "Open model" })).toBeVisible();
    expect(add).toHaveBeenCalledExactlyOnceWith({
      routeName: "gemma-2",
      shareString: "dcshare1.abc",
    });
    expect(steps()).toEqual([
      ["done", "gemma"],
      ["done", "Already added as gemma"],
      ["active", "Use it"],
    ]);

    await user.click(screen.getByRole("button", { name: "Open model" }));
    expect(onOpenModel).toHaveBeenCalledExactlyOnceWith({
      kind: "existing",
      modelDeploymentId: "friend-gemma",
    });
  });

  it("shows Checking… until the latest string's answer, ignoring an earlier one", async () => {
    const user = setupUser();
    const first = deferred<CheckSharedModelResponse>();
    const second = deferred<CheckSharedModelResponse>();
    const check = vi
      .fn<(shareString: string) => Promise<CheckSharedModelResponse>>()
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise);
    renderDialog({ check });

    await user.click(await screen.findByLabelText("Share string"));
    await user.paste("dcshare1.old");
    expect(await screen.findByRole("status")).toHaveTextContent("Checking…");
    await user.clear(screen.getByLabelText("Share string"));
    await user.paste("dcshare1.new");

    second.resolve(offer);
    expect(await screen.findByText("gemma")).toBeVisible();
    await act(async () => {
      first.reject(revoked);
      await first.promise.catch(() => undefined);
    });

    expect(check.mock.calls).toEqual([["dcshare1.old"], ["dcshare1.new"]]);
    expect(steps()[0]).toEqual(["done", "gemma"]);
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });

  it("checks typed text once typing pauses and a paste at once", async () => {
    useFakeTimersWithWaits();
    setTiming(productionTiming);
    const user = setupUser();
    // Unanswered checks keep the field on screen.
    const { check } = renderDialog({
      check: vi.fn(() => new Promise<CheckSharedModelResponse>(() => {})),
    });

    await user.type(await screen.findByLabelText("Share string"), "dcshare1.abc");
    await act(async () => vi.advanceTimersByTimeAsync(productionTiming.shareCheckInputMs - 1));
    expect(check).not.toHaveBeenCalled();

    await act(async () => vi.advanceTimersByTimeAsync(1));
    expect(check).toHaveBeenCalledExactlyOnceWith("dcshare1.abc");

    await user.clear(screen.getByLabelText("Share string"));
    await user.paste("dcshare1.def");
    expect(check).toHaveBeenLastCalledWith("dcshare1.def");
  });

  it("turns a revoked share into a warning and checks a new paste again", async () => {
    const user = setupUser();
    const check = vi
      .fn<(shareString: string) => Promise<CheckSharedModelResponse>>()
      .mockRejectedValueOnce(revoked)
      .mockResolvedValueOnce(offer);
    renderDialog({ check });

    const field = await screen.findByLabelText("Share string");
    await user.click(field);
    await user.paste("dcshare1.abc");

    expect(await screen.findByText("Ask your friend for a new share string.")).toBeVisible();
    expect(steps()).toEqual([
      ["warning", "This share was revoked"],
      ["todo", "Add it to your site"],
      ["todo", "Use it"],
    ]);
    expect(field).toHaveValue("dcshare1.abc");
    expect(field).toBeEnabled();

    await user.tripleClick(field);
    await user.paste("dcshare1.abc");

    expect(await screen.findByLabelText("Name")).toHaveValue("gemma-2");
    expect(check.mock.calls).toEqual([["dcshare1.abc"], ["dcshare1.abc"]]);
  });

  it("tells what to do with a string that isn't a share string", async () => {
    const user = setupUser();
    renderDialog({
      check: () =>
        Promise.reject(
          new ConnectError(
            "this is not a Dotcore share string; copy the whole string",
            Code.InvalidArgument,
          ),
        ),
    });

    await user.click(await screen.findByLabelText("Share string"));
    await user.paste("hello");

    expect(
      await screen.findByText("This is not a Dotcore share string; copy the whole string."),
    ).toBeVisible();
    expect(steps()[0]).toEqual(["warning", "This share string can't be read"]);
  });

  it("refuses a taken name and shows a failed add on the button", async () => {
    const user = setupUser();
    const add = vi.fn(() =>
      Promise.reject(new ConnectError("their site is offline", Code.FailedPrecondition)),
    );
    renderDialog({ add });

    await user.click(await screen.findByLabelText("Share string"));
    await user.paste("dcshare1.abc");
    const name = await screen.findByLabelText("Name");
    await user.clear(name);
    await user.type(name, "chat");
    await user.click(screen.getByRole("button", { name: "Add model" }));

    expect(add).not.toHaveBeenCalled();
    expect(name).toBeInvalid();
    expect(name).toHaveFocus();

    await user.type(name, "-2");
    await user.click(screen.getByRole("button", { name: "Add model" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Add was rejected: their site is offline.",
    );
    expect(add).toHaveBeenCalledExactlyOnceWith({
      routeName: "chat-2",
      shareString: "dcshare1.abc",
    });
    expect(steps()[1]).toEqual(["active", "Add it to your site"]);
  });

  it("opens checking a share string pasted before it, and offers the chat once added", async () => {
    const user = setupUser();
    const onChat = vi.fn();
    const { add, check } = renderDialog({ initialShareString: " dcshare1.abc ", onChat });

    expect(await screen.findByLabelText("Name")).toHaveValue("gemma-2");
    expect(check).toHaveBeenCalledExactlyOnceWith("dcshare1.abc");
    expect(screen.queryByText(ASK_MESSAGE)).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Add model" }));

    expect(await screen.findByRole("button", { name: "Chat with it" })).toHaveFocus();
    expect(add).toHaveBeenCalledExactlyOnceWith({
      routeName: "gemma-2",
      shareString: "dcshare1.abc",
    });

    await user.click(screen.getByRole("button", { name: "Chat with it" }));
    expect(onChat).toHaveBeenCalledExactlyOnceWith(added, "gemma-2");
  });
});
