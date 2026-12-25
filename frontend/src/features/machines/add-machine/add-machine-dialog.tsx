import { timestampDate } from "@bufbuild/protobuf/wkt";
import { ConnectError } from "@connectrpc/connect";
import { Check, Plus, RefreshCw } from "lucide-react";
import { useState } from "react";

import { useClients } from "@/api/clients";
import type { SiteMembershipClient } from "@/api/site-membership-client";
import { CommandTerminal } from "@/components/flow/command-terminal";
import { FlowLayout } from "@/components/flow/flow-layout";
import { Step } from "@/components/flow/steps";
import { ActionButton } from "@/components/ui/action-button";
import { Button } from "@/components/ui/button";
import { CopyField } from "@/components/ui/copy-field";
import { Dialog, DialogContent } from "@/components/ui/dialog";
import { Notice } from "@/components/ui/notice";
import { SegmentedControl, type SegmentedControlOption } from "@/components/ui/segmented-control";
import { Status } from "@/components/ui/status";
import type { JoinAttemptOutcome, JoinAwaitingApproval } from "@/gen/dotcore/site/v1/membership_pb";
import { INSTALLER_URL } from "@/lib/installer-url";

import { ApproveStep } from "./approve-step";
import { AttemptLog, type AttemptRow } from "./attempt-log";
import { CountdownPill, ExpiredBadge } from "./join-countdown";
import { formatClock, peerHost } from "./join-format";
import { type JoinSession, useJoinSession } from "./use-join-session";

/**
 * Adds a machine to the running site: starts a join, shows the command to run on the new machine,
 * and lets the operator review and allow the machine that answers, step by step. Closing it ends a
 * join that has not finished.
 */
export function AddMachineDialog({
  onOpenChange,
  open,
}: {
  onOpenChange: (open: boolean) => void;
  open: boolean;
}) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        className="max-h-[calc(100dvh-2rem)] grid-rows-[auto_minmax(0,1fr)_auto] gap-0 p-0 sm:max-w-[46rem]"
        // Centres the close button on the title row and aligns its icon with the header gutter.
        closeButtonClassName="top-4 right-4 max-sm:top-2.5"
      >
        <JoinFlow onClose={() => onOpenChange(false)} />
      </DialogContent>
    </Dialog>
  );
}

