import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { ChatConversation } from "@/features/chat/chat-conversation";
import type { ChatTurn } from "@/features/chat/use-chat";

function renderTurns(messages: ChatTurn[]) {
  const { container } = render(<ChatConversation messages={messages} streaming={false} />);
  return Array.from(container.querySelectorAll("p")).map((paragraph) => paragraph.textContent);
}

describe("ChatConversation", () => {
  it("marks a message that got no reply as not sent, keeping its text", () => {
    const { container } = render(
      <ChatConversation
        messages={[{ id: 1, role: "user", content: "question", unsent: true }]}
        streaming={false}
      />,
    );

    expect(container.querySelector("[data-unsent]")).toHaveTextContent("question");
    expect(
      screen.getByRole("button", {
        name: "Not sent: The reply failed before any text, so this message isn't part of the conversation. Send it again to retry.",
      }),
    ).toBeVisible();
  });

  it("shows the effort a reply was sent with after its other metrics", () => {
    const { container } = render(
      <ChatConversation
        messages={[
          {
            id: 1,
            role: "assistant",
            content: "a",
            effort: "xhigh",
            metrics: { totalMs: 2400, inputTokens: 5, outputTokens: 7 },
          },
          { id: 2, role: "assistant", content: "b", metrics: { totalMs: 1000 } },
        ]}
        streaming={false}
      />,
    );

    const footers = [...container.querySelectorAll('[data-slot="reply-metrics"]')].map((footer) =>
      [...footer.children].map((item) => item.textContent),
    );
    expect(footers).toEqual([
      [
        "Total time: 2.4 s",
        "Input tokens: 5",
        "Output tokens: 7",
        "Reasoning effort: Effort Extra high",
      ],
      ["Total time: 1.0 s"],
    ]);
  });

  it("drops boundary blank lines of reasoning and answer but keeps interior line breaks", () => {
    const texts = renderTurns([
      {
        id: 1,
        role: "assistant",
        reasoning: "\nfirst\nsecond\n\n",
        content: "\n\nanswer one\nanswer two\n",
      },
    ]);

    expect(texts).toEqual(["first\nsecond", "answer one\nanswer two"]);
  });

  it("shows time, tokens and speed under a finished reply, and nothing under user messages", () => {
    const { container } = render(
      <ChatConversation
        messages={[
          { id: 1, role: "user", content: "hello" },
          {
            id: 2,
            role: "assistant",
            content: "answer",
            metrics: { totalMs: 2400, generationMs: 2000, inputTokens: 128, outputTokens: 412 },
          },
        ]}
        streaming={false}
      />,
    );

    expect(metricItems(container)).toEqual([
      ["Total time: 2.4 s", "Input tokens: 128", "Output tokens: 412", "Speed: 206 tok/s"],
    ]);
    expect(container.querySelector('[data-role="user"] [data-slot="reply-metrics"]')).toBeNull();
  });

  it("shows only the time while streaming and for a reply without usage", () => {
    const streaming = render(
      <ChatConversation
        messages={[
          { id: 1, role: "assistant", content: "a", metrics: { totalMs: 12_345 } },
          { id: 2, role: "user", content: "again" },
          {
            id: 3,
            role: "assistant",
            content: "b",
            metrics: { totalMs: 870, generationMs: 300 },
          },
        ]}
        streaming
      />,
    );

    expect(metricItems(streaming.container)).toEqual([["Total time: 12 s"], ["Total time: 0.9 s"]]);
  });

  it("renders no reasoning block when the reasoning is only whitespace", () => {
    const { container } = render(
      <ChatConversation
        messages={[{ id: 1, role: "assistant", reasoning: "\n\n", content: "answer" }]}
        streaming={false}
      />,
    );

    expect(container.querySelector("details")).toBeNull();
    expect(container.querySelectorAll("p")).toHaveLength(1);
  });
});

/** The text of each metric, per reply footer. */
function metricItems(container: HTMLElement) {
  return [...container.querySelectorAll('[data-slot="reply-metrics"]')].map((footer) =>
    [...footer.children].map((item) => item.textContent),
  );
}

describe("ChatConversation waking hint", () => {
  const pending: ChatTurn[] = [
    { id: 1, role: "user", content: "hello" },
    { id: 2, role: "assistant", content: "" },
  ];

  it("says the model is waking until the first token replaces it", () => {
    const { rerender } = render(<ChatConversation messages={pending} streaming waking />);

    expect(screen.getByRole("status")).toHaveTextContent(
      "Waking the model. The first reply can take a while.",
    );

    rerender(
      <ChatConversation
        messages={[pending[0], { id: 2, role: "assistant", content: "Hi" }]}
        streaming
        waking
      />,
    );

    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    expect(screen.getByText("Hi")).toBeVisible();
  });

  it("shows no hint for a route that is not waking, or once streaming ends", () => {
    const { rerender } = render(<ChatConversation messages={pending} streaming />);
    expect(screen.queryByRole("status")).not.toBeInTheDocument();

    rerender(<ChatConversation messages={pending} streaming={false} waking />);
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });
});
