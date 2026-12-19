import { type ReactNode, useEffect, useMemo, useState } from "react";
import { useNavigate } from "react-router-dom";

import { panelPagePath } from "@/panels/panel-stack";

import { PastedShareContext } from "./pasted-share";
import { shareStringIn } from "./share-string";

/**
 * Catches a share string, or a message carrying one, pasted anywhere in the console outside a field or a dialog, and takes the
 * operator to the page that adds a friend's model with it. The share string is a credential, so it
 * is held in memory only, never in the address.
 */
export function PastedShareProvider({ children }: { children: ReactNode }) {
  const navigate = useNavigate();
  const [shareString, setShareString] = useState<string | null>(null);

  useEffect(() => {
    const onPaste = (event: ClipboardEvent) => {
      if (event.defaultPrevented || pastesIntoPage(event.target)) return;

      const pasted = shareStringIn(event.clipboardData?.getData("text") ?? "");
      if (!pasted) return;

      event.preventDefault();
      setShareString(pasted);
      void navigate(panelPagePath("model-catalog"));
    };

    document.addEventListener("paste", onPaste);
    return () => document.removeEventListener("paste", onPaste);
  }, [navigate]);

  const value = useMemo(() => ({ clear: () => setShareString(null), shareString }), [shareString]);

  return <PastedShareContext.Provider value={value}>{children}</PastedShareContext.Provider>;
}

/** Whether the paste belongs to the page: it lands in a field, or a dialog is open over the page. */
function pastesIntoPage(target: EventTarget | null): boolean {
  if (document.querySelector('[data-slot="dialog-content"]')) return true;
  if (!(target instanceof HTMLElement)) return false;

  return target.isContentEditable || target.closest("input, textarea, select") !== null;
}
