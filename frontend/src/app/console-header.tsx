import { Timer } from "lucide-react";
import { type ReactNode, useContext } from "react";
import { Link } from "react-router-dom";

import { ConsoleSecurityWarning } from "@/app/console-security-warning";
import { ProfileMenu } from "@/app/profile-menu";
import { Badge } from "@/components/ui/badge";
import { SidebarTrigger } from "@/components/ui/sidebar";
import { ConsoleAccessContext } from "@/hooks/console-access-context";
import { useDeveloperSettings } from "@/hooks/use-developer-settings";

/** The full console header, with navigation and site controls. */
export function ConsoleHeader() {
  const authenticationDisabled = useContext(ConsoleAccessContext) === null;

  return (
    <ConsoleTopBar navigation={<SidebarTrigger className="md:hidden" />}>
      <LatencySimulationIndicator />
      <div className="flex shrink-0 items-center gap-2">
        <ConsoleSecurityWarning authenticationDisabled={authenticationDisabled} />
        <ProfileMenu />
      </div>
    </ConsoleTopBar>
  );
}

/** The shared console bar keeps the site's identity visible without requiring access. */
export function ConsoleTopBar({
  children,
  navigation,
}: {
  children?: ReactNode;
  navigation?: ReactNode;
}) {
  return (
    <header className="z-10 flex h-(--header-height) shrink-0 items-center gap-4.5 border-b border-border bg-card pl-3.25 pr-6.5 max-md:gap-2 max-md:px-3.5">
      <div className="flex min-w-0 items-center gap-3">
        {navigation}
        <svg
          data-slot="console-mark"
          className="size-5.5 flex-none"
          viewBox="0 0 44 44"
          aria-hidden="true"
        >
          <rect
            x="1.5"
            y="1.5"
            width="41"
            height="41"
            rx="11.5"
            fill="none"
            stroke="currentColor"
            strokeWidth="3"
          />
          <circle className="fill-primary" cx="22" cy="22" r="6" />
        </svg>
        <span className="flex-none text-[15.5px] font-semibold tracking-[0.2px]">dotcore</span>
      </div>
      <div className="flex-1" />
      {children}
    </header>
  );
}

/** Link to Preferences shown while synthetic latency is on, so a slow Console is never a mystery. */
function LatencySimulationIndicator() {
  const { latencyEnabled, latencyMinMs, latencyMaxMs } = useDeveloperSettings();

  if (!latencyEnabled) {
    return null;
  }

  const range =
    latencyMinMs === latencyMaxMs ? `${latencyMinMs} ms` : `${latencyMinMs}–${latencyMaxMs} ms`;

  return (
    <Link
      aria-label={`Simulated latency ${range}. Open preferences`}
      className="flex-none rounded-full focus-visible:outline-[3px] focus-visible:outline-primary focus-visible:outline-offset-2"
      to="/preferences"
    >
      <Badge className="border-warning" variant="outline">
        <Timer aria-hidden="true" />
        <span className="max-md:sr-only">Latency {range}</span>
      </Badge>
    </Link>
  );
}
