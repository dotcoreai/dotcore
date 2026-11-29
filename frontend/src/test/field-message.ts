import { screen } from "@testing-library/react";

/**
 * The announced copy of a field error shown as a label-row tag, found by its full sentence. A
 * focused field also opens the sentence in a popover, so the text alone can match twice.
 */
export function fieldError(text: string): HTMLElement {
  const alert = screen.queryAllByRole("alert").find((element) => element.textContent === text);
  if (!alert) throw new Error(`No field error reads "${text}".`);
  return alert;
}
