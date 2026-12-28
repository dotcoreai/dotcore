import { useContext, useId } from "react";

import { Field } from "@/components/ui/field";
import { Switch } from "@/components/ui/switch";
import { ConsoleAccessContext } from "@/hooks/console-access-context";

export function RouteAccessLabel({ allowAnonymous }: { allowAnonymous: boolean }) {
  const openSite = useContext(ConsoleAccessContext) === null;
  return (
    <span className="ml-2 text-xs font-normal text-muted-foreground">
      {openSite || allowAnonymous ? "Open" : "Protected"}
    </span>
  );
}

export function RouteAccessField({
  allowAnonymous,
  disabled,
  onChange,
}: {
  allowAnonymous?: boolean;
  disabled?: boolean;
  onChange: (allow: boolean) => void;
}) {
  const id = useId();
  if (useContext(ConsoleAccessContext) === null) return null;
  return (
    <Field
      className="text-sm"
      controlId={id}
      label="Require API key"
      layout="inline"
      message={
        allowAnonymous
          ? {
              tone: "warning",
              tag: "Open",
              text: "Anyone who can reach this site can use this route and wake its models.",
            }
          : undefined
      }
    >
      {(control) => (
        <Switch
          {...control}
          checked={!allowAnonymous}
          disabled={disabled}
          onCheckedChange={(checked) => onChange(!checked)}
        />
      )}
    </Field>
  );
}
