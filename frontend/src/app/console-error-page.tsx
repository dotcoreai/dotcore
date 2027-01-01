import { TriangleAlert } from "lucide-react";
import { Component, type ReactNode, useId } from "react";
import { isRouteErrorResponse, Link, useLocation, useRouteError } from "react-router-dom";

import { ConsoleTopBar } from "@/app/console-header";
import { Button, buttonVariants } from "@/components/ui/button";
import { CodeCopyControl } from "@/components/ui/copy-control";
import { reloadPage } from "@/lib/reload-page";

/**
 * Replaces the current page when it fails to render, keeping the console header and sidebar
 * usable. Navigating to another page clears the error.
 */
export function ConsolePageErrorBoundary() {
  const error = useRouteError();

  return <RouteErrorPage error={error} standalone={false} />;
}

/**
 * Shows the standalone console error page when no address matches or the console shell itself
 * fails to render. An unmatched address is shown as not found; any other failure gets the generic
 * message.
 */
export function ConsoleRootErrorBoundary() {
  const error = useRouteError();

  return <RouteErrorPage error={error} standalone />;
}

/**
 * Shows the standalone console error page when the providers outside routing fail to render. It
 * uses plain links because no router is available there.
 */
export class AppErrorBoundary extends Component<{ children: ReactNode }, AppErrorBoundaryState> {
  state: AppErrorBoundaryState = { error: undefined, failed: false };

  static getDerivedStateFromError(error: unknown): AppErrorBoundaryState {
    return { error, failed: true };
  }

  render() {
    if (!this.state.failed) return this.props.children;

    return (
      <StandaloneErrorShell>
        <ConsoleErrorPage
          actions={
            <>
              <ReloadButton />
              <DocumentHomeLink />
            </>
          }
          description={unexpectedError.description}
          details={formatErrorDetails(this.state.error, currentAddress())}
          heading={unexpectedError.heading}
        />
      </StandaloneErrorShell>
    );
  }
}

interface AppErrorBoundaryState {
  error: unknown;
  failed: boolean;
}

function RouteErrorPage({ error, standalone }: { error: unknown; standalone: boolean }) {
  const location = useLocation();
  const address = `${location.pathname}${location.search}${location.hash}`;
  const notFound = isRouteErrorResponse(error) && error.status === 404;
  const copy = notFound ? notFoundError : unexpectedError;
  const page = (
    <ConsoleErrorPage
      actions={
        notFound ? (
          <RouterHomeLink variant="default" />
        ) : (
          <>
            <ReloadButton />
            <RouterHomeLink />
          </>
        )
      }
      description={copy.description}
      details={notFound ? undefined : formatErrorDetails(error, address)}
      heading={copy.heading}
    />
  );

  if (!standalone) return <div className="flex justify-center py-6">{page}</div>;

  return <StandaloneErrorShell>{page}</StandaloneErrorShell>;
}

function ConsoleErrorPage({
  actions,
  description,
  details,
  heading,
}: {
  actions: ReactNode;
  description: string;
  details?: string;
  heading: string;
}) {
  const headingId = useId();

  return (
    <section
      aria-labelledby={headingId}
      className="grid w-full max-w-md gap-4 rounded-lg border border-border bg-card p-5.5 text-sm leading-normal"
      data-slot="console-error-page"
    >
      <div className="flex items-start gap-3.5">
        <div
          aria-hidden="true"
          className="grid size-11 shrink-0 place-items-center rounded-xl border border-destructive/30 bg-destructive/10 text-destructive"
        >
          <TriangleAlert className="size-5" />
        </div>
        <div className="grid min-w-0 gap-1" role="alert">
          <h1 className="m-0 text-lg/normal font-semibold tracking-tight" id={headingId}>
            {heading}
          </h1>
          <p className="m-0 text-muted-foreground">{description}</p>
        </div>
      </div>
      <div className="flex flex-wrap items-center gap-2">{actions}</div>
      {details === undefined ? null : <ErrorDetails details={details} />}
    </section>
  );
}

function ErrorDetails({ details }: { details: string }) {
  return (
    <details className="border-border border-t pt-3.5">
      <summary className="w-fit cursor-pointer rounded-[5px] text-sm font-medium text-muted-foreground hover:text-foreground focus-visible:outline-[3px] focus-visible:outline-primary focus-visible:outline-offset-2">
        Error details
      </summary>
      <div className="mt-2 grid gap-2">
        <pre className="m-0 max-h-56 overflow-auto rounded-md border border-border bg-muted/50 p-3 font-mono text-xs leading-normal break-all whitespace-pre-wrap text-foreground">
          {details}
        </pre>
        <div className="flex justify-end">
          <CodeCopyControl label="error details" value={details} />
        </div>
      </div>
    </details>
  );
}

function StandaloneErrorShell({ children }: { children: ReactNode }) {
  return (
    <div className="flex h-full flex-col">
      <ConsoleTopBar />
      <main className="flex min-h-0 flex-1 flex-col items-center justify-center overflow-auto bg-background px-3.5 py-6">
        {children}
      </main>
    </div>
  );
}

function ReloadButton() {
  return (
    <Button onClick={reloadPage} size="console" type="button">
      Reload page
    </Button>
  );
}

function RouterHomeLink({ variant = "outline" }: { variant?: "default" | "outline" }) {
  return (
    <Link className={buttonVariants({ size: "console", variant })} to="/">
      Back to home
    </Link>
  );
}

function DocumentHomeLink() {
  return (
    <a className={buttonVariants({ size: "console", variant: "outline" })} href="/">
      Back to home
    </a>
  );
}

function formatErrorDetails(error: unknown, address: string): string {
  return [`Address: ${address}`, formatThrownValue(error)].join("\n\n");
}

function formatThrownValue(error: unknown): string {
  if (isRouteErrorResponse(error)) {
    const data = typeof error.data === "string" ? error.data : safeJson(error.data);
    return [`${error.status} ${error.statusText}`.trim(), data].filter(Boolean).join("\n");
  }

  if (error instanceof Error) {
    return error.stack ?? [error.name, error.message].filter(Boolean).join(": ");
  }

  if (typeof error === "string") return error;

  return safeJson(error) ?? String(error);
}

function safeJson(value: unknown): string | undefined {
  try {
    const json = JSON.stringify(value);
    return json === undefined ? undefined : json;
  } catch {
    return undefined;
  }
}

function currentAddress(): string {
  if (typeof window === "undefined") return "";
  return `${window.location.pathname}${window.location.search}${window.location.hash}`;
}

const unexpectedError = {
  description:
    "An unexpected error stopped this page from opening. Your site and deployments keep running.",
  heading: "This page couldn't be shown",
} as const;

const notFoundError = {
  description: "There's no page at this address.",
  heading: "Page not found",
} as const;
