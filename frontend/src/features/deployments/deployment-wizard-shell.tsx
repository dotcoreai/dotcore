import type { ReactNode, RefObject } from "react";
import { useEffect, useId, useLayoutEffect, useRef, useState } from "react";

import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { cn } from "@/lib/utils";

import { DeploymentDialogFrame } from "./deployment-dialog-frame";

export interface DeploymentWizardShellProps {
  /**
   * Message for the polite live region, such as a change to the step list. The region renders
   * whenever this is defined; pass an empty string to mount it before the first message.
   */
  announcement?: string;
  children: ReactNode;
  currentStep: string;
  /** Controls at the footer's start, such as a Customize button or an Advanced toggle. */
  footerStart?: ReactNode;
  onOpenChange: (open: boolean) => void;
  onPrimary: () => void;
  /** Called by a reachable step header or by Back with the destination step name. */
  onStepChange: (step: string) => void;
  open: boolean;
  openerRef?: RefObject<HTMLElement | null>;
  pending?: boolean;
  /** Content shown on every step, fixed above the footer while the step content scrolls. */
  persistentContent?: ReactNode;
  primaryDisabled?: boolean;
  primaryLabel: string;
  /** A badge beside the resource name, such as a lifecycle state. */
  resourceBadge?: ReactNode;
  resourceColorKey: string;
  resourceName: string;
  /**
   * Shorter names for the step bar, by step name, so the labels fit on one line. Steps without one
   * show their own name; the step's pane and accessible name keep the full name.
   */
  stepLabels?: Readonly<Record<string, string>>;
  steps: readonly string[];
  /**
   * Why the primary action failed, such as a rejected deploy; the dialog decides on which steps.
   * It turns the current step red in the step bar and the primary button red, with the sentence
   * on hover and focus of the button and on tap of the step.
   */
  submitError?: string;
  title: string;
  visitedSteps?: ReadonlySet<string>;
}

/**
 * Provides shared presentation and navigation for deployment wizards: step headers, footer layout,
 * focus on step change, announcements, and the failed state of the primary action. Dialogs own
 * their steps, content, validation, and which step receives submit errors. A single step renders
 * without step headers or Back.
 */
export function DeploymentWizardShell({
  announcement,
  children,
  currentStep,
  footerStart,
  onOpenChange,
  onPrimary,
  onStepChange,
  open,
  openerRef,
  pending = false,
  persistentContent,
  primaryDisabled = false,
  primaryLabel,
  resourceBadge,
  resourceColorKey,
  resourceName,
  stepLabels,
  steps,
  submitError,
  title,
  visitedSteps,
}: DeploymentWizardShellProps) {
  const currentIndex = steps.indexOf(currentStep);
  const previousStep = currentIndex > 0 ? steps[currentIndex - 1] : undefined;
  const bodyRef = useRef<HTMLDivElement>(null);
  const previousStepRef = useRef(currentStep);

  useEffect(() => {
    if (!open) {
      previousStepRef.current = currentStep;
      return;
    }
    if (previousStepRef.current === currentStep) return;
    previousStepRef.current = currentStep;
    const heading = bodyRef.current?.querySelector<HTMLElement>("[data-deployment-step-heading]");
    heading?.focus({ preventScroll: true });
    heading?.scrollIntoView?.({ block: "nearest" });
  }, [currentStep, open]);

  return (
    <DeploymentDialogFrame
      actions={
        <>
          {previousStep ? (
            <Button
              disabled={pending}
              onClick={() => onStepChange(previousStep)}
              size="lg"
              type="button"
              variant="outline"
            >
              Back
            </Button>
          ) : null}
          <ActionButton
            disabled={pending || primaryDisabled}
            error={pending ? undefined : submitError}
            size="lg"
            type="submit"
          >
            {primaryLabel}
          </ActionButton>
        </>
      }
      bodyRef={bodyRef}
      footerStart={footerStart}
      onOpenChange={onOpenChange}
      onSubmit={onPrimary}
      open={open}
      openerRef={openerRef}
      pending={pending}
      persistentContent={persistentContent}
      progress={
        steps.length > 1 ? (
          <DeploymentProgress
            currentIndex={currentIndex}
            disabled={pending}
            error={pending ? undefined : submitError}
            onStepChange={onStepChange}
            stepLabels={stepLabels}
            steps={steps}
            visitedSteps={visitedSteps}
          />
        ) : undefined
      }
      resourceBadge={resourceBadge}
      resourceColorKey={resourceColorKey}
      resourceName={resourceName}
      submitDisabled={primaryDisabled}
      title={title}
    >
      {announcement !== undefined ? (
        <p aria-live="polite" className="sr-only" role="status">
          {announcement}
        </p>
      ) : null}
      {children}
    </DeploymentDialogFrame>
  );
}

