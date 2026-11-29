import type { RefObject } from "react";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { useLocation } from "react-router-dom";

import { ActionButton } from "@/components/ui/action-button";
import { Detail, DetailList } from "@/components/ui/detail-list";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { InspectorShell } from "@/components/ui/inspector-shell";
import { Notice } from "@/components/ui/notice";
import { ResourceTitle } from "@/components/ui/resource-marker";
import type { DeploymentMetadata, DeploymentMetadataUpdate } from "@/domain/deployment-metadata";
import { validateDeploymentName } from "@/domain/deployment-name";
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import type { FieldMessage } from "@/lib/field-message";
import { focusFirstInvalidField, toFieldErrors } from "@/lib/form-validation";
import { usePanelDirtyGuard, usePanelNavigation } from "@/panels/panel-navigation";
import { usePanelPendingNavigation } from "@/panels/panel-navigation-pending";
import { popPanelLocation } from "@/panels/panel-stack";

export interface DeploymentNameSectionProps {
  draft: string;
  /** A validation error of the name, shown as a tag in the label row. */
  error?: FieldMessage;
  inputRef: RefObject<HTMLInputElement | null>;
  /** A note about the name, such as that it was saved; an error takes its place. */
  message?: FieldMessage;
  onBlur: () => void;
  onChange: (value: string) => void;
  onSave: () => void;
  pending: boolean;
  /** Why the last save failed; the Save button shows it until the next save. */
  saveError?: string;
  terminal: boolean;
}

/** Renders the source-neutral Name section used by every deployment editor. */
export function DeploymentNameSection({
  draft,
  error,
  inputRef,
  message,
  onBlur,
  onChange,
  onSave,
  pending,
  saveError,
  terminal,
}: DeploymentNameSectionProps) {
  return (
    <section className="mt-6">
      <Field
        className="text-xs font-medium"
        controlId="deployment-name"
        error={error}
        label="Deployment name"
        message={message}
      >
        {(control) => (
          <Input
            {...control}
            ref={inputRef}
            disabled={pending || terminal}
            onBlur={onBlur}
            onChange={(event) => onChange(event.target.value)}
            value={draft}
          />
        )}
      </Field>
      <ActionButton
        className="mt-4"
        disabled={pending || terminal}
        error={pending ? undefined : saveError}
        onClick={onSave}
        size="console"
        type="button"
      >
        {pending ? "Saving…" : "Save"}
      </ActionButton>
    </section>
  );
}

export interface DeploymentEditorProps {
  /** Identity-marker color key of the deployment shown in the `<name> · Edit` title. */
  colorKey: string;
  deploymentId: string;
  metadata: DeploymentMetadata;
  /** Presentation name of the deployment shown in the `<name> · Edit` title. */
  name: string;
  onClose: () => void;
  onSaveMetadata: (update: DeploymentMetadataUpdate) => Promise<DeploymentMetadata>;
  open: boolean;
  openerRef: RefObject<HTMLElement | null>;
  terminal?: boolean;
}

/** Edits owner-neutral deployment metadata through an owner-specific save adapter. */
export function DeploymentEditor({
  colorKey,
  deploymentId,
  metadata,
  name,
  onClose,
  onSaveMetadata,
  open,
  openerRef,
  terminal = false,
}: DeploymentEditorProps) {
  const location = useLocation();
  const panelNavigation = usePanelNavigation();
  const displayName = metadata.displayName;
  const [baseline, setBaseline] = useState(metadata);
  const [draft, setDraft] = useState(displayName);
  const [error, setError] = useState<FieldMessage>();
  const [saveError, setSaveError] = useState<string>();
  const dirtyFields = useDirtyFields<"name">(open);
  const [pending, setPending] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);
  const terminalRef = useRef(terminal);
  const dirty = draft !== baseline.displayName;

  useLayoutEffect(() => {
    terminalRef.current = terminal;
  }, [terminal]);

  useEffect(() => {
    const timer = window.setTimeout(() => {
      if (draft === baseline.displayName && draft !== displayName) {
        setDraft(displayName);
      }
    });
    return () => window.clearTimeout(timer);
  }, [baseline.displayName, displayName, draft]);

  useEffect(() => {
    const timer = window.setTimeout(() => {
      if (baseline.displayName !== displayName) {
        setBaseline({ displayName });
      }
    });
    return () => window.clearTimeout(timer);
  }, [baseline.displayName, displayName]);

  usePanelDirtyGuard(dirty && !terminal, () => {
    setDraft(baseline.displayName);
    setError(undefined);
    setSaveError(undefined);
  });
  usePanelPendingNavigation(pending, "Saving changes. Inspector navigation is unavailable.");

  const save = async () => {
    const validationError = validateDeploymentName(draft);
    setError(validationError);
    if (validationError) {
      focusFirstInvalidField(
        toFieldErrors([["name", validationError]]),
        new Map([["name", inputRef.current]]),
      );
      return;
    }

    setPending(true);
    setSaveError(undefined);
    try {
      const accepted = await onSaveMetadata({
        fields: ["displayName"],
        metadata: { displayName: draft.trim() },
      });
      if (terminalRef.current) return;
      setBaseline(accepted);
      setDraft(accepted.displayName);
      panelNavigation.navigatePanel(popPanelLocation(location.pathname, location.search), {
        bypassDirtyGuard: true,
        bypassPendingGuard: true,
        replace: true,
      });
    } catch (failure) {
      setSaveError(
        failure instanceof Error ? failure.message : "Deployment name could not be saved.",
      );
    } finally {
      setPending(false);
    }
  };

  return (
    <InspectorShell
      body={
        <div className="inspector-sections">
          <DetailList>
            <Detail label="Deployment ID" value={deploymentId} />
          </DetailList>
          {terminal ? (
            <Notice role="status">
              This deployment is tearing down and can no longer be edited.
            </Notice>
          ) : null}
          <DeploymentNameSection
            draft={draft}
            error={error}
            inputRef={inputRef}
            onBlur={() => {
              if (dirtyFields.isDirty("name")) setError(validateDeploymentName(draft));
            }}
            onChange={(value) => {
              dirtyFields.markDirty("name");
              setDraft(value);
              if (error) setError(validateDeploymentName(value));
            }}
            onSave={() => void save()}
            pending={pending}
            saveError={saveError}
            terminal={terminal}
          />
        </div>
      }
      focusKey={`edit:${deploymentId}`}
      id="deployment-edit-panel"
      navigationDisabledReason={
        pending ? "Saving changes. Inspector navigation is unavailable." : undefined
      }
      onBack={panelNavigation.back}
      onOpenChange={(nextOpen) => {
        if (!nextOpen) onClose();
      }}
      open={open}
      openerRef={openerRef}
      title={<ResourceTitle colorKey={colorKey} name={name} screen="Edit" />}
    />
  );
}
