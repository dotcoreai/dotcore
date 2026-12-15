import { Detail, DetailList } from "@/components/ui/detail-list";
import { InspectorSectionHeader } from "@/components/ui/inspector-section-header";
import {
  FRIEND_MODEL_NAME,
  friendConnectionView,
  sharedModelStateLabel,
} from "@/domain/friend-model";
import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";
import { SharingSiteConnection } from "@/gen/dotcore/model/v1/state_pb";
import { formatExactTokens } from "@/lib/format";

/**
 * The Source section of a friend's model: who shares it, the connection to their site and the
 * model's facts as their site last reported them, refreshed by each health check.
 */
export function FriendModelSource({ deployment }: { deployment: ModelDeployment }) {
  const config = deployment.upstreamDesiredConfiguration;
  const observation = deployment.state?.sharingSite;
  const connection = friendConnectionView(observation);
  const connected = observation?.connection === SharingSiteConnection.CONNECTED;
  const modelState = connected ? sharedModelStateLabel(observation.sharedModelState) : undefined;

  return (
    <section aria-labelledby="friend-source-heading">
      <InspectorSectionHeader headingId="friend-source-heading" title="Source" />
      <DetailList>
        <Detail label="Source" value={FRIEND_MODEL_NAME} />
        <Detail label="Shared by" value={config?.boundary?.trustDomain || "Unknown"} />
        <Detail label="Shared name" value={config?.upstreamModelId || "Unknown"} />
        <Detail label="Connection" message={connection.message} value={connection.label} />
        <Detail label="Their model" value={modelState ?? <NotReported />} />
        <Detail
          label="Context per request"
          value={
            connected && observation.contextPerRequest !== undefined ? (
              `${formatExactTokens(Number(observation.contextPerRequest))} tokens`
            ) : (
              <NotReported />
            )
          }
        />
        <Detail
          label="Image input"
          value={connected ? observation.imageInput ? "Yes" : "No" : <NotReported />}
        />
      </DetailList>
    </section>
  );
}

function NotReported() {
  return <span className="text-muted-foreground">—</span>;
}
