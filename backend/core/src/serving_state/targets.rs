//! Private READY serving-target views. The inference controller publishes the node-hosted and
//! upstream targets its router selects from, and each node publishes its own local runtime
//! targets, which only its status reporting and exact-target serving read.
//!
//! Each view carries one target kind, so the router can never dispatch a local runtime binding
//! without the hosting node's exact-target admission. Every target holds a per-deployment lease
//! that is revoked only when that deployment's exact target changes or disappears. Beside the
//! node targets, the router's view holds the engine start each hosting node reports for them,
//! which changes without revoking any lease.

use std::fmt;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, RwLock},
    time::SystemTime,
};

use dotcore_catalog::CatalogModelId;
use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::{
    catalog::v1::{InferenceRequestKind, UpstreamModelBoundary, UpstreamWireProtocol},
    model::v1::StartedContext,
};
use dotcore_site::{
    view::fencing::{ManagerSession, NodeIncarnation},
    worker_channels::WorkerAddress,
};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::inference::{EngineBinding, EngineBindingIdentity, ResolvedModelImageInputCapacity};
use crate::upstream_endpoint::UpstreamEndpoint;

const BINDING_TOKEN_DOMAIN: &[u8] = b"dotcore.model-binding-token.v1\0";

/// A target kind that one serving-target view publishes, with a lease keyed by its deployment.
///
/// Each view carries exactly one kind, so a reader can only see the targets its writers publish:
/// the router reads node and upstream targets, and a node's private serving reads its local ones.
pub(crate) trait PublishedServingTarget: Clone + PartialEq + Send + Sync + 'static {
    fn deployment_id(&self) -> &ModelDeploymentId;

    /// Whether requests admitted to `previous` stay valid once this target replaces it: it
    /// dispatches the same way, so only facts observed about the target may differ.
    fn keeps_leases_of(&self, previous: &Self) -> bool;
}

/// A cloneable private reader of one serving-target view.
///
/// The target type is a compile-time parameter so the router's view can never contain a local
/// runtime target; see [`PublishedServingTarget`].
#[derive(Clone)]
pub(crate) struct ServingTargetsSource<T: PublishedServingTarget = ServingTarget> {
    targets: Arc<RwLock<ServingTargets<T>>>,
    change_observers: Arc<ServingTargetChangeObservers>,
    launches: Arc<RwLock<ServedLaunches>>,
}

/// Reader of the node's own local runtime targets, for its status and private serving.
pub(crate) type LocalServingTargetsSource = ServingTargetsSource<LocalServingTarget>;

impl<T: PublishedServingTarget> ServingTargetsSource<T> {
    /// Registers a callback for changed controller-owned serving-target evidence.
    pub(crate) fn register_change_observer(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        self.change_observers.register(observer);
    }

    /// Returns the complete atomic target view.
    pub(crate) fn snapshot(&self) -> ServingTargetsSnapshot<T> {
        let targets = self
            .targets
            .read()
            .unwrap_or_else(|value| value.into_inner());
        ServingTargetsSnapshot {
            targets: targets.targets.clone(),
        }
    }

    /// Selects one exact target and arms its deployment lease under the source lock.
    ///
    /// The selector must not perform dispatch or I/O; callers dispatch only after this method
    /// returns and the read lock has been released.
    pub(crate) fn admit<S, E>(
        &self,
        select: impl FnOnce(&[T]) -> Result<(T, S), E>,
    ) -> Result<Option<(S, ServingTargetsLease)>, E> {
        let targets = self
            .targets
            .read()
            .unwrap_or_else(|value| value.into_inner());
        let (target, selected) = select(&targets.targets)?;
        Ok(targets
            .targets
            .contains(&target)
            .then(|| targets.leases.lease_for(target.deployment_id()))
            .flatten()
            .map(|lease| (selected, lease)))
    }

    #[cfg(test)]
    pub(crate) fn lease_for(&self, target: &T) -> Option<ServingTargetsLease> {
        let targets = self
            .targets
            .read()
            .unwrap_or_else(|value| value.into_inner());
        targets
            .targets
            .contains(target)
            .then(|| targets.leases.lease_for(target.deployment_id()))
            .flatten()
    }
}

impl ServingTargetsSource<ServingTarget> {
    /// The engine start the hosting node last reported for a published node target of
    /// `deployment_id`; none while the deployment has no node target or its node reports no
    /// start number.
    pub(crate) fn launch(&self, deployment_id: &str) -> Option<ServedLaunch> {
        self.launches
            .read()
            .unwrap_or_else(|value| value.into_inner())
            .get(deployment_id)
            .copied()
    }
}

/// One engine start of a node-hosted deployment, as its hosting node reports it: with the
/// deployment, the key of the launch that telemetry records name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ServedLaunch {
    pub(crate) lifecycle_generation: u64,
    pub(crate) engine_start: u64,

    /// When the engine became ready, on the hosting node's clock; none until the node reports it.
    pub(crate) ready_at: Option<SystemTime>,
}

