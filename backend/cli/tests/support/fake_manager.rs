//! An in-process stand-in for the running site manager's management API, which `dotc model`,
//! `dotc application`, `dotc scheduler` and `dotc code` contract tests start on a free loopback port and pass to
//! `dotc` through `DOTCORE_MANAGEMENT_ADDR`, for example seeded with one ready and one paused
//! deployment.
//!
//! It keeps deployments and inference routes in memory and changes deployments the way the manager
//! accepts a lifecycle request, without reconciling afterwards, so a test can seed state, run
//! `dotc`, and compare the state before and after. Every call is recorded, and a test can script one call to fail with a
//! chosen status or to answer without changing anything. Scheduling rules follow the manager's
//! rule changes: known target deployments, the exact generation, and a generation raised by one.
//! Model shares follow the manager's share changes: a known route, a share string the real codec
//! encodes, and a revocation that stays.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, mpsc},
    thread,
    time::Duration,
};

use dotcore_proto::dotcore::{
    access::v1::{
        ApiKey, CreateApiKeyRequest, CreateApiKeyResponse, CreateModelShareRequest,
        CreateModelShareResponse, GetSignInStatusRequest, GetSignInStatusResponse,
        ListApiKeysRequest, ListApiKeysResponse, ListModelSharesRequest, ListModelSharesResponse,
        ModelShare, ModelShareUsage, ModelShareView, RevokeApiKeyRequest, RevokeApiKeyResponse,
        RevokeModelShareRequest, RevokeModelShareResponse, SignInRequest, SignInResponse,
        SignOutRequest, SignOutResponse,
        api_key_service_server::{ApiKeyService, ApiKeyServiceServer},
        model_share_service_server::{ModelShareService, ModelShareServiceServer},
        session_service_server::{SessionService, SessionServiceServer},
    },
    application::v1::{
        self as application, ApplicationDeployment, ApplicationDeploymentDesiredState,
        ApplicationDeploymentState, ApplicationLifecycleState, ListApplicationDeploymentsRequest,
        ListApplicationDeploymentsResponse, PauseDeploymentRequest, PauseDeploymentResponse,
        RemoveApplicationDeploymentRequest, RemoveApplicationDeploymentResponse,
        ResolvedApplicationDeploymentSnapshot, ResumeDeploymentRequest, ResumeDeploymentResponse,
        application_deployment_service_server::{
            ApplicationDeploymentService, ApplicationDeploymentServiceServer,
        },
    },
    catalog::v1::{
        self as catalog,
        catalog_service_server::{CatalogService, CatalogServiceServer},
    },
    deployment::v1::ExactPlacement,
    inference::v1::{
        self as inference,
        route_service_server::{RouteService, RouteServiceServer},
    },
    model::v1::{
        self as model, AlreadyAddedSharedModel, CheckSharedModelAddSupportRequest,
        CheckSharedModelAddSupportResponse, CheckSharedModelRequest, CheckSharedModelResponse,
        CreateModelDeploymentRequest, CreateModelDeploymentResponse,
        EstimateLocalModelResourcesRequest, EstimateLocalModelResourcesResponse,
        FollowDeploymentLogsRequest, FollowDeploymentLogsResponse, ListCatalogSupportRequest,
        ListCatalogSupportResponse, ListModelDeploymentsRequest, ListModelDeploymentsResponse,
        ListModelProfileCompatibilityRequest, ListModelProfileCompatibilityResponse,
        ListModelRecommendationsRequest, ListModelRecommendationsResponse, ModelDeployment,
        ModelDeploymentDesiredState, ModelDeploymentIntent, ModelDeploymentSnapshot,
        ModelDeploymentState, ModelDeploymentStatus, PauseModelRequest, PauseModelResponse,
        PreviewLocalModelDeploymentRequest, PreviewLocalModelDeploymentResponse,
        ReadDeploymentLogsRequest, ReadDeploymentLogsResponse, RemoveModelDeploymentRequest,
        RemoveModelDeploymentResponse, ResolvedEngineArtifact,
        ResolvedLocalModelDeploymentSnapshot, ResumeModelRequest, ResumeModelResponse,
        UpdateModelDeploymentMetadataRequest, UpdateModelDeploymentMetadataResponse,
        UpdateModelDeploymentRequest, UpdateModelDeploymentResponse,
        model_deployment_service_server::{ModelDeploymentService, ModelDeploymentServiceServer},
        model_deployment_snapshot,
    },
    scheduling::v1::{
        CreateSchedulingRuleRequest, CreateSchedulingRuleResponse, DeleteSchedulingRuleRequest,
        DeleteSchedulingRuleResponse, GetSchedulingRuleRequest, GetSchedulingRuleResponse,
        IdleRule, ListSchedulingRulesRequest, ListSchedulingRulesResponse,
        ReplaceSchedulingRuleRequest, ReplaceSchedulingRuleResponse, SchedulingRule,
        SchedulingRuleMemberStatus, SchedulingRuleView, SwapGroupRule,
        create_scheduling_rule_request, replace_scheduling_rule_request,
        scheduling_rule::Kind as RuleKind,
        scheduling_rule_service_server::{SchedulingRuleService, SchedulingRuleServiceServer},
    },
    site::v1::{
        ApproveJoinRequest, ApproveJoinResponse, CancelJoinRequest, CancelJoinResponse,
        ConfiguredExecutionTarget, ExecutionTargetWorkloadKind, GetConsoleSettingsRequest,
        GetConsoleSettingsResponse, GetHuggingFaceTokenStatusRequest,
        GetHuggingFaceTokenStatusResponse, ListConfiguredExecutionTargetsRequest,
        ListConfiguredExecutionTargetsResponse, ListHardwareSnapshotsRequest,
        ListHardwareSnapshotsResponse, ListMachinesRequest, ListMachinesResponse, Machine,
        MachineRemovalDeployment, MachineRemovalDeploymentKind, MachineRemovalPlan,
        MachineRemovalRefusal, MachineRemovalRefusalReason, RejectJoinRequest, RejectJoinResponse,
        RemoveMachineRequest, RemoveMachineResponse, StartJoinRequest, StartJoinResponse,
        UpdateConsoleSettingsRequest, UpdateConsoleSettingsResponse, UpdateHuggingFaceTokenRequest,
        UpdateHuggingFaceTokenResponse, WatchJoinRequest, WatchJoinResponse,
        remove_machine_response,
        site_membership_service_server::{SiteMembershipService, SiteMembershipServiceServer},
        site_service_server::{SiteService, SiteServiceServer},
    },
    watch::v1::{
        KeyedResource, WatchResourcesRequest, WatchResourcesResponse, keyed_resource,
        resource_subscription,
        resource_watch_service_server::{ResourceWatchService, ResourceWatchServiceServer},
        watch_resources_response,
    },
};
use dotcore_proto::google::protobuf::Timestamp;
use tokio::sync::{mpsc as async_mpsc, oneshot};
use tonic::{
    Request, Response, Status,
    transport::{Server, server::TcpIncoming},
};

/// Node id of the node that seeded deployments run on.
pub const NODE_ID: &str = "node-1";

/// Display name the fake reports for [`NODE_ID`].
pub const NODE_NAME: &str = "gb10-host";

/// Model execution target of [`NODE_ID`] that seeded deployments are placed on.
pub const MODEL_TARGET_ID: &str = "node-1-model";

/// Application execution target of [`NODE_ID`] that seeded application deployments are placed on.
pub const APPLICATION_TARGET_ID: &str = "node-1-apps";

/// Display name of [`MODEL_TARGET_ID`].
pub const MODEL_TARGET_NAME: &str = "Simulated models";

/// Display name of [`APPLICATION_TARGET_ID`].
pub const APPLICATION_TARGET_NAME: &str = "Docker applications";

/// How long starting the fake may take before the test fails.
const START_DEADLINE: Duration = Duration::from_secs(30);

/// How long a test waits for the client to open a watch before it fails.
const WATCH_DEADLINE: Duration = Duration::from_secs(30);

/// A running fake manager, stopped when dropped.
pub struct FakeManager {
    address: SocketAddr,
    state: Arc<Mutex<FakeState>>,
    watches: Arc<Mutex<VecDeque<PendingWatch>>>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FakeManager {
    /// Starts serving `state` on a free loopback port.
    pub fn start(state: FakeState) -> Self {
        let open_site = state.authentication_disabled;
        let state = Arc::new(Mutex::new(state));
        let (bound, address) = mpsc::channel();
        let (shutdown, stop) = oneshot::channel::<()>();
        let served = Arc::clone(&state);
        let watches = Arc::new(Mutex::new(VecDeque::new()));
        let served_watches = Arc::clone(&watches);
        let thread = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("fake manager runtime");
            runtime.block_on(async move {
                let incoming =
                    TcpIncoming::bind(([127, 0, 0, 1], 0).into()).expect("bind fake manager");
                bound
                    .send(incoming.local_addr().expect("fake manager address"))
                    .expect("report fake manager address");
                Server::builder()
                    .add_service(ModelDeploymentServiceServer::new(FakeModels {
                        state: Arc::clone(&served),
                    }))
                    .add_service(ApplicationDeploymentServiceServer::new(FakeApplications {
                        state: Arc::clone(&served),
                    }))
                    .add_service(CatalogServiceServer::new(FakeCatalogService {
                        state: Arc::clone(&served),
                    }))
                    .add_service(SchedulingRuleServiceServer::new(FakeScheduling {
                        state: Arc::clone(&served),
                    }))
                    .add_service(ModelShareServiceServer::new(FakeShares {
                        state: Arc::clone(&served),
                    }))
                    .add_service(SessionServiceServer::new(FakeSessions(open_site)))
                    .add_service(ApiKeyServiceServer::new(FakeKeys {
                        state: Arc::clone(&served),
                    }))
                    .add_service(SiteServiceServer::new(FakeSite {
                        state: Arc::clone(&served),
                    }))
                    .add_service(RouteServiceServer::new(FakeRoutes {
                        state: Arc::clone(&served),
                    }))
                    .add_service(ResourceWatchServiceServer::new(FakeWatch {
                        state: Arc::clone(&served),
                        watches: served_watches,
                    }))
                    .add_service(SiteMembershipServiceServer::new(FakeMembership {
                        state: served,
                    }))
                    .serve_with_incoming_shutdown(incoming, async {
                        let _ = stop.await;
                    })
                    .await
                    .expect("fake manager serves");
            });
        });
        let address = address
            .recv_timeout(START_DEADLINE)
            .expect("fake manager starts");

