import { type RefObject, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useLocation } from "react-router-dom";

import { ActionButton } from "@/components/ui/action-button";
import { Detail, DetailList } from "@/components/ui/detail-list";
import { FieldMessageTag } from "@/components/ui/field-message";
import { InspectorShell } from "@/components/ui/inspector-shell";
import { Notice } from "@/components/ui/notice";
import { ResourceTitle } from "@/components/ui/resource-marker";
import type { DeploymentMetadata, DeploymentMetadataUpdate } from "@/domain/deployment-metadata";
import { validateDeploymentName } from "@/domain/deployment-name";
import { modelDeploymentPresentationName } from "@/domain/model-projection";
import { DeploymentNameSection } from "@/features/deployments/deployment-editor";
import {
  type ModelDeployment,
  ModelDeploymentDesiredState,
} from "@/gen/dotcore/model/v1/deployment_pb";
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import { fieldError, type FieldMessage } from "@/lib/field-message";
import { type FieldErrors, focusFirstInvalidField, toFieldErrors } from "@/lib/form-validation";
import { usePanelDirtyGuard, usePanelNavigation } from "@/panels/panel-navigation";
import { usePanelPendingNavigation } from "@/panels/panel-navigation-pending";
import { popPanelLocation } from "@/panels/panel-stack";

import { type EditedEndpoint, UpstreamEndpointFields } from "./upstream-endpoint-fields";
import {
  defaultUpstreamForm,
  hasSavedApiKey,
  needsApiKey,
  type SavedEndpoint,
  type UpstreamFormValues,
  validateModelId,
  validateUpstreamBaseUrl,
} from "./upstream-form";

/**
 * Edits an upstream model deployment: its display name and, except for a friend's model, its
 * endpoint, each saved on its own.
 * Drafts survive projection updates, and the panel returns to its parent once nothing is unsaved.
 */
