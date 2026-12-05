import { useState } from "react";

import { Card } from "@/components/ui/card";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { PageSectionHeading } from "@/components/ui/page-header";
import { Switch } from "@/components/ui/switch";
import { PreferenceRow } from "@/features/preferences/preferences-page";
import { useDeveloperSettings } from "@/hooks/use-developer-settings";
import { getBrowserStorage } from "@/lib/browser-storage";
import { MAX_LATENCY_MS, writeDeveloperSettings } from "@/lib/console-preferences";
import { fieldError, type FieldMessage } from "@/lib/field-message";

type LatencyKey = "max" | "min";

/** Latency range applied when simulation is switched on with no range configured yet. */
const SUGGESTED_RANGE = { latencyMinMs: 500, latencyMaxMs: 2_000 };

/** Developer tools for this browser: synthetic API latency and the maintainer view. */
export function DeveloperSection() {
  const settings = useDeveloperSettings();
  // A field shows its typed draft only while that draft is not a stored value, so edits made in
  // another tab show through without an effect.
  const [draft, setDraft] = useState<{ min?: string; max?: string }>({});
  // The delays whose error the operator has been shown: after a blur or Enter on an edit. A shown
  // error follows the typing until it clears; an untouched or half-typed delay shows none.
  const [revealed, setRevealed] = useState<ReadonlySet<LatencyKey>>(new Set());
  const minText = draft.min ?? String(settings.latencyMinMs);
  const maxText = draft.max ?? String(settings.latencyMaxMs);
  const errors = rangeErrors(minText, maxText);
  const error = errors.min ?? errors.max;

  function edit(key: LatencyKey, text: string) {
    const next = { ...draft, [key]: text };
    const nextErrors = rangeErrors(next.min ?? minText, next.max ?? maxText);

    setDraft(next);
    setRevealed((current) => new Set([...current].filter((shown) => nextErrors[shown])));
  }

  // Edits are stored on blur or Enter, so the setting never passes through half-typed values.
  function commit() {
    if (draft.min === undefined && draft.max === undefined) {
      return;
    }

    if (error) {
      setRevealed(new Set((["min", "max"] as const).filter((key) => errors[key])));
      return;
    }

    setRevealed(new Set());
    setDraft({});
    writeDeveloperSettings(getBrowserStorage(), {
      latencyEnabled: settings.latencyEnabled,
      latencyMinMs: parseMs(minText)!,
      latencyMaxMs: parseMs(maxText)!,
      maintainerViewEnabled: settings.maintainerViewEnabled,
    });
  }

  function setEnabled(latencyEnabled: boolean) {
    const unconfigured = settings.latencyMaxMs === 0;

    writeDeveloperSettings(getBrowserStorage(), {
      ...settings,
      ...(latencyEnabled && unconfigured ? SUGGESTED_RANGE : {}),
      latencyEnabled,
    });
  }

  function setMaintainerView(maintainerViewEnabled: boolean) {
    writeDeveloperSettings(getBrowserStorage(), { ...settings, maintainerViewEnabled });
  }

  return (
    <section aria-labelledby="preferences-developer-heading" className="flex flex-col gap-3">
      <PageSectionHeading id="preferences-developer-heading">Developer</PageSectionHeading>
      <Card>
        <PreferenceRow
          description="Delay every API call by a random time within the range below. Delays count toward request timeouts."
          label="Simulate API latency"
        >
          {(labelledBy) => (
            <Switch
              aria-labelledby={labelledBy}
              checked={settings.latencyEnabled}
              onCheckedChange={setEnabled}
            />
          )}
        </PreferenceRow>
        <div className="flex flex-wrap gap-4">
          <LatencyField
            error={revealed.has("min") ? errors.min : undefined}
            id="preferences-latency-min"
            label="Minimum delay (ms)"
            onChange={(text) => edit("min", text)}
            onCommit={commit}
            value={minText}
          />
          <LatencyField
            error={revealed.has("max") ? errors.max : undefined}
            id="preferences-latency-max"
            label="Maximum delay (ms)"
            onChange={(text) => edit("max", text)}
            onCommit={commit}
            value={maxText}
          />
        </div>
        <PreferenceRow
          description="Show the Maintainer page under Models, with the engine release standing."
          label="Show maintainer view"
        >
          {(labelledBy) => (
            <Switch
              aria-labelledby={labelledBy}
              checked={settings.maintainerViewEnabled}
              onCheckedChange={setMaintainerView}
            />
          )}
        </PreferenceRow>
      </Card>
    </section>
  );
}

function LatencyField({
  error,
  id,
  label,
  onChange,
  onCommit,
  value,
}: {
  error?: FieldMessage;
  id: string;
  label: string;
  onChange: (text: string) => void;
  onCommit: () => void;
  value: string;
}) {
  return (
    <Field className="w-44 gap-1.5 text-sm font-medium" controlId={id} error={error} label={label}>
      {(control) => (
        <Input
          {...control}
          inputMode="numeric"
          min={0}
          onBlur={onCommit}
          onChange={(event) => onChange(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Enter") onCommit();
          }}
          step={1}
          type="number"
          value={value}
        />
      )}
    </Field>
  );
}

/** Why the range is invalid, on the delay that fixes it. */
function rangeErrors(minText: string, maxText: string): { max?: FieldMessage; min?: FieldMessage } {
  const min = parseMs(minText);
  const max = parseMs(maxText);
  const notWhole = fieldError("Not whole", "Enter whole milliseconds, 0 or more.");

  if (min === undefined) return { min: notWhole };
  if (max === undefined) return { max: notWhole };

  if (max > MAX_LATENCY_MS) {
    return {
      max: fieldError(
        "Too long",
        `Maximum delay must be at most ${MAX_LATENCY_MS.toLocaleString("en-US")} ms.`,
      ),
    };
  }

  if (min > max) {
    return { min: fieldError("Above maximum", "Minimum delay must not exceed the maximum.") };
  }

  return {};
}

function parseMs(text: string): number | undefined {
  if (!/^\d+$/.test(text.trim())) {
    return undefined;
  }

  return Number(text.trim());
}