        Self {
            address,
            state,
            watches,
            shutdown: Some(shutdown),
            thread: Some(thread),
        }
    }

    /// The loopback address to pass as `--manager` or `DOTCORE_MANAGEMENT_ADDR`.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Locks the in-memory state so a test can read or change it between calls.
    pub fn state(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().expect("fake manager state")
    }

    /// Returns a copy of one seeded model deployment.
    pub fn model_deployment(&self, id: &str) -> ModelDeployment {
        self.state()
            .model_deployments
            .iter()
            .find(|deployment| deployment.model_deployment_id == id)
            .cloned()
            .unwrap_or_else(|| panic!("fake manager has no model deployment {id:?}"))
    }

    /// Returns a copy of one seeded application deployment.
    pub fn application_deployment(&self, id: &str) -> ApplicationDeployment {
        self.state()
            .application_deployments
            .iter()
            .find(|deployment| deployment.application_deployment_id == id)
            .cloned()
            .unwrap_or_else(|| panic!("fake manager has no application deployment {id:?}"))
    }

    /// Scripts the next `WatchResources` call the client opens, and returns the handle that drives
    /// its stream. Scripted streams are taken in order, one per call; a call with none scripted
    /// fails.
    pub fn script_watch(&self) -> WatchStream {
        let (steps, events) = async_mpsc::unbounded_channel();
        let (subscribed_tx, subscribed) = mpsc::channel();
        self.watches
            .lock()
            .expect("fake manager watches")
            .push_back(PendingWatch {
                events,
                subscribed: subscribed_tx,
            });
        WatchStream { steps, subscribed }
    }

    /// Returns every call received so far, oldest first.
    pub fn calls(&self) -> Vec<Call> {
        self.state().calls.clone()
    }
}

impl Drop for FakeManager {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the fake serves and what it has received.
#[derive(Debug, Default)]
pub struct FakeState {
    pub authentication_disabled: bool,
    /// Model deployments in list order.
    pub model_deployments: Vec<ModelDeployment>,

    /// Application deployments in list order.
    pub application_deployments: Vec<ApplicationDeployment>,

    /// Values the reveal calls return, by parameter ID or upstream secret name.
    pub secrets: BTreeMap<String, String>,

    /// Execution targets that carry the node display names.
    pub execution_targets: Vec<ConfiguredExecutionTarget>,

    /// Logs every model deployment serves, and the logs requests received.
    pub model_logs: FakeModelLogs,

    /// Logs every application deployment serves, and the logs requests received.
    pub application_logs: FakeApplicationLogs,

    /// Machines of the site, which the membership service removes.
    pub machines: Vec<FakeMachine>,

    /// The model catalog, what the deploy reads answer, and the deploy requests received.
    pub catalog: FakeCatalog,

    /// Scheduling rules in list order, and the rule changes received.
    pub scheduling: FakeSchedulingRules,

    /// Model shares in list order, and the share changes received.
    pub shares: FakeModelShares,

    /// API key inventory and the creation requests received.
    pub api_keys: FakeApiKeys,

    /// Scripted answers that replace the normal behavior of one call.
    pub scripted: HashMap<Rpc, Scripted>,

    /// Every call received, oldest first.
    pub calls: Vec<Call>,
}

impl FakeState {
    /// Serves `deployments` with the model target of [`NODE_ID`] named [`NODE_NAME`].
    pub fn with_models(deployments: Vec<ModelDeployment>) -> Self {
        Self {
            model_deployments: deployments,
            execution_targets: vec![model_execution_target(NODE_ID, NODE_NAME, MODEL_TARGET_ID)],
            ..Self::default()
        }
    }
}

impl FakeState {
    /// Serves `deployments` with the application target of [`NODE_ID`] named [`NODE_NAME`].
    pub fn with_applications(deployments: Vec<ApplicationDeployment>) -> Self {
        Self {
            application_deployments: deployments,
            execution_targets: vec![application_execution_target(
                NODE_ID,
                NODE_NAME,
                APPLICATION_TARGET_ID,
            )],
            ..Self::default()
        }
    }
}

/// The model catalog the fake serves, the answers of the model deploy reads, and every deploy
/// request received, so a test can assert the exact request `dotc` built.
#[derive(Debug, Default)]
pub struct FakeCatalog {
    /// Catalog models in list order.
    pub models: Vec<catalog::Model>,

    /// The answer of every profile compatibility read.
    pub compatibility: ListModelProfileCompatibilityResponse,

    /// The answer of every deployment preview.
    pub preview: PreviewLocalModelDeploymentResponse,

    /// The answer of a deployment preview that names an engine release, by release ID, in place of
    /// `preview`; an `Err` is the manager's refusal of that release.
    pub release_previews: HashMap<String, Result<PreviewLocalModelDeploymentResponse, Status>>,

    /// The answer of every resource estimate.
    pub estimate: EstimateLocalModelResourcesResponse,

    /// Profile compatibility requests received, oldest first.
    pub compatibility_requests: Vec<ListModelProfileCompatibilityRequest>,

    /// Deployment preview requests received, oldest first.
    pub preview_requests: Vec<PreviewLocalModelDeploymentRequest>,

    /// Resource estimate requests received, oldest first.
    pub estimate_requests: Vec<EstimateLocalModelResourcesRequest>,

    /// Create requests received, oldest first.
    pub create_requests: Vec<CreateModelDeploymentRequest>,

    /// When set, a friend's model create answers it was already added, served by the route
    /// inside when there is one, in place of adding it.
    pub already_added_route: Option<Option<String>>,

    /// Lose the response after saving the model.
    pub lose_create_response: bool,

    /// Catalog applications.
    pub applications: Vec<catalog::Application>,

    /// The targets every application can take now, best first.
    pub application_targets: Vec<application::ApplicationTargetOption>,

    /// The site's inference routes.
    pub routes: Vec<inference::InferenceRouteView>,

    /// Application create requests received, in order.
    pub application_create_requests: Vec<application::CreateApplicationDeploymentRequest>,
}

/// A faked management call.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Rpc {
    ListModelDeployments,

    WatchResources,

    PauseModel,

    ResumeModel,

    RemoveModelDeployment,

    RevealModelDeploymentSecret,

    GetApplicationDeployment,

    ListApplicationDeployments,

    PauseApplicationDeployment,

    ResumeApplicationDeployment,

    RemoveApplicationDeployment,

    RevealApplicationDeploymentSecret,

    ListConfiguredExecutionTargets,

    ListSchedulingRules,

    CreateSchedulingRule,

    ReplaceSchedulingRule,

    DeleteSchedulingRule,

    ListModelShares,

    CreateModelShare,

    RevokeModelShare,

    ListApiKeys,

    CreateApiKey,

    RevokeApiKey,

    ReadModelLogs,

    FollowModelLogs,

    ReadApplicationLogs,

    FollowApplicationLogs,

    ListMachines,

    /// A removal preview, which changes nothing.
    PreviewMachineRemoval,

    RemoveMachine,

    ListModels,

    ListModelProfileCompatibility,

    PreviewLocalModelDeployment,

    EstimateLocalModelResources,

    CreateModelDeployment,

    CheckSharedModelAddSupport,

    ListApplications,

    ListApplicationTargets,

    CreateApplicationDeployment,

    ListRoutes,
}

/// The scheduling rules the rule service holds, and the rule changes it received.
#[derive(Debug, Default)]
pub struct FakeSchedulingRules {
    /// Rules with their targets' live status, in list order.
    pub rules: Vec<SchedulingRuleView>,

    /// Accepted creations.
    pub created: Vec<CreateSchedulingRuleRequest>,

    /// Every replacement received, refused ones included.
    pub replaced: Vec<ReplaceSchedulingRuleRequest>,

    /// Every deletion received, refused ones included.
    pub deleted: Vec<DeleteSchedulingRuleRequest>,

    /// Creations accepted so far, which numbers the ids of new rules.
    created_count: usize,
}

/// API key metadata and the requests that created it.
#[derive(Debug, Default)]
pub struct FakeApiKeys {
    pub keys: Vec<ApiKey>,
    pub created: Vec<CreateApiKeyRequest>,
}

/// Synthetic bearer value returned only by the create call.
pub const FAKE_API_KEY_SECRET: &str = "synthetic-inference-bearer";

/// The model shares the share service holds, and the share changes it received.
#[derive(Debug, Default)]
pub struct FakeModelShares {
    /// Shares with their usage, in list order.
    pub shares: Vec<ModelShareView>,

    /// Every creation received, refused ones included.
    pub created: Vec<CreateModelShareRequest>,

