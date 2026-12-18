import { describe, expect, it, vi } from "vitest";

// Guards the rendering scheduler reset in `./setup`: the first test leaves jsdom holding a fake
// timer, and the second needs a real animation frame to run.
describe("jsdom rendering after fake timers", () => {
  it("leaves a rendering update requested under fake timers", () => {
    vi.useFakeTimers();
    const button = document.createElement("button");
    document.body.append(button);
    button.focus();
    document.body.append(document.createElement("div"));
    button.remove();
    vi.useRealTimers();
  });

  it("still runs an animation frame", async () => {
    const frame = await new Promise<number>((resolve) => {
      window.requestAnimationFrame(resolve);
    });

    expect(frame).toBeGreaterThan(0);
  });
});
