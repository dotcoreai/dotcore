//! The node's re-scan command: scans this machine again and replaces the node's whole target set.
//!
//! It runs on a joined node folder, which proposes the replacement to the site manager, or on the
//! site folder, which re-scans the manager node in place. Both show the change, ask the operator to
//! confirm it and report the restart it needs, as text or as one YAML document; a failure leaves the
//! node with the targets it had.

use std::path::Path;

use anyhow::Context;
use clap::Args;
use dotcore::model::engine::declaration_validator;
use dotcore_domain::diagnostic::diagnostic_chain;
use dotcore_proto::dotcore::site::v1::ExecutionTarget;
use dotcore_site::{
    SITE_FILE,
    initial::{
        probe::{InitialSiteOffer, InitialSiteProbeError},
        request::{InitialApplicationRuntime, InitialSiteRequest},
        validation::SiteInputBundleValidator,
    },
    membership::{
        GpuChoices, ManagerNodeRescan, ManagerNodeRescanError, ManagerRescanOutcome, NodeRescan,
        NodeRescanError, NodeRescanOutcome, RescanCapability, RescanClassification,
        RescanCommitError, RescanError, RescanInstallError, RescanReplacement, RescanScan,
    },
};

use serde::Serialize;

use super::{Notices, lend};
use crate::{
    RootPathArgs,
    output::{LazyTerminal, OutputFormat, require_consent, write_yaml},
    site::system_initial_site_prober,
    terminal::{ConfirmPrompt, Message, MultiSelectPrompt, PromptError, SelectItem, Terminal},
};

/// Arguments of `dotc node rescan`.
#[derive(Debug, Args)]
pub struct NodeRescanArgs {
    /// Replace the targets without showing and confirming them first.
    #[arg(long)]
    pub yes: bool,
}

/// Shown after a joined node sends its proposal, while the manager's operator decides.
const APPROVAL_NOTICE: &str = "Waiting for approval on the manager...";

/// Stated after a replacement the site recorded durably, which the node serves under only once its
/// server starts again.
const RESTART_NOTICE: &str =
    "This node serves under its replacement targets once its server starts again.";

/// Re-scans this machine and replaces the target set of the node this folder belongs to: a joined
/// node through its site manager, the manager node of a site through the site itself.
pub(crate) async fn node_rescan(
    paths: &RootPathArgs,
    arguments: NodeRescanArgs,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let site_dir = paths.site_dir()?;
    require_consent(
        arguments.yes,
        format,
        "re-scanning a node's targets shows the replacement and needs a terminal; run in a terminal or pass --yes to replace them without confirmation",
        "re-scanning a node's targets needs confirmation, which --yaml never asks for; pass --yes to replace them without confirmation",
    )?;

    // YAML output never touches the terminal: nothing is asked and warnings go to stderr.
    let mut lazy_terminal = LazyTerminal::new();
    let terminal: Option<&mut dyn Terminal> = match format {
        OutputFormat::Human => Some(&mut lazy_terminal),
        OutputFormat::Yaml => None,
    };

    // A site folder holds the site itself, so its own manager node is re-scanned here; a node
    // folder belongs to a joined node, which proposes its replacement to its site manager.
    if site_dir.join(SITE_FILE).is_file() {
        return rescan_manager_node(&site_dir, arguments.yes, format, terminal).await;
    }
    rescan_joined_node(&site_dir, arguments.yes, format, terminal).await
}

/// Re-scans a joined node and installs what its site manager records.
async fn rescan_joined_node(
    site_dir: &Path,
    unattended: bool,
    format: OutputFormat,
    mut terminal: Option<&mut dyn Terminal>,
) -> anyhow::Result<()> {
    // Nothing the proposal carries may come from a copy read earlier, so the folder is re-read and
    // re-validated here, under the node's custody lock, which refuses a running node server.
    let node = NodeRescan::open(site_dir).map_err(|error| {
        anyhow::Error::new(error)
            .context(format!("cannot re-scan the node at {}", site_dir.display()))
    })?;
    let request = node.scan_request();
    let offer = probe_machine(&request).await;
    let selection = pick_gpus(
        node.gpu_choices(&offer.report),
        unattended,
        lend(&mut terminal),
    )?;
    let scan = node
        .scan(&offer.report, selection.as_deref())
        .context("scan this machine's replacement targets")?;
    let classification = RescanClassification::classify(node.committed_targets(), &scan.targets);

    present(
        &Review::joined_node(&node),
        &classification,
        &scan,
        &offer,
        docker_absent(&request, &offer, node.committed_targets()),
        unattended,
        lend(&mut terminal),
    )?;

    let site_id = node.site_id().to_owned();
    let node_id = node.node_id().to_owned();
    let outcome = node
        .propose(scan.targets.clone())
        .await
        .map_err(|error| joined_node_failure(error, &node_id))?;
    let outcome_report = match outcome {
        NodeRescanOutcome::Installed { restart_required } => Report::installed(restart_required),
        NodeRescanOutcome::Unchanged => Report::unchanged(),
    };
    report(
        &outcome_report,
        RescannedDocument::new(&outcome_report, site_id, node_id, scan.targets),
        format,
        lend(&mut terminal),
    )
}