    /// The share string of every accepted creation, in order.
    pub share_strings: Vec<String>,

    /// Every revocation received, refused ones included.
    pub revoked: Vec<RevokeModelShareRequest>,
}

/// One machine of the fake site and the deployments placed on it.
#[derive(Clone, Debug)]
pub struct FakeMachine {
    pub node_id: String,
    pub display_name: String,
    pub site_manager: bool,
    pub connected: bool,

    /// Model deployment ids placed on the machine.
    pub deployments: Vec<String>,
}

impl FakeMachine {
    /// A connected worker without deployments.
    pub fn worker(node_id: &str, display_name: &str) -> Self {
        Self {
            node_id: node_id.to_owned(),
            display_name: display_name.to_owned(),
            site_manager: false,
            connected: true,
            deployments: Vec::new(),
        }
    }

    /// The site manager's machine.
    pub fn manager(node_id: &str, display_name: &str) -> Self {
        Self {
            site_manager: true,
            ..Self::worker(node_id, display_name)
        }
    }
}

/// The logs the model deployment service answers with: one read page, then the events of a
/// follow, which ends after them as when the deployment is removed.
#[derive(Debug, Default)]
pub struct FakeModelLogs {
    pub page: model::ReadDeploymentLogsResponse,
    pub follow: Vec<Result<model::FollowDeploymentLogsResponse, Status>>,
    pub reads: Vec<model::ReadDeploymentLogsRequest>,
    pub follows: Vec<model::FollowDeploymentLogsRequest>,
}

/// The logs the application deployment service answers with, as [`FakeModelLogs`].
#[derive(Debug, Default)]
pub struct FakeApplicationLogs {
    pub page: application::ReadDeploymentLogsResponse,
    pub follow: Vec<Result<application::FollowDeploymentLogsResponse, Status>>,
    pub reads: Vec<application::ReadDeploymentLogsRequest>,
    pub follows: Vec<application::FollowDeploymentLogsRequest>,
}

/// One received call and the deployment id it named, if any.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Call {
    pub rpc: Rpc,
    pub id: Option<String>,
}

/// A scripted answer to one call.
#[derive(Clone, Debug)]
pub enum Scripted {
    /// Fail with this status, as the manager does when it refuses a request.
    Fail(Status),

    /// Answer with the deployment as it is, without changing it.
    Unchanged,
}

/// The test's handle on one scripted resource watch. The test pushes payloads, heartbeats and the
/// end of the stream; nothing is sent until it does, so a stream stays silent and open between
/// pushes. Dropping the handle ends the stream normally.
pub struct WatchStream {
    steps: async_mpsc::UnboundedSender<WatchStep>,
    subscribed: mpsc::Receiver<WatchResourcesRequest>,
}

impl WatchStream {
    /// Blocks until the client opens this stream, and returns its request.
    pub fn wait_subscribed(&self) -> WatchResourcesRequest {
        self.subscribed
            .recv_timeout(WATCH_DEADLINE)
            .expect("client opens the scripted watch")
    }

    /// Sends the model deployments as the next payload of the subscription key. The first payload
    /// is followed by `snapshot_complete`.
    pub fn push_models(&self, deployments: Vec<ModelDeployment>) {
        self.send(WatchStep::Payload(
            keyed_resource::Payload::ModelDeployments(ListModelDeploymentsResponse { deployments }),
        ));
    }

    /// Sends the application deployments as the next payload of the subscription key.
    pub fn push_applications(&self, deployments: Vec<ApplicationDeployment>) {
        self.send(WatchStep::Payload(
            keyed_resource::Payload::ApplicationDeployments(ListApplicationDeploymentsResponse {
                deployments,
            }),
        ));
    }

    /// Sends a heartbeat event.
    pub fn heartbeat(&self) {
        self.send(WatchStep::Heartbeat);
    }

    /// Ends the stream normally, after everything pushed before.
    pub fn end(self) {}

    /// Ends the stream with `status`, after everything pushed before.
    pub fn fail(self, status: Status) {
        self.send(WatchStep::Fail(status));
    }

    fn send(&self, step: WatchStep) {
        // A closed receiver means the client already left, which a test may do on purpose.
        let _ = self.steps.send(step);
    }
}

/// One scripted event of a watch stream.
enum WatchStep {
    Payload(keyed_resource::Payload),
    Heartbeat,
    Fail(Status),
}

/// A scripted watch waiting for the client to open it.
struct PendingWatch {
    events: async_mpsc::UnboundedReceiver<WatchStep>,
    subscribed: mpsc::Sender<WatchResourcesRequest>,
}

