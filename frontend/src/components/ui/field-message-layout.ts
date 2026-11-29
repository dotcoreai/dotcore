import { createContext, useContext } from "react";

/** Whether field messages show in the label row here, for fields that draw their own label. */
export function useFieldMessagesInLabelRow(): boolean {
  return useContext(LabelRowMessages);
}

/** Whether the fields inside show their messages in the label row; set by the field component. */
export const LabelRowMessages = createContext(false);
