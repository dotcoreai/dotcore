import { Ban } from "lucide-react";
import { type ReactNode, type RefObject, useCallback, useEffect, useRef, useState } from "react";
import { useLocation } from "react-router-dom";

import { useClients } from "@/api/clients";
import { InspectorActions } from "@/components/inspector-actions/inspector-actions";
import { ActionButton } from "@/components/ui/action-button";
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
import { InspectorShell } from "@/components/ui/inspector-shell";
import { ResourceTitle } from "@/components/ui/resource-marker";
import type { ModelShareView } from "@/gen/dotcore/access/v1/model_shares_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { describeMutationError } from "@/lib/mutation-errors";
import { usePanelNavigation } from "@/panels/panel-navigation";
import { usePanelPendingNavigation } from "@/panels/panel-navigation-pending";
import {
  activePanel,
  appendPanelHref,
  canonicalizePanelLocation,
  type PanelEntry,
  selectPanelLocation,
} from "@/panels/panel-stack";
import { panelTitle } from "@/panels/panel-titles";
import { usePublishPanelTitles } from "@/panels/panel-titles-context";
import { useWatchedModelShares, useWatchedRoutes } from "@/resource-watch/resource-watch";

import { ShareDetails } from "./share-inspector";

/** The share sidebar of the Shares page, and what it offers the page around it. */
export interface ShareSidebarHostState {
  /** Why the shares could not be loaded. */
  loadError?: string;
  /** Whether the shares are still loading once delayed loading shows. */
  loadingVisible: boolean;
  /** The current name of each route by identity. */
  routeNames: ReadonlyMap<string, string>;
  /** Opens the share's sidebar; focus returns to `opener` when it closes. */
  select: (shareId: string, opener: HTMLElement) => void;
  selectedShareId?: string;
  /** Absent until the first payload; a share revoked here shows revoked at once. */
  shares?: ModelShareView[];
  /** The sidebar and its revoke confirmation, rendered by the page. */
  sidebar: ReactNode;
}

/**
 * The share sidebar of the Shares page: a share's state, route, dates and use, and Revoke behind a
 * confirmation. It opens from the panel stack at `shares/share:<id>`, so other screens can link to
 * a share.
 */
export function useShareSidebarHost({
  openerRef,
}: {
  /** The element focus returns to when the sidebar closes; set it before opening the sidebar. */
  openerRef: RefObject<HTMLElement | null>;
}): ShareSidebarHostState {
  const { modelShareClient } = useClients();
  const location = useLocation();
  const panelNavigation = usePanelNavigation();
  const watched = useWatchedModelShares();
  const routes = useWatchedRoutes()?.value?.routes;
  const [revoked, setRevoked] = useState<ReadonlyMap<string, ModelShareView>>(new Map());
  const [confirming, setConfirming] = useState(false);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string>();
  const revokeButtonRef = useRef<HTMLElement>(null);
  const entry = activePanel(
    canonicalizePanelLocation({ pathname: location.pathname, search: location.search }).search,
  );
  const shareId = entry?.page === "shares" ? entry.resourceId : undefined;
  // A share revoked here shows at once; once the watch reports it revoked, its own copy wins.
  const shares = watched?.value?.shares.map((view) =>
    view.share?.revokedAt ? view : (revoked.get(view.share?.modelShareId ?? "") ?? view),
  );
  const selected = shares?.find((view) => view.share?.modelShareId === shareId);
  const loadingVisible = useDelayedLoading(shares === undefined && !watched?.failed);
  const routeNames = new Map(
    (routes ?? []).flatMap((view) =>
      view.route ? [[view.route.inferenceRouteId, view.route.name] as const] : [],
    ),
  );

  usePanelPendingNavigation(pending, revokingReason);
  usePublishPanelTitles(
    (shares ?? []).flatMap((view) =>
      view.share
        ? [panelTitle("shares", "share", view.share.modelShareId, view.share.sharedWith)]
        : [],
    ),
  );

  const closeInspector = useCallback(() => panelNavigation.close(), [panelNavigation]);

  // A share that no longer exists closes its sidebar.
  useEffect(() => {
    if (shares && shareId && !selected) closeInspector();
  }, [closeInspector, selected, shareId, shares]);

  const select = (id: string, opener: HTMLElement) => {
    openerRef.current = opener;
    setError(undefined);
    panelNavigation.navigatePanel(selectPanelLocation(location, shareEntry(id)));
  };

  const revoke = async (id: string) => {
    setPending(true);
    setError(undefined);
    try {
      const response = await modelShareClient.revokeModelShare({ modelShareId: id });
      const share = response.share;
      if (!share) throw new Error("The service returned no share.");
      setRevoked((current) => new Map(current).set(id, share));
      setConfirming(false);
    } catch (failure) {
      setError(
        describeMutationError("Revoke", failure, () => "Check the share's state before retrying."),
      );
    } finally {
      setPending(false);
    }
  };

  const share = selected?.share;
  const routeId = share?.inferenceRouteId ?? "";

  const sidebar = (
    <>
      <InspectorShell
        body={
          share ? (
            <ShareDetails
              routeHref={
                routeNames.has(routeId)
                  ? appendPanelHref(location, {
                      page: "routes",
                      resourceId: routeId,
                      screen: "route",
                    })
                  : undefined
              }
              routeName={routeNames.get(routeId) ?? share.sharedName}
              view={selected}
            />
          ) : null
        }
        footer={
          share && !share.revokedAt ? (
            <InspectorActions
              secondary={[
                {
                  destructive: true,
                  disabled: pending,
                  focusRef: revokeButtonRef,
                  icon: Ban,
                  label: "Revoke",
                  onSelect: () => {
                    setError(undefined);
                    setConfirming(true);
                  },
                },
              ]}
            />
          ) : undefined
        }
        focusKey={shareId}
        id={sharePanelId}
        navigationDisabledReason={pending ? revokingReason : undefined}
        onBack={() => panelNavigation.back()}
        onOpenChange={(next) => {
          if (!next) closeInspector();
        }}
        open={entry?.page === "shares"}
        openerRef={openerRef}
        suspendDismissal={confirming}
        title={
          share ? (
            <ResourceTitle colorKey={share.modelShareId} name={share.sharedWith} />
          ) : (
            "Share details"
          )
        }
      />
      <Dialog
        disablePointerDismissal
        modal
        onOpenChange={(open) => {
          if (!open && !pending) setConfirming(false);
        }}
        open={confirming}
      >
        <DialogContent
          aria-describedby="revoke-share-description"
          finalFocus={revokeButtonRef}
          showCloseButton={false}
        >
          <DialogHeader>
            <DialogTitle>Revoke share for {share?.sharedWith}?</DialogTitle>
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
              onClick={() => share && void revoke(share.modelShareId)}
              type="button"
              variant="destructive"
            >
              {pending ? "Revoking…" : "Revoke"}
            </ActionButton>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );

  return {
    loadError:
      watched?.failed && !watched.value
        ? "Loading shares failed: the resource watch is unavailable."
        : undefined,
    loadingVisible,
    routeNames,
    select,
    selectedShareId: shareId,
    shares,
    sidebar,
  };
}

/** The id of the share sidebar, which rows and openers name in `aria-controls`. */
export const sharePanelId = "model-share-panel";

const revokingReason = "Revoking the share. Inspector navigation is unavailable.";

function shareEntry(resourceId: string): PanelEntry {
  return { page: "shares", resourceId, screen: "share" };
}
