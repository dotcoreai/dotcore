import {
  type ClipboardEvent,
  type FormEvent,
  useEffect,
  useEffectEvent,
  useRef,
  useState,
} from "react";

import { FlowLayout } from "@/components/flow/flow-layout";
import { Step } from "@/components/flow/steps";
import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
import { ChoiceButton } from "@/components/ui/choice-cards";
import { CopyField } from "@/components/ui/copy-field";
import { Dialog, DialogClose, DialogContent } from "@/components/ui/dialog";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Status } from "@/components/ui/status";
import { Textarea } from "@/components/ui/textarea";
import { validateRouteName } from "@/features/models/deployment-exposure";
import { describeMutationError } from "@/features/models/model-mutation-errors";
import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";
import type { CheckSharedModelResponse } from "@/gen/dotcore/model/v1/service_pb";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import { timing } from "@/lib/timing";

import { type ShareRefusal, shareRefusal } from "./friend-model";
import { shareStringIn } from "./share-string";

/** What the operator entered to add a friend's model. */
export interface FriendModelValues {
  /** The route name the apps and clients call it by. */
  routeName: string;
  shareString: string;
}

/**
 * The dialog that adds a friend's model, step by step: the share string they sent, checked as soon
 * as it is pasted, the name to add it under, then what to do with the added model. Without a share
 * string yet, it offers a message asking a friend for one.
 */
export function FriendModelDialog({
  add,
  check,
  existingRouteNames = [],
  initialShareString = "",
  onChat,
  onOpenChange,
  onOpenModel,
}: {
  /** Adds the model; rejects with the reason it failed. */
  add: (values: FriendModelValues) => Promise<ModelDeployment>;
  /** Checks a share string without adding it; rejects with the reason it can't be added. */
  check: (shareString: string) => Promise<CheckSharedModelResponse>;
  existingRouteNames?: readonly string[];
  /** A share string the operator already pasted; the dialog opens checking it. */
  initialShareString?: string;
  /** Opens the chat on the added model's route; absent where the console has no chat. */
  onChat?: (deployment: ModelDeployment, routeName: string) => void;
  onOpenChange: (open: boolean) => void;
  onOpenModel: (deployment: ModelDeployment) => void;
}) {
  const [shareString, setShareString] = useState(initialShareString);
  const shareCheck = useShareCheck(check, initialShareString);
  const [added, setAdded] = useState<{ deployment: ModelDeployment; routeName: string }>();
  const [adding, setAdding] = useState(false);
  const shareStringRef = useRef<HTMLTextAreaElement>(null);
  const useItRef = useRef<HTMLDivElement>(null);
  const checking = useDelayedLoading(shareCheck.result.state === "checking");
  const { result } = shareCheck;

  // A pasted message that carries a share string leaves only the share string in the field.
  const changeShareString = (text: string, pasted: boolean) => {
    const value = shareStringIn(text) ?? text;
    setShareString(value);
    shareCheck.schedule(value, pasted);
  };
  // Pasting the same string again changes nothing, so it re-checks here.
  const pasteShareString = (event: ClipboardEvent<HTMLTextAreaElement>) => {
    const text = event.clipboardData.getData("text");
    const pasted = (shareStringIn(text) ?? text).trim();
    if (pasted && pasted === shareString.trim()) {
      shareCheck.schedule(shareString, true);
    }
  };

  const submit = async (values: FriendModelValues) => {
    setAdding(true);
    try {
      const deployment = await add(values);
      setAdded({ deployment, routeName: values.routeName });
      return undefined;
    } catch (failure) {
      return describeMutationError("Add", failure);
    } finally {
      setAdding(false);
    }
  };

  useEffect(() => {
    if (added) useItRef.current?.querySelector("button")?.focus();
  }, [added]);

  return (
    <Dialog
      disablePointerDismissal
      modal
      onOpenChange={(next) => {
        if (!adding) onOpenChange(next);
      }}
      open
    >
      <DialogContent
        className="max-h-[calc(100dvh-2rem)] grid-rows-[auto_minmax(0,1fr)_auto] gap-0 p-0 sm:max-w-[46rem]"
        // Centres the close button on the title row and aligns its icon with the header gutter.
        closeButtonClassName="top-4 right-4 max-sm:top-2.5"
        initialFocus={shareStringRef}
      >
        <FlowLayout
          footer={
            <DialogClose
              render={
                <Button disabled={adding} variant="outline">
                  {added ? "Close" : "Cancel"}
                </Button>
              }
            />
          }
          title="Add a model from a friend"
        >
          {result.state === "checked" ? (
            <Step number={1} status="done" title={result.offer.sharedName} />
          ) : (
            <Step
              number={1}
              status={result.state === "refused" ? "warning" : "active"}
              title={result.state === "refused" ? result.refusal.title : "Paste the share string"}
            >
              <Textarea
                aria-label="Share string"
                autoComplete="off"
                className="field-sizing-fixed font-mono text-[12.5px] md:text-[12.5px] pointer-coarse:text-[12.5px]"
                onChange={(event) =>
                  changeShareString(
                    event.target.value,
                    (event.nativeEvent as InputEvent).inputType === "insertFromPaste",
                  )
                }
                onPaste={pasteShareString}
                placeholder="dcshare1.…"
                ref={shareStringRef}
                rows={2}
                spellCheck={false}
                value={shareString}
              />
              {result.state === "refused" ? <RefusalHint refusal={result.refusal} /> : null}
              {checking ? <Status>Checking…</Status> : null}
              {shareString.trim() ? null : (
                <>
                  <p className="text-[12.5px] text-muted-foreground">
                    No share string yet? Send a friend this message.
                  </p>
                  <CopyField label="message" prose value={ASK_MESSAGE} />
                </>
              )}
            </Step>
          )}
          {added ? (
            <Step number={2} status="done" title={`Added as ${added.routeName}`} />
          ) : result.state === "checked" ? (
            <AddStep
              existingRouteNames={existingRouteNames}
              offer={result.offer}
              onSubmit={(routeName) => submit({ routeName, shareString: shareString.trim() })}
              pending={adding}
            />
          ) : (
            <Step number={2} status="todo" title="Add it to your site" />
          )}
          {added ? (
            <Step number={3} status="active" title="Use it">
              <div className="grid gap-2" ref={useItRef}>
                {onChat ? (
                  <ChoiceButton
                    description={`Opens the chat on ${added.routeName}.`}
                    onSelect={() => onChat(added.deployment, added.routeName)}
                    title="Chat with it"
                  />
                ) : null}
                <ChoiceButton
                  description="See who shared it, whether you're connected and what it can do."
                  onSelect={() => onOpenModel(added.deployment)}
                  title="Open model"
                />
              </div>
            </Step>
          ) : (
            <Step number={3} status="todo" title="Use it" />
          )}
        </FlowLayout>
      </DialogContent>
    </Dialog>
  );
}

