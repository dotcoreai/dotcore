import { Users } from "lucide-react";

import { Button } from "@/components/ui/button";

/** Page action opening the dialog that adds a model a friend shared. */
export function AddFriendModelAction({ onClick }: { onClick: () => void }) {
  return (
    <Button
      aria-label="Add a model from a friend"
      onClick={onClick}
      size="console"
      type="button"
      variant="outline"
    >
      <Users data-icon="inline-start" />
      {/* Phone widths keep the page heading and both actions on one row, so the label shortens. */}
      <span>
        <span className="sm:hidden">Friend</span>
        <span className="max-sm:hidden">Add from a friend</span>
      </span>
    </Button>
  );
}
