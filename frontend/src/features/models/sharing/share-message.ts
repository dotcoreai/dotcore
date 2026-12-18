import { INSTALLER_URL } from "@/lib/installer-url";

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
    "New to Dotcore? Run this command to install it and add the model:",
    installShareCommand(shareString),
    "",
    "For a coding agent: add this shared model to my Dotcore site by running",
    `dotc model share add ${shareString}`,
    "If the dotc command is missing, don't install anything. Ask me to run the install command above.",
    "",
    "Keep this message private: it works like a password.",
  ].join("\n");
}

/** The standalone command a friend can run to install Dotcore and add the model. */
export function installShareCommand(shareString: string): string {
  return `curl -fsSL ${INSTALLER_URL} | sh -s -- --add-share ${shareString}`;
}
