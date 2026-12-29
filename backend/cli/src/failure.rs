//! Operator-facing rendering of failed commands.
//!
//! Turns a failure into a one-line verdict, the facts behind it, and the next steps to take. Typed
//! backend errors anywhere in the cause chain choose the verdict and remedies; any other failure
//! shows its outermost message and root cause, with the whole cause chain on request. Redirected
//! output keeps a single-line chain.

use std::error::Error;

use dotcore::composition::CompositionError;
use dotcore_site::{
    initial::input_store::InitialSiteWriteError,
    membership::{
        ManagerNodeRescanError, NodeLeaveError, NodeRemovalError, NodeRescanError,
        PlacedDeployment, RescanCommitError, RescanInstallError,
        join::{JoinTokenError, NodeFolderError, NodeJoinError},
    },
    repository::SiteRepositoryError,
    reset::transaction::SiteResetLockError,
    store::NodeStoreLayoutError,
    validation::InvalidModelSnapshotError,
};
use tonic::Code;

use crate::{
    code::{CodeError, CodingAgent},
    hint,
    management::{DeploymentGroup, ManagementError, WaitError},
    model::share::{ShareAddError, ShareAddOutcome},
    node::RejoinNameMismatch,
    reference::{Candidate, ReferenceError, ReferenceKind},
    terminal::{Message, NextStep},
};

/// A command failure arranged for the terminal.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Failure {
    verdict: String,
    facts: Vec<Message>,
    next: Vec<NextStep>,
    causes: Vec<String>,

    /// The process exit code the failure asks for, when it has one of its own.
    exit_code: Option<u8>,
}

impl Failure {
    /// Reads the failure from the error and its cause chain.
    pub(crate) fn from_error(error: &anyhow::Error) -> Self {
        if let Some(error) = error.downcast_ref::<ShareAddError>() {
            return share_add_failure(error);
        }
        let causes = cause_messages(error);
        let mapped = error.chain().find_map(typed_failure);
        let exit_code = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<WaitError>()?.exit_code());
        let failure = match mapped {
            Some((verdict, facts, next)) => Self {
                verdict,
                facts,
                next,
                causes,
                exit_code: None,
            },
            None => Self::unmapped(causes),
        };
        Self {
            exit_code,
            ..failure
        }
    }

    /// The process exit code: the failure's own, else 1.
    pub(crate) fn exit_code(&self) -> u8 {
        self.exit_code.unwrap_or(1)
    }

    /// Lays the failure out as messages; `verbose` adds the cause chain.
    pub(crate) fn messages(&self, verbose: bool) -> Vec<Message> {
        let mut messages = vec![Message::Error(self.verdict.clone())];
        messages.extend(self.facts.iter().cloned());
        if !self.next.is_empty() {
            messages.push(Message::Next(self.next.clone()));
        }
        if verbose && !self.causes.is_empty() {
            messages.push(Message::Heading("Cause".to_owned()));
            messages.extend(
                self.causes
                    .iter()
                    .map(|cause| Message::Info(format!("  {cause}"))),
            );
        }
        messages
    }

    /// Shows the outermost message, the root cause when it differs, and how to see everything.
    fn unmapped(causes: Vec<String>) -> Self {
        let verdict = causes.first().map_or_else(
            || "The command failed".to_owned(),
            |cause| capitalize(cause),
        );
        let mut facts = Vec::new();
        let mut next = Vec::new();
        if causes.len() > 1 {
            if let Some(root) = causes.last() {
                facts.push(Message::Info(format!("  {root}")));
            }
            next.push(NextStep::new("Details: rerun with --verbose"));
        }
        Self {
            verdict,
            facts,
            next,
            causes,
            exit_code: None,
        }
    }
}

/// Leads with what became of a friend's model whose add didn't end ready: the outcome as the
/// verdict, the failure behind it as facts, and its next steps followed by the console's.
fn share_add_failure(error: &ShareAddError) -> Failure {
    let behind = Failure::from_error(&error.source);
    let mut facts = vec![Message::Info(format!("  {}", behind.verdict))];
    facts.extend(behind.facts);
    let mut next = behind.next;
    match &error.outcome {
        ShareAddOutcome::ManagerUnreachable | ShareAddOutcome::Unconfirmed => {}
        ShareAddOutcome::NotAdded => next.push(NextStep::new(
            "Add it in the console instead: Models > Catalog, Add from a friend",
        )),
        ShareAddOutcome::NotReadyYet { .. } => {
            facts.push(Message::Info(
                "  The sharing site's model may be asleep or still connecting".to_owned(),
            ));
            next.push(NextStep::new("Follow it in the console's Models"));
        }
        ShareAddOutcome::NotReady { .. } => {
            next.push(NextStep::new("Check it in the console's Models"));
        }
    }
    let mut causes = vec![error.to_string()];
    causes.extend(behind.causes);
    Failure {
        verdict: capitalize(&error.to_string()),
        facts,
        next,
        causes,
        exit_code: error.outcome.exit_code().or(behind.exit_code),
    }
}

/// Renders the single line printed when stderr is not a terminal, or `--verbose` is not wanted:
/// every distinct cause, each followed by the command hint that completes its remedy.
pub(crate) fn chain_line(error: &anyhow::Error) -> String {
    let mut kept: Vec<(String, String)> = Vec::new();
    for cause in error.chain() {
        let raw = cause.to_string();
        let described = hint::describe(cause);
        let hinted = described != raw;
        if !hinted && kept.iter().any(|(earlier, _)| earlier.contains(&raw)) {
            continue;
        }
        kept.push((raw, described));
    }
    kept.into_iter()
        .map(|(_, described)| described)
        .collect::<Vec<_>>()
        .join(": ")
}

/// The distinct cause messages of the chain, outermost first, without hint suffixes.
fn cause_messages(error: &anyhow::Error) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for cause in error.chain() {
        let raw = cause.to_string();
        if !kept.iter().any(|earlier| earlier.contains(&raw)) {
            kept.push(raw);
        }
    }
    kept
}

type Typed = (String, Vec<Message>, Vec<NextStep>);

