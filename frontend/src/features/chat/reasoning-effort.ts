import type { ReasoningEffort } from "@/api/chat-client";

/** A reasoning effort level and the name the console shows for it. */
export interface ReasoningEffortOption {
  label: string;
  value: ReasoningEffort;
}

/** The levels an operator can send, from the least to the most reasoning. */
export const reasoningEffortOptions: readonly ReasoningEffortOption[] = [
  { label: "None", value: "none" },
  { label: "Minimal", value: "minimal" },
  { label: "Low", value: "low" },
  { label: "Medium", value: "medium" },
  { label: "High", value: "high" },
  { label: "Extra high", value: "xhigh" },
  { label: "Max", value: "max" },
];

/** The shown name of a level. */
export function reasoningEffortLabel(effort: ReasoningEffort): string {
  return reasoningEffortOptions.find((option) => option.value === effort)?.label ?? effort;
}

/** The level a select value names; undefined for the default or an unknown value. */
export function parseReasoningEffort(value: string): ReasoningEffort | undefined {
  return reasoningEffortOptions.find((option) => option.value === value)?.value;
}
