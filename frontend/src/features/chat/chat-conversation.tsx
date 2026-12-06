import { ArrowDown, ArrowUp, Brain, Clock, type LucideIcon, Zap } from "lucide-react";
import { useEffect, useRef } from "react";

import type { ReasoningEffort } from "@/api/chat-client";
import { FieldMessageTag } from "@/components/ui/field-message";
import { reasoningEffortLabel } from "@/features/chat/reasoning-effort";
import type { ChatReplyMetrics, ChatTurn } from "@/features/chat/use-chat";
import { cn } from "@/lib/utils";

/**
 * Scrolling list of turns as plain text, each assistant reply with its time, tokens and speed. The
 * newest content stays in view while streaming. A message that got no reply shows as not sent.
 * While the newest reply has no text yet and the route is waking a sleeping model (`waking`), the
 * reply says so, until the first token replaces it.
 */
export function ChatConversation({
  messages,
  streaming,
  waking = false,
}: {
  messages: ChatTurn[];
  streaming: boolean;
  waking?: boolean;
}) {
  const endRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    endRef.current?.scrollIntoView?.({ block: "end" });
  }, [messages]);

  return (
    <div
      aria-busy={streaming}
      aria-live="polite"
      className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto p-3"
      role="log"
    >
      {messages.map((turn, index) => {
        // Models stream blank lines around the reasoning and the answer; pre-wrap would render them as a gap.
        const reasoning = turn.reasoning?.trim();
        const content = turn.content.trim();
        const awaitingFirstToken =
          streaming &&
          waking &&
          index === messages.length - 1 &&
          turn.role === "assistant" &&
          !reasoning &&
          !content;

        return (
          <div
            className={cn(
              "flex max-w-[85%] flex-col gap-1.5 rounded-lg px-3 py-2 text-sm",
              turn.unsent
                ? "self-end border border-destructive/40 bg-background text-foreground"
                : turn.role === "user"
                  ? "self-end bg-primary text-primary-foreground"
                  : "self-start bg-secondary text-secondary-foreground",
            )}
            data-role={turn.role}
            data-unsent={turn.unsent ? "" : undefined}
            key={turn.id}
          >
            {turn.unsent ? (
              <span className="flex">
                <FieldMessageTag message={unsentMessage} />
              </span>
            ) : null}
            {reasoning ? (
              <details className="text-xs text-muted-foreground">
                <summary className="cursor-pointer">Reasoning</summary>
                <p className="mt-1 break-words whitespace-pre-wrap">{reasoning}</p>
              </details>
            ) : null}
            {awaitingFirstToken ? (
              <p className="text-xs text-muted-foreground" role="status">
                {wakingMessage}
              </p>
            ) : null}
            {content ? <p className="break-words whitespace-pre-wrap">{content}</p> : null}
            {turn.role === "assistant" && turn.metrics ? (
              <ReplyMetrics
                effort={turn.effort}
                metrics={turn.metrics}
                streaming={streaming && index === messages.length - 1}
              />
            ) : null}
          </div>
        );
      })}
      <div ref={endRef} />
    </div>
  );
}

const wakingMessage = "Waking the model. The first reply can take a while.";

const unsentMessage = {
  tag: "Not sent",
  text: "The reply failed before any text, so this message isn't part of the conversation. Send it again to retry.",
  tone: "error",
} as const;

/**
 * A reply's total time, input and output tokens, and generation speed. While the reply streams,
 * only the time shows: token counts arrive with the stream's last event.
 */
function ReplyMetrics({
  effort,
  metrics,
  streaming,
}: {
  effort?: ReasoningEffort;
  metrics: ChatReplyMetrics;
  streaming: boolean;
}) {
  const { generationMs, inputTokens, outputTokens, totalMs } = metrics;
  const items: { icon: LucideIcon; label: string; value: string }[] = [
    { icon: Clock, label: "Total time", value: formatSeconds(totalMs) },
  ];
  if (!streaming) {
    if (inputTokens !== undefined) {
      items.push({ icon: ArrowDown, label: "Input tokens", value: String(inputTokens) });
    }
    if (outputTokens !== undefined) {
      items.push({ icon: ArrowUp, label: "Output tokens", value: String(outputTokens) });
      if (generationMs) {
        const rate = Math.round(outputTokens / (generationMs / 1000));
        items.push({ icon: Zap, label: "Speed", value: `${rate} tok/s` });
      }
    }
  }

  if (effort) {
    items.push({
      icon: Brain,
      label: "Reasoning effort",
      value: `Effort ${reasoningEffortLabel(effort)}`,
    });
  }

  return (
    <div
      className="flex flex-wrap gap-x-3 gap-y-0.5 font-mono text-[11px] text-muted-foreground tabular-nums"
      data-slot="reply-metrics"
    >
      {items.map(({ icon: Icon, label, value }) => (
        <span className="inline-flex items-center gap-1" key={label} title={label}>
          <Icon aria-hidden="true" className="size-3" />
          <span className="sr-only">{label}: </span>
          {value}
        </span>
      ))}
    </div>
  );
}

/** Seconds with one decimal below ten, whole seconds above. */
function formatSeconds(ms: number): string {
  const seconds = ms / 1000;
  return seconds < 10 ? `${seconds.toFixed(1)} s` : `${Math.round(seconds)} s`;
}
