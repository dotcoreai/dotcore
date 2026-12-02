import { useEffect, useMemo, useState } from "react";

/** How a streamed list names its items and orders their versions. */
export interface StreamedListKeys<T> {
  generation: (item: T) => bigint;
  id: (item: T) => string | undefined;
}

/** A streamed list with the mutations the server accepted laid over it until the stream shows them. */
export interface AcceptedMutations<T> {
  /** Shows an accepted create or replace until the stream lists it at that generation or later. */
  accept: (item: T) => void;
  /** Absent until the first payload. */
  items?: T[];
  /** Hides an item whose deletion was accepted until the stream no longer lists it. */
  remove: (id: string) => void;
}

/**
 * A streamed list with accepted mutations laid over it. While `hold` is set (an item is being edited
 * or saved) the streamed list stays as it was when the hold began, so a stream update cannot
 * replace the item being edited; accepted mutations still show.
 */
export function useAcceptedMutations<T>(
  streamedValue: readonly T[] | undefined,
  hold: boolean,
  keys: StreamedListKeys<T>,
): AcceptedMutations<T> {
  const streamed = useHeld(streamedValue, hold);
  const [overlays, setOverlays] = useState<ReadonlyMap<string, Overlay<T>>>(() => new Map());
  const { generation, id } = keys;

  const merged = useMemo(
    () => (streamed ? mergeOverlays(streamed, overlays, id, generation) : undefined),
    [generation, id, overlays, streamed],
  );

  // Overlays the stream shows are dropped, so a later change made elsewhere is not hidden by them.
  useEffect(() => {
    if (!merged?.settled.length) return;

    setOverlays((current) => {
      const next = new Map(current);
      for (const settledId of merged.settled) next.delete(settledId);
      return next;
    });
  }, [merged]);

  const accept = (item: T) => {
    const itemId = id(item);
    if (!itemId) return;

    const created = !streamed?.some((candidate) => id(candidate) === itemId);
    setOverlays((current) => new Map(current).set(itemId, { created, item, kind: "put" }));
  };

  const remove = (itemId: string) =>
    setOverlays((current) => new Map(current).set(itemId, { kind: "remove" }));

  return { accept, items: merged?.items, remove };
}

/**
 * An accepted mutation shown over the streamed list until the stream shows it. A `put` (create or
 * replace) shows the accepted item until the stream lists it at that generation or later; a
 * `remove` hides the item until the stream no longer lists it.
 */
type Overlay<T> =
  | {
      /** Whether the item was not listed yet when accepted, so its absence is not a delete. */
      created: boolean;
      item: T;
      kind: "put";
    }
  | { kind: "remove" };

/**
 * Applies the overlays to the streamed list and names the overlays the stream already shows. A
 * payload read before a mutation but delivered after its response still shows the earlier
 * generation, so it does not settle the mutation.
 */
function mergeOverlays<T>(
  streamed: readonly T[],
  overlays: ReadonlyMap<string, Overlay<T>>,
  id: (item: T) => string | undefined,
  generation: (item: T) => bigint,
): { items: T[]; settled: string[] } {
  const items = [...streamed];
  const settled: string[] = [];

  for (const [itemId, overlay] of overlays) {
    const index = items.findIndex((item) => id(item) === itemId);

    if (overlay.kind === "remove") {
      if (index < 0) settled.push(itemId);
      else items.splice(index, 1);
    } else if (index < 0) {
      // A created item the stream has not listed yet stays; any other absence is a delete.
      if (overlay.created) items.push(overlay.item);
      else settled.push(itemId);
    } else if (generation(items[index]) >= generation(overlay.item)) {
      settled.push(itemId);
    } else {
      items[index] = overlay.item;
    }
  }

  return { items, settled };
}

/** The value as it was when `hold` began, until `hold` ends; a value still loading is not held. */
export function useHeld<T>(value: T | undefined, hold: boolean): T | undefined {
  const [held, setHeld] = useState<{ value: T }>();

  if (hold && !held && value !== undefined) setHeld({ value });
  else if (!hold && held) setHeld(undefined);

  return hold && held ? held.value : value;
}