/// Engine starts of the published node targets, by deployment.
pub(crate) type ServedLaunches = BTreeMap<String, ServedLaunch>;

/// One complete atomic private serving-target snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServingTargetsSnapshot<T = ServingTarget> {
    pub(crate) targets: Vec<T>,
}

/// One target the inference router may select: a node-hosted model deployment, reached in
/// process or over the private channel, or an upstream provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServingTarget {
    Node(NodeServingTarget),

    Upstream(UpstreamServingTarget),
}

impl ServingTarget {
    pub(crate) fn deployment_id(&self) -> &ModelDeploymentId {
        match self {
            Self::Node(target) => &target.deployment_id,
            Self::Upstream(target) => &target.deployment_id,
        }
    }

    /// Returns the request kinds the target serves; upstream targets serve chat only.
    pub(crate) fn request_kinds(&self) -> BTreeSet<InferenceRequestKind> {
        match self {
            Self::Node(target) => target.request_kinds.clone(),
            Self::Upstream(_) => BTreeSet::from([InferenceRequestKind::Chat]),
        }
    }

    /// Returns source-neutral route availability evidence.
    pub(crate) fn route_eligibility(&self) -> ServingTargetEligibility {
        let (deployment_id, reconcile_generation, supports_text, supports_image) = match self {
            Self::Node(target) => (
                target.deployment_id.clone(),
                target.lifecycle_generation,
                true,
                target.image_capacity.is_some(),
            ),
            Self::Upstream(target) => (
                target.deployment_id.clone(),
                target.reconcile_generation,
                target.supports_text,
                target.supports_image,
            ),
        };
        ServingTargetEligibility {
            deployment_id,
            eligible: reconcile_generation > 0,
            supports_text,
            supports_image,
        }
    }
}

impl PublishedServingTarget for ServingTarget {
    fn deployment_id(&self) -> &ModelDeploymentId {
        ServingTarget::deployment_id(self)
    }

    fn keeps_leases_of(&self, previous: &Self) -> bool {
        match (self, previous) {
            (Self::Upstream(target), Self::Upstream(previous)) => target.keeps_leases_of(previous),
            _ => self == previous,
        }
    }
}

/// Source-neutral eligibility and capability evidence for a serving target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServingTargetEligibility {
    pub(crate) deployment_id: ModelDeploymentId,
    pub(crate) eligible: bool,
    pub(crate) supports_text: bool,
    pub(crate) supports_image: bool,
}

/// One private local target and its adapter evidence.
#[derive(Clone)]
pub(crate) struct LocalServingTarget {
    pub(crate) model_id: CatalogModelId,
    pub(crate) engine_kind: i32,
    pub(crate) deployment_id: ModelDeploymentId,
    /// Declared lifecycle generation whose reconciliation published this target.
    pub(crate) lifecycle_generation: u64,
    pub(crate) reconcile_generation: u64,
    pub(crate) binding_identity: EngineBindingIdentity,
    pub(crate) binding: EngineBinding,
    pub(crate) image_capacity: Option<ResolvedModelImageInputCapacity>,

    /// Request kinds the deployment serves, from its immutable deployment snapshot.
    pub(crate) request_kinds: BTreeSet<InferenceRequestKind>,

    /// Context the engine reported once it started; none when it reported none.
    pub(crate) started_context: Option<StartedContext>,
}

impl LocalServingTarget {
    /// Returns the opaque binding token reported as worker serving evidence.
    ///
    /// The token is a domain-separated SHA-256 over the exact engine binding identity, which
    /// binding of that identity serves it, and the lifecycle generation, rendered as lowercase
    /// hex. It names one binding without revealing an endpoint, so a replaced binding, one issued
    /// again after its engine restarted in place, or a new generation always yields a new token.
    pub(crate) fn binding_token(&self) -> String {
        let identity = &self.binding_identity;
        let mut hasher = Sha256::new();
        hasher.update(BINDING_TOKEN_DOMAIN);
        for value in [
            identity.deployment_id(),
            identity.realization_id(),
            identity.service_name(),
        ] {
            hasher.update((value.len() as u64).to_be_bytes());
            hasher.update(value.as_bytes());
        }
        hasher.update(identity.revision().to_be_bytes());
        hasher.update(self.binding.instance().to_be_bytes());
        hasher.update(self.lifecycle_generation.to_be_bytes());
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

impl fmt::Debug for LocalServingTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalServingTarget")
            .field("model_id", &self.model_id)
            .field("deployment_id", &self.deployment_id)
            .field("lifecycle_generation", &self.lifecycle_generation)
            .field("reconcile_generation", &self.reconcile_generation)
            .field("engine_kind", &self.engine_kind)
            .field("binding_identity", &self.binding_identity)
            .field("image_capacity", &self.image_capacity)
            .field("request_kinds", &self.request_kinds)
            .field("started_context", &self.started_context)
            .finish()
    }
}

