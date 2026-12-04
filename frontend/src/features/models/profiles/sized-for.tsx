import { type KeyboardEvent, useEffect, useId, useRef, useState } from "react";

import { CountStepper } from "@/components/ui/count-stepper";
import {
  DropdownMenuGroup,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
} from "@/components/ui/dropdown-menu";
import { Field } from "@/components/ui/field";
import { LinkToggle } from "@/components/ui/link-toggle";
import type { ContextSliderEnds } from "@/features/models/runtime/context-slider-ends";
import { SizeInput } from "@/features/models/runtime/size-input";
import { useDirtyFields } from "@/hooks/use-dirty-fields";
import type { FieldMessage } from "@/lib/field-message";
import { parseSafeInteger } from "@/lib/safe-integer";
import { timing } from "@/lib/timing";

import type { MemoryBasis } from "./profile-compatibility";
import {
  sameSizingScenario,
  scenarioFromInputs,
  type ScenarioInput,
  scenarioInputErrors,
  scenarioInputs,
  type SizingScenario,
  sizingScenarioKey,
} from "./sizing-scenario";

/**
 * The Runs on chip's "Sized for" menu section: defaults, or a custom sizing scenario with the
 * context per request, the optional parallel requests that each profile's own replace when empty,
 * and the optional total context that follows the other two when empty, showing the total the
 * server derives for the profiles, or that it varies among them. The size sliders span the given
 * ends, which cover every profile the scenario sizes. A custom scenario applies once its inputs
 * hold valid values and typing pauses, and at once when an input loses focus; defaults apply at
 * once.
 */
