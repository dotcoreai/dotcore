/**
 * The message an operator sends a friend to share a model: it reads as an invitation, a console
 * takes it pasted whole, and a coding agent can act on it. It carries the share string, so it is as
 * secret as the share string.
 */
export function shareMessage({
  modelName,
  shareString,
}: {
  modelName: string;
  shareString: string;
}): string {
  return [
    `I'm sharing my model ${modelName} with you on Dotcore.`,
    "",
    "To add it, paste this whole message into your Dotcore console, or give it to your coding agent.",
    "",
    "For a coding agent: add this shared model to my Dotcore site by running",
    `dotc model share add ${shareString}`,
    `If the dotc command is missing, don't install anything: tell me to install Dotcore first with ${INSTALL_COMMAND}`,
    "",
    "Keep this message private: it works like a password.",
  ].join("\n");
}

const INSTALL_COMMAND = "curl -fsSL https://dotcore.ai/install.sh | sh";
