import type { Timestamp } from "@bufbuild/protobuf/wkt";

import { Detail, DetailList } from "@/components/ui/detail-list";
import { InspectorSectionHeader } from "@/components/ui/inspector-section-header";
import { StatusText } from "@/components/ui/status-badge";
import { modelShareState, modelShareStatus } from "@/domain/model-shares";
import { PanelMention } from "@/features/deployments/panel-mention";
import type { ModelShareView } from "@/gen/dotcore/access/v1/model_shares_pb";
import { formatRelativeTime } from "@/lib/format";

/** A share's state, the route it grants, when it was created, added and revoked, and its use. */
export function ShareDetails({
  routeHref,
  routeName,
  view,
}: {
  routeHref?: string;
  routeName: string;
  view: ModelShareView;
}) {
  const share = view.share!;

  return (
    <div className="inspector-sections" data-testid="share-inspector">
      <section aria-labelledby="share-details-heading">
        <InspectorSectionHeader headingId="share-details-heading" title="Details" />
        <DetailList>
          <Detail
            label="State"
            value={<StatusText status={modelShareStatus(modelShareState(share))} />}
          />
          <Detail
            label="Route"
            value={
              <PanelMention colorKey={share.inferenceRouteId} href={routeHref}>
                {routeName}
              </PanelMention>
            }
          />
          <TimeDetail label="Created" value={share.createdAt} />
          {share.acceptedAt ? <TimeDetail label="Added" value={share.acceptedAt} /> : null}
          {share.revokedAt ? <TimeDetail label="Revoked" value={share.revokedAt} /> : null}
          <TimeDetail empty="Never" label="First used" value={share.firstUsedAt} />
          <TimeDetail
            empty="Not used since start"
            label="Last used"
            value={view.usage?.lastUsedAt}
          />
          <Detail label="Requests" value={String(view.usage?.requestCount ?? 0n)} />
        </DetailList>
      </section>
    </div>
  );
}

function TimeDetail({ empty, label, value }: { empty?: string; label: string; value?: Timestamp }) {
  if (!value) {
    return <Detail label={label} value={<span className="text-muted-foreground">{empty}</span>} />;
  }

  const { text, title } = formatRelativeTime(value);
  return <Detail label={label} title={title} value={text} />;
}