/// A local model deployment on [`MODEL_TARGET_ID`] of model `Gemma 4 E4B`, with the given name,
/// observed status, and desired state.
pub fn local_model_deployment(
    id: &str,
    name: &str,
    status: ModelDeploymentStatus,
    desired: ModelDeploymentDesiredState,
) -> ModelDeployment {
    ModelDeployment {
        model_deployment_id: id.to_owned(),
        model_deployment_name: name.to_owned(),
        intent: Some(ModelDeploymentIntent {
            placement: Some(ExactPlacement {
                site_node_id: NODE_ID.to_owned(),
                execution_target_id: MODEL_TARGET_ID.to_owned(),
            }),
            ..Default::default()
        }),
        snapshot: Some(ModelDeploymentSnapshot {
            source: Some(model_deployment_snapshot::Source::Local(
                ResolvedLocalModelDeploymentSnapshot {
                    model_id: "gemma-4-e4b".to_owned(),
                    model_display_name: "Gemma 4 E4B".to_owned(),
                    profile_id: "default".to_owned(),
                    engine_artifact: Some(ResolvedEngineArtifact {
                        engine_release_id: "llama-cpp".to_owned(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
        }),
        state: Some(ModelDeploymentState {
            status: status as i32,
            ..Default::default()
        }),
        desired_state: desired as i32,
        ..Default::default()
    }
}

/// A local application deployment on [`APPLICATION_TARGET_ID`] of application `Open WebUI`, with
/// the given name, observed lifecycle, and desired state.
pub fn local_application_deployment(
    id: &str,
    name: &str,
    lifecycle: ApplicationLifecycleState,
    desired: ApplicationDeploymentDesiredState,
) -> ApplicationDeployment {
    let placement = ExactPlacement {
        site_node_id: NODE_ID.to_owned(),
        execution_target_id: APPLICATION_TARGET_ID.to_owned(),
    };
    ApplicationDeployment {
        application_deployment_id: id.to_owned(),
        application_deployment_name: name.to_owned(),
        placement: Some(placement.clone()),
        snapshot: Some(ResolvedApplicationDeploymentSnapshot {
            application_id: "open-webui".to_owned(),
            display_name: "Open WebUI".to_owned(),
            placement: Some(placement),
            ..Default::default()
        }),
        desired_state: desired as i32,
        state: Some(ApplicationDeploymentState {
            lifecycle_state: lifecycle as i32,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// An idle rule at generation `generation` targeting `deployments`, with every target awake.
pub fn idle_rule_view(
    id: &str,
    name: &str,
    generation: u64,
    deployments: &[&str],
    idle: IdleRule,
) -> SchedulingRuleView {
    rule_view(id, name, generation, deployments, RuleKind::Idle(idle))
}

/// A swap group at generation `generation` targeting `deployments`, with every target awake.
pub fn swap_group_view(
    id: &str,
    name: &str,
    generation: u64,
    deployments: &[&str],
    group: SwapGroupRule,
) -> SchedulingRuleView {
    rule_view(
        id,
        name,
        generation,
        deployments,
        RuleKind::SwapGroup(group),
    )
}

fn rule_view(
    id: &str,
    name: &str,
    generation: u64,
    deployments: &[&str],
    kind: RuleKind,
) -> SchedulingRuleView {
    SchedulingRuleView {
        rule: Some(SchedulingRule {
            scheduling_rule_id: id.to_owned(),
            display_name: name.to_owned(),
            model_deployment_ids: deployments.iter().map(|id| (*id).to_owned()).collect(),
            kind: Some(kind),
            generation,
        }),
        members: deployments
            .iter()
            .map(|id| SchedulingRuleMemberStatus {
                model_deployment_id: (*id).to_owned(),
                ..Default::default()
            })
            .collect(),
    }
}

/// A model execution target owned by a node with the given display name.
pub fn model_execution_target(
    site_node_id: &str,
    site_node_display_name: &str,
    execution_target_id: &str,
) -> ConfiguredExecutionTarget {
    ConfiguredExecutionTarget {
        execution_target_id: execution_target_id.to_owned(),
        display_name: MODEL_TARGET_NAME.to_owned(),
        site_node_id: site_node_id.to_owned(),
        site_node_display_name: site_node_display_name.to_owned(),
        workload_kind: ExecutionTargetWorkloadKind::Model as i32,
        ..Default::default()
    }
}

/// An application execution target owned by a node with the given display name.
pub fn application_execution_target(
    site_node_id: &str,
    site_node_display_name: &str,
    execution_target_id: &str,
) -> ConfiguredExecutionTarget {
    ConfiguredExecutionTarget {
        display_name: APPLICATION_TARGET_NAME.to_owned(),
        workload_kind: ExecutionTargetWorkloadKind::Application as i32,
        ..model_execution_target(site_node_id, site_node_display_name, execution_target_id)
    }
}

/// The model deployment service over the shared state.
struct FakeModels {
    state: Arc<Mutex<FakeState>>,
}

impl FakeModels {
    /// Records the call, applies its script, then moves the deployment to `desired` and, when
    /// given, to the observed `status` the manager reports on acceptance.
    fn lifecycle(
        &self,
        rpc: Rpc,
        id: String,
        desired: ModelDeploymentDesiredState,
        status: Option<ModelDeploymentStatus>,
    ) -> Result<ModelDeployment, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        let scripted = record(&mut state, rpc, Some(&id))?;
        if id.is_empty() {
            return Err(Status::invalid_argument(
                "model lifecycle request contains an invalid ID",
            ));
        }
        let deployment = state
            .model_deployments
            .iter_mut()
            .find(|deployment| deployment.model_deployment_id == id)
            .ok_or_else(|| Status::not_found("model lifecycle resource was not found"))?;
        if scripted.is_none() {
            deployment.desired_state = desired as i32;
            if let Some(status) = status {
                deployment.state.get_or_insert_default().status = status as i32;
            }
        }
        Ok(deployment.clone())
    }
}

#[tonic::async_trait]
impl ModelDeploymentService for FakeModels {
    type FollowDeploymentLogsStream = futures_util::stream::Iter<
        std::vec::IntoIter<Result<FollowDeploymentLogsResponse, Status>>,
    >;

    async fn list_model_deployments(
        &self,
        _request: Request<ListModelDeploymentsRequest>,
    ) -> Result<Response<ListModelDeploymentsResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::ListModelDeployments, None)?;
        Ok(Response::new(ListModelDeploymentsResponse {
            deployments: state.model_deployments.clone(),
        }))
    }

    async fn pause_model(
        &self,
        request: Request<PauseModelRequest>,
    ) -> Result<Response<PauseModelResponse>, Status> {
        let deployment = self.lifecycle(
            Rpc::PauseModel,
            request.into_inner().model_deployment_id,
            ModelDeploymentDesiredState::Paused,
            None,
        )?;
        Ok(Response::new(PauseModelResponse {
            deployment: Some(deployment),
        }))
    }

    async fn resume_model(
        &self,
        request: Request<ResumeModelRequest>,
    ) -> Result<Response<ResumeModelResponse>, Status> {
        let deployment = self.lifecycle(
            Rpc::ResumeModel,
            request.into_inner().model_deployment_id,
            ModelDeploymentDesiredState::Present,
            None,
        )?;
        Ok(Response::new(ResumeModelResponse {
            deployment: Some(deployment),
        }))
    }

    async fn remove_model_deployment(
        &self,
        request: Request<RemoveModelDeploymentRequest>,
    ) -> Result<Response<RemoveModelDeploymentResponse>, Status> {
        let deployment = self.lifecycle(
            Rpc::RemoveModelDeployment,
            request.into_inner().model_deployment_id,
            ModelDeploymentDesiredState::Teardown,
            Some(ModelDeploymentStatus::Unloading),
        )?;
        Ok(Response::new(RemoveModelDeploymentResponse {
            deployment: Some(deployment),
        }))
    }

    async fn create_model_deployment(
        &self,
        request: Request<CreateModelDeploymentRequest>,
    ) -> Result<Response<CreateModelDeploymentResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::CreateModelDeployment, None)?;
        let request = request.into_inner();
        state.catalog.create_requests.push(request.clone());
        let deployment = created_deployment(&request, state.catalog.create_requests.len());
        if let Some(route_name) = state.catalog.already_added_route.clone() {
            return Ok(Response::new(CreateModelDeploymentResponse {
                already_added: Some(AlreadyAddedSharedModel {
                    model_deployment_id: deployment.model_deployment_id.clone(),
                    route_name,
                }),
                deployment: Some(deployment),
            }));
        }
        state.model_deployments.push(deployment.clone());
        if state.catalog.lose_create_response {
            return Err(Status::unavailable("response lost"));
        }
        Ok(Response::new(CreateModelDeploymentResponse {
            deployment: Some(deployment),
            already_added: None,
        }))
    }

    async fn preview_local_model_deployment(
        &self,
        request: Request<PreviewLocalModelDeploymentRequest>,
    ) -> Result<Response<PreviewLocalModelDeploymentResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::PreviewLocalModelDeployment, None)?;
        let request = request.into_inner();
        let release = request
            .local
            .as_ref()
            .and_then(|local| local.configuration.as_ref())
            .map(|configuration| configuration.engine_release_id.clone())
            .unwrap_or_default();
        state.catalog.preview_requests.push(request);
        match state.catalog.release_previews.get(&release) {
            Some(answer) => answer.clone().map(Response::new),
            None => Ok(Response::new(state.catalog.preview.clone())),
        }
    }

    async fn estimate_local_model_resources(
        &self,
        request: Request<EstimateLocalModelResourcesRequest>,
    ) -> Result<Response<EstimateLocalModelResourcesResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::EstimateLocalModelResources, None)?;
        state.catalog.estimate_requests.push(request.into_inner());
        Ok(Response::new(state.catalog.estimate.clone()))
    }

    async fn list_model_profile_compatibility(
        &self,
        request: Request<ListModelProfileCompatibilityRequest>,
    ) -> Result<Response<ListModelProfileCompatibilityResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::ListModelProfileCompatibility, None)?;
        state
            .catalog
            .compatibility_requests
            .push(request.into_inner());
        Ok(Response::new(state.catalog.compatibility.clone()))
    }

    async fn list_model_recommendations(
        &self,
        _request: Request<ListModelRecommendationsRequest>,
    ) -> Result<Response<ListModelRecommendationsResponse>, Status> {
        Err(not_faked())
    }

    async fn list_catalog_support(
        &self,
        _request: Request<ListCatalogSupportRequest>,
    ) -> Result<Response<ListCatalogSupportResponse>, Status> {
        Err(not_faked())
    }

    async fn check_shared_model_add_support(
        &self,
        _request: Request<CheckSharedModelAddSupportRequest>,
    ) -> Result<Response<CheckSharedModelAddSupportResponse>, Status> {
        record(
            &mut self.state.lock().expect("fake manager state"),
            Rpc::CheckSharedModelAddSupport,
            None,
        )?;
        Ok(Response::new(CheckSharedModelAddSupportResponse {}))
    }

    async fn check_shared_model(
        &self,
        _request: Request<CheckSharedModelRequest>,
    ) -> Result<Response<CheckSharedModelResponse>, Status> {
        Ok(Response::new(CheckSharedModelResponse {
            shared_name: "Shared".into(),
            shared_by: "Friend".into(),
            proposed_route_name: Some("suggested".into()),
            ..Default::default()
        }))
    }

    async fn reveal_model_deployment_secret(
        &self,
        request: Request<model::RevealModelDeploymentSecretRequest>,
    ) -> Result<Response<model::RevealModelDeploymentSecretResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        record(
            &mut state,
            Rpc::RevealModelDeploymentSecret,
            Some(&request.model_deployment_id),
        )?;
        let name = match request.secret.and_then(|secret| secret.secret) {
            Some(model::model_deployment_secret::Secret::EngineParameterId(id)) => id,
            Some(model::model_deployment_secret::Secret::Upstream(secret)) => {
                model::UpstreamModelSecret::try_from(secret)
                    .expect("known upstream secret")
                    .as_str_name()
                    .to_owned()
            }
            None => return Err(Status::invalid_argument("no secret named")),
        };
        Ok(Response::new(model::RevealModelDeploymentSecretResponse {
            value: revealed(&state, &name)?,
        }))
    }

    async fn update_model_deployment(
        &self,
        _request: Request<UpdateModelDeploymentRequest>,
    ) -> Result<Response<UpdateModelDeploymentResponse>, Status> {
        Err(not_faked())
    }

    async fn read_deployment_logs(
        &self,
        request: Request<ReadDeploymentLogsRequest>,
    ) -> Result<Response<ReadDeploymentLogsResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        record(
            &mut state,
            Rpc::ReadModelLogs,
            Some(&request.model_deployment_id),
        )?;
        state.model_logs.reads.push(request);
        Ok(Response::new(state.model_logs.page.clone()))
    }

    async fn follow_deployment_logs(
        &self,
        request: Request<FollowDeploymentLogsRequest>,
    ) -> Result<Response<Self::FollowDeploymentLogsStream>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        record(
            &mut state,
            Rpc::FollowModelLogs,
            Some(&request.model_deployment_id),
        )?;
        state.model_logs.follows.push(request);
        Ok(Response::new(futures_util::stream::iter(
            state.model_logs.follow.clone(),
        )))
    }

    async fn update_model_deployment_metadata(
        &self,
        _request: Request<UpdateModelDeploymentMetadataRequest>,
    ) -> Result<Response<UpdateModelDeploymentMetadataResponse>, Status> {
        Err(not_faked())
    }
}

/// The scheduling rule service over the shared state, which accepts changes the way the manager
/// does: known target deployments, the exact generation, and a generation raised by one.
struct FakeScheduling {
    state: Arc<Mutex<FakeState>>,
}

impl FakeScheduling {
    /// Fails with the manager's refusal when a target is not a model deployment.
    fn check_targets(state: &FakeState, ids: &[String]) -> Result<(), Status> {
        match ids.iter().find(|id| {
            !state
                .model_deployments
                .iter()
                .any(|deployment| &deployment.model_deployment_id == *id)
        }) {
            Some(id) => Err(Status::invalid_argument(format!(
                "model deployment {id:?} does not exist; target an existing local model deployment"
            ))),
            None => Ok(()),
        }
    }

