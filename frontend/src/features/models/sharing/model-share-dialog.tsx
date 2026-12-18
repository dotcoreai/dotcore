import { type FormEvent, type ReactNode, type RefObject, useRef, useState } from "react";

import { CommandTerminal } from "@/components/flow/command-terminal";
import { FlowLayout } from "@/components/flow/flow-layout";
import { Step } from "@/components/flow/steps";
import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
import { CopyField } from "@/components/ui/copy-field";
import { Dialog, DialogClose, DialogContent } from "@/components/ui/dialog";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { SegmentedControl, type SegmentedControlOption } from "@/components/ui/segmented-control";
import { writeClipboard } from "@/lib/clipboard";
import { useWatchedModelShares } from "@/resource-watch/resource-watch";

import type { CreatedModelShare } from "./create-model-share";
import { installShareCommand, shareMessage } from "./share-message";

/** A route the operator can share, by identity and the name callers know it by. */
export interface ShareableRoute {
  inferenceRouteId: string;
  name: string;
}

/** A model the operator can share, with the routes that reach it. */
export interface ShareableModel {
  id: string;
  name: string;
  routes: readonly ShareableRoute[];
}

/**
 * The dialog that shares a model with a friend's site, in three steps: who the share is for, the
 * share to send them, then the friend adding it, which turns done live once their site has. Naming
 * the friend is optional: an unnamed share is for a friend. The share goes out as a message that a
 * console or a coding agent takes, and creating the share also copies it. With several models it
 * first asks which one; with several routes to the model, which route. The share string shows only once,
 * so while the friend has not added the share, only a close press leaves the dialog.
 */
export function ModelShareDialog({
  models,
  onCreate,
  onOpenChange,
  open,
}: {
  models: readonly ShareableModel[];
  /** Creates the share for a route; rejects with the reason it failed. */
  onCreate: (inferenceRouteId: string, sharedWith: string) => Promise<CreatedModelShare>;
  onOpenChange: (open: boolean) => void;
  open: boolean;
}) {
  const [chosenModelId, setChosenModelId] = useState(models[0]?.id ?? "");
  const [chosenRouteId, setChosenRouteId] = useState("");
  const [sharedWith, setSharedWith] = useState("");
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string>();
  const [created, setCreated] = useState<CreatedShare>();
  const sharedWithRef = useRef<HTMLInputElement>(null);
  const watchedShares = useWatchedModelShares({ enabled: Boolean(created) });
  // The watched models and routes can drop the chosen one; fall back to the first so the selects
  // and submit agree.
  const model = models.find((candidate) => candidate.id === chosenModelId) ?? models[0];
  const routes = model?.routes ?? [];
  const routeId = routes.some((route) => route.inferenceRouteId === chosenRouteId)
    ? chosenRouteId
    : (routes[0]?.inferenceRouteId ?? "");
  const added = Boolean(
    created &&
    watchedShares?.value?.shares.some(
      (view) => view.share?.modelShareId === created.modelShareId && view.share.acceptedAt,
    ),
  );
  const title =
    models.length > 1 && !created ? "Share a model" : `Share ${created?.modelName ?? model?.name}`;

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (pending) return;

    const name = sharedWith.trim();
    setPending(true);
    setError(undefined);
    try {
      const share = await onCreate(routeId, name || UNNAMED_FRIEND);
      const modelName = model?.name ?? "";
      // The press that created the share also copies it; a browser that refuses leaves Copy.
      const copied = await writeClipboard(
        shareMessage({ modelName, shareString: share.shareString }),
      ).then(
        () => true,
        () => false,
      );
      setCreated({
        ...share,
        copied,
        friend: name || "your friend",
        modelName,
      });
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : "The share could not be created.");
    } finally {
      setPending(false);
    }
  };

  return (
    <Dialog
      modal
      onOpenChange={(next, details) => {
        if (pending) return;
        // Until the friend adds the share, only a close press leaves the shown-once share string.
        if (created && !added && details.reason !== "close-press") return;
        onOpenChange(next);
      }}
      open={open}
    >
      <DialogContent
        className="max-h-[calc(100dvh-2rem)] grid-rows-[auto_minmax(0,1fr)_auto] gap-0 p-0 sm:max-w-[46rem]"
        // Centres the close button on the title row and aligns its icon with the header gutter.
        closeButtonClassName="top-4 right-4 max-sm:top-2.5"
        initialFocus={created ? undefined : sharedWithRef}
      >
        <FlowLayout
          footer={
            <DialogClose
              render={
                <Button disabled={pending} type="button" variant="outline">
                  {created ? "Done" : "Cancel"}
                </Button>
              }
            />
          }
          title={title}
        >
          {created ? (
            <>
              <Step number={1} status="done" title={`Shared with ${created.friend}`} />
              <Step
                number={2}
                status={added ? "done" : "active"}
                title={`Send ${created.friend} the share`}
              >
                {added ? null : <SendShare created={created} />}
              </Step>
              <Step
                number={3}
                status={added ? "done" : "active"}
                title={`${sentenceStart(created.friend)} ${added ? "added it" : "adds it"}`}
              />
            </>
          ) : (
            <>
              <Step number={1} status="active" title="Who is it for">
                <ShareForm
                  error={error}
                  model={model}
                  models={models}
                  onChangeModel={setChosenModelId}
                  onChangeRoute={setChosenRouteId}
                  onChangeSharedWith={setSharedWith}
                  onSubmit={(event) => void submit(event)}
                  pending={pending}
                  routeId={routeId}
                  sharedWith={sharedWith}
                  sharedWithRef={sharedWithRef}
                />
              </Step>
              <Step number={2} status="todo" title="Send them the share" />
              <Step number={3} status="todo" title="They add it" />
            </>
          )}
        </FlowLayout>
      </DialogContent>
    </Dialog>
  );
}

