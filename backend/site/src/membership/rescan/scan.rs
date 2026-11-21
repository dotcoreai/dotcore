//! The node's own capability scan for a target re-scan: builds the whole replacement target set.
//!
//! The scan offers each capability this machine has, keeps the committed targets of one it no longer
//! offers, and never adds a real capability beside a simulated one. NVIDIA GPUs are the operator's
//! choice: those the node already uses start selected and the others are offered as new.

use std::collections::BTreeSet;

use dotcore_domain::selected_accelerator_facts;
use dotcore_proto::dotcore::{
    node::v1::DeclaredMachine,
    site::v1::{
        ExecutionTarget, NativeWorkloadLifetime, application_runtime_binding, execution_target,
        model_runtime_binding,
    },
};

use crate::initial::{
    inputs::{NodeTargetChoices, build_execution_targets, nvidia_accelerator_device_ids},
    probe::InitialSiteProbeReport,
    request::{InitialApplicationRuntime, InitialInferenceRuntime, InitialSiteRequest},
};

/// One capability a node's execution targets offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RescanCapability {
    /// Model workloads simulated on the node's declared machine.
    SimulatedModels,

    /// Model workloads for one NVIDIA GPU through Docker.
    NvidiaModels,

    /// Model workloads on the Apple GPU of a macOS node.
    AppleModels,

    /// Application workloads in local Docker containers.
    DockerApplications,

    /// Application workloads of a simulated site.
    SimulatedApplications,
}

impl RescanCapability {
    /// Returns the capability one committed target offers, or `None` for a target whose runtime
    /// binding is absent or names a runtime a node does not build.
    pub fn of(target: &ExecutionTarget) -> Option<Self> {
        match target.runtime_binding.as_ref()? {
            execution_target::RuntimeBinding::ModelRuntime(binding) => {
                match binding.adapter.as_ref()? {
                    model_runtime_binding::Adapter::SimulatedRuntime(_) => {
                        Some(Self::SimulatedModels)
                    }
                    model_runtime_binding::Adapter::DockerRuntime(_) => Some(Self::NvidiaModels),
                    model_runtime_binding::Adapter::NativeRuntime(_) => Some(Self::AppleModels),
                }
            }
            execution_target::RuntimeBinding::ApplicationRuntime(binding) => {
                match binding.adapter.as_ref()? {
                    application_runtime_binding::Adapter::DockerRuntime(_) => {
                        Some(Self::DockerApplications)
                    }
                    application_runtime_binding::Adapter::SimulatedRuntime(_) => {
                        Some(Self::SimulatedApplications)
                    }
                }
            }
        }
    }

    /// Returns whether `probe` finds this capability on the machine. Simulated capabilities
    /// need no hardware, so they always hold.
    fn offered_by(self, probe: &InitialSiteProbeReport) -> bool {
        match self {
            Self::SimulatedModels | Self::SimulatedApplications => true,
            Self::NvidiaModels => {
                probe.nvidia().is_some()
                    && probe.docker().is_some_and(|docker| docker.cdi_enabled())
            }
            Self::AppleModels => probe.apple().is_some(),
            Self::DockerApplications => probe.docker().is_some(),
        }
    }

    /// Names the capability as the operator names it in command flags.
    pub fn label(self) -> &'static str {
        match self {
            Self::SimulatedModels => "simulated inference",
            Self::NvidiaModels => "nvidia inference",
            Self::AppleModels => "apple inference",
            Self::DockerApplications => "docker applications",
            Self::SimulatedApplications => "simulated applications",
        }
    }
}

/// The whole replacement target set one node's scan produced, and the committed targets the scan
/// could not rebuild.
#[derive(Clone, Debug, PartialEq)]
pub struct RescanScan {
    /// Whole replacement target set, built through the site initialization target path.
    pub targets: Vec<ExecutionTarget>,

    /// Committed targets kept as declared because this machine no longer offers their capability,
    /// each with the capability it kept them for.
    pub unavailable: Vec<(RescanCapability, Vec<ExecutionTarget>)>,
}

/// How the NVIDIA GPUs a node runs models on relate to the GPUs this machine reports, as device
/// selectors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuChoices {
    /// Committed selectors this machine still reports, in committed order.
    pub kept: Vec<String>,

    /// Committed selectors this machine no longer reports; their targets stay as declared.
    pub vanished: Vec<String>,

    /// Selectors of GPUs no committed selector names, in probe order.
    pub new: Vec<String>,
}

