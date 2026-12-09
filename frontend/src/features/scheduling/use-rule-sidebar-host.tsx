import { Code, ConnectError } from "@connectrpc/connect";
import { type ReactNode, type RefObject, useCallback, useEffect, useRef, useState } from "react";
import { useLocation } from "react-router-dom";

import { useClients } from "@/api/clients";
import { InspectorShell } from "@/components/ui/inspector-shell";
import { ResourceMarker, ResourceTitle } from "@/components/ui/resource-marker";
import {
  deploymentSiteNodeId,
  modelDeploymentPresentationName,
  projectModelDeploymentStatus,
} from "@/domain/model-projection";
import { placementMachine, placementMachineName } from "@/domain/placement";
import { ruleWakesOnRequest, sleepingMemberIds } from "@/domain/scheduling-rules";
import { deploymentOptions } from "@/features/inference-routes/deployment-options";
import type { ModelDeployment } from "@/gen/dotcore/model/v1/deployment_pb";
import type { SchedulingRuleView } from "@/gen/dotcore/scheduling/v1/rules_pb";
import type { Machine } from "@/gen/dotcore/site/v1/service_pb";
import {
  type StreamedListKeys,
  useAcceptedMutations,
  useHeld,
} from "@/hooks/use-accepted-mutations";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import type { FieldErrors } from "@/lib/form-validation";
import { describeMutationError } from "@/lib/mutation-errors";
import { usePanelDirtyGuard, usePanelNavigation } from "@/panels/panel-navigation";
import { usePanelPendingNavigation } from "@/panels/panel-navigation-pending";
import {
  activePanel,
  appendPanelHref,
  appendPanelLocation,
  canonicalizePanelLocation,
  type PanelEntry,
  selectPanelLocation,
} from "@/panels/panel-stack";
import { panelTitle } from "@/panels/panel-titles";
import { usePublishPanelTitles } from "@/panels/panel-titles-context";
import {
  useWatchedMachines,
  useWatchedModelDeployments,
  useWatchedRoutes,
  useWatchedSchedulingRules,
} from "@/resource-watch/resource-watch";

import {
  membersLeftAsleep,
  newRuleEditor,
  ruleDeclaration,
  ruleEditorFromView,
  type RuleEditorState,
  type RuleKind,
} from "./rule-draft";
import { RuleEditor, RuleKindStep } from "./rule-editor";
import { RuleDetails, RuleInspectorActions, type RuleMemberMention } from "./rule-inspector";
import { SleepingModelsDialog } from "./sleeping-models-dialog";

/** The rule sidebar of the Scheduling page, and what it offers the page around it. */
export interface RuleSidebarHostState {
  /** The name of a model deployment the console knows, by ID. */
  deploymentName: (id: string) => string | undefined;
  /** Why the rules could not be loaded. */
  loadError?: string;
  /** Whether the rules are still loading once delayed loading shows. */
  loadingVisible: boolean;
  /** Opens the create screen; focus returns to the host's return focus target. */
  openCreate: () => void;
  /** Absent until the first payload. */
  rules?: SchedulingRuleView[];
  /** Opens the rule's sidebar; focus returns to `opener` when it closes. */
  select: (view: SchedulingRuleView, opener: HTMLElement) => void;
  selectedRuleId?: string;
  /** The sidebar and its confirmations, rendered by the page. */
  sidebar: ReactNode;
}

/**
 * The rule sidebar of the Scheduling page: a rule's details and editor, and the save and delete
 * confirmations, opened from the panel stack at `scheduling/rule:<id>` so other screens can link to
 * a rule. It owns the rule mutations, the editor's dirty guard, and the streamed rules, held while
 * the editor is open or a mutation is pending. A save that finds the rule changed elsewhere reloads
 * the form with the current rule and says so. Deleting a rule, or saving one that removes sleeping
 * models or stops waking them, first lists those models, since they stay paused.
 */
