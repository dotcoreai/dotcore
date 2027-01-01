import { CodeCopyControl } from "@/components/ui/copy-control";
import { cn } from "@/lib/utils";

/**
 * A command in a terminal-styled pane titled for the place it runs on. Long commands fade
 * after three lines or shorten one value inline. Copy takes the whole command unless it expired.
 */
export function CommandTerminal({
  command,
  compactValue,
  copyLabel,
  dimmed,
  title,
}: {
  command: string;
  compactValue?: string;
  copyLabel: string;
  dimmed?: boolean;
  title: string;
}) {
  const index = compactValue ? command.indexOf(compactValue) : -1;
  return (
    <div className="rounded-xl border border-console-terminal-foreground/15 bg-console-terminal text-console-terminal-foreground">
      <div className="flex items-center gap-1.5 border-b border-console-terminal-foreground/15 px-3 py-2 text-[11.5px] text-console-terminal-foreground/65">
        <span aria-hidden="true" className="flex gap-1.5">
          <i className="size-2.5 rounded-full bg-console-terminal-foreground/25" />
          <i className="size-2.5 rounded-full bg-console-terminal-foreground/25" />
          <i className="size-2.5 rounded-full bg-console-terminal-foreground/25" />
        </span>
        <span className="mr-auto ml-1.5 min-w-0 truncate">{title}</span>
        {dimmed ? null : (
          <CodeCopyControl
            className="border-console-terminal-foreground/25 bg-transparent text-console-terminal-foreground hover:bg-console-terminal-foreground/10 hover:text-console-terminal-foreground dark:border-console-terminal-foreground/25 dark:bg-transparent dark:hover:bg-console-terminal-foreground/10"
            label={copyLabel}
            value={command}
          />
        )}
      </div>
      <div
        className={cn(
          "relative overflow-hidden rounded-b-xl px-4 pt-3.5 pb-4 font-mono text-[12.5px] leading-[1.55] break-all",
          !compactValue && "max-h-[calc(3*1.55*12.5px+1.9rem)]",
          "after:absolute after:inset-x-0 after:bottom-0 after:h-7 after:bg-linear-to-b after:from-transparent after:to-console-terminal after:content-['']",
          dimmed && "opacity-40",
        )}
      >
        <span aria-hidden="true" className="mr-1.5 text-console-pattern-green">
          $
        </span>
        <code>
          {compactValue && index >= 0 ? (
            <>
              {command.slice(0, index)}
              <span className="inline-block max-w-24 truncate align-bottom">{compactValue}</span>
              {command.slice(index + compactValue.length)}
            </>
          ) : (
            command
          )}
        </code>
      </div>
    </div>
  );
}