impl GpuChoices {
    /// The GPUs a re-scan starts from: the ones the node already uses. A node that declares no
    /// NVIDIA GPU yet starts from every GPU the machine offers, so a gained capability is added.
    pub fn preselected(&self) -> Vec<String> {
        let mut selected = self.kept.clone();
        if self.kept.is_empty() && self.vanished.is_empty() {
            selected.extend(self.new.iter().cloned());
        }
        selected
    }
}

/// Returns how `committed` targets' GPUs relate to the GPUs `probe` reports, or `None` when this
/// machine offers no NVIDIA inference.
pub fn gpu_choices(
    committed: &[ExecutionTarget],
    probe: &InitialSiteProbeReport,
) -> Option<GpuChoices> {
    if !RescanCapability::NvidiaModels.offered_by(probe) {
        return None;
    }
    let nvidia = probe.nvidia()?;
    let reported = nvidia.cdi_selectors().collect::<BTreeSet<_>>();

    let (kept, vanished): (Vec<_>, Vec<_>) = committed_nvidia_selectors(committed)
        .into_iter()
        .partition(|selector| reported.contains(selector.as_str()));

    // A GPU a committed selector names, by index, name or UUID, is already in use.
    let facts = nvidia.facts();
    let single_gpu = |selector: &String| {
        selected_accelerator_facts(std::slice::from_ref(selector), facts)
            .and_then(|gpus| <[_; 1]>::try_from(gpus).ok())
            .map(|[gpu]| gpu.device_id.clone())
    };
    let in_use = kept.iter().filter_map(single_gpu).collect::<BTreeSet<_>>();
    let automatic = InitialSiteRequest::new([InitialInferenceRuntime::Nvidia], []);
    let new = nvidia_accelerator_device_ids(&automatic, probe)
        .unwrap_or_default()
        .into_iter()
        .filter(|selector| single_gpu(selector).is_none_or(|gpu| !in_use.contains(&gpu)))
        .collect();
    Some(GpuChoices {
        kept,
        vanished,
        new,
    })
}

/// Returns the request that probes this machine for every capability a node with `committed`
/// targets can offer, which the caller probes before rebuilding the targets.
///
/// A node with simulated inference needs its declared machine to rebuild its targets, so its
/// simulated hardware choices carry over. So does the workload lifetime a native model target
/// declares, which is the node's policy rather than its hardware.
pub fn scan_request(
    committed: &[ExecutionTarget],
    declared: Option<&DeclaredMachine>,
) -> InitialSiteRequest {
    request_for(
        &candidates_of(committed),
        declared,
        workload_lifetime_of(committed),
    )
}

/// Rebuilds the whole replacement target set of `node_id` from `probe`: every candidate capability
/// the probe found gets its targets, and each committed capability it did not find keeps its
/// committed targets.
///
/// `selection` names the NVIDIA GPUs to run models on, among those `gpu_choices` lists as kept or
/// new; `None` starts from `GpuChoices::preselected`. A GPU the machine no longer reports keeps its
/// committed target, and the Docker application target keeps the GPUs it held, in their order.
pub fn scan_replacement(
    node_id: &str,
    committed: &[ExecutionTarget],
    declared: Option<&DeclaredMachine>,
    probe: &InitialSiteProbeReport,
    host_architecture: &str,
    selection: Option<&[String]>,
) -> Result<RescanScan, RescanScanError> {
    let lifetime = workload_lifetime_of(committed);
    let mut offered = candidates_of(committed)
        .into_iter()
        .filter(|capability| capability.offered_by(probe))
        .collect::<BTreeSet<_>>();

    let gpus = gpu_choices(committed, probe);
    let picked = match (&gpus, selection) {
        (Some(gpus), Some(selection)) => picked_gpus(gpus, selection)?,
        (Some(gpus), None) => gpus.preselected(),
        (None, _) => Vec::new(),
    };
    // Every GPU unpicked leaves no GPU target to build, though the machine still offers GPUs.
    if picked.is_empty() {
        offered.remove(&RescanCapability::NvidiaModels);
    }
    let mut request = request_for(&offered, declared, lifetime);
    if offered.contains(&RescanCapability::NvidiaModels) {
        request = request.with_nvidia_cdi_selectors(picked.iter().cloned());
    }

    let mut targets = Vec::new();
    if !offered.is_empty() {
        let mut choices = NodeTargetChoices::resolve(&request, probe, host_architecture)
            .map_err(RescanScanError::Composition)?;
        // GPUs the machine stopped reporting stay on the Docker application target they were on.
        let vanished = match &gpus {
            Some(gpus) => gpus.vanished.clone(),
            None => committed_nvidia_selectors(committed),
        };
        keep_application_gpus(&mut choices, committed, &picked, &vanished);
        targets = build_execution_targets(node_id, &choices);
        keep_committed_names(&mut targets, committed);
    }

    let mut unavailable = Vec::new();
    for capability in &capabilities_of(committed) - &offered {
        // An operator who unpicked every GPU removes the GPU targets the machine still reports.
        let kept = committed
            .iter()
            .filter(|target| RescanCapability::of(target) == Some(capability))
            .filter(|target| !unpicked(capability, target, probe, gpus.as_ref()))
            .cloned()
            .collect::<Vec<_>>();
        // A capability the machine stopped offering keeps its committed targets unchanged, so the
        // replacement stays valid and the targets report unavailable when the node next serves.
        targets.extend(kept.iter().cloned());
        if !kept.is_empty() {
            unavailable.push((capability, kept));
        }
    }
    // A GPU the machine stopped reporting, while others remain, keeps its target the same way.
    if let Some(gpus) = &gpus
        && offered.contains(&RescanCapability::NvidiaModels)
    {
        let kept = committed
            .iter()
            .filter(|target| {
                RescanCapability::of(target) == Some(RescanCapability::NvidiaModels)
                    && target
                        .accelerator_device_ids
                        .iter()
                        .any(|device| gpus.vanished.contains(device))
            })
            .cloned()
            .collect::<Vec<_>>();
        if !kept.is_empty() {
            targets.extend(kept.iter().cloned());
            unavailable.push((RescanCapability::NvidiaModels, kept));
        }
    }
    Ok(RescanScan {
        targets,
        unavailable,
    })
}

