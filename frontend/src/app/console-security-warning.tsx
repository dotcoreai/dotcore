import { LockOpen, TriangleAlert } from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { HintPopover } from "@/components/ui/hint-popover";

/** Shows the active security warnings in the console header or beside the sign-in title. */
export function ConsoleSecurityWarning({
  authenticationDisabled = false,
  inSignInForm = false,
}: {
  authenticationDisabled?: boolean;
  inSignInForm?: boolean;
}) {
  const unencrypted = shouldWarnAboutHttp(window.location);
  if (!unencrypted && !authenticationDisabled) return null;

  const label = inSignInForm ? "Not encrypted" : "Insecure";

  return (
    <HintPopover
      ariaLabel={label}
      contentProps={{
        align: "end",
        className:
          "w-72 max-w-(--available-width) text-sm motion-reduce:animate-none! motion-reduce:transition-none",
        side: "bottom",
      }}
      pinOnPress
      trigger={
        inSignInForm ? (
          <Badge
            className="border-warning-foreground/45 text-warning-foreground motion-reduce:transition-none"
            variant="outline"
          >
            <LockOpen aria-hidden="true" />
            {label}
          </Badge>
        ) : (
          <Badge
            className="hover:border-warning-foreground/45 motion-reduce:transition-none"
            variant="warning"
          >
            <TriangleAlert aria-hidden="true" />
            {label}
          </Badge>
        )
      }
      triggerClassName="shrink-0 cursor-pointer"
    >
      <ul className="grid gap-2">
        {unencrypted ? (
          <li className="grid gap-1">
            <strong className="flex items-center gap-2 font-semibold">
              <LockOpen aria-hidden="true" className="size-4 text-warning-foreground" />
              Connection not encrypted
            </strong>
            <p className="text-muted-foreground">
              Others on your network can read what you send to this console, including passwords.
              Use HTTPS to encrypt the connection.
            </p>
          </li>
        ) : null}
        {authenticationDisabled ? (
          <li className="grid gap-1">
            <strong className="flex items-center gap-2 font-semibold">
              <TriangleAlert aria-hidden="true" className="size-4 text-warning-foreground" />
              Authentication disabled
            </strong>
            <p className="text-muted-foreground">
              Anyone who can reach this site can manage it and use its models without signing in.
            </p>
          </li>
        ) : null}
      </ul>
    </HintPopover>
  );
}

function shouldWarnAboutHttp({ protocol, hostname }: Location): boolean {
  if (protocol !== "http:") return false;

  // The browser canonicalizes IP literals. These hostnames only suppress a UI warning;
  // they neither prove the transport is encrypted nor change who can access the site.
  const host = hostname.replace(/\.$/, "");
  const loopback =
    host === "localhost" ||
    host === "[::1]" ||
    /^127(?:\.\d{1,3}){3}$/.test(host) ||
    /^\[::ffff:7f[\da-f]{2}:[\da-f]{1,4}\]$/.test(host);
  const tailnet = host.endsWith(".ts.net") && host.split(".").every(Boolean);
  return !loopback && !tailnet;
}
