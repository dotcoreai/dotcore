import type { Timestamp } from "@bufbuild/protobuf/wkt";
import { Share2 } from "lucide-react";

import { Button } from "@/components/ui/button";
import { InspectorSectionHeader } from "@/components/ui/inspector-section-header";
import { StatusBadge } from "@/components/ui/status-badge";
import { type ModelShareState, modelShareStatus } from "@/domain/model-shares";
import { formatRelativeTime } from "@/lib/format";
import { PanelLink } from "@/panels/panel-navigation";

/** One active share as a sidebar lists it, with the link that opens its sidebar. */
export interface ShareSummary {
  href: string;
  lastUsedAt?: Timestamp;
  name: string;
  shareId: string;
  state: ModelShareState;
}

/**
 * The sidebar section listing the active shares of a model or route, each opening its share
 * sidebar, with the action that shares it again. `onShare` is absent where nothing can be shared.
 */
export function SharesSection({
  onShare,
  shares,
}: {
  onShare?: () => void;
  shares: readonly ShareSummary[];
}) {
  return (
    <section aria-labelledby="shares-heading">
      <InspectorSectionHeader
        action={
          onShare ? (
            <Button onClick={onShare} size="sm" variant="ghost">
              <Share2 aria-hidden="true" />
              Share
            </Button>
          ) : undefined
        }
        headingId="shares-heading"
        title="Shares"
      />
      {shares.length === 0 ? (
        <p className="mt-3 text-sm text-muted-foreground">Not shared</p>
      ) : (
        <ul aria-label="Shares" className="mt-3 overflow-hidden rounded-lg border border-border">
          {shares.map((share) => (
            <li
              className="flex min-h-11 items-center justify-between gap-3 border-b border-border px-3 py-2 text-sm last:border-b-0"
              key={share.shareId}
            >
              <PanelLink
                className="min-w-0 truncate font-medium text-primary underline-offset-4 hover:underline"
                to={share.href}
              >
                {share.name}
              </PanelLink>
              <span className="flex shrink-0 items-center gap-2">
                {share.lastUsedAt ? (
                  <span
                    className="text-xs text-muted-foreground"
                    title={formatRelativeTime(share.lastUsedAt).title}
                  >
                    {formatRelativeTime(share.lastUsedAt).text}
                  </span>
                ) : null}
                <StatusBadge status={modelShareStatus(share.state)} />
              </span>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
