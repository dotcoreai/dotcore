import { type ComponentProps, useRef, useState } from "react";

import { useClients } from "@/api/clients";
import { ActionButton } from "@/components/ui/action-button";
import { AddAction } from "@/components/ui/add-action";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { EmptyState } from "@/components/ui/empty-state";
import { Notice } from "@/components/ui/notice";
import { PageHeader, PageHeaderHeading, PageSectionHeading } from "@/components/ui/page-header";
import { ModelsSectionIcon, SharesSectionIcon } from "@/components/ui/section-icons";
import { Status } from "@/components/ui/status";
import type { ModelShareView } from "@/gen/dotcore/access/v1/model_shares_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { describeMutationError } from "@/lib/mutation-errors";
import { useWatchedModelShares, useWatchedRoutes } from "@/resource-watch/resource-watch";

import { ShareTable } from "./share-table";

/**
 * The Shares page: the site's model shares with who each is for, when it was used and how often,
 * and a revoke action for each active one.
 */
export function SharesPage() {
  const { modelShareClient } = useClients();
  const watched = useWatchedModelShares();
  const routes = useWatchedRoutes()?.value?.routes;
  const [revoked, setRevoked] = useState<ReadonlyMap<string, ModelShareView>>(new Map());
  const [revoking, setRevoking] = useState<ModelShareView>();
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string>();
  const openerRef = useRef<HTMLElement>(null);
  // A revoked share shows at once; once the watch reports it revoked, its own copy wins.
  const shares = watched?.value?.shares.map((view) =>
    view.share?.revokedAt ? view : (revoked.get(shareId(view)) ?? view),
  );
  const loadingVisible = useDelayedLoading(shares === undefined && !watched?.failed);
  const routeNames = new Map(
    (routes ?? []).flatMap((view) =>
      view.route ? [[view.route.inferenceRouteId, view.route.name] as const] : [],
    ),
  );

  const revoke = async (view: ModelShareView) => {
    setPending(true);
    setError(undefined);
    try {
      const response = await modelShareClient.revokeModelShare({ modelShareId: shareId(view) });
      const share = response.share;
      if (!share) throw new Error("The service returned no share.");
      setRevoked((current) => new Map(current).set(shareId(view), share));
      setRevoking(undefined);
    } catch (failure) {
      setError(
        describeMutationError("Revoke", failure, () => "Check the share's state before retrying."),
      );
    } finally {
      setPending(false);
    }
  };

  return (
    <div className="min-w-0">
      <div className="flex w-full flex-col gap-6">
        <PageHeader>
          <PageHeaderHeading icon={SharesSectionIcon} tabIndex={-1}>
            Shares
          </PageHeaderHeading>
        </PageHeader>
        <section aria-labelledby="shares-heading" className="flex flex-col gap-4">
          <PageSectionHeading id="shares-heading">Model shares</PageSectionHeading>
          <SharesContent
            failed={Boolean(watched?.failed)}
            loadingVisible={loadingVisible}
            onRevoke={(view, opener) => {
              openerRef.current = opener;
              setError(undefined);
              setRevoking(view);
            }}
            routeNames={routeNames}
            shares={shares}
          />
        </section>
      </div>
      <Dialog
        disablePointerDismissal
        modal
        onOpenChange={(open) => {
          if (!open && !pending) setRevoking(undefined);
        }}
        open={Boolean(revoking)}
      >
        <DialogContent
          aria-describedby="revoke-share-description"
          finalFocus={openerRef}
          showCloseButton={false}
        >
          <DialogHeader>
            <DialogTitle>Revoke share for {revoking?.share?.sharedWith}?</DialogTitle>
            <DialogDescription id="revoke-share-description">
              Their site can no longer use the model and sees the share as revoked. Revoking is
              permanent: create a new share to share again.
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <DialogClose
              render={
                <Button disabled={pending} type="button" variant="outline">
                  Cancel
                </Button>
              }
            />
            <ActionButton
              disabled={pending}
              error={pending ? undefined : error}
              onClick={() => revoking && void revoke(revoking)}
              type="button"
              variant="destructive"
            >
              {pending ? "Revoking…" : "Revoke"}
            </ActionButton>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}

function SharesContent({
  failed,
  loadingVisible,
  onRevoke,
  routeNames,
  shares,
}: {
  failed: boolean;
  loadingVisible: boolean;
  onRevoke: ComponentProps<typeof ShareTable>["onRevoke"];
  routeNames: ReadonlyMap<string, string>;
  shares: readonly ModelShareView[] | undefined;
}) {
  if (failed && !shares) {
    return (
      <Notice role="alert" tone="destructive">
        Loading shares failed: the resource watch is unavailable.
      </Notice>
    );
  }
  if (loadingVisible) return <Status>Loading shares…</Status>;
  // Not loaded yet, and the loading look isn't due.
  if (!shares) return null;

  if (!shares.length) {
    return (
      <EmptyState
        action={<AddAction icon={ModelsSectionIcon} label="Go to models" to="/models" />}
        description="Open a model on the Models page and choose Share to let a friend's site use it."
        icon={SharesSectionIcon}
        title="No shares yet"
      />
    );
  }

  return <ShareTable onRevoke={onRevoke} routeNames={routeNames} shares={shares} />;
}

function shareId(view: ModelShareView): string {
  return view.share?.modelShareId ?? "";
}