/// Re-scans the manager node of the site this folder holds and records what the operator confirms.
async fn rescan_manager_node(
    site_dir: &Path,
    unattended: bool,
    format: OutputFormat,
    mut terminal: Option<&mut dyn Terminal>,
) -> anyhow::Result<()> {
    // The site is held from planning through the write, so a running site manager, or another site
    // command writing the site, is refused before anything is read.
    let rescan = ManagerNodeRescan::open(
        site_dir,
        &SiteInputBundleValidator::new(
            declaration_validator(),
            dotcore::model::site_declaration_rules(),
        ),
    )
    .map_err(|error| {
        anyhow::Error::new(error)
            .context(format!("cannot re-scan the site at {}", site_dir.display()))
    })?;
    let request = rescan.scan_request();
    let offer = probe_machine(&request).await;
    let selection = pick_gpus(
        rescan.gpu_choices(&offer.report),
        unattended,
        lend(&mut terminal),
    )?;
    let scan = rescan
        .scan(&offer.report, selection.as_deref())
        .context("scan this machine's replacement targets")?;
    let site_id = rescan.site_id().to_owned();
    let node_id = rescan.node_id().to_owned();

    // The replacement is derived and validated against the site before the operator is asked, so a
    // deployment guard refusal or an invalid replacement never reaches a confirmation prompt.
    let plan: RescanReplacement = rescan
        .plan(scan.targets.clone())
        .map_err(|error| manager_node_failure(error, &node_id))?;
    present(
        &Review::manager_node(&rescan),
        plan.classification(),
        &scan,
        &offer,
        docker_absent(&request, &offer, rescan.committed_targets()),
        unattended,
        lend(&mut terminal),
    )?;

    let outcome = rescan
        .commit(&plan)
        .map_err(|error| manager_node_failure(error, &node_id))?;
    let outcome_report = match outcome {
        ManagerRescanOutcome::Recorded => Report::recorded(),
        ManagerRescanOutcome::Unchanged => Report::unchanged(),
    };
    report(
        &outcome_report,
        RescannedDocument::new(&outcome_report, site_id, node_id, scan.targets),
        format,
        lend(&mut terminal),
    )
}

/// What a re-scan reports, and whether the node still owes the restart it serves under.
struct Report {
    outcome: &'static str,
    summary: &'static str,
    restart_required: bool,
}

impl Report {
    /// The site recorded the replacement and this joined node installed it.
    fn installed(restart_required: bool) -> Self {
        Self {
            outcome: "installed",
            summary: "The site recorded the replacement and this node installed it.",
            restart_required,
        }
    }

    /// The site recorded the replacement in its own declaration, on this machine.
    fn recorded() -> Self {
        Self {
            outcome: "recorded",
            summary: "The site recorded the replacement in its own declaration.",
            restart_required: true,
        }
    }

    /// The whole projection needs no bytes, on either path.
    fn unchanged() -> Self {
        Self {
            outcome: "unchanged",
            summary: "The node's targets are unchanged: nothing was written and no restart is needed.",
            restart_required: false,
        }
    }
}

/// The YAML document of a finished re-scan: the node, what the re-scan did, and the node's targets
/// after it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RescannedDocument {
    outcome: &'static str,
    site_id: String,
    node_id: String,
    restart_required: bool,
    targets: Vec<ExecutionTarget>,
}

