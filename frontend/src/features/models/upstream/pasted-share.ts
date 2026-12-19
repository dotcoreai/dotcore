import { createContext, useContext } from "react";

/** A share string pasted outside any field, waiting for the dialog that adds it. */
export interface PastedShare {
  /** Forgets the pasted share string, once its dialog closes. */
  clear: () => void;
  shareString: string | null;
}

export const PastedShareContext = createContext<PastedShare>({
  clear: () => {},
  shareString: null,
});

/** The share string pasted outside any field, for the page that adds a friend's model. */
export function usePastedShare(): PastedShare {
  return useContext(PastedShareContext);
}
