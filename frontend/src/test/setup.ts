import "@testing-library/jest-dom/vitest";

import { configure } from "@testing-library/dom";
import { cleanup } from "@testing-library/react";
import { afterEach, beforeEach, vi } from "vitest";

import { setTiming, type Timing } from "@/lib/timing";

import { ASYNC_UTIL_TIMEOUT_MS } from "./deadlines";

// One deadline policy: the test timeout and this lookup limit come from `./deadlines`. The defaults
// (5s per test, 1s per lookup) flake correct tests under parallel-worker load in CI, for example a
// module re-import after `vi.resetModules()` or an async UI callback. The limits only give
// assertions more time to pass; a test or lookup that never resolves still fails.
configure({ asyncUtilTimeout: ASYNC_UTIL_TIMEOUT_MS });

// Tests run without UI delays, and retries and reconnects come quickly without spinning. A steady
// refresh waits on nothing, so it never comes within a test. A test whose behavior depends on a
// delay or a refresh sets the production timing for itself.
const testTiming: Timing = Object.freeze({
  loadingRevealMs: 0,
  loadingMinimumVisibleMs: 0,
  sidebarPeekEnterMs: 0,
  sidebarPeekLeaveMs: 0,
  scenarioInputMs: 0,
  commandPreviewInputMs: 0,
  shareCheckInputMs: 0,
  tooltipOpenMs: 0,
  copyFeedbackMs: 0,
  pollRetryMs: Object.freeze([10]),
  logReconnectMs: Object.freeze([10]),
  resourceWatchReopenMs: 10,
  // An hour, which no test outlives; a delay past 2^31-1 ms would fire at once instead.
  profileCompatibilityRefreshMs: 60 * 60 * 1_000,
  recommendationReadMs: 10,
  // An hour, which no test outlives, so the countdown only moves in tests that drive it.
  commandCountdownTickMs: 60 * 60 * 1_000,
});

setTiming(testTiming);

// jsdom's viewport width, which puts responsive components on their desktop layout.
const JSDOM_DEFAULT_WIDTH = 1024;

afterEach(() => {
  cleanup();
  setTiming(testTiming);
  // Files share one environment, so state a test leaves on the window reaches the next file.
  delete window.__DOTCORE_CONFIG__;
  // Stored preferences (for example simulated latency, which adds a header link) would otherwise
  // change what later files render.
  window.localStorage.clear();
  window.sessionStorage.clear();
  Object.defineProperty(window, "innerWidth", {
    configurable: true,
    value: JSDOM_DEFAULT_WIDTH,
    writable: true,
  });
});

// The sidebar primitive's useIsMobile hook reads window.matchMedia, which jsdom does not
// implement. Stubbed globally because the console shell renders the sidebar on every route, so
// any test that mounts a route through the router or the layout needs this. jsdom's default
// 1024px innerWidth already puts the primitive on its desktop branch regardless of `matches`.
beforeEach(() => {
  window.matchMedia = vi.fn().mockImplementation((query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    dispatchEvent: vi.fn(),
  }));
});
