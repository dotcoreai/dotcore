import type { ModelShareClient } from "@/api/model-share-client";
import { describeMutationError } from "@/lib/mutation-errors";

/** A share just created: its identity, and its share string, which is never available again. */
export interface CreatedModelShare {
  modelShareId: string;
  shareString: string;
}

/**
 * Creates a model share for one inference route. A failure rejects with a sentence naming what
 * happened, ready to show on the button that asked.
 */
export async function createModelShare(
  client: ModelShareClient,
  inferenceRouteId: string,
  sharedWith: string,
): Promise<CreatedModelShare> {
  try {
    const response = await client.createModelShare({ inferenceRouteId, sharedWith });
    const modelShareId = response.share?.share?.modelShareId;
    if (!response.shareString || !modelShareId) {
      throw new Error("The service returned no share string.");
    }
    return { modelShareId, shareString: response.shareString };
  } catch (error) {
    throw new Error(
      describeMutationError("Share", error, () => "Check the Shares page before retrying."),
      { cause: error },
    );
  }
}
