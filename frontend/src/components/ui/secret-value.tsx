import { EyeIcon, EyeOffIcon } from "lucide-react";
import { useState } from "react";

import { ActionFeedback } from "@/components/ui/action-feedback";
import { Button } from "@/components/ui/button";
import { IconCopyControl } from "@/components/ui/copy-control";
import { useActionFeedback } from "@/hooks/use-action-feedback";

interface SecretValueProps {
  /** What the secret is, used in the button names ("Reveal <label>"). */
  label: string;
  /** Reads the secret from the service that holds it, each time it is revealed or copied. */
  readValue: () => Promise<string>;
}

/**
 * Shows a secret as a fixed mask until the operator reveals it, with a copy button that copies
 * without revealing. The value is read only when asked for and dropped when hidden again.
 */
export function SecretValue({ label, readValue }: SecretValueProps) {
  const [value, setValue] = useState<string>();
  const [reading, setReading] = useState(false);
  const { feedback, showFeedback } = useActionFeedback();
  const revealed = value !== undefined;
  const toggleName = `${revealed ? "Hide" : "Reveal"} ${label}`;

  const toggle = async () => {
    if (revealed) {
      setValue(undefined);
      return;
    }
    if (reading) return;

    setReading(true);
    try {
      setValue(await readValue());
    } catch {
      showFeedback(`Could not reveal ${label}. Try again.`);
    } finally {
      setReading(false);
    }
  };

  return (
    <span className="inline-flex flex-wrap items-center justify-end gap-x-1.5 gap-y-1">
      <span className="inline-flex min-w-0 items-center gap-1">
        {revealed ? (
          <span className="min-w-0 font-mono break-all select-all">{value}</span>
        ) : (
          <span className="font-mono">••••••••</span>
        )}
        <span className="relative inline-flex shrink-0">
          <ActionFeedback alignEnd text={feedback} />
          <Button
            aria-busy={reading}
            aria-label={toggleName}
            aria-pressed={revealed}
            className="shrink-0 cursor-pointer"
            onClick={() => void toggle()}
            size="icon-xs"
            title={toggleName}
            type="button"
            variant="ghost"
          >
            {revealed ? <EyeOffIcon aria-hidden="true" /> : <EyeIcon aria-hidden="true" />}
          </Button>
        </span>
        <IconCopyControl label={label} readValue={readValue} />
      </span>
    </span>
  );
}
