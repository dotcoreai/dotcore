import { Link2Icon, Unlink2Icon } from "lucide-react";

import { Button } from "@/components/ui/button";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";

/**
 * The link icon of a linked field, a field whose value follows other values until the operator
 * sets it. It sits beside the field's label: a link while the value follows, a broken link once it
 * is the operator's own. Clicking it switches between the two, and its name and tooltip say what
 * the value follows and what a click does.
 */
export function LinkToggle({
  disabled = false,
  following,
  onCustomize,
  onFollow,
  source,
}: {
  disabled?: boolean;
  following: boolean;
  /** Makes the shown value the operator's own. */
  onCustomize: () => void;
  /** Makes the value follow again. */
  onFollow: () => void;
  /** What the value follows, as it reads after "Follows", such as "the deployment name". */
  source: string;
}) {
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            aria-label={`Follow ${source}`}
            aria-pressed={following}
            className="text-muted-foreground aria-pressed:text-primary"
            disabled={disabled}
            onClick={following ? onCustomize : onFollow}
            size="icon-xs"
            type="button"
            variant="ghost"
          />
        }
      >
        {following ? <Link2Icon aria-hidden="true" /> : <Unlink2Icon aria-hidden="true" />}
      </TooltipTrigger>
      <TooltipContent side="top">
        {following
          ? `Follows ${source}. Click to set your own.`
          : `Your own value. Click to follow ${source} again.`}
      </TooltipContent>
    </Tooltip>
  );
}