// Mounted only while the dialog is open, so each opening starts its own join.
function JoinFlow({ onClose }: { onClose: () => void }) {
  const { siteMembershipClient } = useClients();
  const { restart, session } = useJoinSession(siteMembershipClient);
  // Kept across a new command, so the operator doesn't pick again.
  const [commandKind, setCommandKind] = useState<CommandKind>("install");
  const { started, state } = session;

  if (state?.state.case === "awaitingApproval" && !session.error) {
    return (
      <ReviewPhase
        // A new proposal starts a fresh decision.
        key={state.state.value.proposalId}
        awaiting={state.state.value}
        client={siteMembershipClient}
        joinId={started?.joinId ?? ""}
        session={session}
      />
    );
  }

  const name = session.proposal?.displayName ?? "the new machine";
  const expiresAt = started?.expiresAt;

  if (session.error) {
    // A watch that broke off leaves a join that was started; a start error leaves none.
    return started ? (
      <FlowLayout
        footer={
          <ActionButton error={session.error} onClick={restart}>
            Try again
          </ActionButton>
        }
        title="Add a machine"
      >
        <Step number={1} status="done" title={`Command run on ${name}`} />
        <Step number={2} status="warning" title="The machine connects" />
        <Step number={3} status="todo" title="Approve the machine" />
      </FlowLayout>
    ) : (
      <FlowLayout
        footer={
          <ActionButton error={session.error} onClick={restart}>
            Start again
          </ActionButton>
        }
        title="Add a machine"
      >
        <Step number={1} status="warning" title="Run this on the new machine" />
        <Step number={2} status="todo" title="The machine connects" />
        <Step number={3} status="todo" title="Approve the machine" />
      </FlowLayout>
    );
  }

  switch (state?.state.case) {
    case "committed":
      return (
        <FlowLayout
          title="Add a machine"
          footer={
            <>
              <Button className="sm:mr-auto" onClick={restart} variant="ghost">
                <Plus aria-hidden="true" />
                Add another
              </Button>
              <Button onClick={onClose}>Done</Button>
            </>
          }
        >
          <Step number={1} status="done" title={`Command run on ${name}`} />
          <Step number={2} status="done" title={connectedTitle(session)} />
          <Step
            number={3}
            status="done"
            title={`${session.proposal?.displayName ?? "The machine"} added to the site`}
          />
        </FlowLayout>
      );
    case "expired":
      return (
        <FlowLayout
          title="Add a machine"
          footer={
            <>
              <Button className="sm:mr-auto" onClick={onClose} variant="ghost">
                Close
              </Button>
              <Button onClick={restart}>
                <RefreshCw aria-hidden="true" />
                Get a new token
              </Button>
            </>
          }
          status={<ExpiredBadge />}
        >
          <Step number={1} status="warning" title="Run this on the new machine">
            <CommandTerminal
              command={joinCommand(commandKind)}
              copyLabel="join command"
              title="on the new machine"
            />
            <Notice tone="destructive">
              {expiresAt
                ? `This join token expired at ${formatClock(timestampDate(expiresAt))}.`
                : "This join token expired."}{" "}
              Get a new one, then paste it on the new machine.
            </Notice>
          </Step>
          <Step number={2} status="todo" title="The machine connects" />
          <Step number={3} status="todo" title="Approve the machine" />
        </FlowLayout>
      );
    case "cancelled":
      return (
        <FlowLayout footer={<Button onClick={restart}>Start again</Button>} title="Add a machine">
          <Step number={1} status="warning" title="Run this on the new machine">
            <CommandTerminal
              command={joinCommand(commandKind)}
              copyLabel="join command"
              dimmed
              title="on the new machine"
            />
            <Notice tone="warning">The join was cancelled.</Notice>
          </Step>
          <Step number={2} status="todo" title="The machine connects" />
          <Step number={3} status="todo" title="Approve the machine" />
        </FlowLayout>
      );
    case "failed":
      return (
        <FlowLayout footer={<Button onClick={restart}>Start again</Button>} title="Add a machine">
          <Step number={1} status="done" title={`Command run on ${name}`} />
          <Step number={2} status="warning" title="The machine connects">
            <Notice tone="destructive">{state.state.value.reason}</Notice>
          </Step>
          <Step number={3} status="todo" title="Approve the machine" />
        </FlowLayout>
      );
    default:
      return (
        <FlowLayout
          title="Add a machine"
          status={
            expiresAt && session.startedAt ? (
              <CountdownPill expiresAt={expiresAt} startedAt={session.startedAt} />
            ) : undefined
          }
        >
          <Step number={1} status="active" title="Run this on the new machine">
            {started ? (
              <>
                <SegmentedControl
                  aria-label="The new machine"
                  className="self-start"
                  onValueChange={setCommandKind}
                  options={COMMAND_KINDS}
                  value={commandKind}
                />
                <CommandTerminal
                  command={joinCommand(commandKind)}
                  copyLabel="join command"
                  title="on the new machine"
                />
                <p className="text-[12.5px] text-muted-foreground">
                  {commandKind === "install"
                    ? "Installs Dotcore, joins the site and starts it. Paste the token when asked, and keep this open until the machine connects."
                    : "Asks for the token, joins the site and starts Dotcore."}
                </p>
                <div className="grid gap-1.5">
                  <span className="text-[12.5px] font-medium">Join token</span>
                  <CopyField label="join token" oneLine value={started.token} />
                </div>
              </>
            ) : (
              <Status>Starting…</Status>
            )}
          </Step>
          <Step
            number={2}
            status={!started ? "todo" : session.attempts.length > 0 ? "warning" : "active"}
            title="The machine connects"
          >
            {started ? (
              <AttemptLog
                attempts={joinAttemptRows(session.attempts, session.proposal?.displayName)}
                pendingLabel="Waiting for the machine…"
              />
            ) : null}
          </Step>
          <Step number={3} status="todo" title="Approve the machine" />
        </FlowLayout>
      );
  }
}

