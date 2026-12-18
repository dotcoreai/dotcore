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
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import { fieldError, type FieldMessage } from "@/lib/field-message";
import { INSTALLER_URL } from "@/lib/installer-url";
import { useWatchedModelShares } from "@/resource-watch/resource-watch";

import type { CreatedModelShare } from "./create-model-share";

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
 * share string to send them, then the friend adding it, which turns done live once their site has.
 * With several models it first asks which one; with several routes to the model, which route. The
 * share string shows only once, so while the friend has not added the share, only a close press
 * leaves the dialog.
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
  const [sharedWithError, setSharedWithError] = useState<FieldMessage>();
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string>();
  const [created, setCreated] = useState<CreatedShare>();
  const dirtyFields = useDirtyFields<"sharedWith">(open);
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

  const changeSharedWith = (value: string) => {
    setSharedWith(value);
    dirtyFields.markDirty("sharedWith");
    // An error on show is checked again as the operator types; a clean field waits for blur.
    if (sharedWithError) setSharedWithError(validateSharedWith(value));
  };
  const blurSharedWith = () => {
    if (dirtyFields.isDirty("sharedWith")) setSharedWithError(validateSharedWith(sharedWith));
  };
  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (pending) return;

    const invalid = validateSharedWith(sharedWith);
    setSharedWithError(invalid);
    if (invalid) {
      sharedWithRef.current?.focus();
      return;
    }

    const name = sharedWith.trim();
    setPending(true);
    setError(undefined);
    try {
      const share = await onCreate(routeId, name);
      setCreated({ ...share, modelName: model?.name ?? "", sharedWith: name });
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : "The share could not be created.");
    } finally {
      setPending(false);
    }
  };

  return (
    <Dialog
      disablePointerDismissal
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
              <Step number={1} status="done" title={`Shared with ${created.sharedWith}`} />
              <Step
                number={2}
                status={added ? "done" : "active"}
                title={`Send ${created.sharedWith} the share`}
              >
                {added ? null : <SendShare created={created} />}
              </Step>
              <Step
                number={3}
                status={added ? "done" : "active"}
                title={`${created.sharedWith} ${added ? "added it" : "adds it"}`}
              />
            </>
          ) : (
            <>
              <Step number={1} status="active" title="Who is it for">
                <ShareForm
                  error={error}
                  model={model}
                  models={models}
                  onBlurSharedWith={blurSharedWith}
                  onChangeModel={setChosenModelId}
                  onChangeRoute={setChosenRouteId}
                  onChangeSharedWith={changeSharedWith}
                  onSubmit={(event) => void submit(event)}
                  pending={pending}
                  routeId={routeId}
                  sharedWith={sharedWith}
                  sharedWithError={sharedWithError}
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
  modelName: string;
  sharedWith: string;
}

/** Who the share is for and, when there is a choice, which model and route to share. */
function ShareForm({
  error,
  model,
  models,
  onBlurSharedWith,
  onChangeModel,
  onChangeRoute,
  onChangeSharedWith,
  onSubmit,
  pending,
  routeId,
  sharedWith,
  sharedWithError,
  sharedWithRef,
}: {
  error?: string;
  model?: ShareableModel;
  models: readonly ShareableModel[];
  onBlurSharedWith: () => void;
  onChangeModel: (modelId: string) => void;
  onChangeRoute: (routeId: string) => void;
  onChangeSharedWith: (value: string) => void;
  onSubmit: (event: FormEvent) => void;
  pending: boolean;
  routeId: string;
  sharedWith: string;
  sharedWithError?: FieldMessage;
  sharedWithRef: RefObject<HTMLInputElement | null>;
}) {
  const routes = model?.routes ?? [];

  return (
    <form className="flex flex-col gap-3" noValidate onSubmit={onSubmit}>
      <div className="flex flex-wrap gap-3">
        <Field
          className={fieldClass}
          controlId="model-share-with"
          error={sharedWithError}
          label="Who is it for"
        >
          {(control) => (
            <Input
              {...control}
              disabled={pending}
              onBlur={onBlurSharedWith}
              onChange={(event) => onChangeSharedWith(event.target.value)}
              ref={sharedWithRef}
              required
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
          {pending ? "Creating…" : "Create share"}
        </ActionButton>
      </div>
    </form>
  );
}

/** The share string to send, as the friend uses it: an install command, their console or the command line. */
function SendShare({ created }: { created: CreatedShare }) {
  const [via, setVia] = useState<Via>("install");

  const views: Record<Via, ReactNode> = {
    cli: (
      <CommandTerminal
        command={`dotc model share add ${created.shareString}`}
        copyLabel="command"
        title={`on ${created.sharedWith}'s machine`}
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
        command={`curl -fsSL ${INSTALLER_URL} | sh -s -- --add-share ${created.shareString}`}
        copyLabel="command"
        title={`on ${created.sharedWith}'s machine`}
      />
    ),
  };

  return (
    <>
      <SegmentedControl
        aria-label={`How ${created.sharedWith} adds it`}
        className="self-start"
        onValueChange={setVia}
        options={VIA_OPTIONS}
        value={via}
      />
      {views[via]}
      <p className="text-[12.5px] text-muted-foreground">
        Shown only once. Send it privately: it works like a password.
      </p>
    </>
  );
}

type Via = "cli" | "console" | "install";

const VIA_OPTIONS: readonly SegmentedControlOption<Via>[] = [
  { label: "New to Dotcore", value: "install" },
  { label: "Console", value: "console" },
  { label: "Command line", value: "cli" },
];

// Fields share the row and wrap one per line once it is too narrow for them.
const fieldClass = "min-w-0 flex-[1_1_12rem]";

function validateSharedWith(sharedWith: string): FieldMessage | undefined {
  return sharedWith.trim() ? undefined : fieldError("Required", "Enter who the share is for.");
}