    /// Finds the rule at the exact generation, failing as the manager does when it moved on.
    fn rule_at<'a>(
        state: &'a mut FakeState,
        id: &str,
        expected: u64,
    ) -> Result<&'a mut SchedulingRuleView, Status> {
        let view = state
            .scheduling
            .rules
            .iter_mut()
            .find(|view| {
                view.rule
                    .as_ref()
                    .is_some_and(|rule| rule.scheduling_rule_id == id)
            })
            .ok_or_else(|| Status::not_found(format!("scheduling rule {id:?} was not found")))?;
        let current = view.rule.as_ref().map_or(0, |rule| rule.generation);
        if current != expected {
            return Err(Status::failed_precondition(format!(
                "scheduling rule {id:?} is at generation {current}, not {expected}; read it again and retry"
            )));
        }
        Ok(view)
    }
}

struct FakeSessions(bool);

#[tonic::async_trait]
impl SessionService for FakeSessions {
    async fn get_sign_in_status(
        &self,
        _: Request<GetSignInStatusRequest>,
    ) -> Result<Response<GetSignInStatusResponse>, Status> {
        Ok(Response::new(GetSignInStatusResponse {
            signed_in: false,
            authentication_disabled: self.0,
        }))
    }

    async fn sign_in(&self, _: Request<SignInRequest>) -> Result<Response<SignInResponse>, Status> {
        Err(Status::unimplemented("sign in"))
    }

    async fn sign_out(
        &self,
        _: Request<SignOutRequest>,
    ) -> Result<Response<SignOutResponse>, Status> {
        Err(Status::unimplemented("sign out"))
    }
}

/// The inference API key inventory served by the fake manager.
struct FakeKeys {
    state: Arc<Mutex<FakeState>>,
}

#[tonic::async_trait]
impl ApiKeyService for FakeKeys {
    async fn create_api_key(
        &self,
        request: Request<CreateApiKeyRequest>,
    ) -> Result<Response<CreateApiKeyResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::CreateApiKey, None)?;
        let key = ApiKey {
            api_key_id: format!("key-{}", state.api_keys.keys.len() + 1),
            name: request.name.clone(),
            owner_user_id: Some("owner-1".to_owned()),
            created_at: Some(Timestamp {
                seconds: 1_767_323_045,
                nanos: 0,
            }),
            expires_at: request.expires_at,
            ..ApiKey::default()
        };
        state.api_keys.created.push(request);
        state.api_keys.keys.push(key.clone());
        Ok(Response::new(CreateApiKeyResponse {
            key: Some(key),
            secret: FAKE_API_KEY_SECRET.to_owned(),
        }))
    }

    async fn list_api_keys(
        &self,
        _request: Request<ListApiKeysRequest>,
    ) -> Result<Response<ListApiKeysResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::ListApiKeys, None)?;
        Ok(Response::new(ListApiKeysResponse {
            keys: state.api_keys.keys.clone(),
        }))
    }

    async fn revoke_api_key(
        &self,
        request: Request<RevokeApiKeyRequest>,
    ) -> Result<Response<RevokeApiKeyResponse>, Status> {
        let id = request.into_inner().api_key_id;
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::RevokeApiKey, Some(&id))?;
        let key = state
            .api_keys
            .keys
            .iter_mut()
            .find(|key| key.api_key_id == id)
            .ok_or_else(|| Status::not_found("API key not found"))?;
        key.revoked_at.get_or_insert(Timestamp {
            seconds: 1_767_323_075,
            nanos: 0,
        });
        Ok(Response::new(RevokeApiKeyResponse {
            key: Some(key.clone()),
        }))
    }
}

/// The model share service over the shared routes; a new share is active and has a share string
/// whose token names it.
struct FakeShares {
    state: Arc<Mutex<FakeState>>,
}

#[tonic::async_trait]
impl ModelShareService for FakeShares {
    async fn list_model_shares(
        &self,
        _request: Request<ListModelSharesRequest>,
    ) -> Result<Response<ListModelSharesResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::ListModelShares, None)?;
        Ok(Response::new(ListModelSharesResponse {
            shares: state.shares.shares.clone(),
        }))
    }

    async fn create_model_share(
        &self,
        request: Request<CreateModelShareRequest>,
    ) -> Result<Response<CreateModelShareResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        state.shares.created.push(request.clone());
        record(
            &mut state,
            Rpc::CreateModelShare,
            Some(&request.inference_route_id),
        )?;
        let route = state
            .catalog
            .routes
            .iter()
            .filter_map(|view| view.route.as_ref())
            .find(|route| route.inference_route_id == request.inference_route_id)
            .cloned()
            .ok_or_else(|| {
                Status::invalid_argument(format!(
                    "inference route {:?} does not exist; share an existing route",
                    request.inference_route_id
                ))
            })?;
        let model_share_id = format!("share-{}", state.shares.shares.len() + 1);
        let shared_name = if request.shared_name.is_empty() {
            route.name
        } else {
            request.shared_name
        };
        let view = model_share_view(
            &model_share_id,
            &route.inference_route_id,
            &shared_name,
            &request.shared_with,
        );
        let share_string = dotcore::testing::ShareString {
            address: dotcore_domain::deployment::secret::SecretValue::new("tailcat-address"),
            token: dotcore_domain::deployment::secret::SecretValue::new(format!(
                "{model_share_id}.secret"
            )),
            shared_name,
            shared_by: "home".to_owned(),
        }
        .encode()
        .expose()
        .to_owned();
        state.shares.shares.push(view.clone());
        state.shares.share_strings.push(share_string.clone());
        Ok(Response::new(CreateModelShareResponse {
            share: Some(view),
            share_string,
        }))
    }

    async fn revoke_model_share(
        &self,
        request: Request<RevokeModelShareRequest>,
    ) -> Result<Response<RevokeModelShareResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        state.shares.revoked.push(request.clone());
        record(
            &mut state,
            Rpc::RevokeModelShare,
            Some(&request.model_share_id),
        )?;
        let view = state
            .shares
            .shares
            .iter_mut()
            .find(|view| {
                view.share
                    .as_ref()
                    .is_some_and(|share| share.model_share_id == request.model_share_id)
            })
            .ok_or_else(|| {
                Status::not_found(format!(
                    "model share {:?} was not found",
                    request.model_share_id
                ))
            })?;
        if let Some(share) = view.share.as_mut() {
            share
                .revoked_at
                .get_or_insert(dotcore_proto::google::protobuf::Timestamp {
                    seconds: 1_767_323_045,
                    nanos: 0,
                });
        }
        Ok(Response::new(RevokeModelShareResponse {
            share: Some(view.clone()),
        }))
    }
}

/// An active, unused model share of `inference_route_id` created at 2026-01-02T03:04:05Z.
pub fn model_share_view(
    model_share_id: &str,
    inference_route_id: &str,
    shared_name: &str,
    shared_with: &str,
) -> ModelShareView {
    ModelShareView {
        share: Some(ModelShare {
            model_share_id: model_share_id.to_owned(),
            inference_route_id: inference_route_id.to_owned(),
            shared_name: shared_name.to_owned(),
            shared_with: shared_with.to_owned(),
            created_at: Some(dotcore_proto::google::protobuf::Timestamp {
                seconds: 1_767_323_045,
                nanos: 0,
            }),
            ..Default::default()
        }),
        usage: Some(ModelShareUsage::default()),
    }
}

#[tonic::async_trait]
impl SchedulingRuleService for FakeScheduling {
    async fn list_scheduling_rules(
        &self,
        _request: Request<ListSchedulingRulesRequest>,
    ) -> Result<Response<ListSchedulingRulesResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::ListSchedulingRules, None)?;
        Ok(Response::new(ListSchedulingRulesResponse {
            rules: state.scheduling.rules.clone(),
        }))
    }

    async fn get_scheduling_rule(
        &self,
        _request: Request<GetSchedulingRuleRequest>,
    ) -> Result<Response<GetSchedulingRuleResponse>, Status> {
        Err(not_faked())
    }

    async fn create_scheduling_rule(
        &self,
        request: Request<CreateSchedulingRuleRequest>,
    ) -> Result<Response<CreateSchedulingRuleResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::CreateSchedulingRule, None)?;
        Self::check_targets(&state, &request.model_deployment_ids)?;
        state.scheduling.created.push(request.clone());
        state.scheduling.created_count += 1;
        let kind = match request.kind {
            Some(create_scheduling_rule_request::Kind::Idle(idle)) => RuleKind::Idle(idle),
            Some(create_scheduling_rule_request::Kind::SwapGroup(group)) => {
                RuleKind::SwapGroup(group)
            }
            None => return Err(Status::invalid_argument("scheduling rule needs a kind")),
        };
        let ids = request
            .model_deployment_ids
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let id = format!("rule-{}", state.scheduling.created_count);
        let view = rule_view(&id, &request.display_name, 1, &ids, kind);
        state.scheduling.rules.push(view.clone());
        Ok(Response::new(CreateSchedulingRuleResponse {
            rule: Some(view),
        }))
    }

    async fn replace_scheduling_rule(
        &self,
        request: Request<ReplaceSchedulingRuleRequest>,
    ) -> Result<Response<ReplaceSchedulingRuleResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        state.scheduling.replaced.push(request.clone());
        record(
            &mut state,
            Rpc::ReplaceSchedulingRule,
            Some(&request.scheduling_rule_id),
        )?;
        Self::rule_at(
            &mut state,
            &request.scheduling_rule_id,
            request.expected_generation,
        )?;
        Self::check_targets(&state, &request.model_deployment_ids)?;
        let kind = match request.kind {
            Some(replace_scheduling_rule_request::Kind::Idle(idle)) => RuleKind::Idle(idle),
            Some(replace_scheduling_rule_request::Kind::SwapGroup(group)) => {
                RuleKind::SwapGroup(group)
            }
            None => return Err(Status::invalid_argument("scheduling rule needs a kind")),
        };
        let ids = request
            .model_deployment_ids
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let replaced = rule_view(
            &request.scheduling_rule_id,
            &request.display_name,
            request.expected_generation + 1,
            &ids,
            kind,
        );
        *Self::rule_at(
            &mut state,
            &request.scheduling_rule_id,
            request.expected_generation,
        )? = replaced.clone();
        Ok(Response::new(ReplaceSchedulingRuleResponse {
            rule: Some(replaced),
        }))
    }

    async fn delete_scheduling_rule(
        &self,
        request: Request<DeleteSchedulingRuleRequest>,
    ) -> Result<Response<DeleteSchedulingRuleResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        state.scheduling.deleted.push(request.clone());
        record(
            &mut state,
            Rpc::DeleteSchedulingRule,
            Some(&request.scheduling_rule_id),
        )?;
        Self::rule_at(
            &mut state,
            &request.scheduling_rule_id,
            request.expected_generation,
        )?;
        state.scheduling.rules.retain(|view| {
            view.rule
                .as_ref()
                .is_none_or(|rule| rule.scheduling_rule_id != request.scheduling_rule_id)
        });
        Ok(Response::new(DeleteSchedulingRuleResponse {}))
    }
}