/// Returns the GPUs `selection` picks in committed order, then new ones in the order picked, or
/// the selector that names neither a kept nor a new GPU.
fn picked_gpus(gpus: &GpuChoices, selection: &[String]) -> Result<Vec<String>, RescanScanError> {
    if let Some(unknown) = selection
        .iter()
        .find(|selector| !gpus.kept.contains(selector) && !gpus.new.contains(selector))
    {
        return Err(RescanScanError::UnknownGpu {
            selector: unknown.clone(),
        });
    }
    let kept = gpus
        .kept
        .iter()
        .filter(|selector| selection.contains(selector));
    let new = selection
        .iter()
        .filter(|selector| gpus.new.contains(selector));
    Ok(kept.chain(new).cloned().collect())
}

/// Keeps a committed target as declared when the rebuilt one differs from it by display name only.
/// A name follows the GPUs the probe sees, so a GPU appearing or vanishing renames its neighbors;
/// that must not read as a change, which would block a re-scan over a target with deployments.
fn keep_committed_names(targets: &mut [ExecutionTarget], committed: &[ExecutionTarget]) {
    for target in targets {
        let declared = committed
            .iter()
            .find(|declared| declared.execution_target_id == target.execution_target_id);
        if let Some(declared) = declared {
            let renamed = ExecutionTarget {
                display_name: declared.display_name.clone(),
                ..target.clone()
            };
            if renamed == *declared {
                *target = declared.clone();
            }
        }
    }
}

/// Returns the NVIDIA selectors `committed` model targets declare, in committed order.
fn committed_nvidia_selectors(committed: &[ExecutionTarget]) -> Vec<String> {
    committed
        .iter()
        .filter(|target| RescanCapability::of(target) == Some(RescanCapability::NvidiaModels))
        .flat_map(|target| target.accelerator_device_ids.iter().cloned())
        .collect()
}

/// Gives the Docker application target the GPUs it held that stay in use or the machine no longer
/// reports, in their committed order, then the newly picked ones, so an unchanged selection leaves
/// the target as it was.
fn keep_application_gpus(
    choices: &mut NodeTargetChoices,
    committed: &[ExecutionTarget],
    picked: &[String],
    vanished: &[String],
) {
    let held = committed.iter().find_map(|target| {
        (RescanCapability::of(target) == Some(RescanCapability::DockerApplications))
            .then(|| target.accelerator_device_ids.clone())
    });
    let Some(held) = held else {
        return;
    };
    let ordered = held
        .iter()
        .filter(|device| picked.contains(device) || vanished.contains(device))
        .chain(picked.iter().filter(|device| !held.contains(device)))
        .cloned()
        .collect::<Vec<_>>();
    for target in &mut choices.application_targets {
        if target.applications == InitialApplicationRuntime::Docker {
            target.accelerator_device_ids = ordered.clone();
        }
    }
}