export function CatalogSizedFor({
  derivedTotal,
  derivedTotalVaries,
  ends,
  onChange,
  scenario,
}: {
  /** The total context the server derives for every sized profile; absent when unknown or varied. */
  derivedTotal?: number;
  /** Whether the server derives different total contexts for the profiles. */
  derivedTotalVaries: boolean;
  ends: ContextSliderEnds;
  onChange: (scenario: SizingScenario | undefined) => void;
  scenario: SizingScenario | undefined;
}) {
  const [custom, setCustom] = useState(Boolean(scenario));
  const [inputs, setInputs] = useState(() => scenarioInputs(scenario ?? initialCustomScenario));
  const [errors, setErrors] = useState<Partial<Record<ScenarioInput, FieldMessage>>>({});
  // Whether the operator took the total over; until they type one, it stays empty.
  const [totalOwn, setTotalOwn] = useState(false);
  const totalRef = useRef<HTMLInputElement>(null);
  const [shownScenario, setShownScenario] = useState(scenario);
  const dirtyFields = useDirtyFields<ScenarioInput>(true);
  const id = useId();
  const typed = scenarioFromInputs(inputs);

  // A scenario applied elsewhere, such as from browser history, replaces the choice and inputs.
  if (!sameSizingScenario(shownScenario, scenario)) {
    setShownScenario(scenario);
    setCustom(Boolean(scenario));
    if (scenario && !sameSizingScenario(typed, scenario)) {
      setInputs(scenarioInputs(scenario));
      setErrors({});
      setTotalOwn(false);
    }
  }

  // The typed scenario still to apply, which leaving an input applies at once.
  const pending = custom && typed && !sameSizingScenario(typed, scenario) ? typed : undefined;
  const onChangeRef = useRef(onChange);
  const pendingRef = useRef(pending);
  useEffect(() => {
    onChangeRef.current = onChange;
    pendingRef.current = pending;
  });

  const pendingKey = sizingScenarioKey(pending);
  useEffect(() => {
    if (!pendingKey) return;
    const timer = setTimeout(() => {
      if (!pendingRef.current) return;
      onChangeRef.current(pendingRef.current);
      setInputs(cappedInputs);
    }, timing().scenarioInputMs);
    return () => clearTimeout(timer);
  }, [pendingKey]);

  const choose = (choice: string) => {
    const nextCustom = choice === customChoice;
    setCustom(nextCustom);
    if (!nextCustom) {
      onChange(undefined);
    } else if (typed) {
      onChange(typed);
    }
  };
  // A discrete change, from a stepper button or arrow key, applies at once so closing the menu
  // right after can't drop it; typing waits for a pause or for the input to lose focus.
  const change = (input: ScenarioInput, value: string, settled?: boolean) => {
    dirtyFields.markDirty(input);
    const typedInputs = { ...inputs, [input]: value };
    // A settled change shows the context per request as capped at the total.
    const next = settled ? cappedInputs(typedInputs) : typedInputs;
    setInputs(next);
    const nextTyped = scenarioFromInputs(next);
    if (settled && nextTyped && !sameSizingScenario(nextTyped, scenario)) onChange(nextTyped);
    // A shown error follows the inputs until it clears.
    if (errors.parallel || errors.perRequest || errors.total) setErrors(shownErrors(next, errors));
  };
  // Leaving an input applies its value before the menu can close or the chip go, so no later write
  // lands after the menu unmounts.
  const blur = (input: ScenarioInput) => {
    if (pending) onChange(pending);
    setInputs(cappedInputs);
    if (dirtyFields.isDirty(input))
      setErrors((current) => ({ ...current, [input]: scenarioInputErrors(inputs)[input] }));
  };
  const fieldId = (input: ScenarioInput) => `${id}-${input}`;
  const whole = (input: string) => (/^\d+$/.test(input.trim()) ? Number(input.trim()) : undefined);
  // An empty total follows the other two; the toggle hands the total to the operator, empty for
  // them to type, or clears it to follow again.
  const totalFollows = !totalOwn && inputs.total.trim() === "";
  // Both sliders share one scale, so the total context lines up under the context per request.
  const sliderRange = { maximum: Math.max(ends.perRequest, ends.total), minimum: ends.minimum };
  // The operator's own total caps the context per request; a following total never does, since it
  // is that value times the parallel requests.
  const ownTotal = totalFollows ? undefined : whole(inputs.total);
  const perRequestMaximum =
    ownTotal === undefined
      ? ends.perRequest
      : Math.max(ends.minimum, Math.min(ends.perRequest, ownTotal));
  const equalsTotal =
    ownTotal !== undefined && ownTotal >= ends.minimum && ownTotal <= ends.perRequest
      ? { label: "Max", value: ownTotal }
      : undefined;

  return (
    <DropdownMenuGroup>
      <DropdownMenuLabel>Sized for</DropdownMenuLabel>
      <DropdownMenuRadioGroup
        onValueChange={(choice: string) => choose(choice)}
        value={custom ? customChoice : defaultsChoice}
      >
        <DropdownMenuRadioItem value={defaultsChoice}>Defaults</DropdownMenuRadioItem>
        <DropdownMenuRadioItem value={customChoice}>Custom</DropdownMenuRadioItem>
      </DropdownMenuRadioGroup>
      {custom ? (
        <div className="mx-1.5 grid gap-2 border-l border-border pt-1 pb-2 pl-3">
          <Field
            className={fieldClass}
            controlId={fieldId("perRequest")}
            error={errors.perRequest}
            label="Context per request"
          >
            {(control) => (
              <SizeInput
                describedBy={control["aria-describedby"]}
                id={control.id}
                invalid={control["aria-invalid"] === "true"}
                equals={equalsTotal}
                label="Context per request"
                range={{ maximum: perRequestMaximum, minimum: ends.minimum }}
                onBlur={() => blur("perRequest")}
                onChange={(value) => change("perRequest", value)}
                onKeyDown={keepKeys}
                sliderRange={sliderRange}
                unit="tokens"
                value={inputs.perRequest}
              />
            )}
          </Field>
          <Field
            className={fieldClass}
            controlId={fieldId("parallel")}
            error={errors.parallel}
            label="Parallel requests"
          >
            {(control) => (
              <CountStepper
                aria-describedby={control["aria-describedby"]}
                aria-invalid={control["aria-invalid"]}
                id={control.id}
                label="Parallel requests"
                minimum={1}
                onBlur={() => blur("parallel")}
                onChange={(value, step) => change("parallel", value, step?.settled)}
                onKeyDown={keepKeys}
                placeholder="Auto"
                value={inputs.parallel}
              />
            )}
          </Field>
          <Field
            className={fieldClass}
            controlId={fieldId("total")}
            error={errors.total}
            label="Total context"
            labelAddons={
              <LinkToggle
                following={totalFollows}
                onCustomize={() => {
                  setTotalOwn(true);
                  totalRef.current?.focus();
                }}
                onFollow={() => {
                  setTotalOwn(false);
                  change("total", "", true);
                }}
                source="the other context fields"
              />
            }
          >
            {(control) => (
              <SizeInput
                describedBy={control["aria-describedby"]}
                emptyText={totalFollows && derivedTotalVaries ? "Varies" : undefined}
                emptyValue={totalFollows ? derivedTotal : undefined}
                following={totalFollows}
                id={control.id}
                inputRef={totalRef}
                invalid={control["aria-invalid"] === "true"}
                label="Total context"
                range={{ maximum: ends.total, minimum: ends.minimum }}
                onBlur={() => blur("total")}
                onChange={(value) => change("total", value)}
                onKeyDown={keepKeys}
                sliderRange={sliderRange}
                unit="tokens"
                value={inputs.total}
              />
            )}
          </Field>
        </div>
      ) : null}
    </DropdownMenuGroup>
  );
}