/// The application deployment service over the shared state.
struct FakeApplications {
    state: Arc<Mutex<FakeState>>,
}

impl FakeApplications {
    /// Records the call, applies its script, then moves the deployment to `desired` and, when
    /// given, to the observed `lifecycle` the manager reports on acceptance.
    fn lifecycle(
        &self,
        rpc: Rpc,
        id: String,
        desired: ApplicationDeploymentDesiredState,
        lifecycle: Option<ApplicationLifecycleState>,
    ) -> Result<ApplicationDeployment, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        let scripted = record(&mut state, rpc, Some(&id))?;
        if id.is_empty() {
            return Err(Status::invalid_argument(
                "Application lifecycle request contains an invalid ID",
            ));
        }
        let deployment = state
            .application_deployments
            .iter_mut()
            .find(|deployment| deployment.application_deployment_id == id)
            .ok_or_else(|| Status::not_found("Application deployment was not found"))?;
        if scripted.is_none() {
            deployment.desired_state = desired as i32;
            if let Some(lifecycle) = lifecycle {
                deployment.state.get_or_insert_default().lifecycle_state = lifecycle as i32;
            }
        }
        Ok(deployment.clone())
    }
}

#[tonic::async_trait]
impl ApplicationDeploymentService for FakeApplications {
    type FollowDeploymentLogsStream = futures_util::stream::Iter<
        std::vec::IntoIter<Result<application::FollowDeploymentLogsResponse, Status>>,
    >;

    async fn list_application_deployments(
        &self,
        _request: Request<ListApplicationDeploymentsRequest>,
    ) -> Result<Response<ListApplicationDeploymentsResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::ListApplicationDeployments, None)?;
        Ok(Response::new(ListApplicationDeploymentsResponse {
            deployments: state.application_deployments.clone(),
        }))
    }

    async fn reveal_application_deployment_secret(
        &self,
        request: Request<application::RevealApplicationDeploymentSecretRequest>,
    ) -> Result<Response<application::RevealApplicationDeploymentSecretResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        record(
            &mut state,
            Rpc::RevealApplicationDeploymentSecret,
            Some(&request.application_deployment_id),
        )?;
        Ok(Response::new(
            application::RevealApplicationDeploymentSecretResponse {
                value: revealed(&state, &request.parameter_id)?,
            },
        ))
    }

    async fn pause_deployment(
        &self,
        request: Request<PauseDeploymentRequest>,
    ) -> Result<Response<PauseDeploymentResponse>, Status> {
        let deployment = self.lifecycle(
            Rpc::PauseApplicationDeployment,
            request.into_inner().application_deployment_id,
            ApplicationDeploymentDesiredState::Paused,
            None,
        )?;
        Ok(Response::new(PauseDeploymentResponse {
            deployment: Some(deployment),
        }))
    }

    async fn resume_deployment(
        &self,
        request: Request<ResumeDeploymentRequest>,
    ) -> Result<Response<ResumeDeploymentResponse>, Status> {
        let deployment = self.lifecycle(
            Rpc::ResumeApplicationDeployment,
            request.into_inner().application_deployment_id,
            ApplicationDeploymentDesiredState::Present,
            None,
        )?;
        Ok(Response::new(ResumeDeploymentResponse {
            deployment: Some(deployment),
        }))
    }

    async fn remove_application_deployment(
        &self,
        request: Request<RemoveApplicationDeploymentRequest>,
    ) -> Result<Response<RemoveApplicationDeploymentResponse>, Status> {
        let deployment = self.lifecycle(
            Rpc::RemoveApplicationDeployment,
            request.into_inner().application_deployment_id,
            ApplicationDeploymentDesiredState::Teardown,
            Some(ApplicationLifecycleState::Stopping),
        )?;
        Ok(Response::new(RemoveApplicationDeploymentResponse {
            deployment: Some(deployment),
        }))
    }

    async fn get_application_deployment(
        &self,
        request: Request<application::GetApplicationDeploymentRequest>,
    ) -> Result<Response<application::GetApplicationDeploymentResponse>, Status> {
        let id = request.into_inner().application_deployment_id;
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::GetApplicationDeployment, Some(&id))?;
        if id.is_empty() || id.contains(char::is_whitespace) {
            return Err(Status::invalid_argument(
                "Application lifecycle request contains an invalid ID",
            ));
        }
        let deployment = state
            .application_deployments
            .iter()
            .find(|deployment| deployment.application_deployment_id == id)
            .cloned()
            .ok_or_else(|| Status::not_found("application deployment was not found"))?;
        Ok(Response::new(
            application::GetApplicationDeploymentResponse {
                deployment: Some(deployment),
            },
        ))
    }

    async fn create_application_deployment(
        &self,
        request: Request<application::CreateApplicationDeploymentRequest>,
    ) -> Result<Response<application::CreateApplicationDeploymentResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::CreateApplicationDeployment, None)?;
        let request = request.into_inner();
        state
            .catalog
            .application_create_requests
            .push(request.clone());
        let deployment = ApplicationDeployment {
            application_deployment_id: format!(
                "app-created-{}",
                state.catalog.application_create_requests.len()
            ),
            application_deployment_name: request
                .application_deployment_name
                .clone()
                .unwrap_or_default(),
            placement: request.placement.clone(),
            desired_state: ApplicationDeploymentDesiredState::Present as i32,
            ..ApplicationDeployment::default()
        };
        state.application_deployments.push(deployment.clone());
        Ok(Response::new(
            application::CreateApplicationDeploymentResponse {
                deployment: Some(deployment),
            },
        ))
    }

    async fn read_deployment_logs(
        &self,
        request: Request<application::ReadDeploymentLogsRequest>,
    ) -> Result<Response<application::ReadDeploymentLogsResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        record(
            &mut state,
            Rpc::ReadApplicationLogs,
            Some(&request.application_deployment_id),
        )?;
        state.application_logs.reads.push(request);
        Ok(Response::new(state.application_logs.page.clone()))
    }

    async fn follow_deployment_logs(
        &self,
        request: Request<application::FollowDeploymentLogsRequest>,
    ) -> Result<Response<Self::FollowDeploymentLogsStream>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        record(
            &mut state,
            Rpc::FollowApplicationLogs,
            Some(&request.application_deployment_id),
        )?;
        state.application_logs.follows.push(request);
        Ok(Response::new(futures_util::stream::iter(
            state.application_logs.follow.clone(),
        )))
    }

    async fn get_application_deployment_defaults(
        &self,
        _request: Request<application::GetApplicationDeploymentDefaultsRequest>,
    ) -> Result<Response<application::GetApplicationDeploymentDefaultsResponse>, Status> {
        Ok(Response::new(
            application::GetApplicationDeploymentDefaultsResponse::default(),
        ))
    }
    async fn list_application_targets(
        &self,
        request: Request<application::ListApplicationTargetsRequest>,
    ) -> Result<Response<application::ListApplicationTargetsResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(
            &mut state,
            Rpc::ListApplicationTargets,
            Some(&request.into_inner().application_id),
        )?;
        Ok(Response::new(application::ListApplicationTargetsResponse {
            targets: state.catalog.application_targets.clone(),
        }))
    }

    async fn update_application_deployment_metadata(
        &self,
        _request: Request<application::UpdateApplicationDeploymentMetadataRequest>,
    ) -> Result<Response<application::UpdateApplicationDeploymentMetadataResponse>, Status> {
        Err(not_faked())
    }
}

/// The site service over the shared state; only the execution targets are faked.
struct FakeSite {
    state: Arc<Mutex<FakeState>>,
}

struct FakeCatalogService {
    state: Arc<Mutex<FakeState>>,
}