impl PartialEq for LocalServingTarget {
    fn eq(&self, other: &Self) -> bool {
        self.model_id == other.model_id
            && self.deployment_id == other.deployment_id
            && self.lifecycle_generation == other.lifecycle_generation
            && self.reconcile_generation == other.reconcile_generation
            && self.engine_kind == other.engine_kind
            && self.binding_identity == other.binding_identity
            && self.binding.instance() == other.binding.instance()
            && self.image_capacity == other.image_capacity
            && self.request_kinds == other.request_kinds
            && self.started_context == other.started_context
    }
}

impl Eq for LocalServingTarget {}

impl PublishedServingTarget for LocalServingTarget {
    fn deployment_id(&self) -> &ModelDeploymentId {
        &self.deployment_id
    }

    fn keeps_leases_of(&self, previous: &Self) -> bool {
        self == previous
    }
}

/// One node-hosted target that the manager reaches over the private peer channel.
///
/// It names one exact node realization: the hosting node, the manager session and node
/// incarnation that exchanged its evidence, the lifecycle generation it serves, and the opaque
/// binding token the node reported. Its dispatch view never implements Debug.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct NodeServingTarget {
    pub(crate) deployment_id: ModelDeploymentId,
    pub(crate) lifecycle_generation: u64,
    pub(crate) site_node_id: String,

    /// Catalog model the deployment serves, from its immutable deployment snapshot.
    pub(crate) model_id: CatalogModelId,
    pub(crate) image_capacity: Option<ResolvedModelImageInputCapacity>,

    /// Request kinds the deployment serves, from its immutable deployment snapshot.
    pub(crate) request_kinds: BTreeSet<InferenceRequestKind>,

    /// Context the engine reported once it started, from the hosting node's status; none when
    /// it reported none.
    pub(crate) started_context: Option<StartedContext>,
    dispatch: NodeDispatch,
}

impl NodeServingTarget {
    pub(crate) fn new(
        deployment_id: ModelDeploymentId,
        lifecycle_generation: u64,
        site_node_id: String,
        model_id: CatalogModelId,
        image_capacity: Option<ResolvedModelImageInputCapacity>,
        request_kinds: BTreeSet<InferenceRequestKind>,
        dispatch: NodeDispatch,
    ) -> Self {
        Self {
            deployment_id,
            lifecycle_generation,
            site_node_id,
            model_id,
            image_capacity,
            request_kinds,
            started_context: None,
            dispatch,
        }
    }

    /// Sets the context the engine reported once it started.
    pub(crate) fn with_started_context(mut self, started_context: Option<StartedContext>) -> Self {
        self.started_context = started_context;
        self
    }

    /// Returns the dispatch view to the router adapter after target selection.
    pub(crate) fn dispatch(&self) -> &NodeDispatch {
        &self.dispatch
    }

    /// Replaces the request kinds the target serves.
    #[cfg(test)]
    pub(crate) fn with_request_kinds(
        mut self,
        request_kinds: BTreeSet<InferenceRequestKind>,
    ) -> Self {
        self.request_kinds = request_kinds;
        self
    }
}

impl fmt::Debug for NodeServingTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NodeServingTarget")
            .field("deployment_id", &self.deployment_id)
            .field("lifecycle_generation", &self.lifecycle_generation)
            .field("site_node_id", &self.site_node_id)
            .field("model_id", &self.model_id)
            .field("image_capacity", &self.image_capacity)
            .field("request_kinds", &self.request_kinds)
            .field("started_context", &self.started_context)
            .finish_non_exhaustive()
    }
}

/// Router-private data that reaches and names one exact node realization.
///
/// The transport says how the hosting node is reached; the session, incarnation, and binding
/// token let that node authorize exactly this target. It carries no credential.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct NodeDispatch {
    pub(crate) transport: NodeTransport,
    pub(crate) manager_session: ManagerSession,
    pub(crate) node_incarnation: NodeIncarnation,
    pub(crate) binding_token: String,
}

/// How the router reaches the node hosting one node target, chosen by node identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NodeTransport {
    /// Another node, over the private channel to its declared host and reported private port.
    Remote { address: WorkerAddress },

    /// The node sharing the router's process, through its local serving admission.
    InProcess,
}

/// One private eligible upstream target. Its dispatch view never implements Debug.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct UpstreamServingTarget {
    pub(crate) deployment_id: ModelDeploymentId,
    pub(crate) lifecycle_generation: u64,
    pub(crate) reconcile_generation: u64,
    pub(crate) upstream_model_template_id: String,
    pub(crate) wire_protocol: UpstreamWireProtocol,
    pub(crate) supports_text: bool,
    pub(crate) supports_image: bool,

    /// Context per request the endpoint reports for the model, when it reports one.
    pub(crate) context_per_request: Option<u64>,

    pub(crate) boundary: UpstreamModelBoundary,
    pub(crate) dispatch: UpstreamDispatch,
}