/**
 * The step bar: every step shows its number and short name on one line. When the names don't fit
 * the bar's width, only the current step keeps its name and the others show their number.
 */
function DeploymentProgress({
  currentIndex,
  disabled,
  error,
  onStepChange,
  stepLabels,
  steps,
  visitedSteps,
}: {
  currentIndex: number;
  disabled: boolean;
  /** Why the current step's action failed; the step turns red and opens it on tap. */
  error?: string;
  onStepChange: (step: string) => void;
  stepLabels?: Readonly<Record<string, string>>;
  steps: readonly string[];
  visitedSteps?: ReadonlySet<string>;
}) {
  const listRef = useRef<HTMLOListElement>(null);
  const compact = useLabelsOverflow(listRef, steps.length);
  const stepErrorId = useId();

  return (
    <ol
      aria-label="Deployment progress"
      className="relative mt-1 block gap-2 sm:mt-2 sm:grid"
      ref={listRef}
      style={{
        gridTemplateColumns: compact
          ? steps.map((_, index) => (index === currentIndex ? "minmax(0, 1fr)" : "auto")).join(" ")
          : `repeat(${steps.length}, minmax(0, 1fr))`,
      }}
    >
      {steps.map((step, index) => {
        const current = index === currentIndex;
        // Earlier steps are always reachable, as going back skips nothing; later ones only once visited.
        const reachable = current || index < currentIndex || Boolean(visitedSteps?.has(step));
        const label = `${index + 1}. ${stepLabels?.[step] ?? step}`;
        const failed = current && error !== undefined;
        const stepButton = (
          <button
            aria-current={current ? "step" : undefined}
            aria-describedby={failed ? stepErrorId : undefined}
            className={cn(
              "relative block w-full touch-target border-t-2 pt-2 text-left text-xs whitespace-nowrap text-muted-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:cursor-default disabled:opacity-60",
              index <= currentIndex && "border-primary text-foreground",
              reachable && !current && "cursor-pointer hover:text-primary",
              current && "cursor-default",
              failed && "border-destructive text-destructive",
            )}
            data-error={failed ? "" : undefined}
            disabled={disabled || !reachable}
            onClick={() => {
              if (!current) onStepChange(step);
            }}
            title={failed ? undefined : step}
            type="button"
          >
            {/* The full name is the button's accessible name, whichever label is drawn. */}
            <span className="sr-only">
              {index + 1}. {step}
            </span>
            <span aria-hidden="true" className="hidden sm:inline" data-step-label="">
              {compact && !current ? index + 1 : label}
            </span>
            {current ? (
              <span aria-hidden="true" className="sm:hidden">
                Step {index + 1} of {steps.length} — {step}
              </span>
            ) : null}
          </button>
        );
        return (
          <li className={cn("hidden sm:block", current && "block")} key={step}>
            {failed ? (
              // The failed step opens its sentence on hover, focus and tap, so touch can read it.
              <>
                <Popover>
                  <PopoverTrigger openOnHover render={stepButton} />
                  <PopoverContent align="start" className="w-auto max-w-xs text-xs" side="bottom">
                    {error}
                  </PopoverContent>
                </Popover>
                <span hidden id={stepErrorId}>
                  {error}
                </span>
              </>
            ) : (
              stepButton
            )}
            {/* Measures the full label whatever is shown, to tell when the names don't fit. */}
            <span
              aria-hidden="true"
              className="invisible absolute hidden text-xs whitespace-nowrap sm:inline"
              data-step-measure=""
            >
              {label}
            </span>
          </li>
        );
      })}
    </ol>
  );
}

/**
 * Whether the widest full step label is wider than its column of the list, re-measured when the
 * list resizes. Unmeasurable layouts, where every width is zero, count as fitting.
 */
function useLabelsOverflow(listRef: RefObject<HTMLOListElement | null>, stepCount: number) {
  const [overflow, setOverflow] = useState(false);

  useLayoutEffect(() => {
    const list = listRef.current;
    if (!list) return;
    const measure = () => {
      const widest = Math.max(
        0,
        ...Array.from(
          list.querySelectorAll<HTMLElement>("[data-step-measure]"),
          (label) => label.offsetWidth,
        ),
      );
      const gap = Number.parseFloat(getComputedStyle(list).columnGap) || 0;
      const column = (list.clientWidth - gap * (stepCount - 1)) / stepCount;
      setOverflow(widest > column);
    };
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(list);
    return () => observer.disconnect();
  }, [listRef, stepCount]);

  return overflow;
}
