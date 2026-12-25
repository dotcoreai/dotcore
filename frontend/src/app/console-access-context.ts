import { createContext } from "react";

import type { ConsoleSession } from "@/api/console-session";

/** The session's sign-out action, or null if the site explicitly disabled authentication. */
export const ConsoleAccessContext = createContext<ConsoleSession["signOut"] | null | undefined>(
  undefined,
);
