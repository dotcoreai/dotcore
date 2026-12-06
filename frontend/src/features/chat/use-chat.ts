import { useCallback, useEffect, useRef, useState } from "react";

import { type ChatClient, type ChatMessage, type ReasoningEffort } from "@/api/chat-client";

export interface ChatTurn extends ChatMessage {
  id: number;
  /** Reasoning text streamed alongside an assistant reply. Never sent back to the API. */
  reasoning?: string;
  /** How long an assistant reply took and how many tokens it used, measured as it streams. */
  metrics?: ChatReplyMetrics;
  /** The reasoning effort an assistant reply was requested with; unset when none was sent. */
  effort?: ReasoningEffort;
  /**
   * A user message whose reply failed before any text while the composer held other text. It
   * stays in view so it isn't lost, and is never sent back to the API.
   */
  unsent?: boolean;
}

/**
 * Timing and token counts of one assistant reply. Token counts come from the stream's usage
 * report, so they stay unset until it arrives or when the route sends none.
 */
export interface ChatReplyMetrics {
  /** Milliseconds from sending to the last event received. */
  totalMs: number;
  /** Milliseconds from the first generated token to the last; unset before the first. */
  generationMs?: number;
  inputTokens?: number;
  outputTokens?: number;
}

export interface Chat {
  messages: ChatTurn[];
  streaming: boolean;
  error?: string;
  /** The composer's text. A message whose reply fails before any text comes back here when empty. */
  draft: string;
  setDraft: (text: string) => void;
  /**
   * Sends a user message to the route, with the reasoning effort when given; ignored while
   * streaming or without text.
   */
  send: (text: string, effort?: ReasoningEffort) => void;
  /** Stops the reply being streamed and keeps the text received so far. */
  stop: () => void;
  /** Clears the conversation. */
  reset: () => void;
}

/**
 * Conversation state for the chat panel: the turns kept in browser memory and the reply being
 * streamed for the selected route. `route` is the inference route name, sent as the model, and
 * `now` is the millisecond clock replies are timed with.
 */
export function useChat(
  client: ChatClient,
  route: string | undefined,
  now: () => number = performanceNow,
): Chat {
  const [messages, setMessages] = useState<ChatTurn[]>([]);
  const [streaming, setStreaming] = useState(false);
  const [error, setError] = useState<string>();
  const [draft, setDraftState] = useState("");
  const draftRef = useRef(draft);
  const controllerRef = useRef<AbortController | undefined>(undefined);
  const nextId = useRef(1);
  const messagesRef = useRef(messages);

  useEffect(() => {
    messagesRef.current = messages;
  }, [messages]);

  useEffect(() => () => controllerRef.current?.abort(), []);

  const setDraft = useCallback((text: string) => {
    draftRef.current = text;
    setDraftState(text);
  }, []);

  const run = useCallback(
    async (history: ChatTurn[], effort?: ReasoningEffort) => {
      if (!route) return;

      const controller = new AbortController();
      controllerRef.current = controller;
      const replyId = nextId.current++;
      setError(undefined);
      setStreaming(true);
      setMessages([...history, { id: replyId, role: "assistant", content: "", effort }]);

      const update = (change: (reply: ChatTurn) => ChatTurn) =>
        setMessages((current) =>
          current.map((turn) => (turn.id === replyId ? change(turn) : turn)),
        );

      let received = false;
      let failed = false;
      const startedAt = now();
      let firstTokenAt: number | undefined;
      // Reads the clock once per event, outside the state updater, which React may run twice.
      const measure = (change: Partial<ChatReplyMetrics> = {}) => {
        const totalMs = now() - startedAt;
        return (reply: ChatTurn): ChatTurn => ({
          ...reply,
          metrics: { ...reply.metrics, ...change, totalMs },
        });
      };
      const measureToken = () => {
        const at = now();
        firstTokenAt ??= at;
        return measure({ generationMs: at - firstTokenAt });
      };

      const payload = history
        .filter((turn) => !turn.unsent)
        .map(({ role, content }) => ({ role, content }));
      for await (const event of client.streamChat({
        model: route,
        messages: payload,
        reasoningEffort: effort,
        signal: controller.signal,
      })) {
        // A reset or a newer send replaced this run: its remaining events are stale.
        if (controllerRef.current !== controller) break;

        if (event.type === "content") {
          received = true;
          const measured = measureToken();
          update((reply) => measured({ ...reply, content: reply.content + event.text }));
        } else if (event.type === "reasoning") {
          received = true;
          const measured = measureToken();
          update((reply) =>
            measured({ ...reply, reasoning: (reply.reasoning ?? "") + event.text }),
          );
        } else if (event.type === "usage") {
          const { promptTokens, completionTokens } = event.usage;
          update(measure({ inputTokens: promptTokens, outputTokens: completionTokens }));
        } else if (event.type === "error") {
          failed = true;
          setError(event.message);
        }
      }

      if (controllerRef.current === controller) {
        controllerRef.current = undefined;
        setStreaming(false);
        update(measure());
        const last = history.at(-1);
        if (failed && !received && last?.role === "user") {
          // Nothing came back: the message goes back to an empty composer to be sent again, or
          // stays in view, marked unsent, when the operator has typed something else meanwhile.
          if (draftRef.current.trim()) {
            setMessages([...history.slice(0, -1), { ...last, unsent: true }]);
          } else {
            setDraft(last.content);
            setMessages(history.slice(0, -1));
          }
          return;
        }
        // An empty reply carries nothing to show; the error or the stop is the whole outcome.
        setMessages((current) =>
          current.filter((turn) => turn.id !== replyId || turn.content || turn.reasoning),
        );
      }
    },
    [client, now, route, setDraft],
  );

  const send = useCallback(
    (text: string, effort?: ReasoningEffort) => {
      const content = text.trim();
      if (!route || !content || controllerRef.current) return;

      const user: ChatTurn = { id: nextId.current++, role: "user", content };
      void run([...messagesRef.current, user], effort);
    },
    [route, run],
  );

  const stop = useCallback(() => controllerRef.current?.abort(), []);

  const reset = useCallback(() => {
    controllerRef.current?.abort();
    controllerRef.current = undefined;
    setMessages([]);
    setStreaming(false);
    setError(undefined);
  }, []);

  return { messages, streaming, error, draft, setDraft, send, stop, reset };
}

function performanceNow(): number {
  return performance.now();
}
