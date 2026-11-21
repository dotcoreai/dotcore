//! Proves a joined worker replaces its targets through a re-scan while the site manager runs: the
//! operator starts a re-scan and approves the node's proposal, the site records the new target set,
//! the node installs it, and the restarted worker registers under it. A node whose folder lags the
//! site's declaration, as after a lost commit answer, gets that declaration again without a new
//! re-scan or approval.
//!
//! The scenarios use two real processes with generated worker custody and mutual TLS. The worker
//! simulates its hardware, so it gains a GPU by declaring a larger machine before re-scanning.

use std::{collections::BTreeSet, net::SocketAddr, path::Path, time::Duration};

use dotcore_proto::{
    dotcore::site::v1::{
        ApproveRescanRequest, ExecutionTarget, RescanProposal, StartRescanRequest,
        WatchRescanRequest, WatchRescanResponse, rescan_state,
        site_rescan_service_client::SiteRescanServiceClient, watch_rescan_response,
    },
    yaml,
};
use dotcore_site::{
    initial::{
        probe::InitialSiteProbeReport,
        request::{InitialInferenceRuntime, derive_model_execution_target_id},
    },
    membership::{NodeRescan, NodeRescanOutcome},
    node::{
        folder::{NodeFolderValidator, WORKER_MANIFEST_FILE, read_bootstrap},
        observation_configuration::{
            NodeObservationConfigurationDigest, node_observation_configuration,
        },
    },
};
use support::{
    ProcessTestControls, TwoProcessObservationHarness, WORKER_APPLICATION_TARGET_ID,
    WORKER_MODEL_TARGET_ID, WORKER_NODE_ID,
};
use tonic::Streaming;

use crate::support;

/// Simulated GPUs the worker declares for its re-scan: the RTX 5090 it joined with, then a new one.
const RESCANNED_GPUS: &[&str] = &["rtx-5090", "rtx-4090"];

const RESCAN_DEADLINE: Duration = Duration::from_secs(30);
const MACHINE_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[tokio::test]
async fn an_approved_worker_rescan_adds_a_gpu_target_the_restarted_worker_registers() {
    let Some(mut harness) =
        TwoProcessObservationHarness::start_by_live_join(ProcessTestControls::default()).await
    else {
        return;
    };
    let manager_address = management_address(&harness);
    support::wait_for_worker_connection(manager_address).await;
    let digest_before = harness
        .node_folder()
        .observation_configuration_sha256()
        .clone();

    let worker_root = harness.worker().site_root().to_owned();
    harness.worker_mut().shutdown();
    declare_machine(&worker_root, RESCANNED_GPUS);
    let added = approve_rescan(manager_address, &worker_root).await;

    // The 5090 target keeps its identity and declaration; only the 4090 one is new.
    assert_eq!(
        target_ids(&added.unchanged),
        [
            WORKER_APPLICATION_TARGET_ID.to_owned(),
            WORKER_MODEL_TARGET_ID.to_owned()
        ]
        .into()
    );
    assert_eq!(target_ids(&added.added), [added_gpu_target_id()].into());
    assert_eq!(added.added[0].accelerator_device_ids, [gpu_id("rtx-4090")]);
    assert!(
        added.changed.is_empty() && added.removed.is_empty(),
        "{added:?}"
    );

    // The site declares both GPU targets, and the node folder installs them with the site's digest.
    let site = harness.manager_site();
    assert_eq!(
        worker_target_ids(&site.execution_targets),
        expected_target_ids()
    );
    let folder =
        NodeFolderValidator::validate_declared(&worker_root).expect("rescanned node folder");
    assert_eq!(
        target_ids(folder.realization_targets()),
        expected_target_ids()
    );
    let site_digest = NodeObservationConfigurationDigest::for_configuration(
        &node_observation_configuration(&site, WORKER_NODE_ID).expect("site observation"),
    )
    .expect("site observation digest");
    assert_eq!(folder.observation_configuration_sha256(), &site_digest);
    assert_ne!(site_digest, digest_before);
    drop(folder);

    restart_and_verify_registration(&mut harness).await;
}