export function useRuleSidebarHost({
  openerRef,
  returnFocusRef,
}: {
  /** The element focus returns to when the sidebar closes; set it before opening the sidebar. */
  openerRef: RefObject<HTMLElement | null>;
  /** Where focus returns after a create or delete, whose opener is gone. */
  returnFocusRef: RefObject<HTMLElement | null>;
}): RuleSidebarHostState {
  const { schedulingClient: client } = useClients();
  const location = useLocation();
  const panelNavigation = usePanelNavigation();
  const [editor, setEditor] = useState<RuleEditorState>();
  const [editorFor, setEditorFor] = useState<string>();
  const [editorDirty, setEditorDirty] = useState(false);
  const [mutationPending, setMutationPending] = useState(false);
  const [mutationError, setMutationError] = useState<string>();
  const [fieldErrors, setFieldErrors] = useState<FieldErrors>(new Map());
  const [returnToDetail, setReturnToDetail] = useState(false);
  const [saveRequest, setSaveRequest] = useState<{ asleep: string[] }>();
  const [deleteRequest, setDeleteRequest] = useState<{
    asleep: string[];
    generation: bigint;
    id: string;
    name: string;
  }>();
  const [deleteError, setDeleteError] = useState<string>();
  const cancelDialogRef = useRef<HTMLButtonElement>(null);
  const deleteButtonRef = useRef<HTMLElement>(null);
  const deletedRuleIdRef = useRef<string | undefined>(undefined);
  const entry = activePanel(
    canonicalizePanelLocation({ pathname: location.pathname, search: location.search }).search,
  );
  const ruleId = entry?.page === "scheduling" ? entry.resourceId : undefined;
  const isCreate = entry?.page === "scheduling" && entry.screen === "create";
  const isEdit = entry?.page === "scheduling" && entry.screen === "edit";
  const isRule = entry?.page === "scheduling" && entry.screen === "rule";
  // The streamed lists hold while the editor is open or a mutation is pending, so an update cannot
  // replace the rule being edited or race a mutation response.
  const hold = mutationPending || isCreate || isEdit;
  const watchedRules = useWatchedSchedulingRules();
  const rules = useAcceptedMutations(watchedRules?.value?.rules, hold, ruleKeys);
  const deployments = useHeld(useWatchedModelDeployments()?.value?.deployments, hold);
  const routes = useWatchedRoutes()?.value?.routes;
  const machines = useWatchedMachines()?.value?.machines;
  const selectedRule = rules.items?.find((view) => view.rule?.schedulingRuleId === ruleId);
  const loadingVisible = useDelayedLoading(rules.items === undefined);

  // The form starts once per opened screen, from the rule as it was then; a stream update or an
  // accepted save never resets a draft in progress.
  const editorKey = isCreate ? "create" : isEdit && selectedRule ? `edit:${ruleId}` : undefined;
  if (editorFor !== editorKey) {
    setEditorFor(editorKey);
    setEditor(
      editorKey === "create"
        ? newRuleEditor()
        : editorKey && selectedRule
          ? ruleEditorFromView(selectedRule)
          : undefined,
    );
    setFieldErrors(new Map());
    setEditorDirty(false);
    // A failed save belongs to the abandoned draft, so it must not follow into the details.
    setMutationError(undefined);
  }

  usePanelDirtyGuard(editorDirty, () => setEditorDirty(false));
  usePanelPendingNavigation(mutationPending, savingReason);

  const closeInspector = useCallback(
    (bypassPendingGuard = false) => panelNavigation.close({ bypassPendingGuard }),
    [panelNavigation],
  );

  const popInspector = useCallback(() => panelNavigation.back(), [panelNavigation]);

  const select = (view: SchedulingRuleView, opener: HTMLElement) => {
    const id = view.rule?.schedulingRuleId;
    if (!id) return;
    openerRef.current = opener;
    setMutationError(undefined);
    panelNavigation.navigatePanel(selectPanelLocation(location, ruleEntry(id)));
  };

  const openCreate = () => {
    openerRef.current = returnFocusRef.current;
    setMutationError(undefined);
    panelNavigation.navigatePanel(selectPanelLocation(location, createEntry));
  };

  const requestSave = () => {
    if (!editor || mutationPending) return;
    const asleep = membersLeftAsleep(editor);
    if (asleep.length) setSaveRequest({ asleep });
    else void save(editor);
  };

  const save = async (draft: RuleEditorState) => {
    const declaration = ruleDeclaration(draft, deploymentName, takenNames);
    const rule = draft.view?.rule;
    setMutationError(undefined);
    setMutationPending(true);
    try {
      if (rule) {
        const response = await client.rule.replaceSchedulingRule({
          ...declaration,
          expectedGeneration: rule.generation,
          schedulingRuleId: rule.schedulingRuleId,
        });
        if (!response.rule?.rule) throw new Error("Rule update response is missing the rule.");
        rules.accept(response.rule);
        setEditorDirty(false);
        setReturnToDetail(true);
      } else {
        const response = await client.rule.createSchedulingRule(declaration);
        if (!response.rule?.rule) throw new Error("Rule creation response is missing the rule.");
        rules.accept(response.rule);
        setEditorDirty(false);
        openerRef.current = returnFocusRef.current;
        // Replace the create entry so browser Back does not return to a spent create screen.
        panelNavigation.navigatePanel(
          selectPanelLocation(location, ruleEntry(response.rule.rule.schedulingRuleId)),
          { bypassDirtyGuard: true, bypassPendingGuard: true, replace: true },
        );
      }
      setSaveRequest(undefined);
    } catch (error: unknown) {
      setSaveRequest(undefined);
      const current =
        rule && (await changedElsewhere(error, rule.schedulingRuleId, rule.generation));
      if (current) {
        rules.accept(current);
        setEditor(ruleEditorFromView(current));
        setFieldErrors(new Map());
        setEditorDirty(false);
        setMutationError(changedElsewhereMessage);
      } else {
        setMutationError(describeError(rule ? "Rule update" : "Rule creation", error));
      }
    } finally {
      setMutationPending(false);
    }
  };

  // A failed precondition may be a stale generation; reading the rule tells, and gives the current
  // rule to reload the form with. Undefined when the rule did not change.
  const changedElsewhere = async (error: unknown, id: string, generation: bigint) => {
    if (ConnectError.from(error).code !== Code.FailedPrecondition) return undefined;
    try {
      const { rule } = await client.rule.getSchedulingRule({ schedulingRuleId: id });
      return rule?.rule && rule.rule.generation !== generation ? rule : undefined;
    } catch {
      return undefined;
    }
  };

  const requestDelete = () => {
    const rule = selectedRule?.rule;
    if (!rule || mutationPending) return;
    setDeleteError(undefined);
    setDeleteRequest({
      asleep: ruleWakesOnRequest(rule) ? sleepingMemberIds(selectedRule) : [],
      generation: rule.generation,
      id: rule.schedulingRuleId,
      name: rule.displayName,
    });
  };

  const remove = async () => {
    if (!deleteRequest || mutationPending) return;
    setDeleteError(undefined);
    setMutationPending(true);
    try {
      await client.rule.deleteSchedulingRule({
        expectedGeneration: deleteRequest.generation,
        schedulingRuleId: deleteRequest.id,
      });
      openerRef.current = returnFocusRef.current;
      deletedRuleIdRef.current = deleteRequest.id;
      rules.remove(deleteRequest.id);
      setDeleteRequest(undefined);
      closeInspector(true);
    } catch (error: unknown) {
      setDeleteError(describeError("Rule deletion", error));
    } finally {
      setMutationPending(false);
    }
  };

  // A deleted rule is closed by the delete itself; closing again would traverse history twice.
  useEffect(() => {
    if (rules.items && ruleId && !selectedRule && ruleId !== deletedRuleIdRef.current) {
      closeInspector();
    }
  }, [closeInspector, ruleId, rules.items, selectedRule]);

  // A saved edit returns to the rule's details once the dirty and pending guards have released,
  // so the return is neither blocked nor asks to discard the saved draft.
  useEffect(() => {
    if (!returnToDetail || mutationPending || editorDirty) return;
    queueMicrotask(() => setReturnToDetail(false));
    popInspector();
  }, [editorDirty, mutationPending, popInspector, returnToDetail]);

  const localDeployments = (deployments ?? []).filter(
    (deployment) => deployment.snapshot?.source.case === "local",
  );
  const deploymentMentions = new Map<string, RuleMemberMention>(
    localDeployments.map((deployment) => [
      deployment.modelDeploymentId,
      {
        colorKey: deployment.modelDeploymentId,
        href: appendPanelHref(location, {
          page: "models",
          resourceId: deployment.modelDeploymentId,
          screen: "deployment",
        }),
        machineName: deploymentMachineName(deployment, machines),
        name: modelDeploymentPresentationName(deployment),
        status: projectModelDeploymentStatus(deployment),
      },
    ]),
  );
  const deploymentName = (id: string) => deploymentMentions.get(id)?.name;
  const routedDeploymentIds = routes
    ? new Set(
        routes.flatMap(
          (view) => view.route?.fallbackGroups.flatMap((group) => group.modelDeploymentIds) ?? [],
        ),
      )
    : undefined;
  const editedRuleId = editor?.view?.rule?.schedulingRuleId;
  const takenNames = new Set(
    (rules.items ?? [])
      .filter((view) => view.rule?.schedulingRuleId !== editedRuleId)
      .map((view) => view.rule?.displayName ?? ""),
  );
  const editorOptions = ruleDeploymentOptions(
    localDeployments,
    editor?.deploymentIds ?? [],
    rules.items ?? [],
    editor?.kind,
    editedRuleId,
    machines,
  );
  usePublishPanelTitles([
    ...(rules.items ?? []).flatMap((view) =>
      view.rule
        ? [panelTitle("scheduling", "rule", view.rule.schedulingRuleId, view.rule.displayName)]
        : [],
    ),
    ...localDeployments.map((deployment) =>
      panelTitle(
        "models",
        "deployment",
        deployment.modelDeploymentId,
        modelDeploymentPresentationName(deployment),
      ),
    ),
  ]);

  const title = isCreate ? (
    newRuleTitle(editor?.kind)
  ) : selectedRule?.rule ? (
    <ResourceTitle
      colorKey={selectedRule.rule.schedulingRuleId}
      name={selectedRule.rule.displayName}
      screen={isEdit ? "Edit" : undefined}
    />
  ) : isEdit ? (
    "Edit rule"
  ) : (
    "Rule details"
  );

  const sidebar = (
    <>
      <InspectorShell
        body={
          editor && !editor.kind ? (
            <RuleKindStep onPick={(kind) => setEditor({ ...editor, kind })} />
          ) : editor ? (
            <RuleEditor
              deployments={editorOptions}
              editor={editor}
              errors={fieldErrors}
              loading={deployments === undefined}
              modelName={deploymentName}
              onChange={(next) => {
                setEditorDirty(true);
                setEditor(next);
              }}
              onChangeKind={
                isCreate
                  ? () => {
                      setFieldErrors(new Map());
                      setEditor({ ...editor, kind: undefined });
                    }
                  : undefined
              }
              onErrors={setFieldErrors}
              onSave={requestSave}
              pending={mutationPending}
              serverError={mutationError}
              takenNames={takenNames}
            />
          ) : isRule && selectedRule ? (
            <RuleDetails
              deploymentMentions={deploymentMentions}
              routedDeploymentIds={routedDeploymentIds}
              view={selectedRule}
            />
          ) : null
        }
        footer={
          isRule && selectedRule ? (
            <RuleInspectorActions
              deleteFocusRef={deleteButtonRef}
              onDelete={requestDelete}
              onEdit={() =>
                panelNavigation.navigatePanel(
                  appendPanelLocation(location, editEntry(selectedRule.rule!.schedulingRuleId)),
                )
              }
              pending={mutationPending}
            />
          ) : undefined
        }
        // The kind step and the form of a new rule are one screen, so the kind joins the key to
        // move focus to the heading when the step changes.
        focusKey={
          entry ? `${entry.screen}:${entry.resourceId ?? ""}:${editor?.kind ?? ""}` : undefined
        }
        id={rulePanelId}
        navigationDisabledReason={mutationPending ? savingReason : undefined}
        onBack={popInspector}
        onOpenChange={(next) => {
          if (!next) closeInspector();
        }}
        open={entry?.page === "scheduling"}
        openerRef={openerRef}
        suspendDismissal={Boolean(deleteRequest || saveRequest)}
        title={title}
      />
      <SleepingModelsDialog
        actionLabel={mutationPending ? "Saving…" : "Save"}
        asleep={saveRequest?.asleep ?? []}
        cancelRef={cancelDialogRef}
        deploymentName={deploymentName}
        descriptionId="save-rule-description"
        onConfirm={() => editor && void save(editor)}
        onOpenChange={(next) => {
          if (!mutationPending && !next) setSaveRequest(undefined);
        }}
        open={Boolean(saveRequest)}
        pending={mutationPending}
        title="Save rule?"
      >
        Saving leaves these models paused: they no longer wake on request.
      </SleepingModelsDialog>
      <SleepingModelsDialog
        actionLabel={mutationPending ? "Deleting…" : "Delete"}
        asleep={deleteRequest?.asleep ?? []}
        cancelRef={cancelDialogRef}
        deploymentName={deploymentName}
        descriptionId="delete-rule-description"
        destructive
        error={mutationPending ? undefined : deleteError}
        finalFocus={deleteButtonRef}
        onConfirm={() => void remove()}
        onOpenChange={(next) => {
          if (!mutationPending && !next) setDeleteRequest(undefined);
        }}
        open={Boolean(deleteRequest)}
        pending={mutationPending}
        title="Delete rule?"
      >
        Delete rule {deleteRequest ? <ResourceMarker colorKey={deleteRequest.id} /> : null}
        {deleteRequest?.name}? This cannot be undone.
        {deleteRequest?.asleep.length
          ? " These models stay paused and no longer wake on request:"
          : null}
      </SleepingModelsDialog>
    </>
  );

  return {
    deploymentName,
    loadError:
      watchedRules?.failed && !watchedRules.value
        ? "Loading scheduling rules failed: the resource watch is unavailable."
        : undefined,
    loadingVisible,
    openCreate,
    rules: rules.items,
    select,
    selectedRuleId: ruleId,
    sidebar,
  };
}