impl RescannedDocument {
    fn new(
        report: &Report,
        site_id: String,
        node_id: String,
        targets: Vec<ExecutionTarget>,
    ) -> Self {
        Self {
            outcome: report.outcome,
            site_id,
            node_id,
            restart_required: report.restart_required,
            targets,
        }
    }
}

/// Probes this machine for every capability a node can offer; one the machine lacks or can't use is
/// left out of the report rather than failing the re-scan.
async fn probe_machine(request: &InitialSiteRequest) -> InitialSiteOffer {
    system_initial_site_prober().probe_offered(request).await
}

/// What the operator reviews before a replacement, whichever path re-scans the node.
struct Review {
    /// Names the node whose targets change and the site it belongs to.
    heading: String,

    /// Label and path of the folder the committed targets were read from.
    folder: (&'static str, String),

    /// Shown when the scan found the whole projection unchanged.
    unchanged: &'static str,

    /// Asked before the replacement goes ahead.
    confirm: &'static str,

    /// Shown after the confirmation while a joined node waits for its manager to decide; a manager
    /// node records its own replacement, so it waits for nothing.
    notice: Option<&'static str>,
}

impl Review {
    fn joined_node(node: &NodeRescan) -> Self {
        Self {
            heading: format!(
                "Node {} of site {} re-scans its targets",
                node.node_id(),
                node.site_id()
            ),
            folder: ("node folder", node.node_root().display().to_string()),
            unchanged: "The scan found this node's targets unchanged; the site manager confirms \
                        that, writes nothing and no restart is needed.",
            confirm: "Propose this replacement to the site manager?",
            notice: Some(APPROVAL_NOTICE),
        }
    }