/// Reports whether the operator removed `target` by unpicking every GPU the machine reports: the
/// machine still offers NVIDIA, so the target is no vanished capability to keep.
fn unpicked(
    capability: RescanCapability,
    target: &ExecutionTarget,
    probe: &InitialSiteProbeReport,
    gpus: Option<&GpuChoices>,
) -> bool {
    capability == RescanCapability::NvidiaModels
        && RescanCapability::NvidiaModels.offered_by(probe)
        && gpus.is_some_and(|gpus| {
            !target
                .accelerator_device_ids
                .iter()
                .any(|device| gpus.vanished.contains(device))
        })
}

/// Returns the capabilities a re-scan of a node with `committed` targets looks for: the committed
/// ones, plus every real capability of each kind of workload the node does not run simulated.
fn candidates_of(committed: &[ExecutionTarget]) -> BTreeSet<RescanCapability> {
    let mut candidates = capabilities_of(committed);
    if !candidates.contains(&RescanCapability::SimulatedModels) {
        candidates.extend([
            RescanCapability::NvidiaModels,
            RescanCapability::AppleModels,
        ]);
    }
    if !candidates.contains(&RescanCapability::SimulatedApplications) {
        candidates.insert(RescanCapability::DockerApplications);
    }
    candidates
}

/// Returns the capabilities `committed` targets offer, without repeats.
fn capabilities_of(committed: &[ExecutionTarget]) -> BTreeSet<RescanCapability> {
    committed
        .iter()
        .filter_map(RescanCapability::of)
        .collect::<BTreeSet<_>>()
}

/// Composes the request that offers `capabilities`, with the simulated hardware `declared` names and
/// the native workload lifetime the node already runs under.
fn request_for(
    capabilities: &BTreeSet<RescanCapability>,
    declared: Option<&DeclaredMachine>,
    lifetime: NativeWorkloadLifetime,
) -> InitialSiteRequest {
    let mut inference = BTreeSet::new();
    let mut applications = BTreeSet::new();
    for capability in capabilities {
        match capability {
            RescanCapability::SimulatedModels => {
                inference.insert(InitialInferenceRuntime::Simulated);
            }
            RescanCapability::NvidiaModels => {
                inference.insert(InitialInferenceRuntime::Nvidia);
            }
            RescanCapability::AppleModels => {
                inference.insert(InitialInferenceRuntime::Apple);
            }
            RescanCapability::DockerApplications => {
                applications.insert(InitialApplicationRuntime::Docker);
            }
            RescanCapability::SimulatedApplications => {
                applications.insert(InitialApplicationRuntime::Simulated);
            }
        }
    }
    let mut request =
        InitialSiteRequest::new(inference, applications).with_native_workload_lifetime(lifetime);
    if request
        .inference()
        .contains(&InitialInferenceRuntime::Simulated)
    {
        request = request.with_simulated_hardware(
            declared.map_or_else(Vec::new, |machine| machine.choices.clone()),
        );
    }
    request
}

/// Returns the workload lifetime the node's native model targets declare, or the default when it
/// declares none.
fn workload_lifetime_of(committed: &[ExecutionTarget]) -> NativeWorkloadLifetime {
    committed
        .iter()
        .find_map(|target| match target.runtime_binding.as_ref()? {
            execution_target::RuntimeBinding::ModelRuntime(binding) => {
                match binding.adapter.as_ref()? {
                    model_runtime_binding::Adapter::NativeRuntime(native) => {
                        // An unset or unknown lifetime reads as persistent, the request default.
                        Some(
                            NativeWorkloadLifetime::try_from(native.workload_lifetime)
                                .unwrap_or(NativeWorkloadLifetime::Persistent),
                        )
                    }
                    _ => None,
                }
            }
            _ => None,
        })
        .unwrap_or(NativeWorkloadLifetime::Persistent)
}

/// Why a node's replacement target set could not be built.
#[derive(Debug, thiserror::Error)]
pub enum RescanScanError {
    /// The selection names a GPU this machine does not report and the node does not use.
    #[error("{selector:?} is not a GPU this node uses or this machine offers")]
    UnknownGpu { selector: String },