#[tonic::async_trait]
impl CatalogService for FakeCatalogService {
    async fn list_models(
        &self,
        _request: Request<catalog::ListModelsRequest>,
    ) -> Result<Response<catalog::ListModelsResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::ListModels, None)?;
        Ok(Response::new(catalog::ListModelsResponse {
            models: state.catalog.models.clone(),
        }))
    }

    async fn list_engine_releases(
        &self,
        _request: Request<catalog::ListEngineReleasesRequest>,
    ) -> Result<Response<catalog::ListEngineReleasesResponse>, Status> {
        Err(not_faked())
    }

    async fn list_engine_lines(
        &self,
        _request: Request<catalog::ListEngineLinesRequest>,
    ) -> Result<Response<catalog::ListEngineLinesResponse>, Status> {
        Err(not_faked())
    }

    async fn list_applications(
        &self,
        _request: Request<catalog::ListApplicationsRequest>,
    ) -> Result<Response<catalog::ListApplicationsResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::ListApplications, None)?;
        Ok(Response::new(catalog::ListApplicationsResponse {
            applications: state.catalog.applications.clone(),
        }))
    }

    async fn list_upstream_model_templates(
        &self,
        _request: Request<catalog::ListUpstreamModelTemplatesRequest>,
    ) -> Result<Response<catalog::ListUpstreamModelTemplatesResponse>, Status> {
        Err(not_faked())
    }

    async fn list_hardware_classes(
        &self,
        _request: Request<catalog::ListHardwareClassesRequest>,
    ) -> Result<Response<catalog::ListHardwareClassesResponse>, Status> {
        Err(not_faked())
    }
}

#[tonic::async_trait]
impl SiteService for FakeSite {
    async fn list_configured_execution_targets(
        &self,
        _request: Request<ListConfiguredExecutionTargetsRequest>,
    ) -> Result<Response<ListConfiguredExecutionTargetsResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::ListConfiguredExecutionTargets, None)?;
        Ok(Response::new(ListConfiguredExecutionTargetsResponse {
            execution_targets: state.execution_targets.clone(),
        }))
    }

    async fn list_machines(
        &self,
        _request: Request<ListMachinesRequest>,
    ) -> Result<Response<ListMachinesResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::ListMachines, None)?;
        Ok(Response::new(ListMachinesResponse {
            machines: state
                .machines
                .iter()
                .map(|machine| Machine {
                    machine_id: machine.node_id.clone(),
                    display_name: machine.display_name.clone(),
                    site_manager: machine.site_manager,
                    ..Machine::default()
                })
                .collect(),
        }))
    }

    async fn list_hardware_snapshots(
        &self,
        _request: Request<ListHardwareSnapshotsRequest>,
    ) -> Result<Response<ListHardwareSnapshotsResponse>, Status> {
        Err(not_faked())
    }

    async fn get_console_settings(
        &self,
        _request: Request<GetConsoleSettingsRequest>,
    ) -> Result<Response<GetConsoleSettingsResponse>, Status> {
        Err(not_faked())
    }

    async fn update_console_settings(
        &self,
        _request: Request<UpdateConsoleSettingsRequest>,
    ) -> Result<Response<UpdateConsoleSettingsResponse>, Status> {
        Err(not_faked())
    }

    async fn get_hugging_face_token_status(
        &self,
        _request: Request<GetHuggingFaceTokenStatusRequest>,
    ) -> Result<Response<GetHuggingFaceTokenStatusResponse>, Status> {
        Err(not_faked())
    }

    async fn update_hugging_face_token(
        &self,
        _request: Request<UpdateHuggingFaceTokenRequest>,
    ) -> Result<Response<UpdateHuggingFaceTokenResponse>, Status> {
        Err(not_faked())
    }
}

/// The route service over the shared state; only the listing is faked.
struct FakeRoutes {
    state: Arc<Mutex<FakeState>>,
}

#[tonic::async_trait]
impl RouteService for FakeRoutes {
    async fn list_routes(
        &self,
        _request: Request<inference::ListRoutesRequest>,
    ) -> Result<Response<inference::ListRoutesResponse>, Status> {
        let mut state = self.state.lock().expect("fake manager state");
        record(&mut state, Rpc::ListRoutes, None)?;
        Ok(Response::new(inference::ListRoutesResponse {
            routes: state.catalog.routes.clone(),
        }))
    }

    async fn get_route(
        &self,
        _request: Request<inference::GetRouteRequest>,
    ) -> Result<Response<inference::GetRouteResponse>, Status> {
        Err(not_faked())
    }

    async fn create_route(
        &self,
        _request: Request<inference::CreateRouteRequest>,
    ) -> Result<Response<inference::CreateRouteResponse>, Status> {
        Err(not_faked())
    }

    async fn replace_route(
        &self,
        _request: Request<inference::ReplaceRouteRequest>,
    ) -> Result<Response<inference::ReplaceRouteResponse>, Status> {
        Err(not_faked())
    }

    async fn delete_route(
        &self,
        _request: Request<inference::DeleteRouteRequest>,
    ) -> Result<Response<inference::DeleteRouteResponse>, Status> {
        Err(not_faked())
    }
}

/// The resource watch service, which streams what the test pushes to the scripted stream the
/// client opened.
struct FakeWatch {
    state: Arc<Mutex<FakeState>>,
    watches: Arc<Mutex<VecDeque<PendingWatch>>>,
}

/// The state of one open watch stream: where its events come from, the key to name payloads
/// with, and the counters stamping its responses.
struct WatchProgress {
    events: async_mpsc::UnboundedReceiver<WatchStep>,
    key: String,
    tick: u64,
    sent_payload: bool,
    pending: Option<WatchResourcesResponse>,
}

impl WatchProgress {
    fn response(&mut self, event: watch_resources_response::Event) -> WatchResourcesResponse {
        self.tick += 1;
        WatchResourcesResponse {
            manager_session_id: "fake-session".to_owned(),
            tick_sequence: self.tick,
            event: Some(event),
        }
    }

    async fn next(&mut self) -> Option<Result<WatchResourcesResponse, Status>> {
        if let Some(pending) = self.pending.take() {
            return Some(Ok(pending));
        }
        match self.events.recv().await? {
            WatchStep::Payload(payload) => {
                let resource = watch_resources_response::Event::Resource(KeyedResource {
                    key: self.key.clone(),
                    payload: Some(payload),
                });
                let response = self.response(resource);
                if !self.sent_payload {
                    self.sent_payload = true;
                    self.pending = Some(self.response(
                        watch_resources_response::Event::SnapshotComplete(Default::default()),
                    ));
                }
                Some(Ok(response))
            }
            WatchStep::Heartbeat => Some(Ok(self.response(
                watch_resources_response::Event::Heartbeat(Default::default()),
            ))),
            WatchStep::Fail(status) => Some(Err(status)),
        }
    }
}

#[tonic::async_trait]
impl ResourceWatchService for FakeWatch {
    type WatchResourcesStream =
        Pin<Box<dyn futures_util::Stream<Item = Result<WatchResourcesResponse, Status>> + Send>>;

    async fn watch_resources(
        &self,
        request: Request<WatchResourcesRequest>,
    ) -> Result<Response<Self::WatchResourcesStream>, Status> {
        let request = request.into_inner();
        record(
            &mut self.state.lock().expect("fake manager state"),
            Rpc::WatchResources,
            None,
        )?;
        let key = request
            .subscriptions
            .first()
            .map(|subscription| subscription.key.clone())
            .ok_or_else(|| Status::invalid_argument("the watch has no subscription"))?;
        let pending = self
            .watches
            .lock()
            .expect("fake manager watches")
            .pop_front()
            .ok_or_else(|| Status::failed_precondition("no watch stream is scripted"))?;
        let _ = pending.subscribed.send(request);

        let progress = WatchProgress {
            events: pending.events,
            key,
            tick: 0,
            sent_payload: false,
            pending: None,
        };
        Ok(Response::new(Box::pin(futures_util::stream::unfold(
            Some(progress),
            |progress| async move {
                let mut progress = progress?;
                match progress.next().await? {
                    // An error ends the stream, as the manager's does.
                    Err(status) => Some((Err(status), None)),
                    Ok(response) => Some((Ok(response), Some(progress))),
                }
            },
        ))))
    }
}

/// Records one call and applies its script: a scripted failure is returned as the error, and a
/// scripted unchanged answer is returned so the caller skips its change.
fn record(state: &mut FakeState, rpc: Rpc, id: Option<&str>) -> Result<Option<Scripted>, Status> {
    state.calls.push(Call {
        rpc,
        id: id.map(str::to_owned),
    });
    match state.scripted.get(&rpc).cloned() {
        Some(Scripted::Fail(status)) => Err(status),
        scripted => Ok(scripted),
    }
}

/// The membership service over the shared machines; only removal is faked, with the manager's
/// refusal rules.
struct FakeMembership {
    state: Arc<Mutex<FakeState>>,
}

#[tonic::async_trait]
impl SiteMembershipService for FakeMembership {
    type WatchJoinStream = std::pin::Pin<
        Box<dyn futures_util::Stream<Item = Result<WatchJoinResponse, Status>> + Send>,
    >;

    async fn start_join(
        &self,
        _request: Request<StartJoinRequest>,
    ) -> Result<Response<StartJoinResponse>, Status> {
        Err(not_faked())
    }

    async fn watch_join(
        &self,
        _request: Request<WatchJoinRequest>,
    ) -> Result<Response<Self::WatchJoinStream>, Status> {
        Err(not_faked())
    }

    async fn approve_join(
        &self,
        _request: Request<ApproveJoinRequest>,
    ) -> Result<Response<ApproveJoinResponse>, Status> {
        Err(not_faked())
    }

    async fn reject_join(
        &self,
        _request: Request<RejectJoinRequest>,
    ) -> Result<Response<RejectJoinResponse>, Status> {
        Err(not_faked())
    }