impl fmt::Debug for UpstreamServingTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UpstreamServingTarget")
            .field("deployment_id", &self.deployment_id)
            .field("reconcile_generation", &self.reconcile_generation)
            .field(
                "upstream_model_template_id",
                &self.upstream_model_template_id,
            )
            .field("wire_protocol", &self.wire_protocol)
            .field("supports_text", &self.supports_text)
            .field("supports_image", &self.supports_image)
            .field("context_per_request", &self.context_per_request)
            .field("boundary", &self.boundary)
            .finish_non_exhaustive()
    }
}

/// Router-private dispatch configuration for an eligible upstream target.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct UpstreamDispatch {
    pub(crate) endpoint: UpstreamEndpoint,
    pub(crate) upstream_model_id: String,
    pub(crate) api_key: String,
}

impl fmt::Debug for UpstreamDispatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("UpstreamDispatch([redacted])")
    }
}

impl UpstreamServingTarget {
    /// Returns the dispatch view to the router adapter after target selection.
    pub(crate) fn dispatch(&self) -> &UpstreamDispatch {
        &self.dispatch
    }

    /// Whether this target differs from `previous` at most in what probes observe of the
    /// endpoint, image input and context per request, which change as a sharing site's model
    /// sleeps and wakes and never change how a request in flight is dispatched.
    fn keeps_leases_of(&self, previous: &Self) -> bool {
        *self
            == Self {
                supports_image: self.supports_image,
                context_per_request: self.context_per_request,
                ..previous.clone()
            }
    }
}

/// The private reason that invalidates all leases from one serving-target epoch.
pub(crate) type ServingTargetsRevocationReason = crate::inference::InferenceCancellationReason;

/// A private subscription tied to one serving-target publication epoch.
pub(crate) struct ServingTargetsLease {
    epoch: u64,
    revocation: watch::Receiver<Option<ServingTargetsRevocationReason>>,
}

impl ServingTargetsLease {
    pub(crate) fn into_parts(
        self,
    ) -> (u64, watch::Receiver<Option<ServingTargetsRevocationReason>>) {
        (self.epoch, self.revocation)
    }
}

/// The single writer of one serving-target view; clones share that same view.
#[derive(Clone)]
pub(crate) struct ServingTargetsPublisher<T: PublishedServingTarget = ServingTarget> {
    targets: Arc<RwLock<ServingTargets<T>>>,
    change_observers: Arc<ServingTargetChangeObservers>,
    launches: Arc<RwLock<ServedLaunches>>,
}

/// Writer of the node's own local runtime targets, owned by its model realizer.
pub(crate) type LocalServingTargetsPublisher = ServingTargetsPublisher<LocalServingTarget>;

impl<T: PublishedServingTarget> ServingTargetsPublisher<T> {
    pub(crate) fn new() -> (Self, ServingTargetsSource<T>) {
        let publisher = Self {
            targets: Arc::new(RwLock::new(ServingTargets::default())),
            change_observers: Arc::new(ServingTargetChangeObservers::default()),
            launches: Arc::default(),
        };
        let source = publisher.source();
        (publisher, source)
    }

    /// Returns a reader of the target view this publisher writes.
    pub(crate) fn source(&self) -> ServingTargetsSource<T> {
        ServingTargetsSource {
            targets: Arc::clone(&self.targets),
            change_observers: Arc::clone(&self.change_observers),
            launches: Arc::clone(&self.launches),
        }
    }

    /// Replaces the complete target view in one write operation.
    #[cfg(test)]
    pub(crate) fn publish(&self, targets: Vec<T>) {
        self.replace(|_| targets);
    }

    /// Removes every target when reconciliation cannot confirm their validity.
    pub(crate) fn withdraw_all(&self) {
        self.replace(|_| Vec::new());
    }

    /// Removes targets that are not still valid before any runtime mutation.
    pub(crate) fn retain_deployment(&self, deployment_id: &ModelDeploymentId, targets: &[T]) {
        self.replace(|mut published| {
            published.retain(|target| {
                target.deployment_id() != deployment_id || targets.contains(target)
            });
            published
        });
    }

    /// Replaces one deployment's targets while preserving every unrelated target.
    pub(crate) fn upsert_deployment(&self, deployment_id: &ModelDeploymentId, targets: Vec<T>) {
        self.replace(|mut published| {
            published.retain(|target| target.deployment_id() != deployment_id);
            published.extend(targets);
            published
        });
    }

    /// Withdraws one deployment from its origin path before explicit unload returns.
    pub(crate) fn withdraw_deployment(&self, deployment_id: &ModelDeploymentId) {
        self.replace(|mut published| {
            published.retain(|target| target.deployment_id() != deployment_id);
            published
        });
    }