    fn manager_node(rescan: &ManagerNodeRescan) -> Self {
        Self {
            heading: format!(
                "Manager node {} of site {} re-scans its targets",
                rescan.node_id(),
                rescan.site_id()
            ),
            folder: ("site folder", rescan.site_root().display().to_string()),
            unchanged: "The scan found this node's targets unchanged: nothing is written and no \
                        restart is needed.",
            confirm: "Replace this node's targets in the site?",
            notice: None,
        }
    }
}

/// Tells the operator what the machine can't offer, then asks to confirm the replacement unless the
/// run is unattended. The warnings come first so nothing is confirmed without having been shown.
fn present(
    review_of: &Review,
    classification: &RescanClassification,
    scan: &RescanScan,
    offer: &InitialSiteOffer,
    docker_absent: bool,
    unattended: bool,
    mut terminal: Option<&mut dyn Terminal>,
) -> anyhow::Result<()> {
    warn_unavailable(scan, offer, docker_absent, lend(&mut terminal))?;
    if !unattended {
        review(review_of, classification, lend(&mut terminal))?;
    }
    Ok(())
}

/// Asks which NVIDIA GPUs the node runs models on, starting from the ones it already uses, and
/// returns the answer; `None` keeps the scan's own starting choice. There is nothing to ask when
/// the machine offers at most one GPU or nobody is there to answer.
fn pick_gpus(
    choices: Option<GpuChoices>,
    unattended: bool,
    terminal: Option<&mut dyn Terminal>,
) -> anyhow::Result<Option<Vec<String>>> {
    let Some(choices) = choices else {
        return Ok(None);
    };
    let Some(terminal) = terminal else {
        return Ok(None);
    };
    if unattended || choices.kept.len() + choices.new.len() < 2 {
        return Ok(None);
    }

    let offered = choices.kept.iter().chain(&choices.new).collect::<Vec<_>>();
    let preselected = choices.preselected();
    let items = offered.iter().map(|selector| {
        let note = if choices.kept.contains(selector) {
            "this node already uses it"
        } else {
            "new on this machine"
        };
        SelectItem::new(selector.as_str()).with_description(note)
    });
    let checked = offered
        .iter()
        .enumerate()
        .filter(|(_, selector)| preselected.contains(selector))
        .map(|(index, _)| index);
    let prompt =
        MultiSelectPrompt::new("NVIDIA GPUs to run models on", items).with_checked(checked);
    let picked = terminal.multi_select(&prompt)?;
    Ok(Some(
        picked
            .into_iter()
            .map(|index| offered[index].clone())
            .collect(),
    ))
}

/// Shows what the node would replace, and asks the operator to confirm it.
fn review(
    review: &Review,
    classification: &RescanClassification,
    mut terminal: Option<&mut dyn Terminal>,
) -> anyhow::Result<()> {
    {
        let mut notices = Notices::new(lend(&mut terminal));
        notices.info(Message::Heading(review.heading.clone()))?;
        notices.info(Message::KeyValues(vec![(
            review.folder.0.to_owned(),
            review.folder.1.clone(),
        )]))?;
        notices.info(Message::Heading("Proposed targets".to_owned()))?;
        notices.info(Message::KeyValues(vec![
            (
                "unchanged".to_owned(),
                target_names(&classification.unchanged),
            ),
            ("changed".to_owned(), target_names(&classification.changed)),
            ("added".to_owned(), target_names(&classification.added)),
            ("removed".to_owned(), target_names(&classification.removed)),
        ]))?;
        if classification.changed.is_empty()
            && classification.added.is_empty()
            && classification.removed.is_empty()
        {
            notices.info(Message::Info(review.unchanged.to_owned()))?;
        }
    }
    let Some(terminal) = terminal else {
        return Ok(());
    };
    if !terminal.confirm(&ConfirmPrompt::new(review.confirm, false))? {
        return Err(PromptError::Cancelled.into());
    }
    if let Some(notice) = review.notice {
        Notices::new(Some(terminal)).info(Message::Info(notice.to_owned()))?;
    }
    Ok(())
}

/// Returns whether the scan looked for Docker applications, found no Docker at all, and the node
/// has no Docker application target to report unavailable instead. Other absent capabilities are
/// normal on a host and stay unnamed.
fn docker_absent(
    request: &InitialSiteRequest,
    offer: &InitialSiteOffer,
    committed: &[ExecutionTarget],
) -> bool {
    request
        .applications()
        .contains(&InitialApplicationRuntime::Docker)
        && offer.report.docker().is_none()
        && !offer
            .unusable
            .iter()
            .any(|error| matches!(error, InitialSiteProbeError::DockerUnavailable(_)))
        && !committed.iter().any(|target| {
            RescanCapability::of(target) == Some(RescanCapability::DockerApplications)
        })
}

/// Reports each capability this machine no longer offers, whose targets stay as declared, each one
/// present here but unusable, with why, so no target is added or refreshed for it, and an absent
/// Docker, which is the one absence worth naming.
fn warn_unavailable(
    scan: &RescanScan,
    offer: &InitialSiteOffer,
    docker_absent: bool,
    mut terminal: Option<&mut dyn Terminal>,
) -> anyhow::Result<()> {
    let mut notices = Notices::new(lend(&mut terminal));
    if docker_absent {
        notices.warn(&format!(
            "Docker isn't reachable at {}, so the re-scan offers no app target.",
            dotcore_domain::docker::local_endpoint()
        ))?;
    }
    for error in &offer.unusable {
        notices.warn(&format!(
            "This machine has a capability it can't use, so the re-scan offers no target for it: {}",
            diagnostic_chain(error)
        ))?;
    }
    for (capability, targets) in &scan.unavailable {
        notices.warn(&format!(
            "This machine no longer offers {}; its {} {} kept as declared and report unavailable: {}",
            capability.label(),
            targets.len(),
            if targets.len() == 1 {
                "target stays"
            } else {
                "targets stay"
            },
            target_names(targets),
        ))?;
    }
    Ok(())
}

/// Reports what the re-scan left: one YAML document, or the outcome followed by the restart the node
/// still owes, which is stated only for a replacement the site recorded durably.
fn report(
    report: &Report,
    document: RescannedDocument,
    format: OutputFormat,
    mut terminal: Option<&mut dyn Terminal>,
) -> anyhow::Result<()> {
    if format == OutputFormat::Yaml {
        return write_yaml(&document);
    }
    let mut notices = Notices::new(lend(&mut terminal));
    notices.success(report.summary)?;
    if report.restart_required {
        notices.notice(RESTART_NOTICE)?;
    }
    Ok(())
}

/// Names the targets of one classification group, in the order the scan produced them.
fn target_names(targets: &[ExecutionTarget]) -> String {
    if targets.is_empty() {
        return "none".to_owned();
    }
    targets
        .iter()
        .map(|target| target.display_name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Adds what a failed joined-node re-scan left behind, so the operator knows whether the site
/// recorded anything and whether this node installed it.
fn joined_node_failure(error: NodeRescanError, node_id: &str) -> anyhow::Error {
    let context = match &error {
        NodeRescanError::NotDeclared { .. } => format!(
            "node {node_id} is no longer declared in this site; its targets were not replaced"
        ),
        NodeRescanError::Refused { .. } => format!(
            "the site manager refused the replacement for {node_id}; nothing was written on either side"
        ),
        NodeRescanError::OutcomeUnknown { .. } => format!(
            "the site may or may not have recorded the replacement for {node_id}; this node installed nothing"
        ),
        NodeRescanError::Unreachable { .. } => format!(
            "the site manager was not reached, so no replacement was sent for {node_id}; this node keeps the targets it had"
        ),
        NodeRescanError::Install(RescanInstallError::WriteUncertain { node_root, .. }) => format!(
            "the site recorded the replacement for {node_id}, but installing it in {} may not have completed",
            node_root.display()
        ),
        NodeRescanError::Install(_) => format!(
            "the site recorded the replacement for {node_id}, but this node did not install it and keeps the targets it had; run the re-scan again"
        ),
        _ => format!("the re-scan of {node_id} stopped before this node changed its targets"),
    };
    anyhow::Error::new(error).context(context)
}

/// Adds what a failed manager-node re-scan left behind, so the operator knows whether the site
/// recorded the replacement or kept the declaration it had.
fn manager_node_failure(error: ManagerNodeRescanError, node_id: &str) -> anyhow::Error {
    let context = match &error {
        ManagerNodeRescanError::Refused(RescanError::DeploymentGuard { .. }) => format!(
            "the replacement for {node_id} was refused because it would change or remove targets \
             that carry deployments; the site kept the targets it had",
        ),
        ManagerNodeRescanError::Refused(_) => {
            format!("the replacement for {node_id} was refused; the site kept the targets it had")
        }
        ManagerNodeRescanError::Commit(RescanCommitError::OutcomeUncertain(_)) => {
            format!("the site may or may not have recorded the replacement for {node_id}")
        }
        ManagerNodeRescanError::Commit(_) => format!(
            "the site could not record the replacement for {node_id}; it kept the targets it had",
        ),
        _ => format!("the re-scan of {node_id} stopped before the site changed its targets"),
    };
    anyhow::Error::new(error).context(context)
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::site::v1::{
        ApplicationRuntimeBinding, DockerApplicationRuntimeAdapter, ExecutionTarget,
        application_runtime_binding, execution_target,
    };
    use dotcore_site::{
        initial::{
            probe::{InitialSiteOffer, InitialSiteProbeError, InitialSiteProbeReport},
            request::{InitialApplicationRuntime, InitialSiteRequest},
        },
        membership::{GpuChoices, RescanCapability, RescanClassification, RescanScan},
    };

    use super::{
        ManagerNodeRescanError, RESTART_NOTICE, Report, RescanCommitError, RescannedDocument,
        Review, docker_absent, manager_node_failure, pick_gpus, present, report,
    };
    use crate::{
        output::OutputFormat,
        terminal::{Message, ScriptedAnswer, ScriptedPrompt, ScriptedTerminal},
    };

    fn selector(index: usize) -> String {
        format!("nvidia.com/gpu=gpu{index}")
    }

    fn choices(kept: &[usize], new: &[usize]) -> GpuChoices {
        GpuChoices {
            kept: kept.iter().copied().map(selector).collect(),
            vanished: Vec::new(),
            new: new.iter().copied().map(selector).collect(),
        }
    }

    /// The GPUs a node already uses are checked and new ones are not, and the picked indices map
    /// back to the selectors the operator saw.
    #[test]
    fn the_gpu_prompt_starts_from_the_gpus_the_node_uses_and_returns_the_picked_ones() {
        let mut terminal = ScriptedTerminal::interactive([ScriptedAnswer::MultiSelect(vec![0, 2])]);

        let picked = pick_gpus(Some(choices(&[1], &[0, 2])), false, Some(&mut terminal))
            .expect("pick the GPUs");

        // Kept GPUs come first, then new ones: gpu1, gpu0, gpu2.
        assert_eq!(picked, Some(vec![selector(1), selector(2)]));
        let [ScriptedPrompt::MultiSelect(prompt)] = terminal.prompts() else {
            panic!(
                "expected one multi-select prompt, saw {:?}",
                terminal.prompts()
            );
        };
        assert_eq!(
            prompt.checked().iter().copied().collect::<Vec<_>>(),
            vec![0]
        );
        assert_eq!(prompt.items().len(), 3);
    }

    /// With one GPU, no GPUs, or nobody to ask, the scan keeps its own starting choice.
    #[test]
    fn nothing_is_asked_when_there_is_no_choice_to_make() {
        let mut terminal = ScriptedTerminal::interactive([]);

        assert_eq!(
            pick_gpus(Some(choices(&[0], &[])), false, Some(&mut terminal)).expect("one GPU"),
            None
        );
        assert_eq!(
            pick_gpus(None, false, Some(&mut terminal)).expect("no NVIDIA"),
            None
        );
        assert_eq!(
            pick_gpus(Some(choices(&[0], &[1])), true, Some(&mut terminal)).expect("unattended"),
            None
        );
        assert_eq!(
            pick_gpus(Some(choices(&[0], &[1])), false, None).expect("no terminal"),
            None
        );
        assert!(terminal.prompts().is_empty());
    }

    /// What the machine can't offer is shown before the confirmation, so a declined confirmation
    /// has still been told about it.
    #[test]
    fn the_unavailable_warning_is_shown_before_the_confirmation_is_asked() {
        let mut terminal = ScriptedTerminal::interactive([ScriptedAnswer::Confirm(false)]);
        let kept = ExecutionTarget {
            display_name: "NVIDIA GPU 1".to_owned(),
            ..ExecutionTarget::default()
        };
        let scan = RescanScan {
            targets: vec![kept.clone()],
            unavailable: vec![(RescanCapability::NvidiaModels, vec![kept])],
        };
        let offer = InitialSiteOffer {
            report: InitialSiteProbeReport::default(),
            unusable: Vec::new(),
        };
        let review = Review {
            heading: "Node one re-scans its targets".to_owned(),
            folder: ("node folder", "/srv/node".to_owned()),
            unchanged: "unchanged",
            confirm: "Replace?",
            notice: None,
        };

        let declined = present(
            &review,
            &RescanClassification::classify(&[], &[]),
            &scan,
            &offer,
            false,
            false,
            Some(&mut terminal),
        );

        assert!(declined.is_err(), "the operator declined");
        assert!(
            terminal.lines().iter().any(|line| {
                line.contains("no longer offers nvidia inference") && line.contains("NVIDIA GPU 1")
            }),
            "{:?}",
            terminal.lines()
        );
        assert_eq!(terminal.prompts().len(), 1);
    }

    /// An absent Docker is named once, with the socket, before the review.
    #[test]
    fn an_absent_docker_is_named_with_its_socket_before_the_review() {
        let mut terminal = ScriptedTerminal::interactive([ScriptedAnswer::Confirm(true)]);
        let request = InitialSiteRequest::new([], [InitialApplicationRuntime::Docker]);
        let offer = no_offer();
        let absent = docker_absent(&request, &offer, &[]);

        present(
            &review_of(),
            &RescanClassification::classify(&[], &[]),
            &RescanScan {
                targets: Vec::new(),
                unavailable: Vec::new(),
            },
            &offer,
            absent,
            false,
            Some(&mut terminal),
        )
        .expect("present the review");

        assert!(absent);
        assert_eq!(
            terminal.messages()[0],
            Message::Warning(format!(
                "Docker isn't reachable at {}, so the re-scan offers no app target.",
                dotcore_domain::docker::local_endpoint()
            ))
        );
    }

    /// Docker is not named as absent when the node already has a Docker target, when Docker is
    /// present but unusable, or when the scan did not look for it.
    #[test]
    fn docker_is_not_named_absent_when_another_line_covers_it_or_it_was_not_sought() {
        let docker_request = InitialSiteRequest::new([], [InitialApplicationRuntime::Docker]);
        let docker_target = ExecutionTarget {
            runtime_binding: Some(execution_target::RuntimeBinding::ApplicationRuntime(
                ApplicationRuntimeBinding {
                    adapter: Some(application_runtime_binding::Adapter::DockerRuntime(
                        DockerApplicationRuntimeAdapter {},
                    )),
                },
            )),
            ..ExecutionTarget::default()
        };
        let unusable = InitialSiteOffer {
            report: InitialSiteProbeReport::default(),
            unusable: vec![InitialSiteProbeError::DockerUnavailable(anyhow::anyhow!(
                "the daemon does not answer"
            ))],
        };

        assert!(docker_absent(&docker_request, &no_offer(), &[]));
        assert!(!docker_absent(
            &docker_request,
            &no_offer(),
            &[docker_target]
        ));
        assert!(!docker_absent(&docker_request, &unusable, &[]));
        assert!(!docker_absent(
            &InitialSiteRequest::new([], [InitialApplicationRuntime::Simulated]),
            &no_offer(),
            &[]
        ));
    }

    /// A committed replacement is reported as installed together with the restart the node still
    /// owes, which the command states as a fact instead of performing it.
    #[test]
    fn an_installed_replacement_is_reported_with_the_restart_it_owes() {
        assert_eq!(
            human_report(&Report::installed(true)),
            vec![
                Message::Success(
                    "The site recorded the replacement and this node installed it.".to_owned()
                ),
                Message::Info(RESTART_NOTICE.to_owned()),
            ]
        );
    }

    /// A replacement the manager node recorded in its own site is reported with the restart its own
    /// server owes.
    #[test]
    fn a_recorded_manager_replacement_is_reported_with_the_restart_it_owes() {
        assert_eq!(
            human_report(&Report::recorded()),
            vec![
                Message::Success(
                    "The site recorded the replacement in its own declaration.".to_owned()
                ),
                Message::Info(RESTART_NOTICE.to_owned()),
            ]
        );
    }

    /// A whole projection needing no bytes is reported as unchanged, with no restart stated.
    #[test]
    fn an_unchanged_projection_is_reported_without_a_restart() {
        assert_eq!(
            human_report(&Report::unchanged()),
            vec![Message::Success(
                "The node's targets are unchanged: nothing was written and no restart is needed."
                    .to_owned()
            )]
        );
    }

    /// The YAML document names the node, what the re-scan did and the restart it owes, with the
    /// node's targets in their proto JSON form.
    #[test]
    fn the_yaml_document_carries_the_outcome_and_the_targets_in_proto_form() {
        let target = ExecutionTarget {
            execution_target_id: "node-one-docker".to_owned(),
            display_name: "Docker applications".to_owned(),
            site_node_id: "node-one".to_owned(),
            ..ExecutionTarget::default()
        };
        let document = RescannedDocument::new(
            &Report::installed(true),
            "site-one".to_owned(),
            "node-one".to_owned(),
            vec![target],
        );

        assert_eq!(
            dotcore_proto::yaml::to_string(&document).expect("render the document"),
            "nodeId: node-one\n\
             outcome: installed\n\
             restartRequired: true\n\
             siteId: site-one\n\
             targets:\n\
             - displayName: Docker applications\n  \
               executionTargetId: node-one-docker\n  \
               siteNodeId: node-one\n"
        );
    }

    /// A write the site could not complete is reported as leaving the targets it had, so the
    /// operator knows the site was not changed and can fix the cause and run the command again.
    #[test]
    fn a_failed_manager_write_reports_the_targets_the_site_kept() {
        let error = manager_node_failure(
            ManagerNodeRescanError::Commit(RescanCommitError::Failed(anyhow::anyhow!(
                "the site file could not be written"
            ))),
            "node-one",
        );

        assert_eq!(
            format!("{error:#}"),
            "the site could not record the replacement for node-one; it kept the targets it had: \
             the site could not record the replacement; nothing was written: \
             the site file could not be written"
        );
    }

    fn no_offer() -> InitialSiteOffer {
        InitialSiteOffer {
            report: InitialSiteProbeReport::default(),
            unusable: Vec::new(),
        }
    }

    fn review_of() -> Review {
        Review {
            heading: "Node one re-scans its targets".to_owned(),
            folder: ("node folder", "/srv/node".to_owned()),
            unchanged: "unchanged",
            confirm: "Replace?",
            notice: None,
        }
    }

    /// The messages a human report shows on an interactive terminal.
    fn human_report(outcome: &Report) -> Vec<Message> {
        let mut terminal = ScriptedTerminal::interactive([]);
        let document = RescannedDocument::new(
            outcome,
            "site-one".to_owned(),
            "node-one".to_owned(),
            Vec::new(),
        );
        report(outcome, document, OutputFormat::Human, Some(&mut terminal))
            .expect("report the outcome");
        terminal.messages().to_vec()
    }
}
