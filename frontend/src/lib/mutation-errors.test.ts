import { Code, ConnectError } from "@connectrpc/connect";
import { describe, expect, it } from "vitest";

import { describeMutationError } from "./mutation-errors";

describe("describeMutationError", () => {
  const hint = () => "Check the Models page before retrying.";

  it("states a rejection with the service's reason as one sentence", () => {
    expect(
      describeMutationError(
        "Deploy",
        new ConnectError("the context would stop before it finishes.", Code.FailedPrecondition),
        hint,
      ),
    ).toBe("Deploy was rejected: the context would stop before it finishes.");
    expect(
      describeMutationError("Deploy", new ConnectError("no machine", Code.InvalidArgument), hint),
    ).toBe("Deploy was rejected: no machine.");
  });

  it("states an unknown outcome with the reason and the hint", () => {
    expect(
      describeMutationError("Deploy", new ConnectError("timed out. ", Code.Unavailable), hint),
    ).toBe("Deploy may not have completed: timed out. Check the Models page before retrying.");
    expect(describeMutationError("Deploy", new ConnectError("", Code.Unknown), hint)).toBe(
      "Deploy may not have completed: unknown error (no details from the service). Check the Models page before retrying.",
    );
  });

  it("names the status in plain words when the service sends no message", () => {
    expect(describeMutationError("Deploy", new ConnectError("", Code.PermissionDenied), hint)).toBe(
      "Deploy was rejected: permission denied (no details from the service).",
    );
    expect(describeMutationError("Deploy", new ConnectError("", Code.Unavailable), hint)).toBe(
      "Deploy may not have completed: unavailable (no details from the service). Check the Models page before retrying.",
    );
  });
});