/** The id of the rule sidebar, which rows and openers name in `aria-controls`. */
export const rulePanelId = "scheduling-rule-panel";

const createEntry: PanelEntry = { page: "scheduling", screen: "create" };
const savingReason = "Saving changes. Inspector navigation is unavailable.";
const changedElsewhereMessage =
  "This rule changed since you opened it. The form now shows the current rule: make your changes again and save.";

const ruleKeys: StreamedListKeys<SchedulingRuleView> = {
  generation: (view) => view.rule?.generation ?? 0n,
  id: (view) => view.rule?.schedulingRuleId,
};

function ruleEntry(resourceId: string): PanelEntry {
  return { page: "scheduling", resourceId, screen: "rule" };
}

function editEntry(resourceId: string): PanelEntry {
  return { page: "scheduling", resourceId, screen: "edit" };
}

function newRuleTitle(kind: RuleKind | undefined): string {
  switch (kind) {
    case "idle":
      return "New idle rule";
    case "swapGroup":
      return "New swap group";
    default:
      return "New rule";
  }
}

/**
 * The local model deployments the rule's model picker offers. A deployment another rule of the
 * same kind already targets can't be picked, since a deployment has at most one rule of each kind.
 * A swap group's options name each deployment's machine, since members on one machine are the ones
 * that pause each other.
 */