/**
 * The Runs on chip's memory basis menu section: whether profiles are judged against the memory free
 * now beside the running models, or against the machine's total memory.
 */
export function CatalogMemoryBasis({
  basis,
  onChange,
}: {
  basis: MemoryBasis;
  onChange: (basis: MemoryBasis) => void;
}) {
  return (
    <DropdownMenuGroup>
      <DropdownMenuLabel>Memory</DropdownMenuLabel>
      <DropdownMenuRadioGroup
        onValueChange={(choice: string) => onChange(choice === "total" ? "total" : "free")}
        value={basis}
      >
        <DropdownMenuRadioItem value="free">Free now</DropdownMenuRadioItem>
        <DropdownMenuRadioItem value="total">Total</DropdownMenuRadioItem>
      </DropdownMenuRadioGroup>
    </DropdownMenuGroup>
  );
}

// The label row of a field in the menu: small and muted, like the menu's own labels.
const fieldClass = "text-xs font-medium text-muted-foreground";

const defaultsChoice = "defaults";
const customChoice = "custom";

// The scenario Custom starts from when none is set.
const initialCustomScenario: SizingScenario = { contextTokensPerRequest: 32768 };

// The inputs take their own keys, so typing and arrow keys don't move the menu's highlight; Escape
// still closes the menu.
function keepKeys(event: KeyboardEvent) {
  if (event.key !== "Escape") event.stopPropagation();
}

// The inputs with the context per request lowered to the own total when above it; the total, when
// empty or not a whole number, caps nothing.
function cappedInputs(inputs: Record<ScenarioInput, string>): Record<ScenarioInput, string> {
  const perRequest = parseSafeInteger(inputs.perRequest.trim());
  const total = parseSafeInteger(inputs.total.trim());
  if (perRequest === undefined || total === undefined || perRequest <= total) return inputs;
  return { ...inputs, perRequest: String(total) };
}

// The errors of the inputs that show one, re-validated against the inputs.
function shownErrors(
  inputs: Record<ScenarioInput, string>,
  shown: Partial<Record<ScenarioInput, FieldMessage>>,
): Partial<Record<ScenarioInput, FieldMessage>> {
  const errors = scenarioInputErrors(inputs);
  return {
    ...(shown.parallel ? { parallel: errors.parallel } : {}),
    ...(shown.perRequest ? { perRequest: errors.perRequest } : {}),
    ...(shown.total ? { total: errors.total } : {}),
  };
}
