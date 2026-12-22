import { vi } from "vitest";

export class FakeUPlot {
  bbox = { height: 100, left: 0, top: 0, width: 600 };
  cursor = { idx: null };
  over = document.createElement("div");
  setData = vi.fn();
  redraw = vi.fn();
  setCursor = vi.fn();
  setSize = vi.fn();
  valToPos = vi.fn(() => 0);
  destroy = vi.fn();
}
