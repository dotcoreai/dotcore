import { LogOut, Moon, ScrollText } from "lucide-react";
import { useContext, useRef, useState } from "react";
import { useMatch, useNavigate } from "react-router-dom";

import { useClients } from "@/api/clients";
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import {
  ApiKeysSectionIcon,
  GetStartedSectionIcon,
  PreferencesSectionIcon,
} from "@/components/ui/section-icons";
import { DiagnosticLogViewer } from "@/features/diagnostic-logs/diagnostic-log-viewer";
import { ColorScheme } from "@/gen/dotcore/console/v1/preferences_pb";
import { ConsoleAccessContext } from "@/hooks/console-access-context";
import { useDelayedLoading } from "@/hooks/use-delayed-loading";
import { useTheme } from "@/theme/theme-context";

export function ProfileMenu() {
  const { diagnosticLogOperations: diagnostics } = useClients();
  const { colorScheme, setColorScheme } = useTheme();
  const navigate = useNavigate();
  const onApiKeysPage = useMatch("/api-keys") !== null;
  const signOut = useContext(ConsoleAccessContext);
  const [signingOut, setSigningOut] = useState(false);
  const [signOutError, setSignOutError] = useState<string>();
  const showSigningOut = useDelayedLoading(signingOut);
  const [menuOpen, setMenuOpen] = useState(false);
  const [logsOpen, setLogsOpen] = useState(false);
  const openLogsAfterMenuCloseRef = useRef(false);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const darkModeEnabled = colorScheme === ColorScheme.DARK;

  return (
    <>
      <DropdownMenu
        onOpenChange={setMenuOpen}
        onOpenChangeComplete={(open) => {
          if (open || !openLogsAfterMenuCloseRef.current) return;

          openLogsAfterMenuCloseRef.current = false;
          setLogsOpen(true);
        }}
        open={menuOpen}
      >
        <DropdownMenuTrigger
          aria-label={signOut ? "Open profile menu" : "Open console menu"}
          className="console-operator relative inline-flex flex-none touch-target cursor-pointer items-center gap-2.25 border-0 bg-transparent p-0 text-foreground focus-visible:rounded-[5px] focus-visible:outline-[3px] focus-visible:outline-primary focus-visible:outline-offset-2"
          onMouseDown={(event) => {
            event.preventBaseUIHandler();
            setMenuOpen((wasOpen) => !wasOpen);
          }}
          ref={triggerRef}
          type="button"
        >
          {signOut ? (
            <strong className="console-profile-copy text-sm max-md:sr-only">Administrator</strong>
          ) : null}
          <span
            aria-hidden="true"
            className="console-profile-avatar inline-flex size-7.5 items-center justify-center rounded-full bg-info text-[11px] font-bold text-primary"
          >
            {signOut ? "A" : <PreferencesSectionIcon className="size-4" />}
          </span>
        </DropdownMenuTrigger>
        <DropdownMenuContent
          align="end"
          className="w-[min(12rem,calc(100vw-16px))] border border-border"
          sideOffset={8}
        >
          <DropdownMenuItem onClick={() => void navigate("/get-started")}>
            <GetStartedSectionIcon aria-hidden="true" />
            Get started
          </DropdownMenuItem>
          <DropdownMenuItem onClick={() => void navigate("/preferences")}>
            <PreferencesSectionIcon aria-hidden="true" />
            Preferences
          </DropdownMenuItem>
          <DropdownMenuItem
            aria-current={onApiKeysPage ? "page" : undefined}
            onClick={() => void navigate("/api-keys")}
          >
            <ApiKeysSectionIcon aria-hidden="true" />
            API keys
          </DropdownMenuItem>
          <DropdownMenuItem
            onClick={() => {
              openLogsAfterMenuCloseRef.current = true;
              setMenuOpen(false);
            }}
          >
            <ScrollText aria-hidden="true" />
            Site logs
          </DropdownMenuItem>
          <DropdownMenuCheckboxItem
            checked={darkModeEnabled}
            closeOnClick={false}
            onCheckedChange={(checked) =>
              setColorScheme(checked ? ColorScheme.DARK : ColorScheme.LIGHT)
            }
          >
            <Moon aria-hidden="true" />
            Dark mode
          </DropdownMenuCheckboxItem>
          {signOut ? (
            <>
              <DropdownMenuSeparator />
              <DropdownMenuItem
                closeOnClick={false}
                disabled={signingOut}
                onClick={() => {
                  setSigningOut(true);
                  setSignOutError(undefined);
                  void signOut().then((error) => {
                    setSignOutError(error);
                    setSigningOut(false);
                  });
                }}
                variant={signOutError ? "destructive" : "default"}
              >
                <LogOut aria-hidden="true" />
                {signOutError ?? (showSigningOut ? "Signing out" : "Sign out")}
              </DropdownMenuItem>
            </>
          ) : null}
        </DropdownMenuContent>
      </DropdownMenu>
      <DiagnosticLogViewer
        onOpenChange={setLogsOpen}
        open={logsOpen}
        openerRef={triggerRef}
        operations={diagnostics}
      />
    </>
  );
}
