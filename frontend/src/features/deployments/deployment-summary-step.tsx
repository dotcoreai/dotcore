import type { ReactNode, RefObject } from "react";

import { DetailList } from "@/components/ui/detail-list";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { LinkToggle } from "@/components/ui/link-toggle";
import type { FieldMessage } from "@/lib/field-message";
import { cn } from "@/lib/utils";

import { DeploymentFormSection, DeploymentStepHeading } from "./deployment-form-layout";

interface DeploymentSummaryStepProps {
  /** The summary's detail rows, describing what will be deployed. */
  children: ReactNode;
  disabled: boolean;
  name: string;
  nameError?: FieldMessage;
  /** The name input's element ID, which also prefixes its error's ID. */
  nameInputId: string;
  nameRef: RefObject<HTMLInputElement | null>;
  onNameBlur: () => void;
  onNameChange: (name: string) => void;
  /** Fields that follow the name, such as the route name. */
  nameFields?: ReactNode;
  /** Makes the name a linked field, following another value until the operator sets it. */
  nameLink?: DeploymentNameLink;
  /** The step's name for assistive technology; Deploy by default. */
  stepName?: string;
}

/** What a linked deployment name follows, and how it switches between following and custom. */
export interface DeploymentNameLink {
  following: boolean;
  /** What the name follows, such as "the model ID". */
  source: string;
  onCustomize: () => void;
  onFollow: () => void;
}

/**
 * The final Deploy step shared by the deployment dialogs: the deployment name, the fields that
 * follow it, and a summary of what will be deployed.
 */
export function DeploymentSummaryStep({
  children,
  disabled,
  name,
  nameError,
  nameInputId,
  nameRef,
  onNameBlur,
  onNameChange,
  nameFields,
  nameLink,
  stepName = "Deploy",
}: DeploymentSummaryStepProps) {
  return (
    <div className="grid gap-4">
      <DeploymentStepHeading>{stepName}</DeploymentStepHeading>
      <Field
        className="text-sm"
        controlId={nameInputId}
        error={nameError}
        label="Deployment name"
        labelAddons={
          nameLink ? (
            <LinkToggle
              disabled={disabled}
              following={nameLink.following}
              onCustomize={nameLink.onCustomize}
              onFollow={nameLink.onFollow}
              source={nameLink.source}
            />
          ) : undefined
        }
      >
        {(control) => (
          <Input
            {...control}
            className={cn(nameLink?.following && "text-muted-foreground")}
            disabled={disabled}
            onBlur={onNameBlur}
            onChange={(event) => onNameChange(event.target.value)}
            ref={nameRef}
            value={name}
          />
        )}
      </Field>
      {nameFields}
      <DeploymentFormSection title="Summary">
        <div className="rounded-lg border border-border bg-muted/30 px-3 pb-3">
          <DetailList>{children}</DetailList>
        </div>
      </DeploymentFormSection>
    </div>
  );
}
