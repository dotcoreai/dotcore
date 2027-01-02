import type { RefObject } from "react";

import { Field } from "@/components/ui/field";
import { Notice } from "@/components/ui/notice";
import { Status } from "@/components/ui/status";
import { Textarea } from "@/components/ui/textarea";
import {
  DeploymentForm,
  DeploymentStepHeading,
} from "@/features/deployments/deployment-form-layout";
import { quoteArgument } from "@/features/models/runtime/argument-lines";
import { desiredArgv } from "@/features/models/runtime/desired-argv";
import { cn } from "@/lib/utils";

import type { PreviewResult } from "./use-model-deploy-engine";

interface ModelDeployEngineStepProps {
  /** The earlier step whose errors hold back the command, if any. */
  blockedBy?: string;
  /** The custom arguments' tokens, which end the command. */
  customArgumentTokens: readonly string[];
  disabled: boolean;
  inputRef: RefObject<HTMLTextAreaElement | null>;
  onTextChange: (text: string) => void;
  /** The latest command preview, current or not. */
  preview?: PreviewResult;
  text: string;
  /** Whether the shown command is older than the values. */
  updating: boolean;
}

/**
 * The Command step of the model deploy dialog, shown in advanced mode: the launch command the
 * server resolves for the dialog's values, then the custom arguments added at its end, one per
 * line or as a pasted command line. A rejected command shows the server's reason in its place.
 */
export function ModelDeployEngineStep({
  blockedBy,
  customArgumentTokens,
  disabled,
  inputRef,
  onTextChange,
  preview,
  text,
  updating,
}: ModelDeployEngineStepProps) {
  return (
    <DeploymentForm className="gap-5">
      <DeploymentStepHeading>Command</DeploymentStepHeading>
      <section className="grid min-w-0 gap-1.5">
        <div className="flex items-center justify-between gap-3">
          <h3 className="text-sm font-medium" id="launch-command-heading">
            Launch command
          </h3>
          {updating && !blockedBy ? <Status className="text-xs">Updating…</Status> : null}
        </div>
        {blockedBy ? (
          <p className="text-xs text-muted-foreground">
            Fix the errors on the {blockedBy} step to see the command.
          </p>
        ) : preview?.error ? (
          // The command's own place shows why the server rejected it.
          <Notice role="alert" tone="destructive">
            {`The command was rejected: ${preview.error}`}
          </Notice>
        ) : preview?.snapshot ? (
          <LaunchCommand
            customArgumentTokens={customArgumentTokens}
            stale={updating}
            tokens={desiredArgv(preview.snapshot)}
          />
        ) : (
          <Status className="text-xs">Resolving command…</Status>
        )}
      </section>
      <div className="grid min-w-0 gap-2">
        <Field
          className="min-w-0 text-sm"
          controlId="custom-arguments"
          describedBy="custom-arguments-warning"
          help="Arguments added at the end of the launch command, one per line or as a pasted command line."
          label="Custom arguments"
        >
          {(control) => (
            <Textarea
              {...control}
              className="max-h-40 min-h-20 font-mono text-xs md:text-xs"
              disabled={disabled}
              onChange={(event) => onTextChange(event.target.value)}
              placeholder={"--temp 0.7\n--top-k 40"}
              ref={inputRef}
              spellCheck={false}
              value={text}
            />
          )}
        </Field>
        <Notice id="custom-arguments-warning" tone="warning">
          {"Dotcore doesn't check these arguments. Use them at your own risk."}
        </Notice>
      </div>
    </DeploymentForm>
  );
}

/**
 * A resolved command as shell words, one flag per line with its values: the executable and what
 * precedes the first flag make the first line. Values the runtime fills in at launch are muted,
 * and the custom arguments that end it are highlighted. The block scrolls instead of wrapping.
 */
function LaunchCommand({
  customArgumentTokens,
  stale,
  tokens,
}: {
  customArgumentTokens: readonly string[];
  stale: boolean;
  tokens: ReturnType<typeof desiredArgv>;
}) {
  const tail = tokens.slice(tokens.length - customArgumentTokens.length);
  const customFrom =
    customArgumentTokens.length &&
    tail.every(
      ({ placeholder, text }, index) => !placeholder && text === customArgumentTokens[index],
    )
      ? tokens.length - customArgumentTokens.length
      : tokens.length;
  const lines = commandLines(tokens);

  return (
    <pre
      aria-labelledby="launch-command-heading"
      className={cn(
        // The dialog is at most 44rem tall, and the rest of the step takes about 32.5rem of it, so
        // the block gets 11.5rem and shrinks in shorter windows to keep the dialog body still.
        "max-h-[min(11.5rem,max(8rem,calc(100dvh-36.5rem)))] min-w-0 overflow-auto rounded-md outline-none focus-visible:ring-3 focus-visible:ring-ring/50 border border-border bg-muted/40 p-3 font-mono text-xs leading-relaxed text-muted-foreground",
        stale && "opacity-60",
      )}
      role="region"
      // A scrolling block must take focus so the keyboard can scroll it.
      // eslint-disable-next-line jsx-a11y-x/no-noninteractive-tabindex
      tabIndex={0}
    >
      {lines.map((line, lineIndex) => (
        <div className="w-max min-w-full" key={lineIndex}>
          {line.map(({ index, token }) => (
            <span key={index}>
              {index !== line[0].index ? " " : null}
              <span
                className={cn(
                  token.placeholder && "italic",
                  index >= customFrom && "font-semibold text-primary",
                  !token.placeholder && index < customFrom && "text-foreground",
                )}
              >
                {token.placeholder ? token.text : quoteArgument(token.text)}
              </span>
            </span>
          ))}
          {lineIndex < lines.length - 1 ? " \\" : null}
        </div>
      ))}
    </pre>
  );
}

// A token starting with a dash starts a line; the tokens after it, up to the next such token, are
// its values.
function commandLines(tokens: ReturnType<typeof desiredArgv>) {
  const lines: { index: number; token: ReturnType<typeof desiredArgv>[number] }[][] = [];
  tokens.forEach((token, index) => {
    // A negative number, such as -1, is a value that stays on its flag's line.
    if (!lines.length || (!token.placeholder && /^-\D/.test(token.text))) lines.push([]);
    lines[lines.length - 1].push({ index, token });
  });
  return lines;
}