#[tokio::test]
async fn a_worker_whose_folder_lags_the_recorded_rescan_converges_without_approval() {
    let Some(mut harness) =
        TwoProcessObservationHarness::start_by_live_join(ProcessTestControls::default()).await
    else {
        return;
    };
    let manager_address = management_address(&harness);
    support::wait_for_worker_connection(manager_address).await;

    let worker_root = harness.worker().site_root().to_owned();
    harness.worker_mut().shutdown();
    declare_machine(&worker_root, RESCANNED_GPUS);
    let manifest = worker_root.join(WORKER_MANIFEST_FILE);
    let lagging = std::fs::read(&manifest).expect("node manifest before the commit");
    approve_rescan(manager_address, &worker_root).await;
    let installed = std::fs::read(&manifest).expect("node manifest after the commit");

    // The folder loses the committed projection, as when the commit answer never reached it.
    std::fs::write(&manifest, &lagging).expect("restore the lagging node manifest");
    let site_before = std::fs::read(harness.manager().site_root().join("site.yaml"))
        .expect("site before converging");

    // With no re-scan open, the node gets the site's declaration at once and installs it.
    let node = NodeRescan::open(&worker_root).expect("open the lagging node folder");
    let scan = node
        .scan(&InitialSiteProbeReport::default(), None)
        .expect("scan the lagging node");
    let outcome = tokio::time::timeout(RESCAN_DEADLINE, node.propose(scan.targets.clone()))
        .await
        .expect("converged answer deadline")
        .expect("the site answers with its declaration");
    assert_eq!(
        outcome,
        NodeRescanOutcome::Installed {
            restart_required: true
        }
    );
    assert_eq!(
        std::fs::read(&manifest).expect("node manifest after converging"),
        installed
    );

    drop(node);

    // Once installed, a re-read folder proposing the same targets is a no-op.
    let node = NodeRescan::open(&worker_root).expect("open the converged node folder");
    let outcome = tokio::time::timeout(RESCAN_DEADLINE, node.propose(scan.targets))
        .await
        .expect("no-op answer deadline")
        .expect("the site answers that nothing changed");
    assert_eq!(outcome, NodeRescanOutcome::Unchanged);
    drop(node);
    assert_eq!(
        std::fs::read(harness.manager().site_root().join("site.yaml"))
            .expect("site after converging"),
        site_before
    );

    restart_and_verify_registration(&mut harness).await;
}

/// Starts a re-scan of the stopped worker, keeps its watch open, has the node answer it, approves
/// the proposal and waits until the node installed the recorded replacement. Returns the proposal
/// the operator approved.
async fn approve_rescan(manager_address: SocketAddr, worker_root: &Path) -> RescanProposal {
    let mut rescans = rescan_client(manager_address).await;
    let rescan_id = rescans
        .start_rescan(StartRescanRequest {
            node_id: WORKER_NODE_ID.to_owned(),
        })
        .await
        .expect("start the worker's re-scan")
        .into_inner()
        .rescan_id;
    // An unwatched re-scan is cancelled after a short grace, so the watch stays open throughout.
    let mut watch = rescans
        .watch_rescan(WatchRescanRequest {
            rescan_id: rescan_id.clone(),
        })
        .await
        .expect("watch the worker's re-scan")
        .into_inner();
    assert!(
        matches!(
            next_state(&mut watch).await,
            rescan_state::State::Waiting(_)
        ),
        "a started re-scan waits for its node"
    );

    let node = NodeRescan::open(worker_root).expect("open the stopped worker's folder");
    let scan = node
        .scan(&InitialSiteProbeReport::default(), None)
        .expect("scan the worker");
    assert!(scan.unavailable.is_empty(), "{:?}", scan.unavailable);

    // The node's proposal waits for the decision, so the operator decides while it is pending.
    let operator = async {
        let awaiting = match next_state(&mut watch).await {
            rescan_state::State::AwaitingApproval(awaiting) => awaiting,
            other => panic!("expected the proposal awaiting approval, got {other:?}"),
        };
        rescans
            .approve_rescan(ApproveRescanRequest {
                rescan_id: rescan_id.clone(),
                proposal_id: awaiting.proposal_id,
            })
            .await
            .expect("approve the worker's proposal");
        let committed = match next_state(&mut watch).await {
            rescan_state::State::Committed(committed) => committed,
            other => panic!("expected the recorded replacement, got {other:?}"),
        };
        (awaiting.proposal.expect("proposal under review"), committed)
    };
    let (outcome, (proposal, committed)) = tokio::time::timeout(RESCAN_DEADLINE, async {
        tokio::join!(node.propose(scan.targets.clone()), operator)
    })
    .await
    .expect("approved re-scan deadline");
    assert_eq!(
        outcome.expect("the node installs the recorded replacement"),
        NodeRescanOutcome::Installed {
            restart_required: true
        }
    );
    assert_eq!(committed.node_id, WORKER_NODE_ID);
    assert_eq!(target_ids(&committed.targets), expected_target_ids());
    proposal
}

