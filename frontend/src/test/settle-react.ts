import { act } from "@testing-library/react";

/**
 * Waits until React has run the work it already scheduled, such as the effects of its last commit.
 * A lookup over asynchronously loaded data can resolve as soon as an element is committed, before
 * its effects attach the listeners that pointer events need, such as a tooltip's hover.
 */
export async function settleReact(): Promise<void> {
  // An async act waits one macrotask, which runs after React's scheduler task already queued.
  await act(async () => {});
}