export function UpstreamEditInspector({
  deployment,
  error,
  onBack,
  onOpenChange,
  metadata,
  onReadApiKey,
  onSaveEndpoint,
  confirmingAccess,
  onSaveMetadata,
  onSubmit,
  open,
  openerRef,
  pending: initiallyPending = false,
}: {
  deployment: ModelDeployment;
  error?: string;
  onBack: () => void;
  onOpenChange: (open: boolean) => void;
  metadata: DeploymentMetadata;
  /** Reads the saved API key, which the deployment never carries. */
  onReadApiKey: () => Promise<string>;
  onSaveEndpoint?: (values: UpstreamFormValues) => Promise<boolean>;
  confirmingAccess?: boolean;
  onSaveMetadata: (update: DeploymentMetadataUpdate) => Promise<DeploymentMetadata>;
  /** Compatibility callback for isolated endpoint rendering tests. */
  onSubmit?: (values: UpstreamFormValues) => void;
  open: boolean;
  pending?: boolean;
  openerRef: RefObject<HTMLElement | null>;
}) {
  const location = useLocation();
  const panelNavigation = usePanelNavigation();
  const upstreamConfiguration = JSON.stringify(deployment.upstreamDesiredConfiguration);
  const initialName = metadata.displayName;
  const initialValues = useMemo(
    () => defaultUpstreamForm(deployment),
    // Projection equality, rather than object identity, preserves drafts across parent renders.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [upstreamConfiguration],
  );
  const [endpointBaseline, setEndpointBaseline] = useState(initialValues);
  const [endpointDraft, setEndpointDraft] = useState(initialValues);
  const [nameBaseline, setNameBaseline] = useState(initialName);
  const [nameDraft, setNameDraft] = useState(nameBaseline);
  const [endpointError, setEndpointError] = useState<string>();
  const [endpointFieldErrors, setEndpointFieldErrors] = useState<FieldErrors>(new Map());
  const [nameError, setNameError] = useState<FieldMessage>();
  const [nameSaveError, setNameSaveError] = useState<string>();
  const dirtyFields = useDirtyFields<"baseUrl" | "name" | "upstreamModelId">(open);
  const [endpointSaves, setEndpointSaves] = useState(0);
  const [savedSection, setSavedSection] = useState<"name" | "endpoint">();
  const [pending, setPending] = useState(initiallyPending);
  const initializedProjection = useRef(false);
  const nameRef = useRef<HTMLInputElement>(null);
  const apiKeyRef = useRef<HTMLInputElement>(null);
  const baseUrlRef = useRef<HTMLInputElement>(null);
  const upstreamModelIdRef = useRef<HTMLInputElement>(null);
  const endpointDirty = JSON.stringify(endpointDraft) !== JSON.stringify(endpointBaseline);
  const nameDirty = nameDraft !== nameBaseline;
  const dirty = endpointDirty || nameDirty;
  const terminal = deployment.desiredState === ModelDeploymentDesiredState.TEARDOWN;
  // A friend's model has no endpoint to edit: its share string is a credential.
  const friend = deployment.friendModel;
  const savedEndpoint: SavedEndpoint = {
    baseUrl: deployment.upstreamDesiredConfiguration?.endpoint?.baseUrl ?? "",
    hasApiKey: hasSavedApiKey(deployment),
  };
  const terminalRef = useRef(terminal);

  useLayoutEffect(() => {
    terminalRef.current = terminal;
  }, [terminal]);

  useEffect(() => {
    if (!initializedProjection.current) {
      initializedProjection.current = true;
      return;
    }
    const timer = window.setTimeout(() => {
      // Projection changes must advance accepted baselines without replacing unsaved drafts.
      if (
        endpointValuesEqual(endpointDraft, endpointBaseline) &&
        !endpointValuesEqual(endpointDraft, initialValues)
      ) {
        setEndpointDraft(initialValues);
      }
      if (!endpointValuesEqual(endpointBaseline, initialValues)) {
        setEndpointBaseline(initialValues);
      }
      if (nameDraft === nameBaseline && nameDraft !== metadata.displayName) {
        setNameDraft(metadata.displayName);
      }
      if (nameBaseline !== metadata.displayName) {
        setNameBaseline(metadata.displayName);
      }
    });
    return () => window.clearTimeout(timer);
  }, [
    endpointBaseline,
    endpointDraft,
    initialValues,
    metadata.displayName,
    nameBaseline,
    nameDraft,
  ]);

  usePanelDirtyGuard(dirty && !terminal, () => {
    setEndpointDraft(endpointBaseline);
    setNameDraft(nameBaseline);
    setEndpointError(undefined);
    setEndpointFieldErrors(new Map());
    setNameError(undefined);
    setNameSaveError(undefined);
  });
  usePanelPendingNavigation(pending, "Saving changes. Inspector navigation is unavailable.");

  const returnToParent = () => {
    panelNavigation.navigatePanel(popPanelLocation(location.pathname, location.search), {
      bypassDirtyGuard: true,
      bypassPendingGuard: true,
      replace: true,
    });
  };
  const markChangedEndpointFields = (before: UpstreamFormValues, after: UpstreamFormValues) => {
    if (before.baseUrl !== after.baseUrl) dirtyFields.markDirty("baseUrl");
    if (before.upstreamModelId !== after.upstreamModelId) dirtyFields.markDirty("upstreamModelId");
  };
  const validateEndpoint = (values: UpstreamFormValues) => endpointErrors(values, savedEndpoint);
  const changeEndpoint = (next: UpstreamFormValues) => {
    markChangedEndpointFields(endpointDraft, next);
    setEndpointDraft(next);
    if (endpointFieldErrors.size) {
      // Fields showing an error are checked again against the new values.
      const validation = validateEndpoint(next);
      setEndpointFieldErrors(
        toFieldErrors(
          [...endpointFieldErrors.keys()].map((field) => [field, validation.get(field)] as const),
        ),
      );
    }
  };
  const blurEndpointField = (field: "baseUrl" | "upstreamModelId") => {
    if (!dirtyFields.isDirty(field)) return;
    const message = validateEndpoint(endpointDraft).get(field);
    setEndpointFieldErrors((current) => {
      const next = new Map(current);
      if (message) next.set(field, message);
      else next.delete(field);
      return next;
    });
  };
  const saveName = async () => {
    const validationError = validateDeploymentName(nameDraft);
    setNameError(validationError);
    if (validationError) {
      focusFirstInvalidField(
        toFieldErrors([["name", validationError]]),
        new Map([["name", nameRef.current]]),
      );
      return;
    }
    setPending(true);
    setNameSaveError(undefined);
    try {
      const accepted = await onSaveMetadata({
        fields: ["displayName"],
        metadata: { displayName: nameDraft.trim() },
      });
      if (terminalRef.current) return;
      setNameBaseline(accepted.displayName);
      setNameDraft(accepted.displayName);
      setSavedSection("name");
      if (endpointDirty) {
        setEndpointError(undefined);
        return;
      }
      returnToParent();
    } catch (failure) {
      setNameSaveError(
        failure instanceof Error ? failure.message : "Deployment name could not be saved.",
      );
    } finally {
      setPending(false);
    }
  };
  const saveEndpoint = async () => {
    const fieldErrors = validateEndpoint(endpointDraft);
    setEndpointFieldErrors(fieldErrors);
    if (fieldErrors.size) {
      focusFirstInvalidField(
        fieldErrors,
        new Map([
          ["baseUrl", baseUrlRef.current],
          ["upstreamModelId", upstreamModelIdRef.current],
          ["apiKey", apiKeyRef.current],
        ]),
      );
      return;
    }
    setPending(true);
    setEndpointError(undefined);
    try {
      const accepted = onSaveEndpoint
        ? await onSaveEndpoint(endpointDraft)
        : (onSubmit?.(endpointDraft), true);
      if (!accepted) {
        setEndpointError(
          error ?? "Endpoint could not be saved. Check the deployment status and try again.",
        );
        return;
      }
      if (terminalRef.current) return;
      // The key was saved or removed with the endpoint, so the next edit starts without it.
      const saved = { ...endpointDraft, apiKey: "", removeApiKey: false };
      setEndpointBaseline(saved);
      setEndpointDraft(saved);
      setEndpointSaves((count) => count + 1);
      setSavedSection("endpoint");
      if (nameDirty) {
        setEndpointError(undefined);
        return;
      }
      returnToParent();
    } finally {
      setPending(false);
    }
  };

  return (
    <InspectorShell
      suspendDismissal={confirmingAccess}
      body={
        <div className="inspector-sections">
          <DetailList>
            <Detail label="Deployment ID" value={deployment.modelDeploymentId} />
          </DetailList>
          {terminal ? (
            <Notice role="status">
              This deployment is tearing down and can no longer be edited.
            </Notice>
          ) : null}
          <DeploymentNameSection
            draft={nameDraft}
            error={nameError}
            inputRef={nameRef}
            message={
              savedSection === "name" && endpointDirty && !pending
                ? {
                    tag: "Saved",
                    text: "Name saved. Endpoint changes are still unsaved.",
                    tone: "note",
                  }
                : undefined
            }
            onBlur={() => {
              if (dirtyFields.isDirty("name")) setNameError(validateDeploymentName(nameDraft));
            }}
            onChange={(value) => {
              dirtyFields.markDirty("name");
              setNameDraft(value);
              if (nameError) setNameError(validateDeploymentName(value));
            }}
            onSave={() => void saveName()}
            pending={pending}
            saveError={nameSaveError}
            terminal={terminal}
          />
          {friend ? null : (
            <EndpointSection
              apiKeyRef={apiKeyRef}
              baseUrlRef={baseUrlRef}
              disabled={pending || terminal}
              error={pending ? undefined : (error ?? endpointError)}
              fieldErrors={endpointFieldErrors}
              onChange={changeEndpoint}
              onFieldBlur={blurEndpointField}
              onSubmit={() => void saveEndpoint()}
              pending={pending}
              savedNote={savedSection === "endpoint" && nameDirty && !pending}
              saved={{ ...savedEndpoint, readApiKey: onReadApiKey, saves: endpointSaves }}
              upstreamModelIdRef={upstreamModelIdRef}
              values={endpointDraft}
            />
          )}
        </div>
      }
      focusKey={`edit:${deployment.modelDeploymentId}`}
      id="deployment-edit-panel"
      navigationDisabledReason={
        pending ? "Saving changes. Inspector navigation is unavailable." : undefined
      }
      onBack={onBack}
      onOpenChange={onOpenChange}
      open={open}
      openerRef={openerRef}
      title={
        <ResourceTitle
          colorKey={deployment.modelDeploymentId}
          name={modelDeploymentPresentationName(deployment)}
          screen="Edit"
        />
      }
    />
  );
}

