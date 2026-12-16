import { modelShareState } from "@/domain/model-shares";
import type { ModelShareView } from "@/gen/dotcore/access/v1/model_shares_pb";

import type { ShareSummary } from "./shares-section";

/**
 * The active shares, waiting or added, of the given routes as section rows, waiting first. A share
 * whose route is gone keeps the name it was shared as.
 */
export function activeShareSummaries(
  views: readonly ModelShareView[] | undefined,
  routeIds: ReadonlySet<string>,
  hrefFor: (shareId: string) => string,
): ShareSummary[] {
  return (views ?? [])
    .flatMap((view) => {
      const share = view.share;
      if (!share || !routeIds.has(share.inferenceRouteId)) return [];

      const state = modelShareState(share);
      if (state === "revoked") return [];

      return [
        {
          href: hrefFor(share.modelShareId),
          lastUsedAt: view.usage?.lastUsedAt,
          name: share.sharedWith,
          shareId: share.modelShareId,
          state,
        },
      ];
    })
    .sort((a, b) => Number(a.state === "added") - Number(b.state === "added"));
}
