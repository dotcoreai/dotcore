import { Plus } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { useClients } from "@/api/clients";
import { Button } from "@/components/ui/button";
import { EmptyState } from "@/components/ui/empty-state";
import { Notice } from "@/components/ui/notice";
import {
  PageActions,
  PageHeader,
  PageHeaderDescription,
  PageHeaderHeading,
} from "@/components/ui/page-header";
import { ApiKeysSectionIcon } from "@/components/ui/section-icons";
import { Status } from "@/components/ui/status";
import type { ApiKey } from "@/gen/dotcore/access/v1/api_keys_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";

import { ApiKeysTable } from "./api-keys-table";
import { CreateApiKeyDialog } from "./create-api-key-dialog";
import { RevokeApiKeyDialog } from "./revoke-api-key-dialog";

/** Lists the keys the operator can manage. Only the create dialog receives a key's secret. */
export function ApiKeysPage() {
  const { apiKeyClient } = useClients();
  const [list, setList] = useState<KeyList>({ kind: "loading" });
  const [attempt, setAttempt] = useState(0);
  const [creating, setCreating] = useState(false);
  const [revocation, setRevocation] = useState<{ key: ApiKey; open: boolean }>();
  const [announcement, setAnnouncement] = useState("");
  const heading = useRef<HTMLHeadingElement>(null);
  const createOpener = useRef<HTMLButtonElement>(null);
  const revokeOpener = useRef<HTMLButtonElement>(null);
  const loadingVisible = useDelayedLoading(list.kind === "loading");

  useEffect(() => {
    const controller = new AbortController();
    void apiKeyClient.listApiKeys({}, { signal: controller.signal }).then(
      ({ keys }) => {
        if (!controller.signal.aborted) setList({ kind: "ready", keys: [...keys].reverse() });
      },
      () => {
        if (!controller.signal.aborted) setList({ kind: "failed" });
      },
    );
    return () => controller.abort();
  }, [apiKeyClient, attempt]);
  const closeRevocation = () => {
    setRevocation((current) => current && { ...current, open: false });
  };

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <PageHeader>
        <PageHeaderHeading
          icon={ApiKeysSectionIcon}
          id="api-keys-heading"
          ref={heading}
          tabIndex={-1}
        >
          API keys
        </PageHeaderHeading>
        <PageActions>
          <Button
            disabled={list.kind !== "ready"}
            onClick={() => setCreating(true)}
            ref={createOpener}
            size="console"
            type="button"
          >
            <Plus aria-hidden="true" data-icon="inline-start" />
            Create API key
          </Button>
        </PageActions>
      </PageHeader>
      <PageHeaderDescription>
        Use API keys to call models from scripts and apps.
      </PageHeaderDescription>
      {list.kind === "failed" ? (
        <Notice role="alert" tone="destructive">
          Could not load API keys.{" "}
          <Button
            className="h-auto p-0 text-inherit"
            onClick={() => {
              heading.current?.focus();
              setList({ kind: "loading" });
              setAttempt((current) => current + 1);
            }}
            type="button"
            variant="link"
          >
            Try again
          </Button>
        </Notice>
      ) : loadingVisible && list.kind === "loading" ? (
        <Status>Loading API keys…</Status>
      ) : list.kind === "ready" ? (
        list.keys.length ? (
          <ApiKeysTable
            keys={list.keys}
            onRevoke={(key, opener) => {
              revokeOpener.current = opener;
              setRevocation({ key, open: true });
            }}
          />
        ) : (
          <EmptyState
            action={null}
            description="Create a key for a script or app."
            icon={ApiKeysSectionIcon}
            title="No API keys yet"
          />
        )
      ) : null}
      <div aria-live="polite" className="sr-only" role="status">
        {announcement}
      </div>
      <CreateApiKeyDialog
        client={apiKeyClient}
        onClose={() => setCreating(false)}
        onCreate={(key) => {
          setList((current) =>
            current.kind === "ready" ? { kind: "ready", keys: [key, ...current.keys] } : current,
          );
        }}
        open={creating}
        opener={createOpener}
      />
      <RevokeApiKeyDialog
        client={apiKeyClient}
        fallbackFocus={createOpener}
        keyToRevoke={revocation?.key}
        onClose={closeRevocation}
        onRevoke={(key) => {
          setList((current) =>
            current.kind === "ready"
              ? {
                  kind: "ready",
                  keys: current.keys.map((row) => (row.apiKeyId === key.apiKeyId ? key : row)),
                }
              : current,
          );
          setAnnouncement(`Revoked ${key.name}.`);
          closeRevocation();
        }}
        open={revocation?.open ?? false}
        opener={revokeOpener}
      />
    </div>
  );
}

type KeyList = { kind: "loading" | "failed" } | { kind: "ready"; keys: ApiKey[] };