/**
 * Validates the endpoint fields in form order against the saved endpoint; an empty result means the
 * endpoint can be saved.
 */
function endpointErrors(values: UpstreamFormValues, saved: SavedEndpoint): FieldErrors {
  return toFieldErrors([
    ["baseUrl", validateUpstreamBaseUrl(values.baseUrl)],
    ["upstreamModelId", validateModelId(values.upstreamModelId.trim())],
    [
      "apiKey",
      needsApiKey(values, saved)
        ? fieldError(
            "Key needed",
            "The saved key is only for the saved address. Enter a key for this one, or remove the saved key.",
          )
        : undefined,
    ],
  ]);
}

/** The endpoint form of an upstream deployment, saved apart from its name. */
function EndpointSection({
  apiKeyRef,
  baseUrlRef,
  disabled,
  error,
  fieldErrors,
  onChange,
  onFieldBlur,
  onSubmit,
  pending,
  saved,
  savedNote,
  upstreamModelIdRef,
  values,
}: {
  apiKeyRef: RefObject<HTMLInputElement | null>;
  baseUrlRef: RefObject<HTMLInputElement | null>;
  disabled: boolean;
  error?: string;
  fieldErrors: FieldErrors;
  onChange: (values: UpstreamFormValues) => void;
  onFieldBlur: (field: "baseUrl" | "upstreamModelId") => void;
  onSubmit: () => void;
  pending: boolean;
  /** Whether to tag the section as saved while the name changes are still unsaved. */
  savedNote: boolean;
  saved: EditedEndpoint;
  upstreamModelIdRef: RefObject<HTMLInputElement | null>;
  values: UpstreamFormValues;
}) {
  return (
    <section aria-labelledby="endpoint-heading">
      <div className="@container/field flex min-w-0 items-center justify-between gap-2">
        <h3 className="text-sm font-semibold" id="endpoint-heading">
          Endpoint
        </h3>
        {savedNote ? (
          <FieldMessageTag
            message={{
              tag: "Saved",
              text: "Endpoint saved. Name changes are still unsaved.",
              tone: "note",
            }}
          />
        ) : null}
      </div>
      <p className="mt-3 text-sm text-muted-foreground">
        {saved.hasApiKey
          ? "If you change the host, port or protocol, enter a new key or remove the saved one."
          : "Leave the API key blank if the endpoint doesn't require one."}
      </p>
      <form
        aria-labelledby="endpoint-heading"
        className="mt-4"
        noValidate
        onSubmit={(event) => {
          event.preventDefault();
          onSubmit();
        }}
      >
        <UpstreamEndpointFields
          disabled={disabled}
          saved={saved}
          apiKeyRef={apiKeyRef}
          baseUrlRef={baseUrlRef}
          fieldErrors={fieldErrors}
          onChange={onChange}
          onFieldBlur={onFieldBlur}
          upstreamModelIdRef={upstreamModelIdRef}
          values={values}
        />
        <ActionButton
          className="mt-4"
          disabled={disabled}
          error={error}
          size="console"
          type="submit"
        >
          {pending ? "Saving endpoint…" : "Save endpoint"}
        </ActionButton>
      </form>
    </section>
  );
}

function endpointValuesEqual(left: UpstreamFormValues, right: UpstreamFormValues): boolean {
  return JSON.stringify(left) === JSON.stringify(right);
}