    /// Replaces the view with `next(current)` under the write lock, revoking the lease of every
    /// deployment whose exact target changed or disappeared, then notifies observers on change.
    fn replace(&self, next: impl FnOnce(Vec<T>) -> Vec<T>) {
        let mut published = self
            .targets
            .write()
            .unwrap_or_else(|value| value.into_inner());
        let targets = next(published.targets.clone());
        let changed = published.replace(targets);
        drop(published);
        if changed {
            self.change_observers.notify();
        }
    }
}

impl ServingTargetsPublisher<ServingTarget> {
    /// Replaces every node target while preserving upstream targets.
    ///
    /// An unchanged node target keeps its lease, so only deployments whose exact target changed
    /// or disappeared are revoked.
    pub(crate) fn replace_node_targets(&self, targets: Vec<NodeServingTarget>) {
        self.replace(|mut published| {
            published.retain(|target| !matches!(target, ServingTarget::Node(_)));
            published.extend(targets.into_iter().map(ServingTarget::Node));
            published
        });
    }

    /// Replaces the engine starts the hosting nodes report for the node targets. Neither leases
    /// nor change observers notice: a launch is request telemetry, not routing evidence.
    pub(crate) fn replace_launches(&self, launches: ServedLaunches) {
        *self
            .launches
            .write()
            .unwrap_or_else(|value| value.into_inner()) = launches;
    }
}

#[derive(Default)]
struct ServingTargetChangeObservers {
    observers: RwLock<Vec<Arc<dyn Fn() + Send + Sync>>>,
}

impl ServingTargetChangeObservers {
    fn register(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        self.observers
            .write()
            .unwrap_or_else(|value| value.into_inner())
            .push(observer);
    }

    fn notify(&self) {
        let observers = self
            .observers
            .read()
            .unwrap_or_else(|value| value.into_inner())
            .clone();
        for observer in observers {
            observer();
        }
    }
}

/// One published target view and the per-deployment leases of its targets.
struct ServingTargets<T> {
    targets: Vec<T>,
    leases: TargetLeaseRegistry,
}

impl<T> Default for ServingTargets<T> {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            leases: TargetLeaseRegistry::default(),
        }
    }
}

impl<T: PublishedServingTarget> ServingTargets<T> {
    /// Installs `targets`, revoking the leases of changed or removed deployments; returns whether
    /// the view changed.
    fn replace(&mut self, targets: Vec<T>) -> bool {
        self.leases.replace(&self.targets, &targets);
        if self.targets == targets {
            return false;
        }
        self.targets = targets;
        true
    }
}

#[derive(Default)]
struct TargetLeaseRegistry {
    next_epoch: u64,
    leases: HashMap<String, TargetLeasePublisher>,
}

struct TargetLeasePublisher {
    epoch: u64,
    revocation: watch::Sender<Option<ServingTargetsRevocationReason>>,
}

impl TargetLeaseRegistry {
    fn replace<T: PublishedServingTarget>(&mut self, previous: &[T], replacement: &[T]) {
        for target in previous {
            let id = target.deployment_id();
            if !replacement.iter().any(|candidate| {
                candidate.deployment_id() == id && candidate.keeps_leases_of(target)
            }) && let Some(lease) = self.leases.remove(&id.0)
            {
                lease
                    .revocation
                    .send_replace(Some(ServingTargetsRevocationReason::RouteRevoked));
            }
        }
        for target in replacement {
            let id = target.deployment_id();
            if !self.leases.contains_key(&id.0) {
                let (revocation, _) = watch::channel(None);
                let epoch = self.next_epoch;
                self.next_epoch = self
                    .next_epoch
                    .checked_add(1)
                    .expect("serving-target revocation epoch exhausted");
                self.leases
                    .insert(id.0.clone(), TargetLeasePublisher { epoch, revocation });
            }
        }
    }

