import { CodeCopyControl } from "@/components/ui/copy-control";
import { cn } from "@/lib/utils";

/**
 * A boxed value someone copies to send on, such as a share string or a message, with a Copy
 * button beside it. The value stays ordinary selectable text. A command someone runs belongs in a
 * command terminal instead.
 */
export function CopyField({
  label,
  prose = false,
  value,
}: {
  /** What the value is, used in the Copy button's name and as the value's accessible name. */
  label: string;
  /** Shows the value as wrapped sentences rather than a code string. */
  prose?: boolean;
  value: string;
}) {
  const Value = prose ? "p" : "code";

  return (
    <div className="flex items-start gap-2 rounded-lg border border-input bg-input/20 py-2.5 pr-2.5 pl-3">
      <Value
        aria-label={label}
        className={cn(
          "max-h-40 min-w-0 flex-1 self-center overflow-y-auto leading-normal",
          prose
            ? "text-[13.5px] wrap-anywhere whitespace-pre-line"
            : "font-mono text-[12.5px] break-all",
        )}
      >
        {value}
      </Value>
      <CodeCopyControl label={label} value={value} />
    </div>
  );
}