    async fn cancel_join(
        &self,
        _request: Request<CancelJoinRequest>,
    ) -> Result<Response<CancelJoinResponse>, Status> {
        Err(not_faked())
    }

    async fn remove_machine(
        &self,
        request: Request<RemoveMachineRequest>,
    ) -> Result<Response<RemoveMachineResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.state.lock().expect("fake manager state");
        let rpc = if request.validate_only {
            Rpc::PreviewMachineRemoval
        } else {
            Rpc::RemoveMachine
        };
        record(&mut state, rpc, Some(&request.node_id))?;
        let Some(index) = state
            .machines
            .iter()
            .position(|machine| machine.node_id == request.node_id)
        else {
            return Ok(removal(remove_machine_response::Outcome::AlreadyRemoved(
                Default::default(),
            )));
        };
        let machine = state.machines[index].clone();
        let deployments = machine
            .deployments
            .iter()
            .map(|id| MachineRemovalDeployment {
                kind: MachineRemovalDeploymentKind::Model as i32,
                deployment_id: id.clone(),
                name: id.clone(),
                tearing_down: false,
            })
            .collect::<Vec<_>>();
        let refused = |reason: MachineRemovalRefusalReason, message: String| {
            removal(remove_machine_response::Outcome::Refused(
                MachineRemovalRefusal {
                    reason: reason as i32,
                    message,
                    deployments: deployments.clone(),
                    ..MachineRemovalRefusal::default()
                },
            ))
        };
        if machine.site_manager {
            return Ok(refused(
                MachineRemovalRefusalReason::Manager,
                format!(
                    "node {:?} is the site manager and cannot be removed",
                    machine.display_name
                ),
            ));
        }
        if !deployments.is_empty() && !request.forget_deployments {
            return Ok(refused(
                MachineRemovalRefusalReason::DeploymentsPlaced,
                format!(
                    "node {:?} still has {} deployment(s) placed on it: {}",
                    machine.display_name,
                    deployments.len(),
                    machine.deployments.join(", ")
                ),
            ));
        }
        if !deployments.is_empty() && machine.connected {
            return Ok(refused(
                MachineRemovalRefusalReason::Connected,
                format!("node {:?} is connected", machine.display_name),
            ));
        }
        let plan = MachineRemovalPlan {
            node_id: machine.node_id.clone(),
            display_name: machine.display_name.clone(),
            forgotten_deployments: deployments.clone(),
            ..MachineRemovalPlan::default()
        };
        if request.validate_only {
            return Ok(removal(remove_machine_response::Outcome::WouldRemove(plan)));
        }
        state.machines.remove(index);
        Ok(removal(remove_machine_response::Outcome::Removed(plan)))
    }
}

fn removal(outcome: remove_machine_response::Outcome) -> Response<RemoveMachineResponse> {
    Response::new(RemoveMachineResponse {
        outcome: Some(outcome),
    })
}

/// The deployment the fake accepts for a create request: the `created-<n>` deployment of the
/// requested name and placement, queued.
fn created_deployment(request: &CreateModelDeploymentRequest, count: usize) -> ModelDeployment {
    let mut deployment = local_model_deployment(
        &format!("created-{count}"),
        request.model_deployment_name.as_deref().unwrap_or_default(),
        ModelDeploymentStatus::Queued,
        ModelDeploymentDesiredState::Present,
    );
    if let Some(model::create_model_deployment_request::Source::Local(local)) = &request.source
        && let Some(intent) = deployment.intent.as_mut()
    {
        intent.placement = local.placement.clone();
    }
    if let Some(model::create_model_deployment_request::Source::Shared(shared)) = &request.source {
        // A friend's model names the share's credentials without returning them.
        let share = dotcore::testing::ShareString::parse(&shared.share_string)
            .expect("a share string the test encoded");
        deployment.intent = None;
        deployment.snapshot = Some(model::ModelDeploymentSnapshot {
            source: Some(model::model_deployment_snapshot::Source::Upstream(
                Default::default(),
            )),
        });
        deployment.friend_model = true;
        deployment.set_secrets = [
            model::UpstreamModelSecret::ApiKey,
            model::UpstreamModelSecret::TailcatAddress,
        ]
        .map(upstream_secret)
        .to_vec();
        deployment.upstream_desired_configuration =
            Some(model::UpstreamModelDesiredConfiguration {
                upstream_model_id: share.shared_name,
                endpoint: Some(Default::default()),
                boundary: Some(dotcore_proto::dotcore::catalog::v1::UpstreamModelBoundary {
                    trust_domain: share.shared_by,
                    ..Default::default()
                }),
                ..Default::default()
            });
    }
    deployment
}

/// Names a secret of an upstream model configuration, as a deployment lists it.
pub fn upstream_secret(secret: model::UpstreamModelSecret) -> model::ModelDeploymentSecret {
    model::ModelDeploymentSecret {
        secret: Some(model::model_deployment_secret::Secret::Upstream(
            secret.into(),
        )),
    }
}

/// The value of the secret named `name`, which no deployment read returns.
fn revealed(state: &FakeState, name: &str) -> Result<String, Status> {
    state
        .secrets
        .get(name)
        .cloned()
        .ok_or_else(|| Status::not_found("the deployment has no value for this secret"))
}

fn not_faked() -> Status {
    Status::unimplemented("the fake manager does not serve this call")
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::watch::v1::{
        ResourceSubscription, resource_watch_service_client::ResourceWatchServiceClient,
    };
    use tonic::Code;

    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
    }

    fn model_request() -> WatchResourcesRequest {
        WatchResourcesRequest {
            subscriptions: vec![ResourceSubscription {
                key: "models".to_owned(),
                kind: Some(resource_subscription::Kind::ModelDeployments(
                    ListModelDeploymentsRequest::default(),
                )),
            }],
        }
    }

    fn deployment(id: &str, status: ModelDeploymentStatus) -> ModelDeployment {
        local_model_deployment(id, "gemma", status, ModelDeploymentDesiredState::Present)
    }

    fn keyed_models(response: &WatchResourcesResponse) -> (&str, &[ModelDeployment]) {
        let Some(watch_resources_response::Event::Resource(resource)) = &response.event else {
            panic!("expected a resource event, got {response:?}");
        };
        let Some(keyed_resource::Payload::ModelDeployments(models)) = &resource.payload else {
            panic!("expected model deployments, got {resource:?}");
        };
        (resource.key.as_str(), &models.deployments)
    }

    #[test]
    fn a_scripted_watch_streams_each_pushed_payload_and_marks_the_snapshot_after_the_first() {
        let fake = FakeManager::start(FakeState::default());
        let stream = fake.script_watch();
        let starting = deployment("m1", ModelDeploymentStatus::Downloading);
        let ready = deployment("m1", ModelDeploymentStatus::Ready);

        runtime().block_on(async {
            let mut client =
                ResourceWatchServiceClient::connect(format!("http://{}", fake.address()))
                    .await
                    .expect("connect");
            let mut events = client
                .watch_resources(model_request())
                .await
                .expect("open watch")
                .into_inner();
            assert_eq!(stream.wait_subscribed(), model_request());

            stream.push_models(vec![starting.clone()]);
            stream.heartbeat();
            stream.push_models(vec![ready.clone()]);
            let first = events.message().await.expect("first").expect("event");
            let complete = events.message().await.expect("complete").expect("event");
            let heartbeat = events.message().await.expect("heartbeat").expect("event");
            let second = events.message().await.expect("second").expect("event");

            assert_eq!(
                keyed_models(&first),
                ("models", [starting.clone()].as_slice())
            );
            assert!(matches!(
                complete.event,
                Some(watch_resources_response::Event::SnapshotComplete(_))
            ));
            assert!(matches!(
                heartbeat.event,
                Some(watch_resources_response::Event::Heartbeat(_))
            ));
            assert_eq!(
                keyed_models(&second),
                ("models", [ready.clone()].as_slice())
            );
            assert_eq!(
                [
                    first.tick_sequence,
                    complete.tick_sequence,
                    heartbeat.tick_sequence,
                    second.tick_sequence
                ],
                [1, 2, 3, 4]
            );

            stream.end();
            assert!(events.message().await.expect("clean end").is_none());
        });
        assert_eq!(fake.calls().len(), 1);
    }

    #[test]
    fn a_scripted_watch_failure_reaches_the_client_as_that_status_after_earlier_payloads() {
        let fake = FakeManager::start(FakeState::default());
        let stream = fake.script_watch();

        runtime().block_on(async {
            let mut client =
                ResourceWatchServiceClient::connect(format!("http://{}", fake.address()))
                    .await
                    .expect("connect");
            let mut events = client
                .watch_resources(model_request())
                .await
                .expect("open watch")
                .into_inner();

            stream.push_models(vec![deployment("m1", ModelDeploymentStatus::Ready)]);
            stream.fail(Status::unavailable("manager restarting"));
            events.message().await.expect("payload").expect("event");
            events.message().await.expect("snapshot").expect("event");
            let error = events.message().await.expect_err("stream fails");

            assert_eq!(error.code(), Code::Unavailable);
            assert_eq!(error.message(), "manager restarting");
        });
    }

    #[test]
    fn a_watch_with_nothing_scripted_fails() {
        let fake = FakeManager::start(FakeState::default());

        runtime().block_on(async {
            let mut client =
                ResourceWatchServiceClient::connect(format!("http://{}", fake.address()))
                    .await
                    .expect("connect");
            let error = client
                .watch_resources(model_request())
                .await
                .expect_err("no stream scripted");

            assert_eq!(error.code(), Code::FailedPrecondition);
        });
    }
}