/// Restarts the worker under its installed targets and waits until the manager lists it connected
/// with a runtime for each, without the worker being turned away.
async fn restart_and_verify_registration(harness: &mut TwoProcessObservationHarness) {
    let manager_address = management_address(harness);
    let worker_root = harness.worker().site_root().to_owned();
    let refused_before = support::refused_stream_opens(&worker_root, "");
    harness.worker_mut().restart();
    support::wait_for_worker_connection(manager_address).await;
    wait_for_listed_runtimes(manager_address, &expected_target_ids()).await;
    assert_eq!(
        support::refused_stream_opens(&worker_root, ""),
        refused_before,
        "the restarted worker was turned away"
    );
}

/// Waits until the manager lists the worker with an available runtime for exactly `expected`
/// targets.
async fn wait_for_listed_runtimes(manager_address: SocketAddr, expected: &BTreeSet<String>) {
    let mut site =
        dotcore_proto::dotcore::site::v1::site_service_client::SiteServiceClient::connect(format!(
            "http://{manager_address}"
        ))
        .await
        .expect("manager site API connection");
    let mut last = None;
    let listed = tokio::time::timeout(RESCAN_DEADLINE, async {
        loop {
            let worker = site
                .list_machines(dotcore_proto::dotcore::site::v1::ListMachinesRequest {})
                .await
                .expect("manager machine inventory")
                .into_inner()
                .machines
                .into_iter()
                .find(|machine| machine.machine_id == WORKER_NODE_ID)
                .expect("listed worker");
            let available = worker
                .runtimes
                .iter()
                .filter(|runtime| {
                    matches!(
                        runtime.result,
                        Some(dotcore_proto::dotcore::observation::v1::runtime_observation::Result::Available(_))
                    )
                })
                .map(|runtime| runtime.execution_target_id.clone())
                .collect::<BTreeSet<_>>();
            if worker.runtimes.len() == expected.len() && &available == expected {
                return;
            }
            last = Some(worker.runtimes);
            tokio::time::sleep(MACHINE_POLL_INTERVAL).await;
        }
    })
    .await;
    assert!(
        listed.is_ok(),
        "the worker's runtimes never matched {expected:?}; last listed {last:?}"
    );
}

/// Returns the next state the watch reports, skipping heartbeats.
async fn next_state(watch: &mut Streaming<WatchRescanResponse>) -> rescan_state::State {
    tokio::time::timeout(RESCAN_DEADLINE, async {
        loop {
            let event = watch
                .message()
                .await
                .expect("re-scan watch")
                .expect("re-scan watch ended before a final state")
                .event
                .expect("re-scan watch event");
            if let watch_rescan_response::Event::State(state) = event {
                return state.state.expect("re-scan state");
            }
        }
    })
    .await
    .expect("re-scan state deadline")
}

/// Declares simulated `gpus` as the stopped worker's machine in its node folder.
fn declare_machine(worker_root: &Path, gpus: &[&str]) {
    let mut bootstrap = read_bootstrap(worker_root).expect("node manifest");
    bootstrap.declared_machine = Some(support::declared_machine(gpus));
    std::fs::write(
        worker_root.join(WORKER_MANIFEST_FILE),
        yaml::to_string(&bootstrap).expect("node manifest YAML"),
    )
    .expect("write the node manifest");
}

/// The worker's targets after the re-scan: one per GPU and its application target.
fn expected_target_ids() -> BTreeSet<String> {
    [
        WORKER_APPLICATION_TARGET_ID.to_owned(),
        WORKER_MODEL_TARGET_ID.to_owned(),
        added_gpu_target_id(),
    ]
    .into()
}

fn added_gpu_target_id() -> String {
    derive_model_execution_target_id(
        WORKER_NODE_ID,
        InitialInferenceRuntime::Simulated,
        Some(&gpu_id("rtx-4090")),
    )
}

/// The device ID of the simulated GPU `name`.
fn gpu_id(name: &str) -> String {
    support::simulated_machine(&[name])
        .gpu_ids()
        .next()
        .expect("simulated GPU")
        .to_owned()
}

fn worker_target_ids(targets: &[ExecutionTarget]) -> BTreeSet<String> {
    targets
        .iter()
        .filter(|target| target.site_node_id == WORKER_NODE_ID)
        .map(|target| target.execution_target_id.clone())
        .collect()
}

fn target_ids(targets: &[ExecutionTarget]) -> BTreeSet<String> {
    targets
        .iter()
        .map(|target| target.execution_target_id.clone())
        .collect()
}

fn management_address(harness: &TwoProcessObservationHarness) -> SocketAddr {
    harness
        .manager()
        .addresses()
        .management
        .expect("management listener")
}

async fn rescan_client(
    manager_address: SocketAddr,
) -> SiteRescanServiceClient<tonic::transport::Channel> {
    SiteRescanServiceClient::connect(format!("http://{manager_address}"))
        .await
        .expect("manager re-scan API connection")
}