/** The message asking a friend to share a model, ready to copy. */
const ASK_MESSAGE =
  "Can you share a model with me on Dotcore? In your console, go to Models › Shares, click Share a model, and send me the share string it gives you.";

function RefusalHint({ refusal }: { refusal: ShareRefusal }) {
  return <p className="text-[12.5px] text-muted-foreground">{refusal.text}</p>;
}

/** The step that adds the model: the name to add it under, prefilled with a free one. */
function AddStep({
  existingRouteNames,
  offer,
  onSubmit,
  pending,
}: {
  existingRouteNames: readonly string[];
  offer: CheckSharedModelResponse;
  /** Adds the model; resolves to why it failed, or undefined once added. */
  onSubmit: (routeName: string) => Promise<string | undefined>;
  pending: boolean;
}) {
  const [routeName, setRouteName] = useState(offer.proposedRouteName);
  const [nameError, setNameError] = useState<ReturnType<typeof validateRouteName>>();
  const [error, setError] = useState<string>();
  const dirtyFields = useDirtyFields<"routeName">(true);
  const routeNameRef = useRef<HTMLInputElement>(null);
  const validate = (value: string) => validateRouteName(value.trim(), { existingRouteNames });

  // The share string field goes away with a good check, so focus moves on to the name.
  useEffect(() => {
    routeNameRef.current?.focus();
  }, []);

  const change = (value: string) => {
    setRouteName(value);
    dirtyFields.markDirty("routeName");
    // An error on show is checked again as the operator types; a clean field waits for blur.
    if (nameError) setNameError(validate(value));
  };
  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (pending) return;

    const invalid = validate(routeName);
    setNameError(invalid);
    if (invalid) {
      routeNameRef.current?.focus();
      return;
    }

    setError(await onSubmit(routeName.trim()));
  };

  return (
    <Step number={2} status="active" title="Add it to your site">
      <form className="flex flex-col gap-3" noValidate onSubmit={(event) => void submit(event)}>
        <Field controlId="friend-model-route-name" error={nameError} label="Name">
          {(control) => (
            <Input
              {...control}
              autoComplete="off"
              disabled={pending}
              onBlur={() => {
                if (dirtyFields.isDirty("routeName")) setNameError(validate(routeName));
              }}
              onChange={(event) => change(event.target.value)}
              ref={routeNameRef}
              required
              spellCheck={false}
              value={routeName}
            />
          )}
        </Field>
        <div>
          <ActionButton disabled={pending} error={pending ? undefined : error} type="submit">
            {pending ? "Adding…" : "Add model"}
          </ActionButton>
        </div>
      </form>
    </Step>
  );
}

/** Where the check of the pasted share string stands. */
type ShareCheckResult =
  | { state: "idle" }
  | { state: "checking" }
  | { state: "checked"; offer: CheckSharedModelResponse }
  | { state: "refused"; refusal: ShareRefusal };

/**
 * Checks the share string as it changes: at once after a paste, after a pause in typing
 * otherwise. A share string the dialog opens with is checked at once. Only the latest string's
 * answer shows.
 */
function useShareCheck(
  check: (shareString: string) => Promise<CheckSharedModelResponse>,
  initialShareString: string,
) {
  const initial = initialShareString.trim();
  const [result, setResult] = useState<ShareCheckResult>({ state: initial ? "checking" : "idle" });
  const latestRef = useRef(0);
  const timerRef = useRef<ReturnType<typeof setTimeout>>(undefined);
  const run = (request: number, shareString: string) => {
    check(shareString).then(
      (offer) => {
        if (request === latestRef.current) setResult({ state: "checked", offer });
      },
      (failure: unknown) => {
        if (request === latestRef.current) {
          setResult({ state: "refused", refusal: shareRefusal(failure) });
        }
      },
    );
  };
  const runInitial = useEffectEvent(() => {
    if (initial) run(++latestRef.current, initial);
  });

  useEffect(() => {
    runInitial();

    return () => {
      clearTimeout(timerRef.current);
      latestRef.current += 1;
    };
  }, []);

  const schedule = (shareString: string, now: boolean) => {
    clearTimeout(timerRef.current);
    const request = ++latestRef.current;
    const trimmed = shareString.trim();
    if (!trimmed) {
      setResult({ state: "idle" });
      return;
    }

    setResult({ state: "checking" });
    if (now) run(request, trimmed);
    else timerRef.current = setTimeout(() => run(request, trimmed), timing().shareCheckInputMs);
  };

  return { result, schedule };
}
