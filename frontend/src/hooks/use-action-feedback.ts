import { useCallback, useEffect, useRef, useState } from "react";

import { timing } from "@/lib/timing";

/** The feedback text to show now, which clears itself after a moment. */
export function useActionFeedback() {
  const [feedback, setFeedback] = useState<string>();
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);

  useEffect(() => {
    return () => clearTimeout(timer.current);
  }, []);

  const showFeedback = useCallback((text: string) => {
    clearTimeout(timer.current);
    setFeedback(text);
    timer.current = setTimeout(() => setFeedback(undefined), timing().copyFeedbackMs);
  }, []);

  return { feedback, showFeedback };
}