function ruleDeploymentOptions(
  deployments: readonly ModelDeployment[],
  selectedIds: readonly string[],
  rules: readonly SchedulingRuleView[],
  kind: RuleKind | undefined,
  editedRuleId: string | undefined,
  machines: readonly Machine[] | undefined,
) {
  const sameKind = rules.filter(
    (view) => view.rule?.kind.case === kind && view.rule?.schedulingRuleId !== editedRuleId,
  );
  const machineNames = new Map(
    deployments.map((deployment) => [
      deployment.modelDeploymentId,
      deploymentMachineName(deployment, machines),
    ]),
  );

  return deploymentOptions(deployments, selectedIds).map((option) => {
    const machineName = kind === "swapGroup" ? machineNames.get(option.id) : undefined;
    const described = machineName
      ? { ...option, detail: [option.detail, machineName].filter(Boolean).join(" · ") }
      : option;
    const owner = sameKind.find((view) => view.rule?.modelDeploymentIds.includes(option.id));
    return owner && !selectedIds.includes(option.id)
      ? {
          ...described,
          disabled: true,
          reason: {
            tag: "In another rule",
            text: `${owner.rule!.displayName} already schedules this model.`,
          },
        }
      : described;
  });
}

/** The name of the machine a deployment runs on, or undefined while it has none. */
function deploymentMachineName(
  deployment: ModelDeployment,
  machines: readonly Machine[] | undefined,
): string | undefined {
  const siteNodeId = deploymentSiteNodeId(deployment);
  return siteNodeId
    ? placementMachineName(siteNodeId, placementMachine(machines, siteNodeId))
    : undefined;
}

function describeError(action: string, error: unknown): string {
  return describeMutationError(action, error, () => "Check the rules list before retrying.");
}
