/**
 * A message about one field's value: an error stops the form from moving on, a warning and a note
 * never do. The tag is two or three words; the text is the full sentence with what to do.
 */
export interface FieldMessage {
  tag: string;
  text: string;
  tone: FieldMessageTone;
}

export type FieldMessageTone = "error" | "note" | "warning";

/**
 * A validation error as a field message. Its tag says what kind of fix it needs; the sentence
 * says the rest.
 */
// TODO: give every validation error its own tag when the field messages roll out console-wide,
// instead of guessing one from the English sentence.
export function errorMessage(error: string): FieldMessage {
  return {
    tag: /\brequired\.?$/i.test(error) ? "Required" : "Invalid value",
    text: error,
    tone: "error",
  };
}