    /// The probed capabilities could not be resolved into targets.
    #[error("select this machine's replacement execution targets")]
    Composition(#[source] crate::initial::inputs::InitialSiteCompositionError),
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use dotcore_domain::ExecutionPlatform;
    use dotcore_node_hardware::MachineDescription;
    use dotcore_proto::dotcore::{
        node::v1::DeclaredMachine,
        site::v1::{ExecutionTarget, Site},
    };

    use super::super::{
        RescanClassification, derive_replacement, rescan_base,
        test_fixtures::{
            SIMULATED, WORKER, committed, docker_application_target, target_by_role, worker_site,
        },
    };
    use super::{
        GpuChoices, RescanCapability, RescanScanError, gpu_choices, scan_replacement, scan_request,
    };
    use crate::{
        initial::{
            inputs::{NodeTargetChoices, build_execution_targets},
            probe::{InitialSiteProbeReport, test_probe_report_for_platform},
            request::{InitialApplicationRuntime, InitialInferenceRuntime, InitialSiteRequest},
        },
        membership::join::test_fixtures::InitializedSite,
    };

    /// A node that runs simulated workloads re-scans only its simulated capabilities, even on a machine
    /// with real ones: simulated hardware stands in for the real hardware of its kind.
    #[test]
    fn a_simulated_node_re_scans_only_its_simulated_capabilities() {
        let (_fixture, site) = worker_site();
        let base = rescan_base(&site, WORKER).expect("the worker's whole-node base");
        let committed = committed(&site);
        let declared = DeclaredMachine {
            choices: vec![SIMULATED.to_owned()],
            description: None,
        };

        let request = scan_request(&committed, Some(&declared));
        assert_eq!(
            request.inference(),
            &BTreeSet::from([InitialInferenceRuntime::Simulated])
        );
        assert_eq!(
            request.applications(),
            &BTreeSet::from([InitialApplicationRuntime::Simulated])
        );
        assert_eq!(request.simulated_hardware(), vec![SIMULATED.to_owned()]);

        let scan = scan_replacement(
            WORKER,
            &committed,
            Some(&declared),
            &mac_with_docker(),
            "amd64",
            None,
        )
        .expect("the node's scan");

        assert!(scan.unavailable.is_empty());
        assert_eq!(
            capabilities(&scan.targets),
            vec![
                RescanCapability::SimulatedModels,
                RescanCapability::SimulatedApplications,
            ]
        );
        assert!(
            scan.targets
                .iter()
                .all(|target| target.site_node_id == WORKER)
        );

        // The rebuilt set is a whole replacement the site accepts for this node.
        let rules = crate::test_support::site_declaration_rules();
        let replacement =
            derive_replacement(&site, &rules, WORKER, scan.targets.clone(), Some(&base))
                .expect("the scanned replacement is valid");
        assert_eq!(replacement.targets(), &scan.targets);
    }

    /// A node declared with only a native model target, on a Mac that now runs Docker, gains a Docker
    /// application target: the scan looks for every capability the host has, not only the committed
    /// ones, and the native target stays as it was.
    #[test]
    fn a_native_only_node_gains_the_docker_application_target_its_machine_now_offers() {
        let (_fixture, site) = native_only_worker();
        let base = rescan_base(&site, WORKER).expect("the worker's whole-node base");
        let committed = committed(&site);
        assert_eq!(
            capabilities(&committed),
            vec![RescanCapability::AppleModels]
        );

        let request = scan_request(&committed, None);
        assert_eq!(
            request.inference(),
            &BTreeSet::from([
                InitialInferenceRuntime::Nvidia,
                InitialInferenceRuntime::Apple
            ])
        );
        assert_eq!(
            request.applications(),
            &BTreeSet::from([InitialApplicationRuntime::Docker])
        );

        let scan = scan_replacement(
            WORKER,
            &committed,
            None,
            &mac_with_docker(),
            "aarch64",
            None,
        )
        .expect("the node's scan");
        assert!(scan.unavailable.is_empty());

        let rules = crate::test_support::site_declaration_rules();
        let replacement = derive_replacement(&site, &rules, WORKER, scan.targets, Some(&base))
            .expect("a replacement adding a target is valid");
        let classification = replacement.classification();
        assert_eq!(classification.unchanged, committed);
        assert_eq!(
            capabilities(&classification.added),
            vec![RescanCapability::DockerApplications]
        );
        let added = &classification.added[0];
        assert_eq!(added.site_node_id, WORKER);
        assert_eq!(added.display_name, "Docker applications");
        assert_eq!(
            added.platform,
            Some(ExecutionPlatform::linux_arm64().to_oci_platform())
        );
        assert!(classification.changed.is_empty());
        assert!(classification.removed.is_empty());
        assert!(!replacement.is_noop());
    }

    /// Once the added target is committed, the same machine re-scans to the same whole projection: the
    /// re-scan is a no-op that writes nothing.
    #[test]
    fn re_scanning_the_same_machine_after_a_target_was_added_is_a_no_op() {
        let (_fixture, site) = docker_gained_worker();
        let base = rescan_base(&site, WORKER).expect("the worker's whole-node base");
        assert_eq!(
            capabilities(&committed(&site)),
            vec![
                RescanCapability::AppleModels,
                RescanCapability::DockerApplications,
            ]
        );

        let scan = scan_replacement(
            WORKER,
            &committed(&site),
            None,
            &mac_with_docker(),
            "aarch64",
            None,
        )
        .expect("the node's second scan");

        assert_eq!(scan.targets, committed(&site));
        let rules = crate::test_support::site_declaration_rules();
        let replacement = derive_replacement(&site, &rules, WORKER, scan.targets, Some(&base))
            .expect("the repeated replacement is valid");
        assert!(replacement.classification().is_unchanged());
        assert!(replacement.is_noop());
    }

    /// A native model capability the machine no longer offers keeps its committed target, reported as
    /// unavailable, beside the capabilities the machine still offers.
    #[test]
    fn a_native_capability_the_machine_no_longer_offers_is_kept_and_reported_unavailable() {
        let (_fixture, site) = docker_gained_worker();
        let base = rescan_base(&site, WORKER).expect("the worker's whole-node base");
        let apple = committed(&site)
            .into_iter()
            .filter(|target| RescanCapability::of(target) == Some(RescanCapability::AppleModels))
            .collect::<Vec<_>>();

        // Docker still runs, but the Apple GPU is no longer observed.
        let docker_only = test_probe_report_for_platform(
            Some(ExecutionPlatform::linux_arm64()),
            None,
            ["/etc/cdi"],
        );
        let scan = scan_replacement(
            WORKER,
            &committed(&site),
            None,
            &docker_only,
            "aarch64",
            None,
        )
        .expect("the node's scan");

        assert_eq!(
            scan.unavailable,
            vec![(RescanCapability::AppleModels, apple)]
        );
        let rules = crate::test_support::site_declaration_rules();
        let replacement = derive_replacement(&site, &rules, WORKER, scan.targets, Some(&base))
            .expect("a replacement keeping an unavailable target is valid");
        assert!(replacement.classification().is_unchanged());
        assert!(replacement.is_noop());
    }

    /// A capability this machine no longer offers keeps its committed targets in the replacement and is
    /// reported by the scan, so a hardware outage removes no targets and the replacement stays valid.
    #[test]
    fn a_capability_the_machine_no_longer_offers_keeps_its_committed_targets() {
        let (_fixture, site) = worker_site();
        let base = rescan_base(&site, WORKER).expect("the worker's whole-node base");
        let app_target = target_by_role(&committed(&site), "application");
        let mut committed = committed(&site);
        for target in &mut committed {
            if target.execution_target_id == app_target.execution_target_id {
                *target = docker_application_target(WORKER);
            }
        }
        let declared = DeclaredMachine {
            choices: vec![SIMULATED.to_owned()],
            description: None,
        };

        let scan = scan_replacement(
            WORKER,
            &committed,
            Some(&declared),
            &InitialSiteProbeReport::default(),
            "amd64",
            None,
        )
        .expect("the node's scan");

        assert_eq!(
            scan.unavailable,
            vec![(
                RescanCapability::DockerApplications,
                vec![docker_application_target(WORKER)],
            )]
        );
        // The kept target stays exactly as declared, and the replacement covers it once.
        assert_eq!(
            scan.targets
                .iter()
                .filter(|target| target.execution_target_id
                    == docker_application_target(WORKER).execution_target_id)
                .count(),
            1
        );

        let rules = crate::test_support::site_declaration_rules();
        let replacement =
            derive_replacement(&site, &rules, WORKER, scan.targets.clone(), Some(&base))
                .expect("a replacement keeping an unavailable target is valid");
        assert!(
            replacement
                .targets()
                .iter()
                .any(|target| target.runtime_binding
                    == docker_application_target(WORKER).runtime_binding)
        );
    }

    /// What probing a Mac with Docker Desktop running reports: its Apple GPU, and Docker running Linux
    /// on the Mac's architecture.
    fn mac_with_docker() -> InitialSiteProbeReport {
        InitialSiteProbeReport::described(
            &MachineDescription::named("mac-64g").expect("a named Mac"),
        )
        .expect("a probe of the Mac")
    }

    /// Returns the worker site with the worker declared as a Mac set up without Docker: one native
    /// model target on its Apple GPU and no application target.
    fn native_only_worker() -> (InitializedSite, Site) {
        let (fixture, site) = worker_site();
        let request = InitialSiteRequest::new([InitialInferenceRuntime::Apple], []);
        let choices = NodeTargetChoices::resolve(&request, &mac_with_docker(), "aarch64")
            .expect("the native-only targets");
        (
            fixture,
            with_worker_targets(site, build_execution_targets(WORKER, &choices)),
        )
    }

    /// Returns the native-only worker site after a re-scan on the Mac with Docker committed its
    /// replacement: the native model target and the added Docker application target.
    fn docker_gained_worker() -> (InitializedSite, Site) {
        let (fixture, site) = native_only_worker();
        let scan = scan_replacement(
            WORKER,
            &committed(&site),
            None,
            &mac_with_docker(),
            "aarch64",
            None,
        )
        .expect("the node's scan");
        (fixture, with_worker_targets(site, scan.targets))
    }

    /// Returns `site` with the worker's targets replaced by `targets`, as a committed re-scan leaves it.
    fn with_worker_targets(mut site: Site, targets: Vec<ExecutionTarget>) -> Site {
        site.execution_targets
            .retain(|target| target.site_node_id != WORKER);
        site.execution_targets.extend(targets);
        site
    }

    /// Returns the capability of each target, in order.
    fn capabilities(targets: &[ExecutionTarget]) -> Vec<RescanCapability> {
        targets
            .iter()
            .map(|target| RescanCapability::of(target).expect("a scanned capability"))
            .collect()
    }

    const NODE: &str = "node-gpu";
    const ARCHITECTURE: &str = "amd64";

    /// A Linux amd64 machine with `count` RTX 5090 GPUs, named `gpu0` upwards by their CDI selectors.
    fn machine(count: usize) -> InitialSiteProbeReport {
        let gpus = (0..count)
            .map(|index| {
                format!(
                    "  - id: GPU-fixture-{index}\n    vendor: nvidia\n    model: NVIDIA GeForce RTX 5090\n    driverVersion: \"580.173.02\"\n    memory: {{ architecture: dedicated, totalBytes: 34190917632, reservedBytes: 536870912 }}\n"
                )
            })
            .collect::<String>();
        let yaml = format!(
            "platform: linux/amd64\ncpuCount: 16\nhostMemory: {{ totalBytes: 68719476736, idleUsedBytes: 4294967296 }}\ngpus:\n{gpus}"
        );
        let description = MachineDescription::from_yaml("gpu-machine", &yaml).expect("machine");
        InitialSiteProbeReport::described(&description).expect("probe of the machine")
    }

    fn selector(index: usize) -> String {
        format!("nvidia.com/gpu=gpu{index}")
    }

    /// The targets a node declares after running models on `selectors` of a machine of `count` GPUs,
    /// with a Docker application target holding them.
    fn declared(count: usize, selectors: &[usize]) -> Vec<ExecutionTarget> {
        let request = InitialSiteRequest::new(
            [InitialInferenceRuntime::Nvidia],
            [InitialApplicationRuntime::Docker],
        )
        .with_nvidia_cdi_selectors(selectors.iter().copied().map(selector));
        let choices = NodeTargetChoices::resolve(&request, &machine(count), ARCHITECTURE)
            .expect("the declared targets");
        build_execution_targets(NODE, &choices)
    }

    fn rescan(
        committed: &[ExecutionTarget],
        probe: &InitialSiteProbeReport,
        selection: Option<&[String]>,
    ) -> super::RescanScan {
        scan_replacement(NODE, committed, None, probe, ARCHITECTURE, selection).expect("the scan")
    }

    fn devices(targets: &[ExecutionTarget], capability: RescanCapability) -> Vec<Vec<String>> {
        let mut devices = targets
            .iter()
            .filter(|target| RescanCapability::of(target) == Some(capability))
            .map(|target| target.accelerator_device_ids.clone())
            .collect::<Vec<_>>();
        devices.sort();
        devices
    }

    fn unchanged(committed: &[ExecutionTarget], scan: &super::RescanScan) -> bool {
        let classification = RescanClassification::classify(committed, &scan.targets);
        classification.added.is_empty()
            && classification.changed.is_empty()
            && classification.removed.is_empty()
    }

    #[test]
    fn a_node_on_a_gpu_subset_rescans_as_a_no_op() {
        let committed = declared(3, &[1]);

        let scan = rescan(&committed, &machine(3), None);

        assert!(unchanged(&committed, &scan));
        assert!(scan.unavailable.is_empty());
        assert_eq!(
            devices(&scan.targets, RescanCapability::NvidiaModels),
            vec![vec![selector(1)]]
        );
        assert_eq!(
            devices(&scan.targets, RescanCapability::DockerApplications),
            vec![vec![selector(1)]]
        );
    }

    #[test]
    fn a_selection_in_another_order_than_the_probe_is_a_no_op() {
        let committed = declared(2, &[1, 0]);

        let scan = rescan(&committed, &machine(2), None);

        assert!(unchanged(&committed, &scan));
        assert_eq!(
            devices(&scan.targets, RescanCapability::DockerApplications),
            vec![vec![selector(1), selector(0)]]
        );
    }

    #[test]
    fn a_gpu_the_machine_stopped_reporting_keeps_its_target_and_the_application_target_unchanged() {
        let committed = declared(2, &[0, 1]);

        let scan = rescan(&committed, &machine(1), None);

        assert!(unchanged(&committed, &scan));
        assert_eq!(scan.unavailable.len(), 1);
        let (capability, kept) = &scan.unavailable[0];
        assert_eq!(*capability, RescanCapability::NvidiaModels);
        assert_eq!(
            devices(kept, RescanCapability::NvidiaModels),
            vec![vec![selector(1)]]
        );
        assert_eq!(
            devices(&scan.targets, RescanCapability::DockerApplications),
            vec![vec![selector(0), selector(1)]]
        );
    }

    #[test]
    fn a_machine_that_lost_every_gpu_leaves_the_node_as_declared() {
        let committed = declared(2, &[0, 1]);

        let scan = rescan(&committed, &InitialSiteProbeReport::default(), None);

        assert!(unchanged(&committed, &scan));
        assert_eq!(
            devices(&scan.targets, RescanCapability::DockerApplications),
            vec![vec![selector(0), selector(1)]]
        );
    }

    #[test]
    fn unpicking_a_gpu_removes_its_target_and_narrows_the_application_target() {
        let committed = declared(2, &[0, 1]);

        let scan = rescan(&committed, &machine(2), Some(&[selector(0)]));

        let classification = RescanClassification::classify(&committed, &scan.targets);
        assert_eq!(classification.removed.len(), 1);
        assert_eq!(classification.changed.len(), 1);
        assert!(classification.added.is_empty());
        assert_eq!(
            devices(&scan.targets, RescanCapability::NvidiaModels),
            vec![vec![selector(0)]]
        );
        assert_eq!(
            devices(&scan.targets, RescanCapability::DockerApplications),
            vec![vec![selector(0)]]
        );
    }

    #[test]
    fn a_new_gpu_is_offered_unselected_and_added_when_picked() {
        let committed = declared(1, &[0]);
        let probe = machine(2);

        let choices = gpu_choices(&committed, &probe).expect("the machine offers NVIDIA");
        assert_eq!(
            choices,
            GpuChoices {
                kept: vec![selector(0)],
                vanished: Vec::new(),
                new: vec![selector(1)],
            }
        );
        assert_eq!(choices.preselected(), vec![selector(0)]);
        assert!(unchanged(&committed, &rescan(&committed, &probe, None)));

        let picked = rescan(&committed, &probe, Some(&[selector(0), selector(1)]));
        let classification = RescanClassification::classify(&committed, &picked.targets);
        assert_eq!(classification.added.len(), 1);
        assert_eq!(classification.changed.len(), 1);
        assert_eq!(
            devices(&picked.targets, RescanCapability::DockerApplications),
            vec![vec![selector(0), selector(1)]]
        );
    }

    #[test]
    fn a_node_gaining_nvidia_for_the_first_time_starts_from_every_gpu() {
        let request = InitialSiteRequest::new([], [InitialApplicationRuntime::Docker]);
        let choices = NodeTargetChoices::resolve(&request, &machine(2), ARCHITECTURE)
            .expect("a Docker-only node");
        let committed = build_execution_targets(NODE, &choices);
        let probe = machine(2);

        let gpus = gpu_choices(&committed, &probe).expect("the machine offers NVIDIA");
        assert_eq!(gpus.preselected(), vec![selector(0), selector(1)]);

        let scan = rescan(&committed, &probe, None);
        assert_eq!(
            devices(&scan.targets, RescanCapability::NvidiaModels),
            vec![vec![selector(0)], vec![selector(1)]]
        );
    }

    #[test]
    fn a_selection_naming_an_unknown_gpu_is_refused() {
        let committed = declared(1, &[0]);

        let error = scan_replacement(
            NODE,
            &committed,
            None,
            &machine(1),
            ARCHITECTURE,
            Some(&[selector(7)]),
        )
        .expect_err("the unknown GPU");

        assert!(matches!(
            error,
            RescanScanError::UnknownGpu { selector: unknown } if unknown == selector(7)
        ));
    }

    #[test]
    fn a_machine_without_nvidia_offers_no_gpu_choices() {
        assert_eq!(
            gpu_choices(&declared(1, &[0]), &InitialSiteProbeReport::default()),
            None
        );
    }
}