// The proposal under review; keyed by the caller so each proposal starts a fresh decision.
function ReviewPhase({
  awaiting,
  client,
  joinId,
  session,
}: {
  awaiting: JoinAwaitingApproval;
  client: SiteMembershipClient;
  joinId: string;
  session: JoinSession;
}) {
  const [deciding, setDeciding] = useState(false);
  const [failed, setFailed] = useState<{ decision: Decision; message: string }>();
  const { proposal } = awaiting;
  const name = proposal?.displayName ?? "the machine";
  const { expiresAt } = session.started ?? {};

  async function decide(decision: Decision) {
    setDeciding(true);
    setFailed(undefined);

    try {
      await client[decision]({ joinId, proposalId: awaiting.proposalId });
      // The watch moves the dialog on; keep the buttons off until it does.
    } catch (failure) {
      setFailed({ decision, message: ConnectError.from(failure).rawMessage });
      setDeciding(false);
    }
  }

  return (
    <FlowLayout
      title="Add a machine"
      footer={
        <>
          <ActionButton
            disabled={deciding}
            error={failed?.decision === "rejectJoin" ? failed.message : undefined}
            onClick={() => void decide("rejectJoin")}
            variant="destructive"
          >
            Reject
          </ActionButton>
          <ActionButton
            disabled={deciding}
            error={failed?.decision === "approveJoin" ? failed.message : undefined}
            onClick={() => void decide("approveJoin")}
          >
            <Check aria-hidden="true" />
            Approve {name}
          </ActionButton>
        </>
      }
      status={
        expiresAt && session.startedAt ? (
          <CountdownPill expiresAt={expiresAt} startedAt={session.startedAt} />
        ) : undefined
      }
    >
      <Step number={1} status="done" title={`Command run on ${name}`} />
      <Step number={2} status="done" title={connectedTitle(session)} />
      <Step number={3} status="active" title={`Approve ${name}`}>
        {proposal ? <ApproveStep proposal={proposal} /> : null}
      </Step>
    </FlowLayout>
  );
}

// The command for a machine without Dotcore installs it first; one with Dotcore runs dotc. Both
// ask for the token, which is copied apart so it never lands in a shell history.
function joinCommand(kind: CommandKind): string {
  return kind === "install" ? `curl -fsSL ${INSTALLER_URL} | sh -s -- --join` : "dotc node join";
}

// The node's answers that ended without going through, in the words the operator sees for each.
function joinAttemptRows(attempts: JoinAttemptOutcome[], machineName?: string): AttemptRow[] {
  return attempts.map((attempt) => ({ at: attempt.at, text: attemptText(attempt, machineName) }));
}

function attemptText(attempt: JoinAttemptOutcome, machineName?: string): string {
  switch (attempt.outcome.case) {
    case "failed":
      return attempt.outcome.value;
    case "rejected":
      return `You rejected ${machineName ?? "the machine"}.`;
    default:
      return "The attempt ended.";
  }
}

function connectedTitle(session: JoinSession): string {
  const { proposal } = session;
  const name = proposal?.displayName ?? "The machine";
  return proposal?.peerAddress
    ? `${name} connected from ${peerHost(proposal.peerAddress)}`
    : `${name} connected`;
}

/** Which command the new machine runs: the installer, or dotc when Dotcore is already there. */
type Decision = "approveJoin" | "rejectJoin";

type CommandKind = "install" | "dotc";

const COMMAND_KINDS: readonly SegmentedControlOption<CommandKind>[] = [
  { label: "New machine", value: "install" },
  { label: "Has Dotcore", value: "dotc" },
];
