/**
 * A message about one field's value: an error stops the form from moving on, a warning and a note
 * never do. The tag is two or three words naming the kind of fix; the text is the full sentence
 * with what to do.
 */
export interface FieldMessage {
  tag: string;
  text: string;
  tone: FieldMessageTone;
}

export type FieldMessageTone = "error" | "note" | "warning";

/** A validation error with its tag, such as `Required`, and its full sentence. */
export function fieldError(tag: string, text: string): FieldMessage {
  return { tag, text, tone: "error" };
}