/** A created share as the dialog shows it, with the names it was created for. */
interface CreatedShare extends CreatedModelShare {
  /** Whether creating the share also put its message on the clipboard. */
  copied: boolean;
  /** How the dialog names the friend mid-sentence: their name, or a stand-in for an unnamed one. */
  friend: string;
  modelName: string;
}

/** Who the share is for and, when there is a choice, which model and route to share. */
function ShareForm({
  error,
  model,
  models,
  onChangeModel,
  onChangeRoute,
  onChangeSharedWith,
  onSubmit,
  pending,
  routeId,
  sharedWith,
  sharedWithRef,
}: {
  error?: string;
  model?: ShareableModel;
  models: readonly ShareableModel[];
  onChangeModel: (modelId: string) => void;
  onChangeRoute: (routeId: string) => void;
  onChangeSharedWith: (value: string) => void;
  onSubmit: (event: FormEvent) => void;
  pending: boolean;
  routeId: string;
  sharedWith: string;
  sharedWithRef: RefObject<HTMLInputElement | null>;
}) {
  const routes = model?.routes ?? [];

  return (
    <form className="flex flex-col gap-3" noValidate onSubmit={onSubmit}>
      <div className="flex flex-wrap gap-3">
        <Field className={fieldClass} controlId="model-share-with" label="Who is it for">
          {(control) => (
            <Input
              {...control}
              disabled={pending}
              onChange={(event) => onChangeSharedWith(event.target.value)}
              placeholder={UNNAMED_FRIEND}
              ref={sharedWithRef}
              value={sharedWith}
            />
          )}
        </Field>
        {models.length > 1 ? (
          <Field className={fieldClass} controlId="model-share-model" label="Model">
            {(control) => (
              <NativeSelect
                className="w-full"
                disabled={pending}
                onChange={(event) => onChangeModel(event.target.value)}
                value={model?.id ?? ""}
                {...control}
              >
                {models.map((option) => (
                  <NativeSelectOption key={option.id} value={option.id}>
                    {option.name}
                  </NativeSelectOption>
                ))}
              </NativeSelect>
            )}
          </Field>
        ) : null}
        {routes.length > 1 ? (
          <Field className={fieldClass} controlId="model-share-route" label="Route">
            {(control) => (
              <NativeSelect
                className="w-full"
                disabled={pending}
                onChange={(event) => onChangeRoute(event.target.value)}
                value={routeId}
                {...control}
              >
                {routes.map((route) => (
                  <NativeSelectOption key={route.inferenceRouteId} value={route.inferenceRouteId}>
                    {route.name}
                  </NativeSelectOption>
                ))}
              </NativeSelect>
            )}
          </Field>
        ) : null}
      </div>
      <div>
        <ActionButton disabled={pending} error={pending ? undefined : error} type="submit">
          {pending ? "Creating…" : "Create and copy"}
        </ActionButton>
      </div>
    </form>
  );
}

/**
 * The invitation copied when the share is created. A friend can also receive just the
 * install command, the share string or the command for an existing installation.
 */
function SendShare({ created }: { created: CreatedShare }) {
  const [via, setVia] = useState<Via>("message");

  const views: Record<Via, ReactNode> = {
    cli: (
      <CommandTerminal
        command={`dotc model share add ${created.shareString}`}
        copyLabel="command"
        title={`on ${created.friend}'s machine`}
      />
    ),
    console: (
      <>
        <p className="text-[13.5px]">
          In their console, under{" "}
          <span className="font-semibold whitespace-nowrap">Models › Catalog</span>,{" "}
          <kbd className="rounded-[0.35rem] border border-input bg-muted px-1.5 py-px font-sans text-xs font-semibold">
            Add from a friend
          </kbd>{" "}
          takes this share string.
        </p>
        <CopyField label="share string" value={created.shareString} />
      </>
    ),
    install: (
      <CommandTerminal
        command={installShareCommand(created.shareString)}
        copyLabel="command"
        title={`on ${created.friend}'s machine`}
      />
    ),
    message: (
      <>
        <p className="text-[13.5px]">
          {sentenceStart(created.friend)} pastes it into their console, on any page, or gives it to
          their coding agent.
        </p>
        <CopyField label="message" prose value={shareMessage(created)} />
      </>
    ),
  };

  return (
    <>
      <SegmentedControl
        aria-label={`How ${created.friend} adds it`}
        className="self-start max-sm:grid max-sm:grid-cols-2 max-sm:[&>*]:justify-center"
        onValueChange={setVia}
        options={VIA_OPTIONS}
        value={via}
      />
      {views[via]}
      <p className="text-[12.5px] text-muted-foreground">
        {created.copied && via === "message" ? "Copied. " : null}
        Shown only once. Send it privately: it works like a password.
      </p>
    </>
  );
}

type Via = "cli" | "console" | "install" | "message";

const VIA_OPTIONS: readonly SegmentedControlOption<Via>[] = [
  { label: "Message", value: "message" },
  { label: "New to Dotcore", value: "install" },
  { label: "Console", value: "console" },
  { label: "Command line", value: "cli" },
];

// Fields share the row and wrap one per line once it is too narrow for them.
const fieldClass = "min-w-0 flex-[1_1_12rem]";

/** Who an unnamed share is for, as the shares list shows it. */
const UNNAMED_FRIEND = "A friend";

function sentenceStart(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}
