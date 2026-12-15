import type { ModelShareClient } from "@/api/model-share-client";
import { describeMutationError } from "@/lib/mutation-errors";

/**
 * Creates a model share for one inference route and returns its share string. A failure rejects
 * with a sentence naming what happened, ready to show on the button that asked.
 */
export async function createModelShare(
  client: ModelShareClient,
  inferenceRouteId: string,
  sharedWith: string,
): Promise<string> {
  try {
    const response = await client.createModelShare({ inferenceRouteId, sharedWith });
    if (!response.shareString) {
      throw new Error("The service returned no share string.");
    }
    return response.shareString;
  } catch (error) {
    throw new Error(
      describeMutationError("Share", error, () => "Check the Shares page before retrying."),
      { cause: error },
    );
  }
}
