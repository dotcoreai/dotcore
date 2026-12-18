/**
 * The share string in a text, whatever its version: the text itself, or the one inside a message
 * that carries it. Absent when the text holds none.
 */
export function shareStringIn(text: string): string | undefined {
  return /dcshare\d+\.[A-Za-z0-9+/_=-]+/.exec(text)?.[0];
}