    fn lease_for(&self, deployment_id: &ModelDeploymentId) -> Option<ServingTargetsLease> {
        self.leases
            .get(&deployment_id.0)
            .map(|lease| ServingTargetsLease {
                epoch: lease.epoch,
                revocation: lease.revocation.subscribe(),
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{test_support::*, *};

    #[test]
    fn serving_targets_report_the_request_kinds_they_serve() {
        let decision = BTreeSet::from([InferenceRequestKind::Decision]);

        assert_eq!(
            ServingTarget::Node(node_target_for_test("node-model", "token")).request_kinds(),
            BTreeSet::from([InferenceRequestKind::Chat])
        );
        assert_eq!(
            ServingTarget::Node(
                node_target_for_test("node-model", "token").with_request_kinds(decision.clone())
            )
            .request_kinds(),
            decision
        );
        assert_eq!(
            ServingTarget::Upstream(upstream_target_for_test("upstream")).request_kinds(),
            BTreeSet::from([InferenceRequestKind::Chat])
        );
    }

    #[test]
    fn serving_target_change_observers_only_receive_changed_evidence() {
        let (publisher, source) = ServingTargetsPublisher::new();
        let observed = Arc::new(AtomicUsize::new(0));
        let observer_count = Arc::clone(&observed);
        source.register_change_observer(Arc::new(move || {
            observer_count.fetch_add(1, Ordering::SeqCst);
        }));

        publisher.publish(vec![ServingTarget::Upstream(upstream_target_for_test(
            "upstream-deployment",
        ))]);
        publisher.publish(Vec::new());
        publisher.publish(Vec::new());

        assert_eq!(observed.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn unified_source_arms_the_selected_deployment_lease_before_withdrawal() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        publish_local(&publisher, &["local-deployment", "simulated-deployment"]);

        let source = &sources;
        let (deployment_id, lease) = source
            .admit(|targets| {
                let target = targets
                    .iter()
                    .find(|target| target.deployment_id.0 == "simulated-deployment")
                    .expect("published simulated target")
                    .clone();
                let deployment_id = target.deployment_id.0.clone();
                Ok::<_, ()>((target, deployment_id))
            })
            .expect("selection succeeds")
            .expect("exact target remains published while the source lock is held");
        assert_eq!(deployment_id, "simulated-deployment");

        publisher.withdraw_deployment(&ModelDeploymentId(deployment_id));

        assert_eq!(
            *lease.into_parts().1.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(published_ids(source), ["local-deployment"]);
    }

    #[test]
    fn unified_source_keeps_an_unrelated_deployment_lease_epoch_unchanged() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        publish_local(&publisher, &["local-deployment", "simulated-deployment"]);

        let source = &sources;
        let (_, local_lease) = source
            .admit(|targets| {
                let target = targets
                    .iter()
                    .find(|target| target.deployment_id.0 == "local-deployment")
                    .expect("published Local target")
                    .clone();
                Ok::<_, ()>((target, ()))
            })
            .expect("selection succeeds")
            .expect("Local target is published");
        let (epoch, revocation) = local_lease.into_parts();

        publisher.withdraw_deployment(&ModelDeploymentId("simulated-deployment".to_owned()));

        let (_, retained_lease) = source
            .admit(|targets| {
                let target = targets
                    .iter()
                    .find(|target| target.deployment_id.0 == "local-deployment")
                    .expect("retained Local target")
                    .clone();
                Ok::<_, ()>((target, ()))
            })
            .expect("selection succeeds")
            .expect("Local target remains published");
        assert_eq!(retained_lease.into_parts().0, epoch);
        assert_eq!(*revocation.borrow(), None);
    }

    #[test]
    fn publication_replaces_the_complete_serving_snapshot() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        publish_local(&publisher, &["live-deployment"]);

        publisher.withdraw_all();

        assert!(sources.snapshot().targets.is_empty());
    }

    #[test]
    fn changed_publication_revokes_only_its_origin_and_unchanged_publication_keeps_its_epoch() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        publish_local(&publisher, &["live-deployment", "simulated-deployment"]);
        let live_target = sources.snapshot().targets[0].clone();
        let simulated_target = sources.snapshot().targets[1].clone();
        let live_lease = sources.lease_for(&live_target).expect("live lease");
        let simulated_lease = sources
            .lease_for(&simulated_target)
            .expect("Simulated lease");
        let (live_epoch, live_revocation) = live_lease.into_parts();
        let (simulated_epoch, simulated_revocation) = simulated_lease.into_parts();

        publish_local(&publisher, &["live-deployment", "simulated-deployment"]);
        let unchanged_live = sources.lease_for(&live_target).expect("live lease");
        let unchanged_simulated = sources
            .lease_for(&simulated_target)
            .expect("Simulated lease");
        assert_eq!(unchanged_live.into_parts().0, live_epoch);
        assert_eq!(unchanged_simulated.into_parts().0, simulated_epoch);
        assert_eq!(*live_revocation.borrow(), None);
        assert_eq!(*simulated_revocation.borrow(), None);

        publisher.withdraw_deployment(&ModelDeploymentId("live-deployment".to_owned()));

        assert_eq!(
            *live_revocation.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(*simulated_revocation.borrow(), None);
        assert_eq!(published_ids(&sources), ["simulated-deployment"]);
    }

    #[test]
    fn upstream_withdrawal_revokes_only_its_lease_and_preserves_node_continuity() {
        let (publisher, sources) = ServingTargetsPublisher::new();
        let node = ServingTarget::Node(node_target_for_test("node-deployment", &"b".repeat(64)));
        let upstream = ServingTarget::Upstream(upstream_target_for_test("upstream-deployment"));
        publisher.publish(vec![node.clone(), upstream.clone()]);
        let node_lease = sources.lease_for(&node).expect("node lease");
        let upstream_lease = sources.lease_for(&upstream).expect("upstream lease");

        publisher.withdraw_deployment(upstream.deployment_id());

        assert_eq!(*node_lease.into_parts().1.borrow(), None);
        assert_eq!(
            *upstream_lease.into_parts().1.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(sources.snapshot().targets, vec![node]);
    }

    #[test]
    fn per_deployment_retain_preserves_unrelated_targets_and_revokes_only_changed_origin() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        publish_local(&publisher, &["live-deployment", "simulated-deployment"]);
        let live_target = sources.snapshot().targets[0].clone();
        let simulated_target = sources.snapshot().targets[1].clone();
        let live_lease = sources.lease_for(&live_target).expect("live lease");
        let simulated_lease = sources
            .lease_for(&simulated_target)
            .expect("Simulated lease");
        let (_, live_revocation) = live_lease.into_parts();
        let (_, simulated_revocation) = simulated_lease.into_parts();

        publisher.retain_deployment(&ModelDeploymentId("live-deployment".to_owned()), &[]);

        assert_eq!(published_ids(&sources), ["simulated-deployment"]);
        assert_eq!(
            *live_revocation.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(*simulated_revocation.borrow(), None);
    }

    #[test]
    fn per_deployment_upsert_preserves_unrelated_targets_and_revokes_changed_origin() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        publish_local(&publisher, &["live-deployment", "simulated-deployment"]);
        let live_target = sources.snapshot().targets[0].clone();
        let simulated_target = sources.snapshot().targets[1].clone();
        let live_lease = sources.lease_for(&live_target).expect("live lease");
        let simulated_lease = sources
            .lease_for(&simulated_target)
            .expect("Simulated lease");
        let (_, live_revocation) = live_lease.into_parts();
        let (_, simulated_revocation) = simulated_lease.into_parts();
        let replacement = LocalServingTarget {
            reconcile_generation: 7,
            ..local_target_for_test("live-deployment", None)
        };

        publisher.upsert_deployment(
            &ModelDeploymentId("live-deployment".to_owned()),
            vec![replacement],
        );

        let snapshot = sources.snapshot();
        let replaced = snapshot
            .targets
            .iter()
            .find(|target| target.deployment_id.0 == "live-deployment")
            .expect("replaced Local target");
        assert_eq!(replaced.reconcile_generation, 7);
        assert_eq!(sources.snapshot().targets.len(), 2);
        assert_eq!(
            *live_revocation.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(*simulated_revocation.borrow(), None);
    }

    #[test]
    fn node_target_replacement_never_revokes_an_admitted_upstream_lease() {
        let (publisher, sources) = ServingTargetsPublisher::new();
        publisher.upsert_deployment(
            &ModelDeploymentId("upstream-deployment".to_owned()),
            vec![ServingTarget::Upstream(upstream_target_for_test(
                "upstream-deployment",
            ))],
        );
        let (target, lease) = sources
            .admit(|targets| {
                let [target] = targets else {
                    panic!("expected only the upstream target");
                };
                Ok::<_, ()>((target.clone(), target.clone()))
            })
            .expect("selection succeeds")
            .expect("upstream target is admitted");
        let (epoch, revocation) = lease.into_parts();

        publisher.replace_node_targets(vec![node_target_for_test(
            "node-deployment",
            &"b".repeat(64),
        )]);
        publisher.replace_node_targets(Vec::new());

        assert!(matches!(target, ServingTarget::Upstream(_)));
        assert_eq!(sources.snapshot().targets, vec![target.clone()]);
        let retained = sources.lease_for(&target).expect("retained upstream lease");
        assert_eq!(retained.into_parts().0, epoch);
        assert_eq!(*revocation.borrow(), None);
    }

    #[test]
    fn node_replacement_revokes_only_changed_deployments() {
        let (publisher, sources) = ServingTargetsPublisher::new();
        let kept = node_target_for_test("kept-deployment", &"b".repeat(64));
        let replaced = node_target_for_test("replaced-deployment", &"b".repeat(64));
        publisher.replace_node_targets(vec![kept.clone(), replaced.clone()]);
        let (kept_epoch, kept_revocation) = sources
            .lease_for(&ServingTarget::Node(kept.clone()))
            .expect("kept lease")
            .into_parts();
        let (_, replaced_revocation) = sources
            .lease_for(&ServingTarget::Node(replaced))
            .expect("replaced lease")
            .into_parts();

        let new_token = node_target_for_test("replaced-deployment", &"c".repeat(64));
        publisher.replace_node_targets(vec![kept.clone(), new_token.clone()]);

        assert_eq!(
            sources.snapshot().targets,
            vec![
                ServingTarget::Node(kept.clone()),
                ServingTarget::Node(new_token),
            ]
        );
        assert_eq!(
            *replaced_revocation.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(*kept_revocation.borrow(), None);
        assert_eq!(
            sources
                .lease_for(&ServingTarget::Node(kept))
                .expect("kept lease")
                .into_parts()
                .0,
            kept_epoch
        );
    }

    #[test]
    fn node_target_debug_omits_private_dispatch() {
        let target = node_target_for_test("node-deployment", &"b".repeat(64));
        let rendered = format!("{target:?}");

        assert!(rendered.contains("node-deployment"));
        assert!(!rendered.contains("127.0.0.2"));
        assert!(!rendered.contains("47123"));
        assert!(!rendered.contains(&"b".repeat(64)));
        assert!(!rendered.contains(&"1".repeat(32)));
    }

    /// Publishes one local target per id in `deployment_ids`, in order.
    fn publish_local(publisher: &LocalServingTargetsPublisher, deployment_ids: &[&str]) {
        publisher.publish(
            deployment_ids
                .iter()
                .map(|deployment_id| local_target_for_test(deployment_id, None))
                .collect(),
        );
    }

    fn published_ids(sources: &LocalServingTargetsSource) -> Vec<String> {
        sources
            .snapshot()
            .targets
            .into_iter()
            .map(|target| target.deployment_id.0)
            .collect()
    }
}

#[cfg(test)]
pub(super) mod test_support {
    //! Serving targets of each kind, for the tests of serving state and its readers.

    use std::{collections::BTreeSet, sync::Arc};

    use dotcore_catalog::CatalogModelId;
    use dotcore_domain::{clock::SystemClock, deployment::ModelDeploymentId, timing::Timing};
    use dotcore_proto::dotcore::{
        catalog::v1::{InferenceRequestKind, UpstreamModelBoundary, UpstreamWireProtocol},
        engine::v1::EngineKind,
    };
    use dotcore_site::view::fencing::{ManagerSession, NodeIncarnation};

    use super::{
        LocalServingTarget, NodeDispatch, NodeServingTarget, NodeTransport, UpstreamDispatch,
        UpstreamEndpoint, UpstreamServingTarget,
    };
    use crate::inference::{
        EngineBindingIdentity, NativeInferenceProvider as _, ResolvedModelImageInputCapacity,
        simulated::SimulatedNativeProvider,
    };

    pub(crate) fn upstream_target_for_test(deployment_id: &str) -> UpstreamServingTarget {
        upstream_target_for_test_with_dispatch(
            deployment_id,
            "https://test.example/v1",
            "private-model",
            "test-secret",
        )
    }

    pub(crate) fn upstream_target_for_test_with_dispatch(
        deployment_id: &str,
        base_url: &str,
        upstream_model_id: &str,
        api_key: &str,
    ) -> UpstreamServingTarget {
        UpstreamServingTarget {
            lifecycle_generation: 1,
            deployment_id: ModelDeploymentId(deployment_id.to_owned()),
            reconcile_generation: 1,
            upstream_model_template_id: "test-upstream".to_owned(),
            wire_protocol: UpstreamWireProtocol::OpenaiCompatible,
            supports_text: true,
            supports_image: false,
            context_per_request: None,
            boundary: UpstreamModelBoundary {
                locality: 1,
                trust_domain: "test.example".to_owned(),
                data_egress_class: 1,
            },
            dispatch: UpstreamDispatch {
                endpoint: UpstreamEndpoint::BaseUrl(base_url.parse().expect("test upstream URL")),
                upstream_model_id: upstream_model_id.to_owned(),
                api_key: api_key.to_owned(),
            },
        }
    }

    pub(crate) fn node_target_for_test(
        deployment_id: &str,
        binding_token: &str,
    ) -> NodeServingTarget {
        NodeServingTarget::new(
            ModelDeploymentId(deployment_id.to_owned()),
            1,
            "worker-one".to_owned(),
            CatalogModelId("fixture-model".to_owned()),
            None,
            BTreeSet::from([InferenceRequestKind::Chat]),
            NodeDispatch {
                transport: NodeTransport::Remote {
                    address: "127.0.0.2:47123".parse().expect("worker address"),
                },
                manager_session: ManagerSession::parse("a".repeat(32)).expect("manager session"),
                node_incarnation: NodeIncarnation::parse("1".repeat(32))
                    .expect("worker incarnation"),
                binding_token: binding_token.to_owned(),
            },
        )
    }

    pub(crate) fn local_target_for_test(
        deployment_id: &str,
        image_capacity: Option<ResolvedModelImageInputCapacity>,
    ) -> LocalServingTarget {
        let identity = EngineBindingIdentity::new(
            deployment_id,
            format!("{deployment_id}-realization"),
            "http",
            1,
        )
        .expect("binding identity");
        let binding = SimulatedNativeProvider::new(Timing::test().simulated, Arc::new(SystemClock))
            .bind(identity, "fixture-model".to_owned())
            .expect("engine binding");
        LocalServingTarget {
            model_id: CatalogModelId("fixture-model".to_owned()),
            deployment_id: ModelDeploymentId(deployment_id.to_owned()),
            lifecycle_generation: 1,
            reconcile_generation: 1,
            engine_kind: EngineKind::LlamaCpp as i32,
            binding_identity: binding.identity().clone(),
            binding,
            image_capacity,
            request_kinds: BTreeSet::from([InferenceRequestKind::Chat]),
            started_context: None,
        }
    }
}