/// Maps a typed backend error to its verdict, facts and next steps.
fn typed_failure(cause: &(dyn Error + 'static)) -> Option<Typed> {
    if let Some(NodeRemovalError::PlacedDeployments {
        node_name,
        deployments,
    }) = cause.downcast_ref::<NodeRemovalError>()
    {
        return Some(placed_deployments(node_name, deployments));
    }
    if matches!(
        cause.downcast_ref::<SiteRepositoryError>(),
        Some(SiteRepositoryError::SchemaMismatch(_))
    ) || cause.is::<InvalidModelSnapshotError>()
        || matches!(
            cause.downcast_ref::<NodeStoreLayoutError>(),
            Some(NodeStoreLayoutError::UnsupportedSite { .. })
        )
    {
        return Some((
            "This site's saved files don't match this version of dotc".to_owned(),
            Vec::new(),
            vec![
                NextStep::new("Reset the site (this deletes its state):")
                    .with_command("dotc site reset"),
            ],
        ));
    }
    let running_node = |verdict_prefix: &str, node_dir: &std::path::Path| {
        (
            format!(
                "{verdict_prefix} {}: the node is running",
                node_dir.display()
            ),
            Vec::new(),
            vec![NextStep::new(
                "Stop the node server, then run the command again",
            )],
        )
    };
    if let Some(SiteResetLockError::NodeRunning { site_root }) =
        cause.downcast_ref::<SiteResetLockError>()
    {
        return Some(running_node("Can't delete", site_root));
    }
    if let Some(NodeLeaveError::NodeRunning { node_root }) = cause.downcast_ref::<NodeLeaveError>()
    {
        return Some(running_node("Can't leave the site from", node_root));
    }
    if let Some(error) = cause.downcast_ref::<JoinTokenError>() {
        return match error {
            JoinTokenError::NotAToken => Some((
                "That isn't a join token".to_owned(),
                Vec::new(),
                vec![
                    NextStep::new("Copy the whole token printed on the manager by:")
                        .with_command("dotc node add"),
                ],
            )),
            JoinTokenError::BadPayload(_) => Some((
                "The join token is not valid".to_owned(),
                Vec::new(),
                vec![NextStep::new("Get a new token:").with_command("dotc node add")],
            )),
            _ => None,
        };
    }
    if let Some(error) = cause.downcast_ref::<NodeFolderError>() {
        match error {
            NodeFolderError::Exists { root } => {
                return Some((
                    format!("{} already exists", root.display()),
                    Vec::new(),
                    vec![
                        NextStep::new("Join into a folder that doesn't exist yet:")
                            .with_command("dotc node join --site-dir <new folder>"),
                    ],
                ));
            }
            NodeFolderError::OtherSite { root } => {
                return Some(leave_then_join(
                    format!("{} belongs to another site", root.display()),
                    root,
                ));
            }
            NodeFolderError::EarlierTrust { root } => {
                return Some(leave_then_join(
                    format!(
                        "{} belongs to an earlier trust of this site",
                        root.display()
                    ),
                    root,
                ));
            }
            NodeFolderError::NodeRunning { root } => {
                return Some(running_node("Can't join again from", root));
            }
            NodeFolderError::CertificateExpired { .. } => {
                return Some(rejected_node("This node's certificate has expired", true));
            }
            NodeFolderError::CertificateNotYetValid { .. } => {
                return Some(early_certificate());
            }
            _ => {}
        }
    }
    if let Some(error) = cause.downcast_ref::<NodeJoinError>() {
        match error {
            NodeJoinError::NodeNotDeclared(_) => {
                return Some(rejected_node("The site no longer has this node", false));
            }
            NodeJoinError::CertificateNotPinned(_) => {
                return Some(rejected_node(
                    "The site doesn't recognize this node's certificate",
                    false,
                ));
            }
            NodeJoinError::CertificateExpired(_) => {
                return Some(rejected_node("This node's certificate has expired", true));
            }
            NodeJoinError::CertificateNotYetValid(_) => {
                return Some(early_certificate());
            }
            NodeJoinError::PrivateListener { address, source } => {
                return Some((
                    format!(
                        "Can't listen on private port {} at {}",
                        address.port(),
                        address.ip()
                    ),
                    vec![Message::Info(format!("  {source}"))],
                    vec![NextStep::new(
                        "Free that port, or join with another --private-port",
                    )],
                ));
            }
            NodeJoinError::FolderRewrite { root, .. } => {
                return Some(rewritten_folder(
                    "The site recorded the node's new addresses, but its folder wasn't updated",
                    root,
                ));
            }
            NodeJoinError::FolderRewriteUncertain { root, .. } => {
                return Some(rewritten_folder(
                    "The site recorded the node's new addresses, but the folder update may not \
                     be durable",
                    root,
                ));
            }
            _ => {}
        }
    }
    if let Some(error) = cause.downcast_ref::<NodeRescanError>() {
        return match error {
            NodeRescanError::NodeRunning { node_root } => {
                Some(running_node("Can't re-scan the targets of", node_root))
            }
            NodeRescanError::NotDeclared { node_id, .. } => Some((
                format!("The site no longer declares {node_id}"),
                Vec::new(),
                vec![
                    NextStep::new("Clean up this machine's node folder, then join as a new node:")
                        .with_command("dotc node leave"),
                ],
            )),
            NodeRescanError::Refused { reason } => Some((
                "The site manager refused the replacement".to_owned(),
                vec![Message::Info(format!("  {reason}"))],
                Vec::new(),
            )),
            NodeRescanError::OutcomeUnknown { reason } => Some((
                "The site may have recorded this replacement, but this node did not get the answer"
                    .to_owned(),
                vec![Message::Info(format!("  {reason}"))],
                vec![NextStep::new(
                    "Run the re-scan again: nothing was installed here, and the site's recorded \
                     declaration decides",
                )],
            )),
            NodeRescanError::Install(RescanInstallError::WriteUncertain { node_root, .. }) => Some((
                "The site recorded the replacement, but this node's files may not have been updated"
                    .to_owned(),
                vec![Message::Info(format!("  {}", node_root.display()))],
                vec![NextStep::new(
                    "Do not start this node; run the re-scan again to install what the site recorded:",
                )
                .with_command("dotc node rescan")],
            )),
            _ => None,
        };
    }
    if let Some(error) = cause.downcast_ref::<ManagerNodeRescanError>() {
        return match error {
            ManagerNodeRescanError::SiteRunning { site_root } => Some((
                format!(
                    "Can't re-scan this machine's manager node: the site at {} is running",
                    site_root.display()
                ),
                Vec::new(),
                vec![
                    NextStep::new(
                        "Stop this machine's site, then run this command again to re-scan its targets",
                    ),
                    NextStep::new("Start the site again once the re-scan reports its result"),
                ],
            )),
            ManagerNodeRescanError::NotManagerNode { node_id } => Some((
                format!("{node_id} is not this site's manager node"),
                Vec::new(),
                vec![NextStep::new(
                    "Re-scan this machine's own manager node from the site folder it was created in",
                )],
            )),
            ManagerNodeRescanError::Commit(RescanCommitError::OutcomeUncertain(_)) => Some((
                "The site may have recorded this replacement, but the answer did not arrive"
                    .to_owned(),
                vec![Message::Info(
                    "  The site's own declaration decides: it holds the replacement or still the \
                     targets it had."
                        .to_owned(),
                )],
                vec![
                    NextStep::new("Restart this machine's site to serve under what it recorded"),
                    NextStep::new(
                        "Run the re-scan again if the site still holds the targets it had before",
                    ),
                ],
            )),
            ManagerNodeRescanError::Commit(_) => Some((
                "The site kept the targets its manager node had".to_owned(),
                Vec::new(),
                vec![NextStep::new(
                    "Run the re-scan again once the cause below is resolved",
                )],
            )),
            _ => None,
        };
    }
    if let Some(RejoinNameMismatch { name, root }) = cause.downcast_ref::<RejoinNameMismatch>() {
        return Some((
            format!("{name} is not the node in {}", root.display()),
            Vec::new(),
            vec![NextStep::new(
                "Join again without --name, or with the name the node was added under",
            )],
        ));
    }
    if matches!(
        cause.downcast_ref::<InitialSiteWriteError>(),
        Some(InitialSiteWriteError::IntentConflict)
    ) {
        return Some((
            "This site already has a different configuration".to_owned(),
            Vec::new(),
            vec![NextStep::new(
                "Replace it by adding --replace to the same command",
            )],
        ));
    }
    if matches!(
        cause.downcast_ref::<CompositionError>(),
        Some(CompositionError::NotSiteManager { .. })
    ) {
        return Some((
            "This machine is a joined node, not the site manager".to_owned(),
            Vec::new(),
            vec![
                NextStep::new("Start it from its own node folder after joining it:")
                    .with_command("dotc node join"),
            ],
        ));
    }
    if matches!(
        cause.downcast_ref::<CompositionError>(),
        Some(CompositionError::RemovedFromSite)
    ) {
        return Some(removed_from_site());
    }
    if let Some(CompositionError::UnresolvableNodeHost { host, source }) =
        cause.downcast_ref::<CompositionError>()
    {
        return Some(unresolvable_node_host(host, source));
    }
    if let Some(error) = cause.downcast_ref::<ManagementError>() {
        return Some(management_failure(error));
    }
    if let Some(error) = cause.downcast_ref::<ReferenceError>() {
        return Some(reference_failure(error));
    }
    if let Some(error) = cause.downcast_ref::<WaitError>() {
        return Some(wait_failure(error));
    }
    if let Some(error) = cause.downcast_ref::<CodeError>() {
        return Some(code_failure(error));
    }
    None
}

/// The steps that retire a node folder this machine cannot join again from and join as new.
fn leave_then_join(verdict: String, root: &std::path::Path) -> Typed {
    let leave = format!(
        "dotc node leave --site-dir {}",
        shell_word(&root.display().to_string())
    );
    (
        verdict,
        Vec::new(),
        vec![
            NextStep::new("Leave that site on this machine:").with_command(leave),
            NextStep::new("Then, on the manager, get a new token to join as a new node:")
                .with_command("dotc node add"),
        ],
    )
}

/// A node the site manager removed: retire its folder here, then join as a new node.
fn removed_from_site() -> Typed {
    (
        "This node is no longer a member of its site".to_owned(),
        Vec::new(),
        vec![
            NextStep::new("Clean up its folder and workloads on this machine:")
                .with_command("dotc node leave"),
            NextStep::new(
                "Then get a new join command from the site (the console, or on the manager):",
            )
            .with_command("dotc node add"),
            NextStep::new("Run the join command it prints on this machine:")
                .with_command("dotc node join"),
        ],
    )
}

/// A manager refusal of a node that joins again from a folder the site no longer accepts.
fn rejected_node(verdict: &str, remove_first: bool) -> Typed {
    let mut next = Vec::new();
    if remove_first {
        next.push(
            NextStep::new("Remove the node on the manager:")
                .with_command("dotc node remove <node name>"),
        );
    }
    next.push(NextStep::new("Leave the site on this machine:").with_command("dotc node leave"));
    next.push(
        NextStep::new("Then, on the manager, get a new token to join as a new node:")
            .with_command("dotc node add"),
    );
    (verdict.to_owned(), Vec::new(), next)
}

/// A node certificate that is not valid yet, which usually means a clock is behind.
fn early_certificate() -> Typed {
    (
        "This node's certificate is not valid yet".to_owned(),
        Vec::new(),
        vec![NextStep::new(
            "Check the clocks of this machine and the manager, then join again",
        )],
    )
}

/// A rejoin the site recorded whose node folder update failed or may not be durable.
fn rewritten_folder(verdict: &str, root: &std::path::Path) -> Typed {
    (
        verdict.to_owned(),
        vec![Message::Info(format!("  {}", root.display()))],
        vec![
            NextStep::new("On the manager, get a new token to join again:")
                .with_command("dotc node add"),
        ],
    )
}

/// A node host name the server cannot resolve: start the network that provides it, or reset the
/// site with another host. The resolver's own failure stays as the fact.
fn unresolvable_node_host(
    host: &dotcore_domain::SiteNodeHost,
    source: &dotcore_domain::HostResolutionError,
) -> Typed {
    let mut root: &(dyn Error + 'static) = source;
    while let Some(next) = root.source() {
        root = next;
    }
    (
        format!("Can't resolve the node host {host}"),
        vec![Message::Info(format!("  {root}"))],
        vec![
            NextStep::new("Start the network that provides it, then start the server again"),
            NextStep::new("Or reset the site with another host (this deletes its state):")
                .with_command("dotc site reset --host <host>"),
        ],
    )
}

fn management_failure(error: &ManagementError) -> Typed {
    match error {
        ManagementError::Unreachable { address, .. } => (
            format!("Can't reach the manager at {address}"),
            Vec::new(),
            vec![
                NextStep::new("Start the site manager:").with_command("dotcore"),
                NextStep::new("Or pass its address with --manager or DOTCORE_MANAGEMENT_ADDR"),
            ],
        ),
        ManagementError::Call {
            group,
            action,
            code,
            message,
        } => {
            let verdict = if refusal(*code) {
                format!("The manager refused to {action}")
            } else {
                format!("Can't {action}")
            };
            let next = match code {
                Code::NotFound => vec![list_step(*group)],
                _ => Vec::new(),
            };
            (verdict, manager_message(message), next)
        }
        ManagementError::LocalCredentialReadTask { .. }
        | ManagementError::LocalCredentialReadTimedOut { .. } => (
            "Couldn't finish reading the site's local credential".to_owned(),
            Vec::new(),
            vec![NextStep::new("Try the command again")],
        ),
        ManagementError::LocalCredentialUnreadable { .. } => (
            "Can't read the site's local credential".to_owned(),
            vec![Message::Info(
                "  Only the site's owner can use dotc, on the machine where the site runs"
                    .to_owned(),
            )],
            Vec::new(),
        ),
        ManagementError::LocalCredentialInvalid { .. } => (
            "The site's local credential is not usable".to_owned(),
            Vec::new(),
            vec![NextStep::new("Restart the site")],
        ),
        ManagementError::NotAccepted { action, desired } => (
            format!("The manager did not accept the request to {action}"),
            vec![Message::Info(format!("  Its desired state is {desired}"))],
            Vec::new(),
        ),
    }
}

/// The manager's own explanation of a failed call, as a fact when it gave one.
fn manager_message(message: &str) -> Vec<Message> {
    if message.is_empty() {
        Vec::new()
    } else {
        vec![Message::Info(format!("  {message}"))]
    }
}

fn wait_failure(error: &WaitError) -> Typed {
    let subject = error.subject();
    let name = &subject.name;
    let wait_again =
        |text: &str| NextStep::new(text).with_command(subject.group.command("wait", &subject.id));
    match error {
        WaitError::Failed { failure, .. } => {
            let mut facts = manager_message(&failure.message);
            facts.extend(
                failure
                    .diagnostics
                    .iter()
                    .map(|diagnostic| Message::Info(format!("  {diagnostic}"))),
            );
            (
                format!("{name} failed"),
                facts,
                vec![
                    NextStep::new("See its logs:")
                        .with_command(subject.group.command("logs", &subject.id)),
                ],
            )
        }
        WaitError::Paused { .. } => (
            format!("{name} was paused before it was ready"),
            Vec::new(),
            Vec::new(),
        ),
        WaitError::TornDown { .. } => {
            (format!("{name} is being torn down"), Vec::new(), Vec::new())
        }
        WaitError::Removed { .. } => (
            format!("{name} was removed"),
            Vec::new(),
            vec![list_step(subject.group)],
        ),
        WaitError::TimedOut { timeout, last, .. } => (
            format!("{name} is not ready after {timeout}"),
            vec![Message::Info(format!("  Last state: {last}"))],
            vec![wait_again("Keep waiting:")],
        ),
        WaitError::Lost { reason, .. } => (
            format!("Lost the site manager while waiting for {name}"),
            vec![Message::Info(format!("  {reason}"))],
            vec![wait_again("Wait again:")],
        ),
    }
}

fn reference_failure(error: &ReferenceError) -> Typed {
    match error {
        ReferenceError::Unknown {
            kind: ReferenceKind::Deployment(group),
            reference,
            ..
        } => (
            format!("No {} matches {reference}", group.noun()),
            Vec::new(),
            vec![list_step(*group)],
        ),
        ReferenceError::Unknown {
            kind,
            reference,
            known,
        } => (
            format!("No {} matches {reference}", kind.noun()),
            candidate_table(*kind, known),
            vec![pass_candidate_step(*kind)],
        ),
        ReferenceError::Ambiguous {
            kind,
            reference,
            matches,
        } => (
            format!("{} {}s match {reference}", matches.len(), kind.noun()),
            candidate_table(*kind, matches),
            vec![pass_candidate_step(*kind)],
        ),
    }
}

/// The objects a reference could name, by id and name, or by name for a kind without ids.
fn candidate_table(kind: ReferenceKind, candidates: &[Candidate]) -> Vec<Message> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let (header, rows) = if kind.has_ids() {
        (
            vec!["ID".to_owned(), "NAME".to_owned()],
            candidates
                .iter()
                .map(|candidate| vec![candidate.id.clone(), candidate.name.clone()])
                .collect(),
        )
    } else {
        (
            vec!["NAME".to_owned()],
            candidates
                .iter()
                .map(|candidate| vec![candidate.name.clone()])
                .collect(),
        )
    };
    vec![Message::Table { header, rows }]
}

fn pass_candidate_step(kind: ReferenceKind) -> NextStep {
    if kind.has_ids() {
        NextStep::new("Pass one of these ids instead")
    } else {
        NextStep::new("Pass one of these names instead")
    }
}

fn code_failure(error: &CodeError) -> Typed {
    let route_facts = |ready: &[String]| {
        ready
            .iter()
            .map(|name| Message::Info(format!("  {name}")))
            .collect()
    };
    match error {
        CodeError::InferenceUnreachable { address, .. } => (
            format!("Can't reach the inference API at {address}"),
            Vec::new(),
            inference_address_steps(),
        ),
        CodeError::InferenceRefused { address, status } => (
            format!("The inference API at {address} answered with status {status}"),
            Vec::new(),
            inference_address_steps(),
        ),
        CodeError::InvalidRouteList { address, .. } => (
            format!("The answer from {address} is not an inference route list"),
            Vec::new(),
            inference_address_steps(),
        ),
        CodeError::NoRoute => (
            "The site has no ready inference route".to_owned(),
            Vec::new(),
            vec![NextStep::new(
                "Create a route in the console, or wait for its model to be ready",
            )],
        ),
        CodeError::UnknownRoute { agent, name, ready } => (
            format!("No ready inference route matches {name}"),
            route_facts(ready),
            vec![
                pass_route_step(*agent),
                NextStep::new("Or wait for its model to be ready"),
            ],
        ),
        CodeError::RouteRequired { agent, ready } => (
            "Choosing a route needs a terminal".to_owned(),
            route_facts(ready),
            vec![pass_route_step(*agent)],
        ),
        CodeError::AgentNotInstalled { agent } => (
            format!("{} is not installed", agent.display_name()),
            vec![Message::Info(format!(
                "  No `{}` executable on PATH",
                agent.name()
            ))],
            vec![
                NextStep::new(format!(
                    "Install {}, then run the command again:",
                    agent.display_name()
                ))
                .with_command(agent.install_hint()),
            ],
        ),
    }
}

/// Where to find the inference API address the command should use.
fn inference_address_steps() -> Vec<NextStep> {
    vec![
        NextStep::new("Pass its address with --inference-addr or DOTCORE_INFERENCE_ADDR"),
        NextStep::new("A route's Connect screen in the console shows the address"),
    ]
}

/// The copyable command that starts the agent on a named route.
fn pass_route_step(agent: CodingAgent) -> NextStep {
    NextStep::new("Pass one of these routes:")
        .with_command(format!("dotc code {} --model <route>", agent.name()))
}

/// Whether a status code means the manager judged the request itself, rather than failing to
/// carry it out.
fn refusal(code: Code) -> bool {
    matches!(
        code,
        Code::InvalidArgument
            | Code::NotFound
            | Code::AlreadyExists
            | Code::PermissionDenied
            | Code::FailedPrecondition
            | Code::OutOfRange
            | Code::Unauthenticated
    )
}

fn list_step(group: DeploymentGroup) -> NextStep {
    NextStep::new(format!("List the {}s:", group.noun())).with_command(group.list_command())
}

fn placed_deployments(node_name: &str, deployments: &[PlacedDeployment]) -> Typed {
    let count = deployments.len();
    let verdict = format!(
        "Can't remove {node_name}: it still runs {count} deployment{}",
        if count == 1 { "" } else { "s" }
    );
    let facts = vec![
        Message::Heading("Placed on this node".to_owned()),
        Message::Table {
            header: ["KIND", "NAME", "STATE"].map(str::to_owned).to_vec(),
            rows: deployments
                .iter()
                .map(|deployment| {
                    vec![
                        deployment.kind.to_string(),
                        deployment.name.clone(),
                        deployment.state.to_owned(),
                    ]
                })
                .collect(),
        },
    ];
    let next = vec![
        NextStep::new("Remove them in the console first (the site must be running), or"),
        NextStep::new("Drop them without cleaning up the node:").with_command(format!(
            "dotc node remove {} --forget-deployments",
            shell_word(node_name)
        )),
    ];
    (verdict, facts, next)
}

/// Quotes a word for a copyable command only when it needs it.
pub(crate) fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

pub(crate) fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use dotcore_site::{
        initial::input_store::InitialSiteWriteError,
        membership::{
            DeploymentKind, ManagerNodeRescanError, NodeLeaveError, NodeRemovalError,
            PlacedDeployment,
            join::{JoinTokenError, NodeFolderError, NodeJoinError},
        },
        repository::SiteRepositoryError,
        reset::transaction::SiteResetLockError,
    };
    use tonic::Status;

    use super::{Failure, chain_line};
    use crate::{
        management::{DeploymentGroup, ManagementError, Manager, ManagerAddress, call_failed},
        model::share::{ShareAddError, ShareAddOutcome},
        node::RejoinNameMismatch,
        reference::{Candidate, ReferenceError, ReferenceKind},
        terminal::{Message, NextStep},
    };

    fn placed() -> anyhow::Error {
        anyhow::Error::new(NodeRemovalError::PlacedDeployments {
            node_name: "gb10-host-2".to_owned(),
            deployments: vec![PlacedDeployment {
                kind: DeploymentKind::Model,
                id: "model-3eb5".to_owned(),
                name: "Gemma 4 E4B QAT".to_owned(),
                state: "present",
            }],
        })
        .context("cannot remove node \"gb10-host-2\"")
    }

    fn lines(failure: &Failure, verbose: bool) -> Vec<String> {
        failure
            .messages(verbose)
            .iter()
            .flat_map(Message::plain_lines)
            .collect()
    }

    #[test]
    fn placed_deployments_show_the_verdict_the_deployments_and_both_ways_forward() {
        let failure = Failure::from_error(&placed());

        assert_eq!(
            lines(&failure, false),
            [
                "✘ Can't remove gb10-host-2: it still runs 1 deployment",
                "Placed on this node",
                "  KIND   NAME             STATE",
                "  model  Gemma 4 E4B QAT  present",
                "Next",
                "  › Remove them in the console first (the site must be running), or",
                "  › Drop them without cleaning up the node:",
                "      dotc node remove gb10-host-2 --forget-deployments",
            ]
        );
    }

    #[test]
    fn verbose_adds_the_deduplicated_cause_chain_after_the_next_steps() {
        let lines = lines(&Failure::from_error(&placed()), true);

        assert_eq!(&lines[8], "Cause");
        assert_eq!(lines[9], "  cannot remove node \"gb10-host-2\"");
        assert!(lines[10].starts_with("  node \"gb10-host-2\" still has 1 deployment(s)"));
        assert_eq!(lines.len(), 11);
    }

    #[test]
    fn a_schema_mismatch_anywhere_in_the_chain_asks_for_a_reset() {
        let decode = serde_json::from_str::<u32>("\"text\"").expect_err("decode failure");
        let error = anyhow::Error::new(InitialSiteWriteError::DeploymentInspection(
            SiteRepositoryError::SchemaMismatch(decode),
        ))
        .context("site init failed");

        assert_eq!(
            Failure::from_error(&error).messages(false),
            [
                Message::Error(
                    "This site's saved files don't match this version of dotc".to_owned()
                ),
                Message::Next(vec![
                    NextStep::new("Reset the site (this deletes its state):")
                        .with_command("dotc site reset")
                ]),
            ]
        );
    }

    #[test]
    fn join_token_mistakes_name_the_command_that_prints_a_token() {
        let not_a_token = anyhow::Error::new(JoinTokenError::NotAToken)
            .context("the join token file holds an invalid token");
        let damaged = anyhow::Error::new(JoinTokenError::BadPayload("bad".to_owned()));

        assert_eq!(
            lines(&Failure::from_error(&not_a_token), false),
            [
                "✘ That isn't a join token",
                "Next",
                "  › Copy the whole token printed on the manager by:",
                "      dotc node add",
            ]
        );
        assert_eq!(
            lines(&Failure::from_error(&damaged), false)[0],
            "✘ The join token is not valid"
        );
    }

    #[test]
    fn an_intent_conflict_asks_for_replace() {
        let error = anyhow::Error::new(InitialSiteWriteError::IntentConflict);

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ This site already has a different configuration",
                "Next",
                "  › Replace it by adding --replace to the same command",
            ]
        );
    }

    #[test]
    fn a_running_node_stops_delete_and_leave_with_their_own_verdict() {
        let delete = anyhow::Error::new(SiteResetLockError::NodeRunning {
            site_root: "/x/node".into(),
        })
        .context("cannot delete the node folder at /x/node; stop the node server and retry");
        let leave = anyhow::Error::new(NodeLeaveError::NodeRunning {
            node_root: "/x/node".into(),
        })
        .context("cannot leave the site from /x/node");

        assert_eq!(
            lines(&Failure::from_error(&delete), false),
            [
                "✘ Can't delete /x/node: the node is running",
                "Next",
                "  › Stop the node server, then run the command again",
            ]
        );
        assert_eq!(
            lines(&Failure::from_error(&leave), false),
            [
                "✘ Can't leave the site from /x/node: the node is running",
                "Next",
                "  › Stop the node server, then run the command again",
            ]
        );
    }

    #[test]
    fn a_folder_of_another_site_or_trust_is_left_before_joining_as_a_new_node() {
        for (error, verdict) in [
            (
                NodeFolderError::OtherSite {
                    root: "/x/my node".into(),
                },
                "✘ /x/my node belongs to another site",
            ),
            (
                NodeFolderError::EarlierTrust {
                    root: "/x/my node".into(),
                },
                "✘ /x/my node belongs to an earlier trust of this site",
            ),
        ] {
            let error = anyhow::Error::new(error).context("cannot join again from /x/my node");

            assert_eq!(
                lines(&Failure::from_error(&error), false),
                [
                    verdict,
                    "Next",
                    "  › Leave that site on this machine:",
                    "      dotc node leave --site-dir '/x/my node'",
                    "  › Then, on the manager, get a new token to join as a new node:",
                    "      dotc node add",
                ]
            );
        }
    }

    #[test]
    fn a_refused_re_scan_shows_the_managers_reason_and_no_next_step() {
        let error = anyhow::Error::new(super::NodeRescanError::Refused {
            reason: "no re-scan is open for this node; start one before running the command again"
                .to_owned(),
        });

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ The site manager refused the replacement",
                "  no re-scan is open for this node; start one before running the command again",
            ]
        );
    }

    #[test]
    fn a_running_site_stops_re_scanning_its_own_manager_node() {
        let error = anyhow::Error::new(ManagerNodeRescanError::SiteRunning {
            site_root: "/x/site".into(),
        })
        .context("cannot re-scan the site at /x/site");

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ Can't re-scan this machine's manager node: the site at /x/site is running",
                "Next",
                "  › Stop this machine's site, then run this command again to re-scan its targets",
                "  › Start the site again once the re-scan reports its result",
            ]
        );
    }

    #[test]
    fn a_running_node_stops_a_join_again() {
        let error = anyhow::Error::new(NodeFolderError::NodeRunning {
            root: "/x/node".into(),
        })
        .context("cannot join again from /x/node");

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ Can't join again from /x/node: the node is running",
                "Next",
                "  › Stop the node server, then run the command again",
            ]
        );
    }

    #[test]
    fn a_manager_refusing_the_folder_asks_to_leave_and_join_as_a_new_node() {
        let refused = |error: fn(tonic::Status) -> NodeJoinError| {
            anyhow::Error::new(error(tonic::Status::failed_precondition("refused")))
                .context("node join failed")
        };

        assert_eq!(
            lines(
                &Failure::from_error(&refused(NodeJoinError::NodeNotDeclared)),
                false
            ),
            [
                "✘ The site no longer has this node",
                "Next",
                "  › Leave the site on this machine:",
                "      dotc node leave",
                "  › Then, on the manager, get a new token to join as a new node:",
                "      dotc node add",
            ]
        );
        assert_eq!(
            lines(
                &Failure::from_error(&refused(NodeJoinError::CertificateNotPinned)),
                false
            )[0],
            "✘ The site doesn't recognize this node's certificate"
        );
        assert_eq!(
            lines(
                &Failure::from_error(&refused(NodeJoinError::CertificateExpired)),
                false
            ),
            [
                "✘ This node's certificate has expired",
                "Next",
                "  › Remove the node on the manager:",
                "      dotc node remove <node name>",
                "  › Leave the site on this machine:",
                "      dotc node leave",
                "  › Then, on the manager, get a new token to join as a new node:",
                "      dotc node add",
            ]
        );
    }

    #[test]
    fn a_taken_private_port_names_the_port_the_address_and_the_flag() {
        let error = anyhow::Error::new(NodeJoinError::PrivateListener {
            address: "127.0.0.3:50053".parse().expect("address"),
            source: std::io::Error::from(std::io::ErrorKind::AddrInUse),
        })
        .context("node join failed");

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ Can't listen on private port 50053 at 127.0.0.3",
                "  address in use",
                "Next",
                "  › Free that port, or join with another --private-port",
            ]
        );
    }

    #[test]
    fn a_failed_folder_rewrite_asks_for_another_join_with_a_new_token() {
        let error = anyhow::Error::new(NodeJoinError::FolderRewrite {
            root: "/x/node".into(),
            source: NodeFolderError::Storage(anyhow::anyhow!("disk full")),
        })
        .context("node join failed");

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ The site recorded the node's new addresses, but its folder wasn't updated",
                "  /x/node",
                "Next",
                "  › On the manager, get a new token to join again:",
                "      dotc node add",
            ]
        );
    }

    #[test]
    fn a_folder_rewrite_that_may_not_be_durable_asks_for_another_join() {
        let error = anyhow::Error::new(NodeJoinError::FolderRewriteUncertain {
            root: "/x/node".into(),
            source: NodeFolderError::RewriteUncertain(anyhow::anyhow!("sync failed")),
        })
        .context("node join failed");

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ The site recorded the node's new addresses, but the folder update may not be durable",
                "  /x/node",
                "Next",
                "  › On the manager, get a new token to join again:",
                "      dotc node add",
            ]
        );
    }

    #[test]
    fn a_folder_certificate_outside_its_validity_gets_its_own_next_steps() {
        let expired = anyhow::Error::new(NodeFolderError::CertificateExpired {
            root: "/x/node".into(),
        })
        .context("cannot join again from /x/node");
        let early = anyhow::Error::new(NodeFolderError::CertificateNotYetValid {
            root: "/x/node".into(),
        })
        .context("cannot join again from /x/node");
        let refused_early = anyhow::Error::new(NodeJoinError::CertificateNotYetValid(
            tonic::Status::failed_precondition("refused"),
        ))
        .context("node join failed");

        assert_eq!(
            lines(&Failure::from_error(&expired), false),
            [
                "✘ This node's certificate has expired",
                "Next",
                "  › Remove the node on the manager:",
                "      dotc node remove <node name>",
                "  › Leave the site on this machine:",
                "      dotc node leave",
                "  › Then, on the manager, get a new token to join as a new node:",
                "      dotc node add",
            ]
        );
        for error in [early, refused_early] {
            assert_eq!(
                lines(&Failure::from_error(&error), false),
                [
                    "✘ This node's certificate is not valid yet",
                    "Next",
                    "  › Check the clocks of this machine and the manager, then join again",
                ]
            );
        }
    }

    #[test]
    fn a_name_that_is_not_the_folders_node_asks_to_drop_the_flag() {
        let error = anyhow::Error::new(RejoinNameMismatch {
            name: "other".to_owned(),
            root: "/x/node".into(),
        });

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ other is not the node in /x/node",
                "Next",
                "  › Join again without --name, or with the name the node was added under",
            ]
        );
    }

    #[test]
    fn a_removed_node_server_start_names_the_leave_and_join_commands() {
        let error = anyhow::Error::new(dotcore::composition::CompositionError::RemovedFromSite)
            .context("server start failed");

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ This node is no longer a member of its site",
                "Next",
                "  › Clean up its folder and workloads on this machine:",
                "      dotc node leave",
                "  › Then get a new join command from the site (the console, or on the manager):",
                "      dotc node add",
                "  › Run the join command it prints on this machine:",
                "      dotc node join",
            ]
        );
    }

    #[test]
    fn an_unmapped_failure_shows_its_outer_message_its_root_cause_and_the_verbose_hint() {
        let error = anyhow::anyhow!("connection refused").context("server start failed");

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ Server start failed",
                "  connection refused",
                "Next",
                "  › Details: rerun with --verbose",
            ]
        );
        let single = anyhow::anyhow!("no such directory");
        assert_eq!(
            lines(&Failure::from_error(&single), false),
            ["✘ No such directory"]
        );
    }

    #[test]
    fn the_plain_line_drops_repeated_causes_but_keeps_hinted_ones() {
        let error = anyhow::anyhow!("inner text").context("inner text: more");

        assert_eq!(chain_line(&error), "inner text: more");
    }

    #[test]
    fn an_unreachable_manager_names_the_address_and_how_to_start_or_point_at_it() {
        let (address, error) = unreachable_manager();
        let failure = Failure::from_error(&error.context("cannot list model deployments"));
        let verdict = format!("✘ Can't reach the manager at http://{address}");
        let layout = [
            verdict.as_str(),
            "Next",
            "  › Start the site manager:",
            "      dotcore",
            "  › Or pass its address with --manager or DOTCORE_MANAGEMENT_ADDR",
        ];

        assert_eq!(lines(&failure, false), layout);
        let verbose = lines(&failure, true);
        assert_eq!(verbose[..5], layout);
        assert_eq!(
            verbose[5..],
            [
                "Cause".to_owned(),
                "  cannot list model deployments".to_owned(),
                format!("  cannot reach the manager at http://{address}"),
                "  transport error".to_owned(),
                "  tcp connect error".to_owned(),
                format!(
                    "  {}",
                    std::io::Error::from_raw_os_error(libc::ECONNREFUSED)
                ),
            ]
        );
    }

    #[test]
    fn a_share_add_leads_with_what_became_of_the_model_and_exits_69_without_a_manager() {
        let (address, error) = unreachable_manager();
        let unreachable = Failure::from_error(&anyhow::Error::new(ShareAddError::new(
            ShareAddOutcome::ManagerUnreachable,
            error,
        )));
        let refused = Failure::from_error(&anyhow::Error::new(ShareAddError::new(
            ShareAddOutcome::NotAdded,
            call_failed(DeploymentGroup::Model, "add a friend's model")(
                Status::failed_precondition("The share was revoked"),
            )
            .into(),
        )));

        assert_eq!(
            (lines(&unreachable, false), unreachable.exit_code()),
            (
                vec![
                    "✘ The friend's model was not added: no site manager answered".to_owned(),
                    format!("  Can't reach the manager at http://{address}"),
                    "Next".to_owned(),
                    "  › Start the site manager:".to_owned(),
                    "      dotcore".to_owned(),
                    "  › Or pass its address with --manager or DOTCORE_MANAGEMENT_ADDR".to_owned(),
                ],
                69
            )
        );
        assert_eq!(
            (lines(&refused, false), refused.exit_code()),
            (
                vec![
                    "✘ The friend's model was not added".to_owned(),
                    "  The manager refused to add a friend's model".to_owned(),
                    "  The share was revoked".to_owned(),
                    "Next".to_owned(),
                    "  › Add it in the console instead: Models > Catalog, Add from a friend"
                        .to_owned(),
                ],
                1
            )
        );
    }

    #[test]
    fn an_unreachable_manager_plain_line_carries_the_hint() {
        let (address, error) = unreachable_manager();

        assert_eq!(
            chain_line(&error),
            format!(
                "cannot reach the manager at http://{address}; start it with `dotcore` \
                 or pass its address with --manager: transport error: tcp connect error: \
                 {}",
                std::io::Error::from_raw_os_error(libc::ECONNREFUSED)
            )
        );
    }

    #[test]
    fn a_failed_precondition_shows_the_manager_message_without_a_next_step() {
        let error = anyhow::Error::new(call_failed(DeploymentGroup::Model, "pause Gemma")(
            Status::failed_precondition(
                "model lifecycle operation is not valid for the current state",
            ),
        ));
        let failure = Failure::from_error(&error);
        let layout = [
            "✘ The manager refused to pause Gemma",
            "  model lifecycle operation is not valid for the current state",
        ];

        assert_eq!(lines(&failure, false), layout);
        assert_eq!(
            lines(&failure, true),
            [
                &layout[..],
                &[
                    "Cause",
                    "  cannot pause Gemma: the manager returned FailedPrecondition: model \
                     lifecycle operation is not valid for the current state",
                ],
            ]
            .concat()
        );
        assert_eq!(
            chain_line(&error),
            "cannot pause Gemma: the manager returned FailedPrecondition: model lifecycle \
             operation is not valid for the current state"
        );
    }

    #[test]
    fn a_not_found_status_lists_the_deployments() {
        let error = anyhow::Error::new(call_failed(DeploymentGroup::Application, "resume Notes")(
            Status::not_found("application deployment was not found"),
        ))
        .context("cannot resume Notes");
        let failure = Failure::from_error(&error);
        let layout = [
            "✘ The manager refused to resume Notes",
            "  application deployment was not found",
            "Next",
            "  › List the application deployments:",
            "      dotc application list",
        ];

        assert_eq!(lines(&failure, false), layout);
        assert_eq!(
            lines(&failure, true),
            [
                &layout[..],
                &[
                    "Cause",
                    "  cannot resume Notes",
                    "  cannot resume Notes: the manager returned NotFound: application \
                     deployment was not found",
                ],
            ]
            .concat()
        );
    }

    #[test]
    fn a_status_the_manager_could_not_carry_out_reads_as_cannot() {
        let error = anyhow::Error::new(call_failed(DeploymentGroup::Model, "pause Gemma")(
            Status::unavailable("Model lifecycle outcome is uncertain."),
        ));

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ Can't pause Gemma",
                "  Model lifecycle outcome is uncertain."
            ]
        );
    }

    #[test]
    fn an_unaccepted_lifecycle_request_shows_the_returned_desired_state() {
        let error = anyhow::Error::new(ManagementError::NotAccepted {
            action: "pause Gemma".to_owned(),
            desired: "Present".to_owned(),
        });

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ The manager did not accept the request to pause Gemma",
                "  Its desired state is Present",
            ]
        );
    }

    #[test]
    fn unknown_and_ambiguous_references_point_at_the_list_or_the_candidates() {
        let candidate = |id: &str, name: &str| Candidate {
            id: id.to_owned(),
            name: name.to_owned(),
        };
        let unknown = anyhow::Error::new(ReferenceError::Unknown {
            kind: ReferenceKind::Deployment(DeploymentGroup::Model),
            reference: "gemma".to_owned(),
            known: vec![candidate("qwen3-8-27b-3cfmn", "Qwen 3.8 27B")],
        });
        let ambiguous = anyhow::Error::new(ReferenceError::Ambiguous {
            kind: ReferenceKind::Deployment(DeploymentGroup::Model),
            reference: "qwen".to_owned(),
            matches: vec![
                candidate("qwen3-8-27b-3cfmn", "Qwen 3.8 27B"),
                candidate("qwen3-8-8b-7tq2m", "Qwen 3.8 8B"),
            ],
        });
        let unknown_node = anyhow::Error::new(ReferenceError::Unknown {
            kind: ReferenceKind::Node,
            reference: "gpu9".to_owned(),
            known: vec![
                candidate("node-00aa", "gpu1"),
                candidate("node-00bb", "gpu2"),
            ],
        });
        let ambiguous_route = anyhow::Error::new(ReferenceError::Ambiguous {
            kind: ReferenceKind::Route,
            reference: "co".to_owned(),
            matches: vec![candidate("code", "code"), candidate("coder", "coder")],
        });

        assert_eq!(
            lines(&Failure::from_error(&unknown), true),
            [
                "✘ No model deployment matches gemma",
                "Next",
                "  › List the model deployments:",
                "      dotc model list",
                "Cause",
                "  no model deployment matches \"gemma\"",
            ]
        );
        assert_eq!(
            chain_line(&unknown),
            "no model deployment matches \"gemma\"; see `dotc model list`"
        );
        assert_eq!(
            lines(&Failure::from_error(&ambiguous), false),
            [
                "✘ 2 model deployments match qwen",
                "  ID                 NAME",
                "  qwen3-8-27b-3cfmn  Qwen 3.8 27B",
                "  qwen3-8-8b-7tq2m   Qwen 3.8 8B",
                "Next",
                "  › Pass one of these ids instead",
            ]
        );
        assert_eq!(
            chain_line(&ambiguous),
            "2 model deployments match \"qwen\": qwen3-8-27b-3cfmn (Qwen 3.8 27B), \
             qwen3-8-8b-7tq2m (Qwen 3.8 8B); pass one of the ids instead"
        );
        assert_eq!(
            lines(&Failure::from_error(&unknown_node), false),
            [
                "✘ No node matches gpu9",
                "  ID         NAME",
                "  node-00aa  gpu1",
                "  node-00bb  gpu2",
                "Next",
                "  › Pass one of these ids instead",
            ]
        );
        assert_eq!(
            chain_line(&unknown_node),
            "no node matches \"gpu9\"; known nodes: node-00aa (gpu1), node-00bb (gpu2)"
        );
        assert_eq!(
            lines(&Failure::from_error(&ambiguous_route), false),
            [
                "✘ 2 inference routes match co",
                "  NAME",
                "  code",
                "  coder",
                "Next",
                "  › Pass one of these names instead",
            ]
        );
        assert_eq!(
            chain_line(&ambiguous_route),
            "2 inference routes match \"co\": code, coder; pass one of the names instead"
        );
    }

    #[test]
    fn an_unknown_route_lists_the_ready_routes_to_pass_instead() {
        let error = anyhow::Error::new(crate::code::CodeError::UnknownRoute {
            agent: crate::code::CodingAgent::Pi,
            name: "draft".to_owned(),
            ready: vec!["chat".to_owned(), "code".to_owned()],
        });

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ No ready inference route matches draft",
                "  chat",
                "  code",
                "Next",
                "  › Pass one of these routes:",
                "      dotc code pi --model <route>",
                "  › Or wait for its model to be ready",
            ]
        );
    }

    #[test]
    fn a_refused_route_listing_says_where_to_find_the_address() {
        let error = anyhow::Error::new(crate::code::CodeError::InferenceRefused {
            address: "10.0.0.5:50052".parse().expect("address"),
            status: 503,
        });

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ The inference API at http://10.0.0.5:50052 answered with status 503",
                "Next",
                "  › Pass its address with --inference-addr or DOTCORE_INFERENCE_ADDR",
                "  › A route's Connect screen in the console shows the address",
            ]
        );
    }

    /// Connects to a loopback port nothing listens on and returns its address and the failure.
    fn unreachable_manager() -> (std::net::SocketAddr, anyhow::Error) {
        let reserved = dotcore::testing::reserve_port();
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], reserved.port()));
        let manager = address
            .to_string()
            .parse::<ManagerAddress>()
            .expect("loopback address");
        let error = crate::build_runtime()
            .expect("test runtime")
            .block_on(Manager::connect(&manager))
            .expect_err("nothing listens on the port");
        (address, anyhow::Error::new(error))
    }

    #[test]
    fn node_names_with_spaces_are_quoted_in_copyable_commands() {
        let error = anyhow::Error::new(NodeRemovalError::PlacedDeployments {
            node_name: "Worker two".to_owned(),
            deployments: Vec::new(),
        });

        assert!(
            lines(&Failure::from_error(&error), false)
                .contains(&"      dotc node remove 'Worker two' --forget-deployments".to_owned())
        );
    }

    fn unresolvable_node_host(host: &str) -> anyhow::Error {
        anyhow::Error::new(
            dotcore::composition::CompositionError::UnresolvableNodeHost {
                host: dotcore_domain::SiteNodeHost::parse(host).expect("host"),
                source: dotcore_domain::HostResolutionError::Lookup {
                    host: host.to_owned(),
                    source: std::io::Error::other("failed to lookup address information"),
                },
            },
        )
        .context("server start failed")
    }

    #[test]
    fn an_unresolvable_node_host_asks_to_start_its_network_or_reset_the_host() {
        let error = unresolvable_node_host("gpu1.example.ts.net");

        assert_eq!(
            lines(&Failure::from_error(&error), false),
            [
                "✘ Can't resolve the node host gpu1.example.ts.net",
                "  failed to lookup address information",
                "Next",
                "  › Start the network that provides it, then start the server again",
                "  › Or reset the site with another host (this deletes its state):",
                "      dotc site reset --host <host>",
            ]
        );
        assert_eq!(
            chain_line(&error),
            "server start failed: cannot resolve the node host gpu1.example.ts.net; start \
             the network that provides it and start the server again, or reset the site with \
             another node host using `dotc site reset --host`: could not resolve host name \
             gpu1.example.ts.net; check that the network providing it is up: failed to \
             lookup address information"
        );
    }
}
