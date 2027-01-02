//! Whole-backend integration coverage for deterministic OpenAI-compatible upstream fixtures.

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc, LazyLock, Mutex, Once,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use dotcore::{
    composition::{BackendOptions, BackendTestOverrides},
    testing::{
        FakeTunnel, FakeTunnelReach, LocalRelay, ManualClock, ShareString,
        SimulatedInferenceTestSupport, Timing,
    },
};
use dotcore_domain::{
    clock::{Clock, VirtualClock},
    deployment::secret::SecretValue,
    timing::ModelTiming,
};
use dotcore_proto::dotcore::{
    access::v1::{CreateModelShareRequest, ListModelSharesRequest, RevokeModelShareRequest},
    catalog::v1::{UpstreamModelBoundary, UpstreamModelDataEgressClass, UpstreamModelLocality},
    inference::v1::{
        CreateRouteRequest, FallbackGroup, FallbackGroupSelection, InferenceRoute,
        InferenceRouteView, ListRoutesRequest, ReplaceRouteRequest, chat_message,
    },
    model::v1::{
        AlreadyAddedSharedModel, CheckSharedModelRequest, CheckSharedModelResponse,
        CreateModelDeploymentRequest, CreateModelDeploymentResponse,
        CreateSharedModelDeploymentRequest, CreateUpstreamModelDeploymentRequest,
        DirectRouteExposure, ModelDeployment, ModelDeploymentExposure, ModelDeploymentMetadata,
        ModelDeploymentSecret, ModelDeploymentStatus, OpenAiCompatibleEndpointConfiguration,
        PauseModelRequest, RemoveModelDeploymentRequest, ResumeModelRequest, SharedModelState,
        SharingSiteConnection, SharingSiteObservation, UpdateModelDeploymentMetadataRequest,
        UpdateModelDeploymentRequest, UpstreamModelDesiredConfiguration,
        UpstreamModelInputCapabilities, UpstreamModelSecret, create_model_deployment_request,
        model_deployment_exposure, model_deployment_secret::Secret,
    },
    scheduling::v1::{
        CreateSchedulingRuleRequest, IdleRule, ListSchedulingRulesRequest,
        create_scheduling_rule_request,
    },
};
use dotcore_proto::google::protobuf::FieldMask;
use dotcore_runtime_backends::simulated::SimulatedRuntimeTestSupport;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, broadcast, oneshot},
};
use tracing::{Event, Subscriber, field, span};
use tracing_subscriber::{
    Layer,
    layer::{Context, SubscriberExt},
    registry::LookupSpan,
    util::SubscriberInitExt,
};

use crate::support;

const CREDENTIAL: &str = "fixture-secret-do-not-log";
const SHARE_ADDRESS: &str = "tailcat-address-do-not-log";
const SHARE_TOKEN: &str = "share-1.token-do-not-log";
/// Text a scripted upstream puts in its refusals.
const REFUSAL_BODY: &str = "upstream-refusal-do-not-log";
const SHARED_MODEL: &str = "gemma";
/// The name a sharing site shows its shared model under, apart from its own route name.
const SHARED_LOCAL_MODEL: &str = "friends-fixture-model";
/// The tunnel port sharing sites serve shares on.
const SHARE_PORT: u16 = 80;
const ONE_PIXEL_PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAAD0lEQVR4AQEEAPv/AAAAAAAEAAFlScNgAAAAAElFTkSuQmCC";
const PUBLIC_MODEL: &str = "scripted-model";
const PRIVATE_MODEL: &str = "upstream-private-model";
const READY_TIMEOUT: Duration = Duration::from_secs(5);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(15);
const LEASE_CONTINUITY_TIMEOUT: Duration = Duration::from_secs(35);

/// Bounds a wait that crosses a real tunnel: a tunnel's own checks wait up to 10 s, and a dial up
/// to 20 s.
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(45);

/// Post-outage recovery bound. A withdrawn upstream returns to service only
/// when the controller's next scheduled probe runs, so the wait spans the 10 s
/// initial retry delay, a worst-case two-request probe pass at the 5 s probe
/// timeout, and the lifecycle publication that follows.
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(30);

fn install_credential_guard() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        tracing_subscriber::registry()
            .with(CredentialGuard)
            .try_init()
            .expect("upstream integration credential guard must install");
    });
}

struct CredentialGuard;

impl<S> Layer<S> for CredentialGuard
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, _id: &span::Id, _ctx: Context<'_, S>) {
        attrs.record(&mut CredentialVisitor);
    }

    fn on_record(&self, _id: &span::Id, values: &span::Record<'_>, _ctx: Context<'_, S>) {
        values.record(&mut CredentialVisitor);
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        event.record(&mut CredentialVisitor);
        if event.metadata().fields().field("classification").is_some() {
            let mut probe = ProbeEvent::default();
            event.record(&mut probe);
            if probe.success && probe.is_probe {
                let _ = HEALTHY_PROBES.send(probe.deployment_id);
            }
        }
    }
}

// An unchanged healthy deployment has no lifecycle transition. The probe event is emitted
// after the backend records the result and schedules the next check.
static HEALTHY_PROBES: LazyLock<broadcast::Sender<String>> =
    LazyLock::new(|| broadcast::channel(16).0);

#[derive(Default)]
struct ProbeEvent {
    is_probe: bool,
    success: bool,
    deployment_id: String,
}

impl field::Visit for ProbeEvent {
    fn record_str(&mut self, field: &field::Field, value: &str) {
        if field.name() == "event_kind" {
            self.is_probe = value == "model_upstream_probe";
        }
    }

    fn record_debug(&mut self, field: &field::Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "deployment_id" => self.deployment_id = format!("{value:?}"),
            "classification" => self.success = format!("{value:?}") == "Success",
            _ => {}
        }
    }
}

struct CredentialVisitor;

impl field::Visit for CredentialVisitor {
    fn record_debug(&mut self, _field: &field::Field, value: &dyn std::fmt::Debug) {
        assert_observability_redacted(&format!("{value:?}"));
    }

    fn record_str(&mut self, _field: &field::Field, value: &str) {
        assert_observability_redacted(value);
    }
}

/// Credentials a test learns while it runs, such as a share string a site creates.
static LEARNED_CREDENTIALS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Guards `credential` like the fixed ones from now on.
fn guard_credential(credential: &str) {
    LEARNED_CREDENTIALS
        .lock()
        .expect("learned credentials")
        .push(credential.to_owned());
}

fn assert_observability_redacted(value: &str) {
    for credential in [CREDENTIAL, SHARE_ADDRESS, SHARE_TOKEN, REFUSAL_BODY] {
        assert!(
            !value.contains(credential),
            "credential leaked into a trace or log record"
        );
    }
    let leaked = LEARNED_CREDENTIALS
        .lock()
        .expect("learned credentials")
        .iter()
        .any(|credential| value.contains(credential.as_str()));
    assert!(!leaked, "credential leaked into a trace or log record");
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CapturedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

#[derive(Clone, Default)]
struct UpstreamState {
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    outage: Arc<Mutex<bool>>,
    outage_after_get_count: Arc<Mutex<Option<usize>>>,
    block_inference: Arc<AtomicBool>,
    inference_started: Arc<AtomicBool>,
    inference_started_signal: Arc<Notify>,
    inference_cancelled: Arc<AtomicBool>,
    inference_cancelled_signal: Arc<Notify>,
    /// The model a sharing site lists, when the upstream answers as one.
    shared_model: Arc<Mutex<Option<SharedListing>>>,
    /// Whether Chat answers stop partway, as when a tunnel drops mid-answer.
    cut_answers: Arc<AtomicBool>,
    /// Whether requests without the credential are refused, with an error body no log may hold.
    requires_credential: Arc<AtomicBool>,
}

/// A model a scripted sharing site lists, with the facts its listing shows.
struct SharedListing {
    model: String,
    context_per_request: u64,
    image_input: bool,
}

struct ScriptedUpstream {
    address: std::net::SocketAddr,
    state: UpstreamState,
    shutdown: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl ScriptedUpstream {
    async fn start() -> Self {
        let listener = tokio::time::timeout(READY_TIMEOUT, TcpListener::bind("127.0.0.1:0"))
            .await
            .expect("scripted upstream listener deadline")
            .expect("scripted upstream listener");
        let address = listener.local_addr().expect("scripted upstream address");
        let state = UpstreamState::default();
        let worker_state = state.clone();
        let (shutdown, mut signal) = oneshot::channel();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut signal => return,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { return };
                        let state = worker_state.clone();
                        tokio::spawn(async move { serve_request(stream, state).await });
                    }
                }
            }
        });
        Self {
            address,
            state,
            shutdown: Some(shutdown),
            task,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }

    fn requests(&self) -> Vec<CapturedRequest> {
        self.state
            .requests
            .lock()
            .expect("upstream requests")
            .clone()
    }

    fn set_outage(&self, outage: bool) {
        *self.state.outage.lock().expect("upstream outage") = outage;
        if !outage {
            *self
                .state
                .outage_after_get_count
                .lock()
                .expect("upstream delayed outage") = None;
        }
    }

    fn fail_after_the_next_get(&self) {
        let next_get = self
            .requests()
            .iter()
            .filter(|request| request.method == "GET")
            .count()
            + 1;
        *self
            .state
            .outage_after_get_count
            .lock()
            .expect("upstream delayed outage") = Some(next_get);
    }

    /// Answers model list requests as a sharing site listing `model`, text only.
    fn share(&self, model: &str) {
        *self.state.shared_model.lock().expect("shared model") = Some(SharedListing {
            model: model.to_owned(),
            context_per_request: 32_768,
            image_input: false,
        });
    }

    /// Changes the context per request and image input the shared model's listing shows.
    fn change_shared_facts(&self, context_per_request: u64, image_input: bool) {
        let mut shared = self.state.shared_model.lock().expect("shared model");
        let listing = shared.as_mut().expect("a shared model");
        listing.context_per_request = context_per_request;
        listing.image_input = image_input;
    }

    fn cut_answers(&self, cut: bool) {
        self.state.cut_answers.store(cut, Ordering::SeqCst);
    }

    /// Refuses each request that doesn't carry the credential.
    fn require_credential(&self, required: bool) {
        self.state
            .requires_credential
            .store(required, Ordering::SeqCst);
    }

    /// Counts discovery requests, including preflight and health checks.
    fn probe_count(&self) -> usize {
        self.requests()
            .iter()
            .filter(|request| request.method == "GET")
            .count()
    }

    fn inference_attempt_count(&self) -> usize {
        self.requests()
            .iter()
            .filter(|request| request.method == "POST")
            .count()
    }

    fn block_inference(&self) {
        self.state.block_inference.store(true, Ordering::SeqCst);
    }

    async fn wait_for_blocked_inference(&self) {
        wait_for_signal(
            &self.state.inference_started,
            &self.state.inference_started_signal,
            "blocked upstream inference",
        )
        .await;
    }

    async fn wait_for_inference_cancellation(&self) {
        wait_for_signal(
            &self.state.inference_cancelled,
            &self.state.inference_cancelled_signal,
            "upstream inference cancellation",
        )
        .await;
    }

    async fn stop(mut self) {
        self.shutdown
            .take()
            .expect("upstream shutdown")
            .send(())
            .ok();
        tokio::time::timeout(READY_TIMEOUT, self.task)
            .await
            .expect("scripted upstream shutdown deadline")
            .expect("scripted upstream task");
    }
}

#[tokio::test]
async fn simulated_and_upstream_routes_coexist_through_independent_lifecycles() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = support::temporary_fast_fixture();
    let site_path = fixture.join("site.yaml");
    fs::set_permissions(&site_path, fs::Permissions::from_mode(0o600)).expect("Site permissions");
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut model = backend.model_client();

    let simulated = model
        .create_model_deployment(local_creation_request("fixture-model".to_owned()))
        .await
        .expect("load simulated model")
        .into_inner()
        .deployment
        .expect("simulated deployment");
    let simulated_ready =
        wait_for_lifecycle(&mut model, &simulated, ModelDeploymentStatus::Ready).await;

    let duplicate = model
        .create_model_deployment(upstream_creation_request(
            "fixture-model".to_owned(),
            endpoint_configuration(&upstream),
        ))
        .await
        .expect_err("API must reject a duplicate simulated route");
    assert_eq!(duplicate.code(), tonic::Code::AlreadyExists);
    wait_for_model_ids(&backend, &["fixture-model"]).await;
    assert_simulated_unchanged(&mut model, &simulated_ready).await;

    let upstream_deployment = model
        .create_model_deployment(upstream_creation_request(
            PUBLIC_MODEL.to_owned(),
            endpoint_configuration(&upstream),
        ))
        .await
        .expect("load distinct upstream model")
        .into_inner()
        .deployment
        .expect("upstream deployment");
    wait_for_lifecycle(
        &mut model,
        &upstream_deployment,
        ModelDeploymentStatus::Ready,
    )
    .await;
    wait_for_model_ids(&backend, &["fixture-model", PUBLIC_MODEL]).await;

    let simulated_response = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"fixture-model","messages":[{"role":"user","content":"local"}]}"#,
    )
    .await;
    assert_eq!(simulated_response.status, 200);
    assert_eq!(json(&simulated_response)["model"], "fixture-model");
    assert_eq!(
        json(&simulated_response)["choices"][0]["message"]["content"],
        "Simulated response."
    );
    let upstream_attempts = upstream.inference_attempt_count();
    let upstream_response = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"scripted-model","messages":[{"role":"user","content":"remote"}]}"#,
    )
    .await;
    assert_eq!(upstream_response.status, 200);
    assert_eq!(json(&upstream_response)["model"], PUBLIC_MODEL);
    assert_one_inference_attempt(&upstream, upstream_attempts);
    assert_simulated_unchanged(&mut model, &simulated_ready).await;

    let edited = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            model_deployment_id: upstream_deployment.model_deployment_id.clone(),
            upstream_desired_configuration: Some(endpoint_configuration_for_model(
                &upstream,
                "upstream-private-model-v2",
            )),
            remove_api_key: false,
            ..Default::default()
        })
        .await
        .expect("edit upstream model")
        .into_inner()
        .deployment
        .expect("edited upstream deployment");
    wait_for_lifecycle(&mut model, &edited, ModelDeploymentStatus::Ready).await;
    wait_for_model_ids(&backend, &["fixture-model", PUBLIC_MODEL]).await;
    assert_simulated_unchanged(&mut model, &simulated_ready).await;

    model
        .remove_model_deployment(RemoveModelDeploymentRequest {
            model_deployment_id: upstream_deployment.model_deployment_id,
        })
        .await
        .expect("unload upstream model");
    wait_for_model_ids(&backend, &["fixture-model"]).await;
    assert_simulated_unchanged(&mut model, &simulated_ready).await;
    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn upstream_only_site_without_execution_targets_serves_and_unloads_its_route() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = support::temporary_fast_fixture();
    let site_path = fixture.join("site.yaml");
    let mut site: dotcore_proto::dotcore::site::v1::Site =
        dotcore_site::validation::decode_site(&site_path).expect("fixture site");
    site.execution_targets.clear();
    dotcore::testing::write_site(&site_path, &site);
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut model = backend.model_client();

    let deployment = model
        .create_model_deployment(upstream_creation_request(
            PUBLIC_MODEL.to_owned(),
            endpoint_configuration(&upstream),
        ))
        .await
        .expect("load upstream model")
        .into_inner()
        .deployment
        .expect("upstream deployment");
    wait_for_lifecycle(&mut model, &deployment, ModelDeploymentStatus::Ready).await;
    wait_for_model_ids(&backend, &[PUBLIC_MODEL]).await;
    let attempts = upstream.inference_attempt_count();
    let response = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"scripted-model","messages":[{"role":"user","content":"remote"}]}"#,
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(json(&response)["model"], PUBLIC_MODEL);
    assert_one_inference_attempt(&upstream, attempts);

    model
        .remove_model_deployment(RemoveModelDeploymentRequest {
            model_deployment_id: deployment.model_deployment_id,
        })
        .await
        .expect("unload upstream model");
    wait_for_removed(&mut model).await;
    wait_for_model_ids(&backend, &[]).await;
    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn direct_site_mixed_custom_route_projects_like_a_management_created_route() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = support::temporary_fast_fixture();
    let configuration = support::configuration(&fixture);
    let backend = support::RunningBackend::start(configuration.clone()).await;
    let mut models = backend.model_client();
    let simulated = models
        .create_model_deployment(hidden_local_creation_request("fixture-model"))
        .await
        .expect("load simulated model")
        .into_inner()
        .deployment
        .expect("simulated deployment");
    let upstream_deployment = models
        .create_model_deployment(hidden_upstream_creation_request(
            PUBLIC_MODEL,
            endpoint_configuration(&upstream),
        ))
        .await
        .expect("load upstream model")
        .into_inner()
        .deployment
        .expect("upstream deployment");
    wait_for_lifecycle(&mut models, &simulated, ModelDeploymentStatus::Ready).await;
    wait_for_lifecycle(
        &mut models,
        &upstream_deployment,
        ModelDeploymentStatus::Ready,
    )
    .await;
    backend.stop().await;
    wait_for_state_release(&fixture).await;

    let site_path = fixture.join("site.yaml");
    let mut site: dotcore_proto::dotcore::site::v1::Site =
        dotcore_site::validation::decode_site(&site_path).expect("persisted site");
    let direct_route = InferenceRoute {
        inference_route_id: "site-mixed-route".to_owned(),
        name: "site-mixed-route".to_owned(),
        enabled: true,
        fallback_groups: mixed_custom_groups(
            &simulated.model_deployment_id,
            &upstream_deployment.model_deployment_id,
        ),
        generation: 1,
        ..Default::default()
    };
    site.inference_routes.push(direct_route.clone());
    dotcore::testing::write_site(&site_path, &site);

    let backend = support::RunningBackend::start(configuration).await;
    let mut models = backend.model_client();
    wait_for_lifecycle(&mut models, &simulated, ModelDeploymentStatus::Ready).await;
    wait_for_lifecycle(
        &mut models,
        &upstream_deployment,
        ModelDeploymentStatus::Ready,
    )
    .await;
    let direct_routes = wait_for_eligible_route_members(&backend, &direct_route.name).await;
    assert_eq!(direct_routes.len(), 1);
    let direct = direct_routes.into_iter().next().expect("direct site route");
    assert_eq!(direct.route.as_ref(), Some(&direct_route));

    let managed = backend
        .route_client()
        .create_route(CreateRouteRequest {
            name: "managed-mixed-route".to_owned(),
            enabled: true,
            fallback_groups: direct_route.fallback_groups.clone(),
            ..Default::default()
        })
        .await
        .expect("create mixed route")
        .into_inner()
        .route
        .expect("managed route");
    assert_eq!(direct.availability, managed.availability);

    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn management_created_mixed_custom_route_persists_and_reloads_with_the_same_projection() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = support::temporary_fast_fixture();
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut models = backend.model_client();
    let simulated = models
        .create_model_deployment(hidden_local_creation_request("fixture-model"))
        .await
        .expect("load simulated model")
        .into_inner()
        .deployment
        .expect("simulated deployment");
    let upstream_deployment = models
        .create_model_deployment(hidden_upstream_creation_request(
            PUBLIC_MODEL,
            endpoint_configuration(&upstream),
        ))
        .await
        .expect("load upstream model")
        .into_inner()
        .deployment
        .expect("upstream deployment");
    wait_for_lifecycle(&mut models, &simulated, ModelDeploymentStatus::Ready).await;
    wait_for_lifecycle(
        &mut models,
        &upstream_deployment,
        ModelDeploymentStatus::Ready,
    )
    .await;

    let fallback_groups = mixed_custom_groups(
        &simulated.model_deployment_id,
        &upstream_deployment.model_deployment_id,
    );
    let created = backend
        .route_client()
        .create_route(CreateRouteRequest {
            name: "mixed-route".to_owned(),
            enabled: true,
            fallback_groups: fallback_groups.clone(),
            ..Default::default()
        })
        .await
        .expect("create mixed route")
        .into_inner()
        .route
        .expect("created route")
        .route
        .expect("created declaration");
    assert_eq!(created.name, "mixed-route");
    assert!(created.enabled);
    assert_eq!(created.fallback_groups, fallback_groups);
    assert_eq!(created.generation, 1);

    let persisted: dotcore_proto::dotcore::site::v1::Site =
        dotcore_site::validation::decode_site(&fixture.join("site.yaml")).expect("persisted site");
    assert_eq!(persisted.inference_routes, std::slice::from_ref(&created));

    backend.stop().await;
    wait_for_state_release(&fixture).await;
    let reloaded = support::RunningBackend::start(support::configuration(&fixture)).await;
    let routes = reloaded
        .route_client()
        .list_routes(ListRoutesRequest {})
        .await
        .expect("list reloaded routes")
        .into_inner()
        .routes;
    assert_eq!(routes.len(), 1);
    assert_eq!(
        routes[0].route.as_ref().expect("reloaded declaration"),
        &created
    );

    reloaded.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn mixed_custom_route_selects_controller_targets_by_declared_round_robin_policy() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = support::temporary_fast_fixture();
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut models = backend.model_client();
    let simulated = models
        .create_model_deployment(hidden_local_creation_request("fixture-model"))
        .await
        .expect("load simulated model")
        .into_inner()
        .deployment
        .expect("simulated deployment");
    let upstream_deployment = models
        .create_model_deployment(hidden_upstream_creation_request(
            PUBLIC_MODEL,
            endpoint_configuration(&upstream),
        ))
        .await
        .expect("load upstream model")
        .into_inner()
        .deployment
        .expect("upstream deployment");
    wait_for_lifecycle(&mut models, &simulated, ModelDeploymentStatus::Ready).await;
    wait_for_lifecycle(
        &mut models,
        &upstream_deployment,
        ModelDeploymentStatus::Ready,
    )
    .await;

    let created = backend
        .route_client()
        .create_route(CreateRouteRequest {
            name: "mixed-route".to_owned(),
            enabled: true,
            fallback_groups: vec![FallbackGroup {
                selection: FallbackGroupSelection::RoundRobin as i32,
                model_deployment_ids: vec![
                    simulated.model_deployment_id.clone(),
                    upstream_deployment.model_deployment_id.clone(),
                ],
            }],
            ..Default::default()
        })
        .await
        .expect("create mixed route")
        .into_inner()
        .route
        .expect("created route")
        .route
        .expect("created declaration");
    assert_eq!(created.name, "mixed-route");
    assert_eq!(
        created.fallback_groups[0].selection,
        FallbackGroupSelection::RoundRobin as i32
    );
    wait_for_eligible_route_members(&backend, &created.name).await;

    let upstream_attempts = upstream.inference_attempt_count();
    let simulated_response = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"mixed-route","messages":[{"role":"user","content":"local"}]}"#,
    )
    .await;
    assert_eq!(simulated_response.status, 200);
    assert_eq!(json(&simulated_response)["model"], "mixed-route");
    assert_eq!(
        json(&simulated_response)["choices"][0]["message"]["content"],
        "Simulated response."
    );
    assert_eq!(upstream.inference_attempt_count(), upstream_attempts);

    let upstream_response = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"mixed-route","messages":[{"role":"user","content":"remote"}]}"#,
    )
    .await;
    assert_public_response(&upstream_response, &upstream);
    assert_eq!(upstream_response.status, 200);
    assert_eq!(json(&upstream_response)["model"], "mixed-route");
    assert_eq!(
        json(&upstream_response)["choices"][0]["message"]["content"],
        "Scripted response."
    );
    assert_one_inference_attempt(&upstream, upstream_attempts);

    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn management_replaces_custom_route_with_mixed_ready_members_once() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = support::temporary_fast_fixture();
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut models = backend.model_client();
    let simulated = models
        .create_model_deployment(hidden_local_creation_request("fixture-model"))
        .await
        .expect("load simulated model")
        .into_inner()
        .deployment
        .expect("simulated deployment");
    let upstream_deployment = models
        .create_model_deployment(hidden_upstream_creation_request(
            PUBLIC_MODEL,
            endpoint_configuration(&upstream),
        ))
        .await
        .expect("load upstream model")
        .into_inner()
        .deployment
        .expect("upstream deployment");
    wait_for_lifecycle(&mut models, &simulated, ModelDeploymentStatus::Ready).await;
    wait_for_lifecycle(
        &mut models,
        &upstream_deployment,
        ModelDeploymentStatus::Ready,
    )
    .await;

    let mut routes = backend.route_client();
    let created = routes
        .create_route(CreateRouteRequest {
            name: "replace-mixed-route".to_owned(),
            enabled: true,
            allow_anonymous: true,
            fallback_groups: custom_groups(&simulated.model_deployment_id),
            ..Default::default()
        })
        .await
        .expect("create route")
        .into_inner()
        .route
        .expect("created route")
        .route
        .expect("created declaration");
    let fallback_groups = mixed_custom_groups(
        &simulated.model_deployment_id,
        &upstream_deployment.model_deployment_id,
    );
    let mut replacement = ReplaceRouteRequest {
        inference_route_id: created.inference_route_id.clone(),
        expected_generation: created.generation,
        name: created.name.clone(),
        enabled: created.enabled,
        fallback_groups: fallback_groups.clone(),
        allow_anonymous: true,
        ..Default::default()
    };
    let id = &upstream_deployment.model_deployment_id;
    let revision = upstream_deployment.lifecycle_generation;
    assert_ne!(revision, 0);
    for confirmations in [Default::default(), [(id.clone(), revision + 1)].into()] {
        replacement.confirmed_upstreams = confirmations;
        let refusal = routes.replace_route(replacement.clone()).await.unwrap_err();
        assert_eq!(refusal.code(), tonic::Code::FailedPrecondition);
        assert!(refusal.message().contains("Confirm anonymous"));
    }
    replacement.confirmed_upstreams = [(id.clone(), revision)].into();
    let replaced = routes
        .replace_route(replacement)
        .await
        .expect("replace route with mixed members")
        .into_inner()
        .route
        .expect("replaced route")
        .route
        .expect("replaced declaration");
    assert_eq!(replaced.inference_route_id, created.inference_route_id);
    assert_eq!(replaced.fallback_groups, fallback_groups);
    assert_eq!(replaced.generation, created.generation + 1);

    let mut edit = UpdateModelDeploymentRequest {
        model_deployment_id: id.clone(),
        upstream_desired_configuration: Some(endpoint_configuration_for_model(
            &upstream,
            "new-model",
        )),
        ..Default::default()
    };
    let route_id = &created.inference_route_id;
    for confirmations in [
        Default::default(),
        [(route_id.clone(), created.generation)].into(),
    ] {
        edit.confirmed_open_routes = confirmations;
        let refusal = models
            .update_model_deployment(edit.clone())
            .await
            .unwrap_err();
        assert_eq!(refusal.code(), tonic::Code::FailedPrecondition);
        assert!(refusal.message().contains("Confirm anonymous"));
    }
    edit.confirmed_open_routes = [(route_id.clone(), replaced.generation)].into();
    let edited = models
        .update_model_deployment(edit)
        .await
        .unwrap()
        .into_inner()
        .deployment
        .unwrap();
    assert!(edited.lifecycle_generation > revision);

    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn upstream_health_churn_preserves_simulated_route_and_lifecycle() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = support::temporary_fast_fixture();
    let site_path = fixture.join("site.yaml");
    fs::set_permissions(&site_path, fs::Permissions::from_mode(0o600)).expect("Site permissions");
    let runtime_support =
        dotcore_runtime_backends::simulated::SimulatedRuntimeTestSupport::with_stop_failures(0);
    let inference_support = dotcore::testing::SimulatedInferenceTestSupport::blocked();
    let backend = support::RunningBackend::start_with_simulated_test_supports(
        support::configuration(&fixture),
        runtime_support,
        inference_support.clone(),
    )
    .await;
    let mut model = backend.model_client();
    let simulated = model
        .create_model_deployment(local_creation_request("fixture-model".to_owned()))
        .await
        .expect("load simulated model")
        .into_inner()
        .deployment
        .expect("simulated deployment");
    let simulated_ready =
        wait_for_lifecycle(&mut model, &simulated, ModelDeploymentStatus::Ready).await;
    let upstream_deployment = model
        .create_model_deployment(upstream_creation_request(
            PUBLIC_MODEL.to_owned(),
            endpoint_configuration(&upstream),
        ))
        .await
        .expect("load upstream model")
        .into_inner()
        .deployment
        .expect("upstream deployment");
    wait_for_lifecycle(
        &mut model,
        &upstream_deployment,
        ModelDeploymentStatus::Ready,
    )
    .await;
    wait_for_model_ids(&backend, &["fixture-model", PUBLIC_MODEL]).await;

    let simulated_request = request_at_with_timeout(
        backend.inference_address(),
        "POST",
        "/v1/chat/completions",
        br#"{"model":"fixture-model","messages":[{"role":"user","content":"local"}]}"#,
        LEASE_CONTINUITY_TIMEOUT,
    );
    tokio::pin!(simulated_request);
    tokio::select! {
        response = &mut simulated_request => panic!("Simulated request completed before upstream health churn: {}", response.status),
        () = inference_support.wait_for_blocked_inference() => {}
    };

    upstream.fail_after_the_next_get();
    let failed_health_edit = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            model_deployment_id: upstream_deployment.model_deployment_id.clone(),
            upstream_desired_configuration: Some(endpoint_configuration_for_model(
                &upstream,
                "upstream-private-model-v2",
            )),
            remove_api_key: false,
            ..Default::default()
        })
        .await
        .expect("accept edit before its recurring health failure")
        .into_inner()
        .deployment
        .expect("edited upstream deployment");
    wait_for_lifecycle_with_timeout(
        &mut model,
        &failed_health_edit,
        ModelDeploymentStatus::Unavailable,
        HEALTH_TIMEOUT,
    )
    .await;
    wait_for_model_ids(&backend, &["fixture-model"]).await;
    assert_simulated_unchanged(&mut model, &simulated_ready).await;

    upstream.set_outage(false);
    let recovered_health_edit = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            model_deployment_id: upstream_deployment.model_deployment_id.clone(),
            upstream_desired_configuration: Some(endpoint_configuration_for_model(
                &upstream,
                "upstream-private-model-v3",
            )),
            remove_api_key: false,
            ..Default::default()
        })
        .await
        .expect("accept recovery edit")
        .into_inner()
        .deployment
        .expect("recovered upstream deployment");
    wait_for_lifecycle_with_timeout(
        &mut model,
        &recovered_health_edit,
        ModelDeploymentStatus::Ready,
        HEALTH_TIMEOUT,
    )
    .await;
    wait_for_model_ids(&backend, &["fixture-model", PUBLIC_MODEL]).await;
    inference_support.release_blocked_inference();
    let simulated_response = tokio::time::timeout(READY_TIMEOUT, &mut simulated_request)
        .await
        .expect("admitted simulated request completion deadline");
    assert_eq!(simulated_response.status, 200);
    assert_eq!(json(&simulated_response)["model"], "fixture-model");
    assert_eq!(
        json(&simulated_response)["choices"][0]["message"]["content"],
        "Simulated response."
    );
    assert_simulated_serves(&backend).await;
    assert_simulated_unchanged(&mut model, &simulated_ready).await;

    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn upstream_withdrawal_cancels_its_request_without_interrupting_simulated_serving() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = support::temporary_fast_fixture();
    let site_path = fixture.join("site.yaml");
    fs::set_permissions(&site_path, fs::Permissions::from_mode(0o600)).expect("Site permissions");
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut model = backend.model_client();
    let simulated = model
        .create_model_deployment(local_creation_request("fixture-model".to_owned()))
        .await
        .expect("load simulated model")
        .into_inner()
        .deployment
        .expect("simulated deployment");
    let simulated_ready =
        wait_for_lifecycle(&mut model, &simulated, ModelDeploymentStatus::Ready).await;
    let upstream_deployment = model
        .create_model_deployment(upstream_creation_request(
            PUBLIC_MODEL.to_owned(),
            endpoint_configuration(&upstream),
        ))
        .await
        .expect("load upstream model")
        .into_inner()
        .deployment
        .expect("upstream deployment");
    wait_for_lifecycle(
        &mut model,
        &upstream_deployment,
        ModelDeploymentStatus::Ready,
    )
    .await;

    upstream.block_inference();
    let inference_attempts = upstream.inference_attempt_count();
    let inference = request_at(
        backend.inference_address(),
        "POST",
        "/v1/chat/completions",
        br#"{"model":"scripted-model","messages":[{"role":"user","content":"remote"}]}"#,
    );
    tokio::pin!(inference);
    tokio::select! {
        response = &mut inference => panic!("blocked upstream inference completed early: {}", response.status),
        () = upstream.wait_for_blocked_inference() => {}
    };
    assert_one_inference_attempt(&upstream, inference_attempts);

    model
        .remove_model_deployment(RemoveModelDeploymentRequest {
            model_deployment_id: upstream_deployment.model_deployment_id,
        })
        .await
        .expect("withdraw upstream model");
    upstream.wait_for_inference_cancellation().await;
    let cancelled = tokio::time::timeout(READY_TIMEOUT, &mut inference)
        .await
        .expect("cancelled inference response deadline");
    assert_ne!(
        cancelled.status, 200,
        "withdrawn upstream request must not succeed"
    );
    wait_for_model_ids(&backend, &["fixture-model"]).await;
    assert_simulated_serves(&backend).await;
    assert_simulated_unchanged(&mut model, &simulated_ready).await;
    assert_one_inference_attempt(&upstream, inference_attempts);

    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn generic_endpoint_covers_composed_lifecycle_and_public_boundaries() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = upstream_fixture();
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut model = backend.model_client();

    let initial_configuration = endpoint_configuration(&upstream);
    let loaded = model
        .create_model_deployment(upstream_creation_request(
            PUBLIC_MODEL.to_owned(),
            initial_configuration.clone(),
        ))
        .await
        .expect("load upstream model")
        .into_inner()
        .deployment
        .expect("loaded upstream model");
    assert_management_deployment(&loaded);
    let withheld_configuration = UpstreamModelDesiredConfiguration {
        api_key: String::new(),
        ..initial_configuration
    };
    assert_eq!(
        loaded.upstream_desired_configuration.as_ref(),
        Some(&withheld_configuration)
    );
    assert_owner_only(&fixture.join("site.yaml"));
    let ready = wait_for_lifecycle(&mut model, &loaded, ModelDeploymentStatus::Ready).await;
    assert_eq!(
        ready.upstream_desired_configuration.as_ref(),
        Some(&withheld_configuration)
    );

    let list = request(&backend, "GET", "/v1/models", b"").await;
    assert_public_response(&list, &upstream);
    assert_eq!(list.status, 200);
    assert_eq!(
        json(&list),
        serde_json::json!({
            "object":"list", "data":[{"id":PUBLIC_MODEL,"object":"model","created":0,"owned_by":"dotcore"}]
        })
    );

    let chat = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"scripted-model","messages":[{"role":"user","content":"hello"}]}"#,
    )
    .await;
    assert_public_response(&chat, &upstream);
    assert_eq!(chat.status, 200);
    assert_eq!(json(&chat)["model"], PUBLIC_MODEL);
    assert_eq!(
        json(&chat)["choices"][0]["message"]["content"],
        "Scripted response."
    );

    let tools = request(&backend, "POST", "/v1/chat/completions", br#"{"model":"scripted-model","messages":[{"role":"user","content":"use a tool"}],"tools":[{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}]}"#).await;
    assert_public_response(&tools, &upstream);
    assert_eq!(tools.status, 200);
    assert_eq!(
        json(&tools)["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "read_file"
    );

    let stream = request(&backend, "POST", "/v1/chat/completions", br#"{"model":"scripted-model","messages":[{"role":"user","content":"stream"}],"stream":true,"stream_options":{"include_usage":true}}"#).await;
    assert_public_response(&stream, &upstream);
    assert_eq!(stream.status, 200);
    assert_stream_response(&stream.body, PUBLIC_MODEL);

    // The upstream is always asked for usage; the client sees it only when it asked.
    let unrequested = request(&backend, "POST", "/v1/chat/completions", br#"{"model":"scripted-model","messages":[{"role":"user","content":"stream"}],"stream":true}"#).await;
    assert_public_response(&unrequested, &upstream);
    assert_eq!(unrequested.status, 200);
    let unrequested_body = String::from_utf8(unrequested.body.clone()).expect("stream UTF-8");
    assert_eq!(unrequested_body.matches("data: ").count(), 4);
    assert!(!unrequested_body.contains("usage"));
    let upstream_stream_options = upstream
        .requests()
        .iter()
        .rev()
        .find_map(|captured| {
            serde_json::from_slice::<serde_json::Value>(&captured.body)
                .ok()
                .filter(|body| body["stream"] == true)
        })
        .expect("streamed upstream request")["stream_options"]
        .clone();
    assert_eq!(
        upstream_stream_options,
        serde_json::json!({"include_usage": true})
    );

    let responses = request(
        &backend,
        "POST",
        "/v1/responses",
        br#"{"model":"scripted-model","store":false,"input":"hello"}"#,
    )
    .await;
    assert_public_response(&responses, &upstream);
    assert_eq!(responses.status, 200);
    assert_eq!(json(&responses)["model"], PUBLIC_MODEL);
    assert_eq!(
        json(&responses)["output"][0]["content"][0]["text"],
        "Scripted response."
    );

    let image = request(&backend, "POST", "/v1/chat/completions", br#"{"model":"scripted-model","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=","detail":"auto"}}]}]}"#).await;
    assert_public_response(&image, &upstream);
    assert_eq!(image.status, 200);

    // The deployment goes back as it was read, without its key, and keeps the saved one.
    let replacement = UpstreamModelDesiredConfiguration {
        upstream_model_id: "upstream-private-model-v2".to_owned(),
        ..withheld_configuration
    };
    let edited = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            model_deployment_id: loaded.model_deployment_id.clone(),
            upstream_desired_configuration: Some(replacement.clone()),
            remove_api_key: false,
            ..Default::default()
        })
        .await
        .expect("edit upstream model")
        .into_inner()
        .deployment
        .expect("edited upstream model");
    assert_management_deployment(&edited);
    assert_eq!(
        edited.upstream_desired_configuration.as_ref(),
        Some(&replacement)
    );
    assert!(!saved_site(&fixture).contains(CREDENTIAL));
    assert!(saved_secrets(&fixture).contains(CREDENTIAL));
    assert_owner_only(&fixture.join("site.yaml"));
    wait_for_lifecycle(&mut model, &edited, ModelDeploymentStatus::Ready).await;

    upstream.set_outage(true);
    let failed = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"scripted-model","messages":[{"role":"user","content":"outage"}]}"#,
    )
    .await;
    assert_public_response(&failed, &upstream);
    assert_eq!(failed.status, 502);
    assert_eq!(json(&failed)["error"]["type"], "upstream_error");
    let failed_update = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            model_deployment_id: loaded.model_deployment_id.clone(),
            upstream_desired_configuration: Some(endpoint_configuration_for_model(
                &upstream,
                "upstream-private-model-v3",
            )),
            remove_api_key: false,
            ..Default::default()
        })
        .await
        .expect_err("outage must reject an unverified replacement");
    assert_eq!(failed_update.code(), tonic::Code::FailedPrecondition);
    upstream.set_outage(false);
    let current = model
        .list_model_deployments(dotcore_proto::dotcore::model::v1::ListModelDeploymentsRequest {})
        .await
        .expect("deployment list after rejected update")
        .into_inner()
        .deployments;
    assert_eq!(current.len(), 1);
    assert_eq!(
        current[0].upstream_desired_configuration.as_ref(),
        Some(&replacement),
        "a rejected candidate must not replace the active configuration"
    );
    assert_eq!(
        json(&request(&backend, "GET", "/v1/models", b"").await)["data"],
        serde_json::json!([{"id":PUBLIC_MODEL,"object":"model","created":0,"owned_by":"dotcore"}])
    );
    let recovered = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"scripted-model","messages":[{"role":"user","content":"recovered"}]}"#,
    )
    .await;
    assert_public_response(&recovered, &upstream);
    assert_eq!(recovered.status, 200);
    assert_eq!(json(&recovered)["model"], PUBLIC_MODEL);

    let unloaded = model
        .remove_model_deployment(RemoveModelDeploymentRequest {
            model_deployment_id: loaded.model_deployment_id.clone(),
        })
        .await
        .expect("unload upstream model")
        .into_inner()
        .deployment
        .expect("unloaded upstream model");
    assert_management_deployment(&unloaded);
    wait_for_removed(&mut model).await;
    assert_eq!(
        request(&backend, "GET", "/v1/models", b"").await.status,
        200
    );
    assert!(
        json(&request(&backend, "GET", "/v1/models", b"").await)["data"]
            .as_array()
            .expect("models")
            .is_empty()
    );

    let requests = upstream.requests();
    let public = support::inference::client(backend.inference_address()).await;
    assert_caller_key_absent(&requests, public.key());
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method == "GET" && request.path == "/v1/models")
            .count(),
        5
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method == "POST")
            .count(),
        8
    );
    assert!(requests.iter().all(
        |request| request.headers.get("authorization") == Some(&format!("Bearer {CREDENTIAL}"))
    ));
    assert!(requests.iter().any(|request| {
        serde_json::from_slice::<serde_json::Value>(&request.body)
            .ok()
            .and_then(|body| {
                body.get("model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            == Some(PRIVATE_MODEL.to_owned())
    }));
    assert!(requests.iter().any(|request| {
        serde_json::from_slice::<serde_json::Value>(&request.body)
            .ok()
            .and_then(|body| {
                body.get("model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            == Some("upstream-private-model-v2".to_owned())
    }));
    assert_public_bytes(
        &serde_json::to_string(
            &requests
                .iter()
                .map(|request| &request.body)
                .collect::<Vec<_>>(),
        )
        .expect("captured payloads"),
    );
    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn generic_endpoint_rejects_failed_loads_and_dispatches_without_a_key() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = upstream_fixture();
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut model = backend.model_client();

    upstream.set_outage(true);
    let failed_load = model
        .create_model_deployment(upstream_creation_request(
            "failed-model".to_owned(),
            endpoint_configuration(&upstream),
        ))
        .await
        .expect_err("unreachable endpoint must reject a new deployment");
    assert_eq!(failed_load.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        failed_load.message(),
        format!(
            "Upstream endpoint preflight failed: The endpoint rejected the verification request; request URL: {}/models; HTTP status: 503",
            upstream.base_url(),
        )
    );
    assert!(!failed_load.message().contains(['\n', '\r']));
    assert!(failed_load.message().len() <= 2_048);
    assert_eq!(failed_load.details(), b"");
    assert!(
        model
            .list_model_deployments(
                dotcore_proto::dotcore::model::v1::ListModelDeploymentsRequest {}
            )
            .await
            .expect("deployment list after failed load")
            .into_inner()
            .deployments
            .is_empty(),
        "a failed load must not create a declaration"
    );
    assert_eq!(
        json(&request(&backend, "GET", "/v1/models", b"").await),
        serde_json::json!({"object":"list", "data":[]})
    );
    assert_eq!(
        backend
            .route_client()
            .list_routes(ListRoutesRequest {})
            .await
            .expect("route list after failed load")
            .into_inner()
            .routes,
        vec![],
        "a failed load must not create a exposure route"
    );
    assert_eq!(
        upstream.inference_attempt_count(),
        0,
        "endpoint preflight must not send inference requests"
    );

    upstream.set_outage(false);
    let mut keyless_configuration = endpoint_configuration(&upstream);
    keyless_configuration.api_key.clear();
    let loaded = model
        .create_model_deployment(upstream_creation_request(
            "keyless-model".to_owned(),
            keyless_configuration,
        ))
        .await
        .expect("keyless upstream load")
        .into_inner()
        .deployment
        .expect("keyless deployment");
    wait_for_lifecycle(&mut model, &loaded, ModelDeploymentStatus::Ready).await;
    let preflight = upstream.requests().pop().expect("keyless preflight");
    assert_eq!(preflight.method, "GET");
    assert_eq!(preflight.path, "/v1/models");
    assert!(
        !preflight.headers.contains_key("authorization"),
        "keyless preflight must not send authorization"
    );

    let inference = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"keyless-model","messages":[{"role":"user","content":"hello"}]}"#,
    )
    .await;
    assert_public_response(&inference, &upstream);
    assert_eq!(inference.status, 200);
    let dispatched = upstream.requests().pop().expect("keyless inference");
    assert_eq!(dispatched.method, "POST");
    assert_eq!(dispatched.path, "/v1/chat/completions");
    assert!(
        !dispatched.headers.contains_key("authorization"),
        "keyless inference must not send authorization"
    );

    model
        .remove_model_deployment(RemoveModelDeploymentRequest {
            model_deployment_id: loaded.model_deployment_id,
        })
        .await
        .expect("unload keyless deployment");
    wait_for_removed(&mut model).await;
    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn invalid_raw_multibyte_endpoint_url_is_normalized_and_truncated_at_utf8_boundaries() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = upstream_fixture();
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut model = backend.model_client();
    let mut configuration = endpoint_configuration(&upstream);
    configuration.endpoint.as_mut().expect("endpoint").base_url =
        format!("{} \n\r\t{}", "é".repeat(190), "é".repeat(210));

    let failed = model
        .create_model_deployment(upstream_creation_request(
            "invalid-multibyte-url".to_owned(),
            configuration,
        ))
        .await
        .expect_err("invalid endpoint must reject a new deployment");
    let expected_url = format!("{} {}…", "é".repeat(190), "é".repeat(192));

    assert_eq!(failed.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        failed.message(),
        format!(
            "Upstream endpoint preflight failed: The endpoint configuration is invalid; request URL: {expected_url}; cause: The upstream endpoint URL is invalid."
        )
    );
    assert!(!failed.message().contains(['\n', '\r', '\t']));
    assert!(failed.message().len() <= 2_048);
    assert_eq!(failed.details(), b"");
    assert!(
        model
            .list_model_deployments(
                dotcore_proto::dotcore::model::v1::ListModelDeploymentsRequest {}
            )
            .await
            .expect("deployment list after invalid endpoint")
            .into_inner()
            .deployments
            .is_empty()
    );

    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn transport_failure_returns_plain_preflight_message_without_accepting_state() {
    install_credential_guard();
    // A reserved port is held from other test processes and nothing listens on it, so the
    // preflight is refused; a stopped upstream's port could be bound again by another test.
    let offline_port = dotcore_domain::test_support::ports::reserve_port();
    let base_url = format!("http://127.0.0.1:{}/v1", offline_port.port());
    let fixture = upstream_fixture();
    let endpoint = endpoint_configuration_at(base_url.clone(), PRIVATE_MODEL);
    let expected_request_url = format!("{base_url}/models");
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut model = backend.model_client();

    let failed = model
        .create_model_deployment(upstream_creation_request(
            "offline-model".to_owned(),
            endpoint,
        ))
        .await
        .expect_err("offline endpoint must reject a new deployment");

    assert_eq!(failed.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        failed.message(),
        format!(
            "Upstream endpoint preflight failed: The endpoint could not be reached; request URL: {expected_request_url}; cause: network connection failed"
        )
    );
    assert!(!failed.message().contains(['\n', '\r']));
    assert!(failed.message().len() <= 2_048);
    assert_eq!(failed.details(), b"");
    assert_eq!(
        model
            .list_model_deployments(
                dotcore_proto::dotcore::model::v1::ListModelDeploymentsRequest {}
            )
            .await
            .expect("deployment list after transport failure")
            .into_inner()
            .deployments,
        vec![]
    );
    assert_eq!(
        backend
            .route_client()
            .list_routes(ListRoutesRequest {})
            .await
            .expect("route list after transport failure")
            .into_inner()
            .routes,
        vec![]
    );

    backend.stop().await;
}

#[tokio::test]
async fn generic_endpoint_restart_direct_yaml_and_permissions_use_fresh_preflight() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = upstream_fixture();
    let configuration = support::configuration(&fixture);
    let backend = support::RunningBackend::start(configuration.clone()).await;
    let mut model = backend.model_client();
    let loaded = model
        .create_model_deployment(upstream_creation_request(
            "restart-model".to_owned(),
            endpoint_configuration(&upstream),
        ))
        .await
        .expect("generic endpoint load")
        .into_inner()
        .deployment
        .expect("generic endpoint deployment");
    assert_management_deployment(&loaded);
    wait_for_lifecycle(&mut model, &loaded, ModelDeploymentStatus::Ready).await;
    let initial_probe_count = upstream
        .requests()
        .iter()
        .filter(|request| request.method == "GET")
        .count();
    assert_eq!(initial_probe_count, 2);
    assert!(
        upstream
            .requests()
            .iter()
            .filter(|request| request.method == "GET")
            .all(|request| request.path == "/v1/models")
    );
    assert_eq!(
        json(&request(&backend, "GET", "/v1/models", b"").await),
        serde_json::json!({
            "object":"list", "data":[{"id":"restart-model","object":"model","created":0,"owned_by":"dotcore"}]
        })
    );
    let chat_attempts = upstream.inference_attempt_count();
    let chat = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"restart-model","messages":[{"role":"user","content":"hello"}]}"#,
    )
    .await;
    assert_eq!(chat.status, 200);
    assert_eq!(json(&chat)["model"], "restart-model");
    assert_eq!(
        json(&chat)["choices"][0]["message"]["content"],
        "Scripted response."
    );
    assert_one_inference_attempt(&upstream, chat_attempts);

    let tools_attempts = upstream.inference_attempt_count();
    let tools = request(&backend, "POST", "/v1/chat/completions", br#"{"model":"restart-model","messages":[{"role":"user","content":"use a tool"}],"tools":[{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}]}"#).await;
    assert_eq!(tools.status, 200);
    assert_eq!(
        json(&tools)["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "read_file"
    );
    assert_one_inference_attempt(&upstream, tools_attempts);

    let stream_attempts = upstream.inference_attempt_count();
    let stream = request(&backend, "POST", "/v1/chat/completions", br#"{"model":"restart-model","messages":[{"role":"user","content":"stream"}],"stream":true,"stream_options":{"include_usage":true}}"#).await;
    assert_eq!(stream.status, 200);
    assert_stream_response(&stream.body, "restart-model");
    assert_one_inference_attempt(&upstream, stream_attempts);

    let responses_attempts = upstream.inference_attempt_count();
    let responses = request(
        &backend,
        "POST",
        "/v1/responses",
        br#"{"model":"restart-model","store":false,"input":"hello"}"#,
    )
    .await;
    assert_eq!(responses.status, 200);
    assert_eq!(json(&responses)["model"], "restart-model");
    assert_eq!(
        json(&responses)["output"][0]["content"][0]["text"],
        "Scripted response."
    );
    assert_one_inference_attempt(&upstream, responses_attempts);

    let image_attempts = upstream.inference_attempt_count();
    let image = request(&backend, "POST", "/v1/chat/completions", br#"{"model":"restart-model","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=","detail":"auto"}}]}]}"#).await;
    assert_eq!(image.status, 200);
    assert_one_inference_attempt(&upstream, image_attempts);

    let updated = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            model_deployment_id: loaded.model_deployment_id.clone(),
            upstream_desired_configuration: Some(endpoint_configuration_for_model(
                &upstream,
                "upstream-private-model-v2",
            )),
            remove_api_key: false,
            ..Default::default()
        })
        .await
        .expect("generic endpoint edit")
        .into_inner()
        .deployment
        .expect("generic endpoint edited deployment");
    wait_for_lifecycle(&mut model, &updated, ModelDeploymentStatus::Ready).await;

    upstream.set_outage(true);
    let failed_update = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            model_deployment_id: loaded.model_deployment_id.clone(),
            upstream_desired_configuration: Some(endpoint_configuration_for_model(
                &upstream,
                "upstream-private-model-v3",
            )),
            remove_api_key: false,
            ..Default::default()
        })
        .await
        .expect_err("outage must reject an unverified replacement");
    assert_eq!(failed_update.code(), tonic::Code::FailedPrecondition);
    upstream.set_outage(false);

    let before_restart = support::inference::client(backend.inference_address()).await;
    let persisted = fs::read_to_string(fixture.join("site.yaml")).expect("persisted site");
    assert!(!persisted.contains(CREDENTIAL));
    let private = saved_secrets(&fixture);
    assert!(private.contains(CREDENTIAL));
    assert!(!private.contains(before_restart.key()));
    assert!(
        !persisted.contains(before_restart.key()),
        "site storage contains the fixture key"
    );
    assert_owner_only(&fixture.join("site.yaml"));
    let probe_count_before_restart = upstream
        .requests()
        .iter()
        .filter(|request| request.method == "GET")
        .count();
    backend.stop().await;
    wait_for_state_release(&fixture).await;

    upstream.set_outage(true);
    // The restarted backend retries a failed verification only when the test advances its clock
    // past the production retry delay, so no retry probe lands between the exact counts.
    let production = Timing::production().model;
    let timing = Timing {
        model: ModelTiming {
            upstream_retry: production.upstream_retry,
            friend_retry_max: production.friend_retry_max,
            ..Timing::test().model
        },
        ..Timing::test()
    };
    timing.check().expect("restart timing");
    let clock = ManualClock::new();
    let restarted = support::RunningBackend::start_with_overrides(
        configuration.clone(),
        BackendOptions {
            timing,
            ..BackendOptions::test()
        },
        BackendTestOverrides {
            clock: Some(Arc::new(clock.clone())),
            ..BackendTestOverrides::test()
        },
    )
    .await;
    let after_restart = support::inference::client(restarted.inference_address()).await;
    assert!(
        before_restart.key() == after_restart.key(),
        "a fixture reuses its inference key across a restart",
    );
    let mut restarted_model = restarted.model_client();
    // The retained record reads Ready until the fresh preflight fails, so Unavailable proves
    // the probe ran and was classified before the served model list is checked.
    wait_for_lifecycle(
        &mut restarted_model,
        &loaded,
        ModelDeploymentStatus::Unavailable,
    )
    .await;
    assert_eq!(
        json(&request(&restarted, "GET", "/v1/models", b"").await),
        serde_json::json!({"object":"list", "data":[]})
    );
    assert_eq!(
        upstream
            .requests()
            .iter()
            .filter(|request| request.method == "GET")
            .count(),
        probe_count_before_restart + 1
    );
    upstream.set_outage(false);
    clock.advance(production.upstream_retry.initial);
    let recovered = wait_for_lifecycle_with_timeout(
        &mut restarted_model,
        &loaded,
        ModelDeploymentStatus::Ready,
        RECOVERY_TIMEOUT,
    )
    .await;
    assert_eq!(recovered.model_deployment_id, loaded.model_deployment_id);
    assert_eq!(
        upstream
            .requests()
            .iter()
            .filter(|request| request.method == "GET")
            .count(),
        probe_count_before_restart + 2
    );
    let unloaded = restarted_model
        .remove_model_deployment(RemoveModelDeploymentRequest {
            model_deployment_id: loaded.model_deployment_id,
        })
        .await
        .expect("unload recovered upstream model")
        .into_inner()
        .deployment
        .expect("unloaded recovered upstream model");
    assert_management_deployment(&unloaded);
    wait_for_removed(&mut restarted_model).await;
    restarted.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn a_friends_model_added_from_a_share_string_serves_through_its_tunnel_across_restarts() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    upstream.share(SHARED_MODEL);
    let transport = FakeTunnelReach::default();
    transport.set(
        SHARE_ADDRESS,
        FakeTunnel::Connected(upstream.base_url().parse().expect("tunnel URL")),
    );
    let fixture = upstream_fixture();
    let configuration = support::configuration(&fixture);
    // Health checks of a ready model run only when the test advances this clock.
    let clock = ManualClock::new();
    let overrides = || BackendTestOverrides {
        tunnel_reach: Some(transport.clone()),
        clock: Some(Arc::new(clock.clone())),
        ..BackendTestOverrides::test()
    };
    let backend = support::RunningBackend::start_with_overrides(
        configuration.clone(),
        BackendOptions::test(),
        overrides(),
    )
    .await;
    let mut model = backend.model_client();
    let share_string = ShareString {
        address: SecretValue::new(SHARE_ADDRESS),
        token: SecretValue::new(SHARE_TOKEN),
        shared_name: SHARED_MODEL.to_owned(),
        shared_by: "home".to_owned(),
    }
    .encode();

    let (added, ready) =
        add_friends_model_when_ready(&mut model, share_string.expose(), READY_TIMEOUT).await;

    assert_eq!(
        ready.state.and_then(|state| state.sharing_site),
        Some(SharingSiteObservation {
            connection: SharingSiteConnection::Connected as i32,
            shared_model_state: SharedModelState::Ready as i32,
            context_per_request: Some(32_768),
            image_input: false,
        })
    );
    let persisted = fs::read_to_string(fixture.join("site.yaml")).expect("persisted site");
    assert!(!persisted.contains(SHARE_ADDRESS));
    assert!(!persisted.contains(SHARE_TOKEN));
    let private = saved_secrets(&fixture);
    assert!(private.contains(SHARE_ADDRESS));
    assert!(private.contains(SHARE_TOKEN));
    // Bare digits can occur in a random generation or checksum.
    let tunnel_port = format!(":{}", upstream.address.port());
    for contents in [persisted, private] {
        assert!(
            !contents.contains(&tunnel_port),
            "the site keeps the tailcat address, never the tunnel's port"
        );
    }
    assert_eq!(
        json(&request(&backend, "GET", "/v1/models", b"").await),
        shared_model_listing(32_768)
    );
    let attempts = upstream.inference_attempt_count();
    let chat = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"gemma","messages":[{"role":"user","content":"hello"}]}"#,
    )
    .await;
    assert_eq!(chat.status, 200);
    assert_eq!(
        json(&chat)["choices"][0]["message"]["content"],
        "Scripted response."
    );
    assert_one_inference_attempt(&upstream, attempts);
    let share_headers = |request: &CapturedRequest| {
        (
            request.method.clone(),
            request.headers.get("authorization").cloned(),
            request.headers.get("dotcore-share-version").cloned(),
        )
    };
    let requests = upstream.requests();
    let public = support::inference::client(backend.inference_address()).await;
    assert_caller_key_absent(&requests, public.key());
    assert_eq!(
        requests.iter().map(share_headers).collect::<Vec<_>>(),
        requests
            .iter()
            .map(|request| (
                request.method.clone(),
                Some(format!("Bearer {SHARE_TOKEN}")),
                Some("1".to_owned())
            ))
            .collect::<Vec<_>>()
    );

    // Image input and context per request follow what the sharing site shows at each health
    // check, never what it showed when the model was added.
    let image_chat = serde_json::json!({"model":SHARED_MODEL,"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":ONE_PIXEL_PNG}}]}]}).to_string();
    let refused = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        image_chat.as_bytes(),
    )
    .await;
    assert_eq!(
        (refused.status, json(&refused)["error"]["code"].clone()),
        (400, serde_json::json!("image_input_not_supported"))
    );
    let next_health_check = Timing::test().model.upstream_healthy_interval * 2;
    upstream.change_shared_facts(65_536, true);
    clock.advance(next_health_check);
    wait_for_model_listing(&backend, &shared_model_listing(65_536)).await;
    let attempts = upstream.inference_attempt_count();
    let admitted = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        image_chat.as_bytes(),
    )
    .await;
    assert_eq!(admitted.status, 200);
    assert_one_inference_attempt(&upstream, attempts);
    upstream.change_shared_facts(16_384, false);
    clock.advance(next_health_check);
    wait_for_model_listing(&backend, &shared_model_listing(16_384)).await;
    let refused_again = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        image_chat.as_bytes(),
    )
    .await;
    assert_eq!(
        (
            refused_again.status,
            json(&refused_again)["error"]["code"].clone()
        ),
        (400, serde_json::json!("image_input_not_supported"))
    );
    assert_eq!(upstream.inference_attempt_count(), attempts + 1);

    // A tunnel that drops mid-answer ends the connection cleanly, so only the answer's own framing
    // shows it was cut short.
    upstream.cut_answers(true);
    let cut = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"gemma","messages":[{"role":"user","content":"hello"}]}"#,
    )
    .await;
    let cut_stream = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"gemma","messages":[{"role":"user","content":"hello"}],"stream":true}"#,
    )
    .await;
    upstream.cut_answers(false);
    assert_eq!(
        (cut.status, json(&cut)),
        (
            502,
            serde_json::json!({"error":{
                "code":null,
                "message":"The inference engine returned an invalid response.",
                "param":null,
                "type":"upstream_error",
            }})
        )
    );
    let cut_stream_body = String::from_utf8(cut_stream.body).expect("public SSE");
    assert_eq!(cut_stream.status, 200);
    assert!(
        cut_stream_body.ends_with(
            "data: {\"error\":{\"code\":null,\"message\":\"The inference engine returned an \
             invalid response.\",\"param\":null,\"type\":\"upstream_error\"}}\n\n"
        ),
        "{cut_stream_body}"
    );
    assert!(!cut_stream_body.contains("[DONE]"), "{cut_stream_body}");

    // After an outage the model returns by itself, on its second successful check. No request is
    // sent meanwhile, since one would trigger an early check.
    transport.set(SHARE_ADDRESS, FakeTunnel::Offline);
    clock.advance(next_health_check);
    let offline = wait_for_lifecycle_while(
        &mut model,
        &added,
        ModelDeploymentStatus::Unavailable,
        READY_TIMEOUT,
        || clock.advance(Timing::test().model.friend_retry_max),
    )
    .await;
    assert_eq!(
        offline.state.and_then(|state| state.sharing_site),
        Some(offline_friend())
    );
    transport.set(
        SHARE_ADDRESS,
        FakeTunnel::Connected(upstream.base_url().parse().expect("tunnel URL")),
    );
    // Runs the pending retry, which leaves the confirming check still ahead.
    clock.advance(Timing::test().model.friend_retry_max);
    let confirming = wait_for_sharing_site(
        &mut model,
        &added,
        SharingSiteObservation {
            context_per_request: Some(16_384),
            ..friends_model_observation(SharedModelState::Ready)
        },
    )
    .await;
    assert_eq!(
        confirming.state.map(|state| state.status),
        Some(ModelDeploymentStatus::Unavailable as i32)
    );
    clock.advance(Timing::test().model.friend_confirmation_delay);
    wait_for_lifecycle(&mut model, &added, ModelDeploymentStatus::Ready).await;
    let attempts = upstream.inference_attempt_count();
    let recovered_chat = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"gemma","messages":[{"role":"user","content":"hello"}]}"#,
    )
    .await;
    assert_eq!(recovered_chat.status, 200);
    assert_one_inference_attempt(&upstream, attempts);
    assert_eq!(
        upstream.requests().last().map(share_headers),
        Some((
            "POST".to_owned(),
            Some(format!("Bearer {SHARE_TOKEN}")),
            Some("1".to_owned())
        ))
    );

    let probes_before_restart = upstream
        .requests()
        .iter()
        .filter(|request| request.method == "GET")
        .count();
    backend.stop().await;
    wait_for_state_release(&fixture).await;
    let restarted = support::RunningBackend::start_with_overrides(
        configuration,
        BackendOptions::test(),
        overrides(),
    )
    .await;
    let mut restarted_model = restarted.model_client();
    let recovered =
        wait_for_lifecycle(&mut restarted_model, &added, ModelDeploymentStatus::Ready).await;
    assert_eq!(recovered.model_deployment_id, added.model_deployment_id);
    assert!(
        upstream
            .requests()
            .iter()
            .filter(|request| request.method == "GET")
            .count()
            > probes_before_restart,
        "the restarted site probes the sharing site again"
    );
    assert_eq!(
        json(&request(&restarted, "GET", "/v1/models", b"").await)["data"][0]["id"],
        SHARED_MODEL
    );
    restarted.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn a_friends_route_checks_early_and_sends_the_request_once_before_the_periodic_retry() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    upstream.share(SHARED_MODEL);
    let transport = FakeTunnelReach::default();
    let online = FakeTunnel::Connected(upstream.base_url().parse().expect("tunnel URL"));
    transport.set(SHARE_ADDRESS, online.clone());
    let fixture = upstream_fixture();
    let configuration = support::configuration(&fixture);
    let clock = Arc::new(VirtualClock::starting_at(std::time::UNIX_EPOCH));
    let overrides = || BackendTestOverrides {
        tunnel_reach: Some(transport.clone()),
        clock: Some(clock.clone()),
        ..BackendTestOverrides::test()
    };
    let backend = support::RunningBackend::start_with_overrides(
        configuration.clone(),
        BackendOptions::test(),
        overrides(),
    )
    .await;
    let share_string = ShareString {
        address: SecretValue::new(SHARE_ADDRESS),
        token: SecretValue::new(SHARE_TOKEN),
        shared_name: SHARED_MODEL.to_owned(),
        shared_by: "home".to_owned(),
    }
    .encode();
    let (added, _) = add_friends_model_when_ready(
        &mut backend.model_client(),
        share_string.expose(),
        READY_TIMEOUT,
    )
    .await;
    backend.stop().await;
    wait_for_state_release(&fixture).await;

    transport.set(SHARE_ADDRESS, FakeTunnel::Offline);
    let backend = support::RunningBackend::start_with_overrides(
        configuration,
        BackendOptions::test(),
        overrides(),
    )
    .await;
    let offline =
        wait_for_sharing_site(&mut backend.model_client(), &added, offline_friend()).await;
    assert_eq!(
        offline.state.expect("friend state").status(),
        ModelDeploymentStatus::Unavailable
    );
    assert_eq!(
        json(&request(&backend, "GET", "/v1/models", b"").await)["data"],
        serde_json::json!([])
    );
    let chat = br#"{"model":"gemma","messages":[{"role":"user","content":"hello"}]}"#;
    let seen = upstream.requests().len();
    let attempts = upstream.inference_attempt_count();
    let reaches = transport.reach_count();
    let image = serde_json::json!({
        "model": SHARED_MODEL,
        "messages": [{"role": "user", "content": [{"type": "image_url", "image_url": {"url": ONE_PIXEL_PNG}}]}],
    }).to_string();
    let incompatible = request(&backend, "POST", "/v1/chat/completions", image.as_bytes()).await;
    assert_eq!(
        (
            incompatible.status,
            json(&incompatible)["error"]["code"].clone()
        ),
        (400, serde_json::json!("image_input_not_supported"))
    );
    assert_eq!(
        transport.reach_count(),
        reaches,
        "incompatible input does not trigger verification"
    );
    let refused = request(&backend, "POST", "/v1/chat/completions", chat).await;
    assert_eq!(refused.status, 503);
    assert_eq!(
        transport.reach_count(),
        reaches + 1,
        "one early check, no inference dispatch"
    );
    assert_eq!(upstream.requests().len(), seen);

    clock.advance(Timing::test().model.friend_refresh_cooldown);
    let now = clock.now();
    transport.set(SHARE_ADDRESS, online);
    let recovered = request(&backend, "POST", "/v1/chat/completions", chat).await;
    assert_eq!(
        (
            recovered.status,
            json(&recovered)["choices"][0]["message"]["content"].clone()
        ),
        (200, serde_json::json!("Scripted response."))
    );
    assert_eq!(clock.now(), now, "the periodic retry stayed asleep");
    assert_one_inference_attempt(&upstream, attempts);
    let captured = upstream.requests();
    assert_eq!(
        captured[seen..]
            .iter()
            .map(|request| (request.method.as_str(), request.path.as_str()))
            .collect::<Vec<_>>(),
        [("GET", "/v1/models"), ("POST", "/v1/chat/completions")]
    );
    backend.stop().await;
    upstream.stop().await;
}

/// Two sites share a model for real: the sharing site serves it on simulated inference and its
/// tunnel server, the receiving site reaches it through its own tunnel, and both meet only at a
/// relay on the test host.
#[tokio::test]
async fn a_model_shared_between_two_sites_serves_through_a_local_relay_until_revoked() {
    install_credential_guard();
    let relay = LocalRelay::start().await;
    let owner = RelaySite::start_sharing(&relay, true).await;
    let receiving = RelaySite::start_receiving(&relay).await;
    let next_health_check = Timing::test().model.upstream_healthy_interval * 2;

    // The sharing site runs two models and shares one under a name of its own.
    let mut owner_models = owner.backend.model_client();
    let local = create_ready_local_model(
        &mut owner_models,
        local_creation_request("fixture-model".to_owned()),
    )
    .await;
    create_ready_local_model(
        &mut owner_models,
        CreateModelDeploymentRequest {
            exposure: Some(direct_exposure("unshared-model")),
            ..local_creation_request("fixture-model".to_owned())
        },
    )
    .await;
    let created = share_route(&owner, "fixture-model", SHARED_LOCAL_MODEL, "friend").await;
    let share = &created.share;
    let model_share_id = created.model_share_id.clone();
    let mut shares = owner.backend.share_client();

    // Publishing the share starts the server asynchronously. Probe it through a separate
    // client so the receiving site's first check still has to establish its own tunnel.
    let address = share.address.expose();
    let token = share.token.expose();
    wait_for_shared_state(&relay, address, token, "ready").await;
    let relay_connections_before_check = relay.connections();
    assert!(
        relay_connections_before_check >= 2,
        "the sharing site and readiness probe met at the local relay"
    );

    // Checking the share string shows what it offers and stores nothing: the receiving site
    // keeps no deployment and the share keeps waiting for the friend.
    let mut receiving_models = receiving.backend.model_client();
    let checked = check_shared_model(&mut receiving_models, &created.share_string).await;
    let relay_connections_after_check = relay.connections();
    assert!(
        relay_connections_after_check > relay_connections_before_check,
        "the receiving site opens its own connection to the local relay"
    );
    let waiting = owner_share(&mut shares, &model_share_id).await;
    assert_eq!(
        checked,
        CheckSharedModelResponse {
            shared_name: SHARED_LOCAL_MODEL.to_owned(),
            shared_by: created.share.shared_by.clone(),
            proposed_route_name: Some(SHARED_LOCAL_MODEL.to_owned()),
            already_added: None,
        }
    );
    assert_eq!(
        receiving_models
            .list_model_deployments(
                dotcore_proto::dotcore::model::v1::ListModelDeploymentsRequest {}
            )
            .await
            .expect("receiving deployments")
            .into_inner()
            .deployments,
        []
    );
    assert_eq!(
        (waiting.accepted_at, waiting.first_used_at),
        (None, None),
        "checking a share string leaves the share waiting"
    );

    // The receiving site adds the friend's model from the share string alone.
    let (added, ready) =
        add_friends_model_when_ready(&mut receiving_models, &created.share_string, TUNNEL_TIMEOUT)
            .await;
    assert_eq!(
        ready.state.and_then(|state| state.sharing_site),
        Some(friends_model_observation(SharedModelState::Ready))
    );

    // The add marks the share as added, before any chat request; a new check finds the share
    // already added under the shared name.
    let added_share = owner_share(&mut shares, &model_share_id).await;
    assert_eq!(
        (
            added_share.accepted_at.is_some(),
            added_share.first_used_at.is_some()
        ),
        (true, false)
    );
    assert_eq!(
        check_shared_model(&mut receiving_models, &created.share_string)
            .await
            .already_added,
        Some(already_added(&added, Some(SHARED_LOCAL_MODEL)))
    );
    assert_eq!(
        owner_share(&mut shares, &model_share_id).await.accepted_at,
        added_share.accepted_at,
        "a later check leaves the added time as it was"
    );

    // A streamed answer comes back whole, under the shared name.
    let streamed = request_at_with_timeout(
        receiving.backend.inference_address(),
        "POST",
        "/v1/chat/completions",
        format!(
            r#"{{"model":"{SHARED_LOCAL_MODEL}","messages":[{{"role":"user","content":"hello"}}],"stream":true}}"#
        )
        .as_bytes(),
        TUNNEL_TIMEOUT,
    )
    .await;
    assert_eq!(streamed.status, 200);
    assert_eq!(
        relay.connections(),
        relay_connections_after_check,
        "checking, adding, probing, and dispatching reuse the receiving site's tunnel"
    );
    assert_eq!(
        streamed_answer(&streamed.body),
        (
            vec![SHARED_LOCAL_MODEL.to_owned()],
            "Simulated response.".to_owned()
        )
    );
    let listed = shares
        .list_model_shares(ListModelSharesRequest {})
        .await
        .expect("share list")
        .into_inner()
        .shares;
    assert_eq!(
        listed
            .iter()
            .map(|view| {
                let share = view.share.as_ref().expect("listed share");
                (
                    share.model_share_id.clone(),
                    share.inference_route_id.clone(),
                    share.shared_name.clone(),
                    share.shared_with.clone(),
                    share.first_used_at.is_some(),
                    share.revoked_at.is_some(),
                    view.usage.as_ref().map(|usage| usage.request_count),
                )
            })
            .collect::<Vec<_>>(),
        [(
            model_share_id.clone(),
            created.route.inference_route_id.clone(),
            SHARED_LOCAL_MODEL.to_owned(),
            "friend".to_owned(),
            true,
            false,
            Some(1),
        )]
    );

    let used_share = owner_share(&mut shares, &model_share_id).await;
    assert_eq!(
        (used_share.accepted_at, used_share.first_used_at.is_some()),
        (added_share.accepted_at, true),
        "a chat request sets the first use and leaves the added time"
    );

    // The receiving site sees the sharing site's model state at its next health check.
    owner_models
        .pause_model(PauseModelRequest {
            model_deployment_id: local.model_deployment_id.clone(),
        })
        .await
        .expect("shared model paused");
    wait_for_lifecycle(&mut owner_models, &local, ModelDeploymentStatus::Paused).await;
    wait_for_shared_state(&relay, address, token, "unavailable").await;
    receiving.clock.advance(next_health_check);
    let paused = wait_for_sharing_site(
        &mut receiving_models,
        &added,
        friends_model_observation(SharedModelState::Unavailable),
    )
    .await;
    owner_models
        .resume_model(ResumeModelRequest {
            model_deployment_id: local.model_deployment_id.clone(),
        })
        .await
        .expect("shared model resumed");
    wait_for_lifecycle(&mut owner_models, &local, ModelDeploymentStatus::Ready).await;
    wait_for_shared_state(&relay, address, token, "ready").await;
    receiving.clock.advance(next_health_check);
    let resumed = wait_for_sharing_site(
        &mut receiving_models,
        &added,
        friends_model_observation(SharedModelState::Ready),
    )
    .await;
    assert_eq!(
        (
            paused
                .state
                .map(|state| (state.status, state.status_message)),
            resumed.state.map(|state| state.status)
        ),
        (
            Some((
                ModelDeploymentStatus::Unavailable as i32,
                "The model is unavailable on the sharing site".to_owned()
            )),
            Some(ModelDeploymentStatus::Ready as i32)
        ),
        "a model the sharing site can't serve is unavailable until it can again"
    );

    // The share reaches only its model: not the sharing site's other models, its route under
    // its own name, its management API, or any other port.
    let unshared_chat = share_request(
        &relay,
        address,
        token,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"unshared-model","messages":[{"role":"user","content":"hello"}]}"#,
    )
    .await;
    let own_name_chat = share_request(
        &relay,
        address,
        token,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"fixture-model","messages":[{"role":"user","content":"hello"}]}"#,
    )
    .await;
    let management = share_request(
        &relay,
        address,
        token,
        "POST",
        "/dotcore.model.v1.ModelDeploymentService/ListModelDeployments",
        b"",
    )
    .await;
    let answer = |response: &HttpResponse| {
        (
            response.status,
            String::from_utf8_lossy(&response.body).into_owned(),
        )
    };
    let not_found = (404, answer(&unshared_chat).1);
    assert_eq!(
        [&unshared_chat, &own_name_chat, &management].map(answer),
        [not_found.clone(), not_found.clone(), not_found],
        "every other request gets the same not-found answer"
    );
    for port in [
        owner.backend.management_address().port(),
        owner.backend.inference_address().port(),
    ] {
        assert_eq!(
            relay
                .request(address, port, b"GET / HTTP/1.1\r\n\r\n")
                .await,
            None,
            "the tunnel takes no connection on another port"
        );
    }
    let listing = share_request(&relay, address, token, "GET", "/v1/models", b"").await;
    assert_eq!(
        json(&listing)["data"]
            .as_array()
            .expect("shared model list")
            .iter()
            .map(|model| model["id"].clone())
            .collect::<Vec<_>>(),
        [serde_json::json!(SHARED_LOCAL_MODEL)]
    );

    // Revoking the only share ends the friend's model at its next health check: the sharing
    // site keeps serving through the revocation grace, so the refusal reaches the friend's site.
    shares
        .revoke_model_share(RevokeModelShareRequest {
            model_share_id: model_share_id.clone(),
        })
        .await
        .expect("share revoked");
    let refused = share_request(&relay, address, token, "GET", "/v1/models", b"").await;
    receiving.clock.advance(next_health_check);
    let revoked = wait_for_lifecycle(
        &mut receiving_models,
        &added,
        ModelDeploymentStatus::Unavailable,
    )
    .await
    .state
    .expect("revoked state");
    assert_eq!(refused.status, 401);
    let revoked_share = owner_share(&mut shares, &model_share_id).await;
    assert_eq!(
        (
            revoked_share.accepted_at,
            revoked_share.revoked_at.is_some()
        ),
        (added_share.accepted_at, true),
        "revoking keeps the added time"
    );
    assert_eq!(
        (revoked.status_message.as_str(), revoked.sharing_site),
        (
            "The share was revoked",
            Some(SharingSiteObservation {
                connection: SharingSiteConnection::Revoked as i32,
                ..Default::default()
            })
        )
    );

    // A revoked share the site already added is answered as added, by the check and by the add,
    // without asking the sharing site; the add's own route name is neither applied nor checked.
    let checked_again = check_shared_model(&mut receiving_models, &created.share_string).await;
    let added_again = create_friends_model(
        &mut receiving_models,
        &created.share_string,
        Some(direct_exposure("another-name")),
    )
    .await
    .expect("revoked share added again")
    .into_inner();
    assert_eq!(
        (
            checked_again.already_added,
            added_again.already_added,
            added_again
                .deployment
                .map(|deployment| deployment.model_deployment_id),
        ),
        (
            Some(already_added(&added, Some(SHARED_LOCAL_MODEL))),
            Some(already_added(&added, Some(SHARED_LOCAL_MODEL))),
            Some(added.model_deployment_id.clone()),
        )
    );

    // A revoked share this site never added is refused by the check and by the add as before,
    // and the refused add saves nothing.
    let never_added = share_route(&owner, "fixture-model", SHARED_LOCAL_MODEL, "late-friend").await;
    shares
        .revoke_model_share(RevokeModelShareRequest {
            model_share_id: never_added.model_share_id.clone(),
        })
        .await
        .expect("second share revoked");
    let deployments_before = deployment_ids(&mut receiving_models).await;
    let refused_check = receiving_models
        .check_shared_model(CheckSharedModelRequest {
            share_string: never_added.share_string.clone(),
        })
        .await
        .expect_err("revoked share checked");
    let refused_add = create_friends_model(&mut receiving_models, &never_added.share_string, None)
        .await
        .expect_err("revoked share added");
    assert_eq!(
        (refused_check.code(), refused_check.message()),
        (refused_add.code(), refused_add.message())
    );
    assert_eq!(refused_add.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        deployment_ids(&mut receiving_models).await,
        deployments_before,
        "the refused add saved nothing"
    );

    // Once the grace ends the sharing site stops answering, yet the friend's model stays revoked:
    // a revocation is final, so the receiving site never asks again. A plain upstream model
    // shows each health check pass running.
    let upstream = ScriptedUpstream::start().await;
    let plain = receiving_models
        .create_model_deployment(upstream_creation_request(
            "plain-model",
            endpoint_configuration(&upstream),
        ))
        .await
        .expect("plain upstream model")
        .into_inner()
        .deployment
        .expect("plain upstream deployment");
    wait_for_lifecycle(&mut receiving_models, &plain, ModelDeploymentStatus::Ready).await;
    owner
        .clock
        .advance(Timing::test().sharing.revoked_share_grace);
    owner.backend.stop().await;
    for _ in 0..2 {
        let probes = upstream.probe_count();
        let mut healthy = HEALTHY_PROBES.subscribe();
        receiving.clock.advance(next_health_check);
        tokio::time::timeout(READY_TIMEOUT, async {
            while healthy.recv().await.expect("health probe event") != plain.model_deployment_id {}
        })
        .await
        .expect("plain model health check completed");
        assert_eq!(upstream.probe_count(), probes + 1);
    }
    let after_grace = wait_for_lifecycle(
        &mut receiving_models,
        &added,
        ModelDeploymentStatus::Unavailable,
    )
    .await
    .state
    .expect("state after the grace");
    assert_eq!(
        (after_grace.status_message, after_grace.sharing_site),
        (
            "The share was revoked".to_owned(),
            Some(SharingSiteObservation {
                connection: SharingSiteConnection::Revoked as i32,
                ..Default::default()
            })
        )
    );

    receiving.backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn a_friend_request_wakes_the_owners_model_and_a_dropped_request_releases_its_hold() {
    install_credential_guard();
    let relay = LocalRelay::start().await;
    let runtime = SimulatedRuntimeTestSupport::with_stop_failures(0).with_model_transition_gates();
    runtime.release_preparation_gate();
    runtime.release_readiness_gate();
    let owner = RelaySite::start_sharing_with(&relay, false, |overrides| {
        overrides.simulated_runtime = Some(runtime.clone());
    })
    .await;
    let receiving = RelaySite::start_receiving(&relay).await;
    let mut owner_models = owner.backend.model_client();
    let local = create_ready_local_model(
        &mut owner_models,
        local_creation_request("fixture-model".to_owned()),
    )
    .await;
    let created = share_route(&owner, "fixture-model", SHARED_LOCAL_MODEL, "friend").await;
    let mut receiving_models = receiving.backend.model_client();
    let (added, _) =
        add_friends_model_when_ready(&mut receiving_models, &created.share_string, TUNNEL_TIMEOUT)
            .await;
    owner
        .backend
        .scheduling_rule_client()
        .create_scheduling_rule(CreateSchedulingRuleRequest {
            display_name: "Wake on request".to_owned(),
            model_deployment_ids: vec![local.model_deployment_id.clone()],
            kind: Some(create_scheduling_rule_request::Kind::Idle(IdleRule {
                wake_on_request: true,
                ..Default::default()
            })),
        })
        .await
        .expect("create owner wake rule");
    sleep_shared_model(
        &owner,
        &relay,
        &created.share,
        &receiving,
        &added,
        &local,
        &runtime,
    )
    .await;

    let address = receiving.backend.inference_address();
    let request = streamed_friend_request("wake the owner");
    let held = send_request_at(address, "POST", "/v1/chat/completions", &request).await;
    wait_for_owner_waiters(&owner, &local, 1).await;
    tokio::time::timeout(READY_TIMEOUT, runtime.wait_for_readiness_gate())
        .await
        .expect("the owner starts waking its model");
    support::sleeping_route::SleepingRoute::assert_unanswered(&held);

    let cancelled = send_request_at(address, "POST", "/v1/chat/completions", &request).await;
    wait_for_owner_waiters(&owner, &local, 2).await;
    let cancelled_at = std::time::Instant::now();
    drop(cancelled);
    wait_for_owner_waiters(&owner, &local, 1).await;
    eprintln!(
        "owner released cancelled hold in {:?}",
        cancelled_at.elapsed()
    );

    runtime.release_readiness_gate();
    let answer = read_response(held, TUNNEL_TIMEOUT).await;
    assert_eq!(answer.status, 200);
    assert_simulated_friend_stream(&answer.body);
    wait_for_owner_waiters(&owner, &local, 0).await;

    sleep_shared_model(
        &owner,
        &relay,
        &created.share,
        &receiving,
        &added,
        &local,
        &runtime,
    )
    .await;
    let abandoned = send_request_at(address, "POST", "/v1/chat/completions", &request).await;
    wait_for_owner_waiters(&owner, &local, 1).await;
    support::sleeping_route::SleepingRoute::assert_unanswered(&abandoned);
    let stopped_at = std::time::Instant::now();
    tokio::join!(
        receiving.backend.stop(),
        wait_for_owner_waiters(&owner, &local, 0)
    );
    eprintln!(
        "recipient shutdown released its hold in {:?}",
        stopped_at.elapsed()
    );
    runtime.release_readiness_gate();
    wait_for_lifecycle(&mut owner_models, &local, ModelDeploymentStatus::Ready).await;
    owner.backend.stop().await;
}

/// A separate test from scheduler wake: the same admitted stream must survive five real minutes
/// without response bytes, then deliver all its remaining events and the end marker.
#[tokio::test]
#[ignore = "five-minute tunnel qualification; select net_friend_stream_survives_five_minutes with just backend::test --run-ignored only"]
async fn net_friend_stream_survives_five_minutes() {
    install_credential_guard();
    let relay = LocalRelay::start().await;
    let simulation = SimulatedInferenceTestSupport::blocked_after_stream_events(2);
    let owner = RelaySite::start_sharing_with(&relay, false, |overrides| {
        overrides.simulated_inference = Some(simulation.clone());
    })
    .await;
    let receiving = RelaySite::start_receiving(&relay).await;
    create_ready_local_model(
        &mut owner.backend.model_client(),
        local_creation_request("fixture-model".to_owned()),
    )
    .await;
    let created = share_route(&owner, "fixture-model", SHARED_LOCAL_MODEL, "friend").await;
    let connect_started = std::time::Instant::now();
    tokio::time::timeout(
        Duration::from_secs(10),
        add_friends_model_when_ready(
            &mut receiving.backend.model_client(),
            &created.share_string,
            TUNNEL_TIMEOUT,
        ),
    )
    .await
    .expect("both sites meet via the test relay in under ten seconds");
    let connections = relay.connections();
    assert!(connections >= 2, "both sites connected to the test relay");
    eprintln!(
        "site connect and preflight completed in {:?}",
        connect_started.elapsed()
    );

    let content: String = ('a'..='z').cycle().take(8 * 1024 * 1024).collect();
    let request = streamed_friend_request(&content);
    let mut stream = tokio::time::timeout(
        TUNNEL_TIMEOUT,
        send_request_at(
            receiving.backend.inference_address(),
            "POST",
            "/v1/chat/completions",
            &request,
        ),
    )
    .await
    .expect("eight MiB request written in time");
    let mut bytes = read_stream_prefix(&mut stream).await;
    let silent_since = std::time::Instant::now();
    assert!(
        tokio::time::timeout(Duration::from_secs(300), stream.read_u8())
            .await
            .is_err(),
        "stream produced an early byte or closed before five minutes ({:?})",
        silent_since.elapsed()
    );
    let quiet = silent_since.elapsed();
    assert!(quiet >= Duration::from_secs(300));
    simulation.release_blocked_inference();
    tokio::time::timeout(TUNNEL_TIMEOUT, stream.read_to_end(&mut bytes))
        .await
        .expect("stream completes after the silence")
        .expect("rest of the streamed answer");
    let answer = parse_response(&bytes);
    assert_eq!(answer.status, 200);
    assert_simulated_friend_stream(&answer.body);
    let requests = simulation.received_chat_requests();
    let [request] = requests.as_slice() else {
        panic!("owner received {} requests, expected one", requests.len());
    };
    let Some(chat_message::Content::TextContent(received)) = &request.messages[0].content else {
        panic!("missing text at the owner");
    };
    assert!(
        received == &content,
        "eight MiB request payload changed in transit"
    );
    eprintln!(
        "owner received {} identical payload bytes once; complete stream after {quiet:?}",
        received.len()
    );
    receiving.backend.stop().await;
    owner.backend.stop().await;
}

#[tokio::test]
async fn disconnecting_a_friends_stream_cancels_the_owners_inference() {
    install_credential_guard();
    let relay = LocalRelay::start().await;
    let simulation = SimulatedInferenceTestSupport::blocked_after_stream_events(2);
    let owner = RelaySite::start_sharing_with(&relay, false, |overrides| {
        overrides.simulated_inference = Some(simulation.clone());
    })
    .await;
    let receiving = RelaySite::start_receiving(&relay).await;
    create_ready_local_model(
        &mut owner.backend.model_client(),
        local_creation_request("fixture-model".to_owned()),
    )
    .await;
    let created = share_route(&owner, "fixture-model", SHARED_LOCAL_MODEL, "friend").await;
    add_friends_model_when_ready(
        &mut receiving.backend.model_client(),
        &created.share_string,
        TUNNEL_TIMEOUT,
    )
    .await;
    let request = streamed_friend_request("cancel after the first token");
    let mut stream = send_request_at(
        receiving.backend.inference_address(),
        "POST",
        "/v1/chat/completions",
        &request,
    )
    .await;
    read_stream_prefix(&mut stream).await;
    let cancelled_at = std::time::Instant::now();
    drop(stream);
    tokio::time::timeout(READY_TIMEOUT, simulation.wait_for_stream_disconnect())
        .await
        .expect("the owner sees the disconnect in under five seconds");
    eprintln!(
        "owner cancelled committed stream in {:?}",
        cancelled_at.elapsed()
    );
    assert_eq!(simulation.received_chat_requests().len(), 1);

    let mut abandoned = send_request_at(
        receiving.backend.inference_address(),
        "POST",
        "/v1/chat/completions",
        &request,
    )
    .await;
    read_stream_prefix(&mut abandoned).await;
    let stopped_at = std::time::Instant::now();
    let ((), disconnect) = tokio::join!(
        receiving.backend.stop(),
        tokio::time::timeout(READY_TIMEOUT, simulation.wait_for_stream_disconnect()),
    );
    disconnect.expect("the owner sees the receiving site stop in under five seconds");
    eprintln!(
        "recipient shutdown cancelled its committed stream in {:?}",
        stopped_at.elapsed()
    );
    assert_eq!(simulation.received_chat_requests().len(), 2);
    owner.backend.stop().await;
}

/// A friend's model is added once per share: the same share string again saves nothing and names
/// the route it already has, a different share under a taken shared name gets a suffixed route, and
/// an explicit route name that is taken is refused.
#[tokio::test]
async fn an_open_site_requires_consent_only_for_the_first_add_of_a_friends_model() {
    install_credential_guard();
    let relay = LocalRelay::start().await;
    let owner = RelaySite::start_sharing(&relay, false).await;
    let fixture = upstream_fixture();
    support::management::opt_out_site(&fixture);
    let receiving = RelaySite::start(&relay, fixture, ManualClock::new(), false, |_| {}).await;
    let mut local = owner.backend.model_client();
    create_ready_local_model(
        &mut local,
        local_creation_request("fixture-model".to_owned()),
    )
    .await;
    let share = share_route(&owner, "fixture-model", SHARED_LOCAL_MODEL, "friend").await;
    let mut models = receiving.backend.model_client();
    let refusal = create_friends_model(&mut models, &share.share_string, None)
        .await
        .unwrap_err();
    assert_eq!(refusal.code(), tonic::Code::FailedPrecondition);
    assert!(refusal.message().contains("Confirm anonymous"));
    assert!(deployment_ids(&mut models).await.is_empty());
    assert!(route_names(&receiving).await.is_empty());

    let mut exposure = direct_exposure("shared");
    let Some(model_deployment_exposure::Kind::Direct(direct)) = &mut exposure.kind else {
        unreachable!()
    };
    direct.confirm_anonymous_upstream = true;
    let added = create_friends_model(&mut models, &share.share_string, Some(exposure))
        .await
        .unwrap()
        .into_inner()
        .deployment
        .unwrap();
    let repeated = create_friends_model(&mut models, &share.share_string, None)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        repeated.already_added,
        Some(already_added(&added, Some("shared")))
    );
    assert_eq!(
        deployment_ids(&mut models).await,
        [added.model_deployment_id]
    );
    receiving.backend.stop().await;
    owner.backend.stop().await;
}

#[tokio::test]
async fn a_share_added_twice_is_one_model_and_a_taken_shared_name_gets_a_free_route() {
    install_credential_guard();
    let relay = LocalRelay::start().await;
    let owner = RelaySite::start_sharing(&relay, false).await;
    let receiving = RelaySite::start_receiving(&relay).await;
    let mut owner_models = owner.backend.model_client();
    create_ready_local_model(
        &mut owner_models,
        local_creation_request("fixture-model".to_owned()),
    )
    .await;
    let first = share_route(&owner, "fixture-model", SHARED_LOCAL_MODEL, "friend").await;
    let second = share_route(&owner, "fixture-model", SHARED_LOCAL_MODEL, "other-friend").await;
    let third = share_route(&owner, "fixture-model", SHARED_LOCAL_MODEL, "third-friend").await;
    let mut receiving_models = receiving.backend.model_client();
    let mut shares = owner.backend.share_client();

    // The first add is routed under the shared name.
    let (first_added, _) =
        add_friends_model_when_ready(&mut receiving_models, &first.share_string, TUNNEL_TIMEOUT)
            .await;
    assert_eq!(route_names(&receiving).await, [SHARED_LOCAL_MODEL]);

    // Adding the same share again answers with the first route and saves nothing; the check says
    // the same, and neither asks the sharing site, which stays as the first add left it.
    let accepted_at = owner_share(&mut shares, &first.model_share_id)
        .await
        .accepted_at;
    let again = create_friends_model(&mut receiving_models, &first.share_string, None)
        .await
        .expect("same share added again")
        .into_inner();
    assert_eq!(
        (
            again.already_added,
            again
                .deployment
                .map(|deployment| deployment.model_deployment_id)
        ),
        (
            Some(already_added(&first_added, Some(SHARED_LOCAL_MODEL))),
            Some(first_added.model_deployment_id.clone())
        )
    );
    assert_eq!(
        check_shared_model(&mut receiving_models, &first.share_string)
            .await
            .already_added,
        Some(already_added(&first_added, Some(SHARED_LOCAL_MODEL)))
    );
    assert_eq!(
        (
            deployment_ids(&mut receiving_models).await,
            route_names(&receiving).await,
            owner_share(&mut shares, &first.model_share_id)
                .await
                .accepted_at
        ),
        (
            vec![first_added.model_deployment_id.clone()],
            vec![SHARED_LOCAL_MODEL.to_owned()],
            accepted_at
        )
    );

    // A different share under the taken shared name is proposed and lands under the free name.
    let checked = check_shared_model(&mut receiving_models, &second.share_string).await;
    assert_eq!(
        (checked.proposed_route_name, checked.already_added),
        (Some(format!("{SHARED_LOCAL_MODEL}-2")), None)
    );
    let (second_added, _) =
        add_friends_model_when_ready(&mut receiving_models, &second.share_string, TUNNEL_TIMEOUT)
            .await;
    assert_ne!(
        second_added.model_deployment_id,
        first_added.model_deployment_id
    );
    assert_eq!(
        route_names(&receiving).await,
        [
            SHARED_LOCAL_MODEL.to_owned(),
            format!("{SHARED_LOCAL_MODEL}-2")
        ]
    );

    // A route name the caller picked that is taken still fails, and saves nothing.
    let refused = create_friends_model(
        &mut receiving_models,
        &third.share_string,
        Some(direct_exposure(SHARED_LOCAL_MODEL)),
    )
    .await
    .expect_err("taken explicit route name");
    assert_eq!(refused.code(), tonic::Code::AlreadyExists);
    let mut added_ids = vec![
        first_added.model_deployment_id.clone(),
        second_added.model_deployment_id.clone(),
    ];
    added_ids.sort();
    assert_eq!(
        deployment_ids(&mut receiving_models).await,
        added_ids,
        "the refused add saved nothing"
    );

    receiving.backend.stop().await;
    owner.backend.stop().await;
}

/// Sites that restart while the network is down start at once, keep serving their own models, and
/// reconnect to each other when the network returns.
#[tokio::test]
async fn sites_restarted_with_no_network_serve_locally_and_reconnect_when_it_returns() {
    install_credential_guard();
    let relay = LocalRelay::start().await;
    let owner = RelaySite::start_sharing(&relay, false).await;
    let receiving = RelaySite::start_receiving(&relay).await;
    let upstream = ScriptedUpstream::start().await;
    let mut owner_models = owner.backend.model_client();
    create_ready_local_model(
        &mut owner_models,
        local_creation_request("fixture-model".to_owned()),
    )
    .await;
    let created = share_route(&owner, "fixture-model", SHARED_LOCAL_MODEL, "friend").await;
    let mut receiving_models = receiving.backend.model_client();
    let plain = receiving_models
        .create_model_deployment(upstream_creation_request(
            PUBLIC_MODEL,
            endpoint_configuration_for_model(&upstream, PUBLIC_MODEL),
        ))
        .await
        .expect("plain upstream model")
        .into_inner()
        .deployment
        .expect("plain upstream deployment");
    wait_for_lifecycle(&mut receiving_models, &plain, ModelDeploymentStatus::Ready).await;
    let (added, _) =
        add_friends_model_when_ready(&mut receiving_models, &created.share_string, TUNNEL_TIMEOUT)
            .await;

    relay.set_online(false);
    let owner = tokio::time::timeout(READY_TIMEOUT, owner.restart(&relay))
        .await
        .expect("the sharing site starts without waiting for the network");
    let RelaySite {
        backend, fixture, ..
    } = receiving;
    backend.stop().await;
    wait_for_state_release(&fixture).await;
    let clock = Arc::new(VirtualClock::starting_at(
        dotcore_domain::real_time::wall_now(),
    ));
    let receiving = tokio::time::timeout(
        READY_TIMEOUT,
        support::RunningBackend::start_with_overrides(
            support::configuration(&fixture),
            BackendOptions::test(),
            BackendTestOverrides {
                relays: Some(relay.relays()),
                clock: Some(clock.clone()),
                ..BackendTestOverrides::test()
            },
        ),
    )
    .await
    .expect("the receiving site starts without waiting for the network");
    let own_chat = |model: &'static str| {
        format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"local"}}]}}"#)
    };
    let owner_answer = request(
        &owner.backend,
        "POST",
        "/v1/chat/completions",
        own_chat("fixture-model").as_bytes(),
    )
    .await;
    let receiving_answer = request(
        &receiving,
        "POST",
        "/v1/chat/completions",
        own_chat(PUBLIC_MODEL).as_bytes(),
    )
    .await;
    assert_eq!(
        (
            owner_answer.status,
            json(&owner_answer)["choices"][0]["message"]["content"].clone(),
            receiving_answer.status,
            json(&receiving_answer)["model"].clone(),
        ),
        (
            200,
            serde_json::json!("Simulated response."),
            200,
            serde_json::json!(PUBLIC_MODEL),
        ),
        "each site serves its own models with no network"
    );

    let timing = Timing::test();
    let mut receiving_models = receiving.model_client();
    wait_for_sharing_site_while(&mut receiving_models, &added, offline_friend(), || {
        clock.advance(timing.model.friend_retry_max);
    })
    .await;
    let shared_chat = own_chat(SHARED_LOCAL_MODEL);
    let still_offline = request(
        &receiving,
        "POST",
        "/v1/chat/completions",
        shared_chat.as_bytes(),
    )
    .await;
    assert_eq!(
        still_offline.status, 503,
        "an offline request gets the unavailable answer"
    );

    // Let another request ask for a check, without reaching the next periodic probe.
    clock.advance(timing.model.friend_refresh_cooldown);
    let before_periodic_retry = clock.now();
    relay.set_online(true);
    let address = created.share.address.expose();
    let token = created.share.token.expose();
    wait_for_shared_state(&relay, address, token, "ready").await;
    let shared_answer = request_at_with_timeout(
        receiving.inference_address(),
        "POST",
        "/v1/chat/completions",
        shared_chat.as_bytes(),
        TUNNEL_TIMEOUT,
    )
    .await;
    assert_eq!(
        clock.now(),
        before_periodic_retry,
        "no periodic retry became due"
    );
    assert_eq!(
        (
            shared_answer.status,
            json(&shared_answer)["choices"][0]["message"]["content"].clone()
        ),
        (200, serde_json::json!("Simulated response.")),
        "the friend's model serves once the network returns"
    );

    owner.backend.stop().await;
    receiving.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn direct_yaml_upstream_starts_without_site_init_or_runtime_discovery() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = upstream_fixture();
    let site_path = fixture.join("site.yaml");
    let mut site: dotcore_proto::dotcore::site::v1::Site =
        dotcore_site::validation::decode_site(&site_path).expect("Site");
    let (declaration, private) = direct_deployment(&upstream);
    site.model_deployments.push(declaration);
    site.inference_routes
        .push(direct_route("yaml-model", "deployment-1"));
    dotcore::testing::write_site_pair(
        &site_path,
        &site,
        Some(dotcore_proto::dotcore::site::manager::v1::SiteSecrets {
            models: vec![private],
            ..Default::default()
        }),
    );
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut model = backend.model_client();
    let deployment = wait_for_lifecycle(
        &mut model,
        &ModelDeployment {
            model_deployment_id: "deployment-1".to_owned(),
            ..Default::default()
        },
        ModelDeploymentStatus::Ready,
    )
    .await;
    assert_eq!(deployment.model_deployment_id, "deployment-1");
    assert_eq!(
        request(&backend, "GET", "/v1/models", b"").await.status,
        200
    );
    model
        .remove_model_deployment(RemoveModelDeploymentRequest {
            model_deployment_id: deployment.model_deployment_id,
        })
        .await
        .expect("unload YAML model");
    wait_for_removed(&mut model).await;
    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn direct_yaml_rejects_a_simulated_and_upstream_duplicate_route() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = support::temporary_fast_fixture();
    let configuration = support::configuration(&fixture);
    let backend = support::RunningBackend::start(configuration.clone()).await;
    let mut model = backend.model_client();
    let simulated = model
        .create_model_deployment(local_creation_request("fixture-model".to_owned()))
        .await
        .expect("load simulated model")
        .into_inner()
        .deployment
        .expect("simulated deployment");
    wait_for_lifecycle(&mut model, &simulated, ModelDeploymentStatus::Ready).await;
    backend.stop().await;
    wait_for_state_release(&fixture).await;

    let site_path = fixture.join("site.yaml");
    let mut site: dotcore_proto::dotcore::site::v1::Site =
        dotcore_site::validation::decode_site(&site_path).expect("Site");
    let (declaration, private) = direct_deployment(&upstream);
    site.model_deployments.push(declaration);
    site.inference_routes
        .push(direct_route("fixture-model", "deployment-1"));
    dotcore::testing::write_site_pair(
        &site_path,
        &site,
        Some(dotcore_proto::dotcore::site::manager::v1::SiteSecrets {
            models: vec![private],
            ..Default::default()
        }),
    );

    let result = support::prepare_backend(configuration, std::future::pending()).await;
    let error = match result {
        Ok(_) => panic!("duplicate direct YAML site must not compose"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("desired site failure"),
        "unexpected duplicate direct-YAML error: {error:#}"
    );
    assert!(
        upstream.requests().is_empty(),
        "invalid YAML must not probe upstream"
    );

    upstream.stop().await;
}

#[tokio::test]
async fn startup_rejects_over_permissive_private_configuration() {
    install_credential_guard();
    use std::os::unix::fs::PermissionsExt;
    let upstream = ScriptedUpstream::start().await;
    let fixture = upstream_fixture();
    let site_path = fixture.join("site.yaml");
    let mut site: dotcore_proto::dotcore::site::v1::Site =
        dotcore_site::validation::decode_site(&site_path).expect("Site");
    let (declaration, private) = direct_deployment(&upstream);
    site.model_deployments.push(declaration);
    site.inference_routes
        .push(direct_route("unsafe-model", "deployment-1"));
    dotcore::testing::write_site_pair(
        &site_path,
        &site,
        Some(dotcore_proto::dotcore::site::manager::v1::SiteSecrets {
            models: vec![private],
            ..Default::default()
        }),
    );
    fs::set_permissions(
        fixture.join("secrets.yaml"),
        fs::Permissions::from_mode(0o644),
    )
    .expect("permissive mode");
    let error = match dotcore::composition::Backend::prepare(
        dotcore::composition::BackendConfiguration {
            site_paths: support::configuration(&fixture),
            telemetry_directory: None,
            dotcore_sources: Default::default(),
            role: dotcore::composition::BackendRole::Manager(
                dotcore::composition::ServerConfiguration {
                    management_bind_address: "127.0.0.1:0".parse().expect("management"),
                    inference_bind_address: "127.0.0.1:0".parse().expect("inference"),
                    private_listener: dotcore::composition::ManagerPrivateListener::SiteDefault {
                        port: 0,
                    },
                    allowed_origins: vec!["http://127.0.0.1:5173".parse().expect("origin")],
                },
            ),
        },
        async {},
    )
    .await
    {
        Ok(_) => panic!("permissive credential file must be rejected"),
        Err(error) => error,
    };
    assert!(format!("{:#}", anyhow::Error::from(error)).contains("chmod 600 on secrets.yaml"));
    upstream.stop().await;
}

#[tokio::test]
async fn ready_upstream_metadata_update_preserves_dispatch_without_preflight_and_endpoint_edit_repreflights()
 {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = upstream_fixture();
    let backend = support::RunningBackend::start_with_overrides(
        support::configuration(&fixture),
        BackendOptions::test(),
        BackendTestOverrides {
            clock: Some(Arc::new(VirtualClock::starting_at(std::time::UNIX_EPOCH))),
            ..BackendTestOverrides::test()
        },
    )
    .await;
    let mut model = backend.model_client();
    let created = model
        .create_model_deployment(upstream_creation_request(
            "scripted-model",
            endpoint_configuration(&upstream),
        ))
        .await
        .expect("create upstream deployment")
        .into_inner()
        .deployment
        .expect("created upstream deployment");
    let ready = wait_for_lifecycle(&mut model, &created, ModelDeploymentStatus::Ready).await;
    wait_for_model_ids(&backend, &[PUBLIC_MODEL]).await;
    let requests_before_metadata_update = upstream.requests();

    let renamed = model
        .update_model_deployment_metadata(UpdateModelDeploymentMetadataRequest {
            model_deployment_id: created.model_deployment_id.clone(),
            metadata: Some(ModelDeploymentMetadata {
                display_name: Some("Ready upstream metadata update".to_owned()),
            }),
            update_mask: Some(FieldMask {
                paths: vec!["display_name".to_owned()],
            }),
        })
        .await
        .expect("update ready upstream deployment")
        .into_inner()
        .deployment
        .expect("renamed upstream deployment");
    assert_eq!(
        renamed.model_deployment_id, created.model_deployment_id,
        "rename preserves immutable target identity"
    );
    assert_eq!(
        renamed.model_deployment_name,
        "Ready upstream metadata update"
    );
    assert_eq!(renamed.state, ready.state);
    assert_eq!(
        renamed.upstream_desired_configuration,
        ready.upstream_desired_configuration
    );
    assert_eq!(
        upstream.requests(),
        requests_before_metadata_update,
        "metadata updates must not repeat endpoint preflight or alter upstream dispatch"
    );

    let dispatched = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"scripted-model","messages":[{"role":"user","content":"rename"}]}"#,
    )
    .await;
    assert_public_response(&dispatched, &upstream);
    assert_eq!(dispatched.status, 200);
    assert_eq!(json(&dispatched)["model"], "scripted-model");

    let requests_before_edit = upstream.requests();
    assert_eq!(
        requests_before_edit.len(),
        requests_before_metadata_update.len() + 1
    );
    // Only the preflight can succeed. The edit must be accepted before its first health
    // check fails, and frozen time keeps the retry outside the count.
    upstream.fail_after_the_next_get();
    let mut replacement = endpoint_configuration_for_model(&upstream, "upstream-private-model-v2");
    replacement
        .endpoint
        .as_mut()
        .expect("replacement endpoint")
        .base_url = format!("{}/alternate", upstream.base_url());
    let edited = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            model_deployment_id: created.model_deployment_id.clone(),
            upstream_desired_configuration: Some(replacement),
            remove_api_key: false,
            ..Default::default()
        })
        .await
        .expect("edit upstream endpoint configuration")
        .into_inner()
        .deployment
        .expect("edited upstream deployment");
    assert_ne!(
        edited.upstream_desired_configuration,
        renamed.upstream_desired_configuration
    );
    wait_for_lifecycle(&mut model, &edited, ModelDeploymentStatus::Unavailable).await;
    let requests_after_edit = upstream.requests();
    let edit_requests = &requests_after_edit[requests_before_edit.len()..];
    assert_eq!(edit_requests.len(), 2, "one preflight and one health check");
    for request in edit_requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/v1/alternate/models");
    }

    backend.stop().await;
    upstream.stop().await;
}

fn local_creation_request(model_id: String) -> CreateModelDeploymentRequest {
    CreateModelDeploymentRequest {
        source: Some(
            dotcore_proto::dotcore::model::v1::create_model_deployment_request::Source::Local(
                dotcore_proto::dotcore::model::v1::CreateLocalModelDeploymentRequest {
                    model_id: model_id.clone(),
                    profile_id: "fixture-profile".to_owned(),
                    placement: Some(support::exact_placement("fixture-node", "fixture-target")),
                    configuration: Some(support::local_model_configuration(
                        "fixture-artifact",
                        32_768,
                    )),
                },
            ),
        ),
        exposure: Some(direct_exposure(model_id)),
        model_deployment_name: None,
    }
}

fn hidden_local_creation_request(model_id: &str) -> CreateModelDeploymentRequest {
    CreateModelDeploymentRequest {
        source: Some(
            dotcore_proto::dotcore::model::v1::create_model_deployment_request::Source::Local(
                dotcore_proto::dotcore::model::v1::CreateLocalModelDeploymentRequest {
                    model_id: model_id.to_owned(),
                    profile_id: "fixture-profile".to_owned(),
                    placement: Some(support::exact_placement("fixture-node", "fixture-target")),
                    configuration: Some(support::local_model_configuration(
                        "fixture-artifact",
                        32_768,
                    )),
                },
            ),
        ),
        exposure: Some(hidden_exposure()),
        model_deployment_name: None,
    }
}

fn upstream_creation_request(
    route_name: impl Into<String>,
    desired_configuration: UpstreamModelDesiredConfiguration,
) -> CreateModelDeploymentRequest {
    CreateModelDeploymentRequest {
        source: Some(
            dotcore_proto::dotcore::model::v1::create_model_deployment_request::Source::Upstream(
                CreateUpstreamModelDeploymentRequest {
                    upstream_model_template_id: "openai-compatible".to_owned(),
                    desired_configuration: Some(desired_configuration),
                },
            ),
        ),
        exposure: Some(direct_exposure(route_name)),
        model_deployment_name: None,
    }
}

fn hidden_upstream_creation_request(
    _model_id: &str,
    desired_configuration: UpstreamModelDesiredConfiguration,
) -> CreateModelDeploymentRequest {
    CreateModelDeploymentRequest {
        source: Some(
            dotcore_proto::dotcore::model::v1::create_model_deployment_request::Source::Upstream(
                CreateUpstreamModelDeploymentRequest {
                    upstream_model_template_id: "openai-compatible".to_owned(),
                    desired_configuration: Some(desired_configuration),
                },
            ),
        ),
        exposure: Some(hidden_exposure()),
        model_deployment_name: None,
    }
}

fn mixed_custom_groups(
    simulated_deployment_id: &str,
    upstream_deployment_id: &str,
) -> Vec<FallbackGroup> {
    vec![
        FallbackGroup {
            selection: FallbackGroupSelection::Single as i32,
            model_deployment_ids: vec![simulated_deployment_id.to_owned()],
        },
        FallbackGroup {
            selection: FallbackGroupSelection::Single as i32,
            model_deployment_ids: vec![upstream_deployment_id.to_owned()],
        },
    ]
}

fn custom_groups(model_deployment_id: &str) -> Vec<FallbackGroup> {
    vec![FallbackGroup {
        selection: FallbackGroupSelection::Single as i32,
        model_deployment_ids: vec![model_deployment_id.to_owned()],
    }]
}

fn direct_exposure(route_name: impl Into<String>) -> ModelDeploymentExposure {
    ModelDeploymentExposure {
        kind: Some(model_deployment_exposure::Kind::Direct(
            DirectRouteExposure {
                route_name: route_name.into(),
                ..Default::default()
            },
        )),
    }
}

#[tokio::test]
async fn deployments_with_shared_provider_model_id_dispatch_to_their_own_endpoints() {
    install_credential_guard();
    let first_upstream = ScriptedUpstream::start().await;
    let second_upstream = ScriptedUpstream::start().await;
    let fixture = upstream_fixture();
    let tunnel = FakeTunnelReach::default();
    let backend = support::RunningBackend::start_with_overrides(
        support::configuration(&fixture),
        BackendOptions::test(),
        BackendTestOverrides {
            tunnel_reach: Some(tunnel.clone()),
            ..BackendTestOverrides::test()
        },
    )
    .await;
    let mut model = backend.model_client();

    let first = model
        .create_model_deployment(upstream_creation_request(
            "first-route",
            endpoint_configuration(&first_upstream),
        ))
        .await
        .expect("first deployment")
        .into_inner()
        .deployment
        .expect("first deployment record");
    let second = model
        .create_model_deployment(upstream_creation_request(
            "second-route",
            endpoint_configuration(&second_upstream),
        ))
        .await
        .expect("second deployment with the same provider model ID")
        .into_inner()
        .deployment
        .expect("second deployment record");
    assert_ne!(first.model_deployment_id, second.model_deployment_id);
    wait_for_lifecycle(&mut model, &first, ModelDeploymentStatus::Ready).await;
    wait_for_lifecycle(&mut model, &second, ModelDeploymentStatus::Ready).await;

    let first_attempts = first_upstream.inference_attempt_count();
    let second_attempts = second_upstream.inference_attempt_count();
    assert_eq!(
        request(
            &backend,
            "POST",
            "/v1/chat/completions",
            br#"{"model":"first-route","messages":[{"role":"user","content":"first"}]}"#,
        )
        .await
        .status,
        200
    );
    assert_one_inference_attempt(&first_upstream, first_attempts);
    assert_eq!(second_upstream.inference_attempt_count(), second_attempts);
    assert_eq!(
        request(
            &backend,
            "POST",
            "/v1/chat/completions",
            br#"{"model":"second-route","messages":[{"role":"user","content":"second"}]}"#,
        )
        .await
        .status,
        200
    );
    assert_one_inference_attempt(&second_upstream, second_attempts);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &first_upstream
                .requests()
                .pop()
                .expect("first dispatch")
                .body,
        )
        .expect("first dispatch payload")["model"],
        PRIVATE_MODEL
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &second_upstream
                .requests()
                .pop()
                .expect("second dispatch")
                .body,
        )
        .expect("second dispatch payload")["model"],
        PRIVATE_MODEL
    );

    backend.stop().await;
    assert_eq!(tunnel.reach_count(), 0, "provider URLs need no tunnel");
    first_upstream.stop().await;
    second_upstream.stop().await;
}

#[tokio::test]
async fn hidden_upstream_deployment_creates_no_route() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let fixture = upstream_fixture();
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut model = backend.model_client();
    let mut routes = backend.route_client();
    let mut deployment_request =
        upstream_creation_request("unused-route", endpoint_configuration(&upstream));
    deployment_request.exposure = Some(hidden_exposure());
    let deployment = model
        .create_model_deployment(deployment_request)
        .await
        .expect("hidden upstream deployment")
        .into_inner()
        .deployment
        .expect("hidden deployment record");
    wait_for_lifecycle(&mut model, &deployment, ModelDeploymentStatus::Ready).await;

    assert_eq!(
        routes
            .list_routes(ListRoutesRequest {})
            .await
            .expect("route list")
            .into_inner()
            .routes,
        []
    );
    assert_eq!(
        json(&request(&backend, "GET", "/v1/models", b"").await),
        serde_json::json!({"object":"list", "data":[]})
    );

    model
        .remove_model_deployment(RemoveModelDeploymentRequest {
            model_deployment_id: deployment.model_deployment_id,
        })
        .await
        .expect("remove hidden deployment");
    wait_for_removed(&mut model).await;
    backend.stop().await;
    upstream.stop().await;
}

#[tokio::test]
async fn a_saved_key_never_reaches_an_address_it_was_not_saved_for() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    let elsewhere = ScriptedUpstream::start().await;
    let fixture = upstream_fixture();
    let clock = Arc::new(VirtualClock::starting_at(std::time::UNIX_EPOCH));
    let backend = support::RunningBackend::start_with_overrides(
        support::configuration(&fixture),
        BackendOptions::test(),
        BackendTestOverrides {
            clock: Some(clock.clone()),
            ..BackendTestOverrides::test()
        },
    )
    .await;
    let mut model = backend.model_client();
    let mut healthy = HEALTHY_PROBES.subscribe();
    let created = create_upstream(&mut model, endpoint_configuration(&upstream)).await;
    let ready = wait_for_lifecycle(&mut model, &created, ModelDeploymentStatus::Ready).await;
    wait_for_model_ids(&backend, &[PUBLIC_MODEL]).await;
    let requests_before_edits = upstream.requests();

    let port = upstream.address.port();
    for (changed, base_url, insecure) in [
        ("port", elsewhere.base_url(), true),
        ("host", format!("http://localhost:{port}/v1"), true),
        ("scheme", format!("https://127.0.0.1:{port}/v1"), false),
    ] {
        let mut replacement = keyless(endpoint_configuration_at(base_url, PRIVATE_MODEL));
        replacement
            .endpoint
            .as_mut()
            .expect("replacement endpoint")
            .allow_insecure_http = insecure;
        let refused = model
            .update_model_deployment(UpdateModelDeploymentRequest {
                model_deployment_id: created.model_deployment_id.clone(),
                upstream_desired_configuration: Some(replacement),
                remove_api_key: false,
                ..Default::default()
            })
            .await
            .expect_err(changed);
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition, "{changed}");
        assert_eq!(
            refused.message(),
            "The saved API key is only for the address it was saved with. Enter the key again, or remove it.",
            "{changed}"
        );
    }
    assert_eq!(
        upstream.requests(),
        requests_before_edits,
        "a refused edit sends nothing"
    );

    // The next health check and inference show where the deployment still sends its key.
    while healthy.try_recv().is_ok() {}
    clock.advance(Timing::test().model.upstream_healthy_interval * 2);
    tokio::time::timeout(READY_TIMEOUT, async {
        while healthy.recv().await.expect("health probe event") != created.model_deployment_id {}
    })
    .await
    .expect("health check after the refused edits");
    let answered = request(
        &backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"scripted-model","messages":[{"role":"user","content":"hello"}]}"#,
    )
    .await;
    assert_eq!(answered.status, 200);
    assert_eq!(
        elsewhere.requests(),
        [],
        "the new address receives no request"
    );
    assert_eq!(
        listed(&mut model).await[0].upstream_desired_configuration,
        ready.upstream_desired_configuration
    );

    // With a key of its own, the new address is used and gets only that key.
    let mut replacement = endpoint_configuration(&elsewhere);
    replacement.api_key = "key-for-the-new-address".to_owned();
    let moved = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            model_deployment_id: created.model_deployment_id.clone(),
            upstream_desired_configuration: Some(replacement),
            remove_api_key: false,
            ..Default::default()
        })
        .await
        .expect("edit with a key for the new address")
        .into_inner()
        .deployment
        .expect("moved deployment");
    wait_for_lifecycle(&mut model, &moved, ModelDeploymentStatus::Ready).await;
    assert!(elsewhere.requests().iter().all(|request| {
        request.headers.get("authorization") == Some(&"Bearer key-for-the-new-address".to_owned())
    }));

    backend.stop().await;
    upstream.stop().await;
    elsewhere.stop().await;
}

#[tokio::test]
async fn a_path_edit_keeps_the_saved_key_until_it_is_removed() {
    install_credential_guard();
    let upstream = ScriptedUpstream::start().await;
    upstream.require_credential(true);
    let fixture = upstream_fixture();
    let backend = support::RunningBackend::start(support::configuration(&fixture)).await;
    let mut model = backend.model_client();
    let created = create_upstream(&mut model, endpoint_configuration(&upstream)).await;
    wait_for_lifecycle(&mut model, &created, ModelDeploymentStatus::Ready).await;

    // The server refuses requests without the key, so the edit only passes with the saved one.
    let mut replacement = keyless(endpoint_configuration_at(
        format!("{}/alternate", upstream.base_url()),
        PRIVATE_MODEL,
    ));
    let edited = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            model_deployment_id: created.model_deployment_id.clone(),
            upstream_desired_configuration: Some(replacement.clone()),
            remove_api_key: false,
            ..Default::default()
        })
        .await
        .expect("path edit without a key")
        .into_inner()
        .deployment
        .expect("edited deployment");
    wait_for_lifecycle(&mut model, &edited, ModelDeploymentStatus::Ready).await;
    wait_for_model_ids(&backend, &[PUBLIC_MODEL]).await;
    let chat = br#"{"model":"scripted-model","messages":[{"role":"user","content":"hello"}]}"#;
    let answered = request(&backend, "POST", "/v1/chat/completions", chat).await;
    assert_eq!(answered.status, 200);
    let last = upstream.requests().pop().expect("inference request");
    assert_eq!(last.path, "/v1/alternate/chat/completions");
    assert_eq!(
        last.headers.get("authorization"),
        Some(&format!("Bearer {CREDENTIAL}"))
    );

    let removal = UpdateModelDeploymentRequest {
        model_deployment_id: created.model_deployment_id.clone(),
        upstream_desired_configuration: Some(replacement.clone()),
        remove_api_key: true,
        ..Default::default()
    };
    let refused = model
        .update_model_deployment(removal.clone())
        .await
        .expect_err("the server still needs the key");
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        refused.message(),
        format!(
            "Upstream endpoint preflight failed: The endpoint rejected the verification request; request URL: {}/alternate/models; HTTP status: 401",
            upstream.base_url(),
        )
    );
    let contradictory = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            upstream_desired_configuration: Some(endpoint_configuration(&upstream)),
            ..removal.clone()
        })
        .await
        .expect_err("a key both set and removed");
    assert_eq!(contradictory.code(), tonic::Code::InvalidArgument);
    assert!(!saved_site(&fixture).contains(CREDENTIAL));
    assert!(saved_secrets(&fixture).contains(CREDENTIAL));

    upstream.require_credential(false);
    let requests_before_removal = upstream.requests().len();
    let removed = model
        .update_model_deployment(removal)
        .await
        .expect("remove the saved key")
        .into_inner()
        .deployment
        .expect("deployment without a key");
    wait_for_lifecycle(&mut model, &removed, ModelDeploymentStatus::Ready).await;
    wait_for_model_ids(&backend, &[PUBLIC_MODEL]).await;
    let answered = request(&backend, "POST", "/v1/chat/completions", chat).await;
    assert_eq!(answered.status, 200);
    let after_removal = upstream.requests().split_off(requests_before_removal);
    assert!(
        after_removal.iter().any(|request| request.method == "POST"),
        "inference reached the server"
    );
    assert!(
        after_removal
            .iter()
            .all(|request| !request.headers.contains_key("authorization"))
    );
    assert!(!saved_site(&fixture).contains(CREDENTIAL));

    assert!(!fixture.join("secrets.yaml").exists());

    // Without a saved key, a new address needs none.
    let elsewhere = ScriptedUpstream::start().await;
    replacement
        .endpoint
        .as_mut()
        .expect("replacement endpoint")
        .base_url = elsewhere.base_url();
    let moved = model
        .update_model_deployment(UpdateModelDeploymentRequest {
            model_deployment_id: created.model_deployment_id.clone(),
            upstream_desired_configuration: Some(replacement),
            remove_api_key: false,
            ..Default::default()
        })
        .await
        .expect("move a deployment without a key")
        .into_inner()
        .deployment
        .expect("moved deployment");
    wait_for_lifecycle(&mut model, &moved, ModelDeploymentStatus::Ready).await;

    backend.stop().await;
    upstream.stop().await;
    elsewhere.stop().await;
}

async fn create_upstream(
    model: &mut ModelClient,
    configuration: UpstreamModelDesiredConfiguration,
) -> ModelDeployment {
    model
        .create_model_deployment(upstream_creation_request(PUBLIC_MODEL, configuration))
        .await
        .expect("create upstream deployment")
        .into_inner()
        .deployment
        .expect("created upstream deployment")
}

async fn listed(model: &mut ModelClient) -> Vec<ModelDeployment> {
    model
        .list_model_deployments(dotcore_proto::dotcore::model::v1::ListModelDeploymentsRequest {})
        .await
        .expect("deployment list")
        .into_inner()
        .deployments
}

fn saved_secrets(fixture: &Path) -> String {
    let path = fixture.join("secrets.yaml");
    assert_owner_only(&path);
    fs::read_to_string(path).expect("saved secrets")
}

fn saved_site(fixture: &Path) -> String {
    fs::read_to_string(fixture.join("site.yaml")).expect("saved site")
}

fn keyless(configuration: UpstreamModelDesiredConfiguration) -> UpstreamModelDesiredConfiguration {
    UpstreamModelDesiredConfiguration {
        api_key: String::new(),
        ..configuration
    }
}

fn hidden_exposure() -> ModelDeploymentExposure {
    ModelDeploymentExposure {
        kind: Some(model_deployment_exposure::Kind::Hidden(Default::default())),
    }
}

fn endpoint_configuration(upstream: &ScriptedUpstream) -> UpstreamModelDesiredConfiguration {
    endpoint_configuration_for_model(upstream, PRIVATE_MODEL)
}

fn endpoint_configuration_for_model(
    upstream: &ScriptedUpstream,
    model: &str,
) -> UpstreamModelDesiredConfiguration {
    endpoint_configuration_at(upstream.base_url(), model)
}

fn endpoint_configuration_at(base_url: String, model: &str) -> UpstreamModelDesiredConfiguration {
    UpstreamModelDesiredConfiguration {
        upstream_model_id: model.to_owned(),
        api_key: CREDENTIAL.to_owned(),
        input_capabilities: Some(UpstreamModelInputCapabilities {
            supports_text: true,
            supports_image: true,
        }),
        endpoint: Some(OpenAiCompatibleEndpointConfiguration {
            base_url,
            allow_insecure_http: true,
            tailcat_address: String::new(),
        }),
        boundary: Some(UpstreamModelBoundary {
            locality: UpstreamModelLocality::Private as i32,
            trust_domain: "scripted.test".to_owned(),
            data_egress_class: UpstreamModelDataEgressClass::PrivateNetwork as i32,
        }),
    }
}

fn direct_deployment(
    upstream: &ScriptedUpstream,
) -> (
    dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    dotcore_proto::dotcore::site::manager::v1::ModelSecrets,
) {
    let (stored, private) =
        dotcore::testing::upstream_fixture_parts("deployment-1", &endpoint_configuration(upstream));
    let template = dotcore_catalog::test_support::openai_compatible_template();
    (
        dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration {
            model_deployment_id: "deployment-1".to_owned(),
            snapshot: Some(dotcore_proto::dotcore::model::v1::ModelDeploymentSnapshot {
                source: Some(
                    dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source::Upstream(
                        dotcore_proto::dotcore::model::v1::UpstreamModelDeploymentSnapshot {
                            upstream_model_template: Some(template),
                        },
                    ),
                ),
            }),
            desired_state: dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState::Present
                as i32,
            upstream_desired_configuration: Some(stored),
            lifecycle_generation: 1,
            lifecycle_transition:
                dotcore_proto::dotcore::model::v1::ModelDeploymentLifecycleTransition::Create as i32,
            ..Default::default()
        },
        private,
    )
}

fn direct_route(route_name: &str, model_deployment_id: &str) -> InferenceRoute {
    InferenceRoute {
        inference_route_id: format!("route-{route_name}"),
        name: route_name.to_owned(),
        enabled: true,
        fallback_groups: vec![FallbackGroup {
            selection: FallbackGroupSelection::Single as i32,
            model_deployment_ids: vec![model_deployment_id.to_owned()],
        }],
        generation: 1,
        ..Default::default()
    }
}

/// A site with no execution targets and no deployments, its site file owner-only.
fn upstream_fixture() -> support::TemporaryFixture {
    let fixture = support::temporary_fixture();
    let site_path = fixture.join("site.yaml");
    let mut site: dotcore_proto::dotcore::site::v1::Site =
        dotcore_site::validation::decode_site(&site_path).expect("Site fixture");
    site.execution_targets.clear();
    site.model_deployments = vec![];
    dotcore::testing::write_site(&site_path, &site);
    fixture
}

fn assert_one_inference_attempt(upstream: &ScriptedUpstream, attempts_before: usize) {
    assert_eq!(upstream.inference_attempt_count(), attempts_before + 1);
}

fn assert_stream_response(body: &[u8], public_model: &str) {
    let stream = String::from_utf8(body.to_vec()).expect("upstream stream UTF-8");
    let events = stream
        .split("\n\n")
        .filter(|event| !event.is_empty())
        .map(|event| event.strip_prefix("data: ").expect("SSE data frame"))
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 5);
    assert_eq!(events[4], "[DONE]");

    let chunks = events[..4]
        .iter()
        .map(|event| serde_json::from_str::<serde_json::Value>(event).expect("SSE JSON frame"))
        .collect::<Vec<_>>();
    assert!(
        chunks
            .iter()
            .all(|chunk| chunk["model"] == serde_json::Value::String(public_model.to_owned()))
    );
    assert_eq!(
        chunks[1]["choices"][0]["delta"]["content"],
        "Scripted response."
    );
    assert_eq!(chunks[2]["choices"][0]["finish_reason"], "stop");
    assert_eq!(
        chunks[3]["usage"],
        serde_json::json!({"prompt_tokens":1,"completion_tokens":1,"total_tokens":2})
    );
}

fn assert_management_deployment(deployment: &ModelDeployment) {
    let configuration = deployment
        .upstream_desired_configuration
        .as_ref()
        .expect("upstream configuration");
    assert_eq!(configuration.api_key, "");
    assert_eq!(
        deployment.set_secrets,
        [ModelDeploymentSecret {
            secret: Some(Secret::Upstream(UpstreamModelSecret::ApiKey as i32)),
        }]
    );
    assert_eq!(
        deployment.model_deployment_id,
        "upstream-private-model-e9dcf"
    );
    assert!(matches!(
        deployment
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.source.as_ref()),
        Some(dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source::Upstream(_))
    ));
}

fn assert_public_bytes(value: &str) {
    assert!(
        !value.contains(CREDENTIAL),
        "credential leaked into public data: {value}"
    );
    assert!(
        !value.contains("upstream-private-model"),
        "private upstream model leaked into public data: {value}"
    );
}

fn assert_public_response(response: &HttpResponse, upstream: &ScriptedUpstream) {
    let body = String::from_utf8_lossy(&response.body);
    assert_public_bytes(&body);
    assert!(
        !body.contains(&upstream.base_url()),
        "private upstream endpoint leaked into public data: {body}"
    );
}

fn assert_owner_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        fs::metadata(path)
            .expect("Site metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

type ModelClient = dotcore_proto::dotcore::model::v1::model_deployment_service_client::ModelDeploymentServiceClient<crate::support::management::ManagementChannel>;

type ShareClient =
    dotcore_proto::dotcore::access::v1::model_share_service_client::ModelShareServiceClient<
        crate::support::management::ManagementChannel,
    >;

async fn wait_for_lifecycle(
    client: &mut ModelClient,
    deployment: &ModelDeployment,
    lifecycle: ModelDeploymentStatus,
) -> ModelDeployment {
    wait_for_lifecycle_with_timeout(client, deployment, lifecycle, READY_TIMEOUT).await
}

async fn wait_for_lifecycle_with_timeout(
    client: &mut ModelClient,
    deployment: &ModelDeployment,
    lifecycle: ModelDeploymentStatus,
    timeout: Duration,
) -> ModelDeployment {
    wait_for_lifecycle_while(client, deployment, lifecycle, timeout, || {}).await
}

async fn wait_for_lifecycle_while(
    client: &mut ModelClient,
    deployment: &ModelDeployment,
    lifecycle: ModelDeploymentStatus,
    timeout: Duration,
    mut while_waiting: impl FnMut(),
) -> ModelDeployment {
    let started = std::time::Instant::now();
    let mut last_observed = None;
    let result = tokio::time::timeout(timeout, async {
        loop {
            let deployments = client
                .list_model_deployments(
                    dotcore_proto::dotcore::model::v1::ListModelDeploymentsRequest {},
                )
                .await
                .expect("deployment list")
                .into_inner()
                .deployments;
            if let Some(found) = deployments
                .into_iter()
                .find(|candidate| candidate.model_deployment_id == deployment.model_deployment_id)
            {
                let current = found.state.as_ref().map(|state| state.status);
                if current == Some(lifecycle as i32) {
                    return found;
                }
                last_observed = current;
            }
            while_waiting();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    result.unwrap_or_else(|_| {
        let observed = last_observed
            .map(|status| {
                ModelDeploymentStatus::try_from(status)
                    .map(|status| format!("{status:?}"))
                    .unwrap_or_else(|_| format!("unknown({status})"))
            })
            .unwrap_or_else(|| "no deployment state".to_owned());
        panic!(
            "upstream lifecycle timeout after {:?}: expected {:?}, deployment {}, observed {}",
            started.elapsed(),
            lifecycle,
            deployment.model_deployment_id,
            observed
        )
    })
}

async fn assert_simulated_unchanged(client: &mut ModelClient, expected: &ModelDeployment) {
    let current = wait_for_lifecycle(client, expected, ModelDeploymentStatus::Ready).await;
    assert_eq!(current.model_deployment_id, expected.model_deployment_id);
    assert_eq!(current.snapshot, expected.snapshot);
    assert_eq!(current.desired_state, expected.desired_state);
}

async fn assert_simulated_serves(backend: &support::RunningBackend) {
    let response = request(
        backend,
        "POST",
        "/v1/chat/completions",
        br#"{"model":"fixture-model","messages":[{"role":"user","content":"local"}]}"#,
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(json(&response)["model"], "fixture-model");
    assert_eq!(
        json(&response)["choices"][0]["message"]["content"],
        "Simulated response."
    );
}

/// The served model list holding only the friend's model, with its context per request.
fn shared_model_listing(context_per_request: u64) -> serde_json::Value {
    serde_json::json!({"object":"list","data":[{"id":SHARED_MODEL,"object":"model","created":0,"owned_by":"dotcore","context_length":context_per_request}]})
}

/// Waits until the served model list is `expected`, failing with the last list seen.
async fn wait_for_model_listing(backend: &support::RunningBackend, expected: &serde_json::Value) {
    let mut last_observed = None;
    let result = tokio::time::timeout(READY_TIMEOUT, async {
        loop {
            let listing = json(&request(backend, "GET", "/v1/models", b"").await);
            if listing == *expected {
                return;
            }
            last_observed = Some(listing);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        result.is_ok(),
        "served model list never became {expected}; last seen {last_observed:?}"
    );
}

/// What the receiving site shows of the friend's model in `state`, with the sharing site's facts
/// for the local fixture model.
fn friends_model_observation(state: SharedModelState) -> SharingSiteObservation {
    SharingSiteObservation {
        connection: SharingSiteConnection::Connected as i32,
        shared_model_state: state as i32,
        context_per_request: Some(32_768),
        image_input: false,
    }
}

/// The models a streamed answer names and the text it carries, once it ends with its end marker.
fn streamed_answer(body: &[u8]) -> (Vec<String>, String) {
    let stream = String::from_utf8(body.to_vec()).expect("SSE UTF-8");
    let events = stream
        .split("\n\n")
        .filter(|event| !event.is_empty())
        .map(|event| event.strip_prefix("data: ").expect("SSE data frame"))
        .collect::<Vec<_>>();
    assert_eq!(events.last(), Some(&"[DONE]"), "{stream}");
    let chunks = events[..events.len() - 1]
        .iter()
        .map(|event| serde_json::from_str::<serde_json::Value>(event).expect("SSE JSON frame"))
        .collect::<Vec<_>>();
    let mut models = chunks
        .iter()
        .map(|chunk| chunk["model"].as_str().expect("chunk model").to_owned())
        .collect::<Vec<_>>();
    models.dedup();
    let text = chunks
        .iter()
        .filter_map(|chunk| chunk["choices"][0]["delta"]["content"].as_str())
        .collect();
    (models, text)
}

fn assert_caller_key_absent(requests: &[CapturedRequest], key: &str) {
    assert!(
        requests.iter().all(|request| {
            request.headers.values().all(|value| !value.contains(key))
                && !request
                    .body
                    .windows(key.len())
                    .any(|part| part == key.as_bytes())
        }),
        "the provider or share endpoint received the public inference key",
    );
}

/// Sends one request to the share port of the sharing site at `address` with `token`, through a
/// tunnel of the test's own.
async fn share_request(
    relay: &LocalRelay,
    address: &str,
    token: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> HttpResponse {
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\ndotcore-share-version: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(body);
    let answer = relay
        .request(address, SHARE_PORT, &request)
        .await
        .expect("the share port takes connections");
    parse_response(&answer)
}

/// Waits until the sharing site lists its shared model in `expected` state.
async fn wait_for_shared_state(relay: &LocalRelay, address: &str, token: &str, expected: &str) {
    let mut last_observed = None;
    let result = tokio::time::timeout(TUNNEL_TIMEOUT, async {
        loop {
            let listing = share_request(relay, address, token, "GET", "/v1/models", b"").await;
            let state = json(&listing)["data"][0]["dotcore"]["state"].clone();
            if state == expected {
                return;
            }
            last_observed = Some(state);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        result.is_ok(),
        "shared model state never became {expected}; last seen {last_observed:?}"
    );
}

fn offline_friend() -> SharingSiteObservation {
    SharingSiteObservation {
        connection: SharingSiteConnection::Offline as i32,
        ..Default::default()
    }
}

/// Waits until the receiving site shows `expected` from the friend's model's sharing site.
async fn wait_for_sharing_site(
    client: &mut ModelClient,
    deployment: &ModelDeployment,
    expected: SharingSiteObservation,
) -> ModelDeployment {
    wait_for_sharing_site_while(client, deployment, expected, || {}).await
}

async fn wait_for_sharing_site_while(
    client: &mut ModelClient,
    deployment: &ModelDeployment,
    expected: SharingSiteObservation,
    mut while_waiting: impl FnMut(),
) -> ModelDeployment {
    let mut last_observed = None;
    let result = tokio::time::timeout(READY_TIMEOUT, async {
        loop {
            let found = client
                .list_model_deployments(
                    dotcore_proto::dotcore::model::v1::ListModelDeploymentsRequest {},
                )
                .await
                .expect("deployment list")
                .into_inner()
                .deployments
                .into_iter()
                .find(|candidate| candidate.model_deployment_id == deployment.model_deployment_id)
                .expect("friend's deployment");
            let observed = found.state.as_ref().and_then(|state| state.sharing_site);
            if observed == Some(expected) {
                return found;
            }
            last_observed = observed;
            while_waiting();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    result.unwrap_or_else(|_| {
        panic!("sharing site never showed {expected:?}; last seen {last_observed:?}")
    })
}

async fn wait_for_model_ids(backend: &support::RunningBackend, expected: &[&str]) {
    tokio::time::timeout(READY_TIMEOUT, async {
        loop {
            let response = request(backend, "GET", "/v1/models", b"").await;
            let body = json(&response);
            let actual = body["data"]
                .as_array()
                .expect("models data")
                .iter()
                .map(|model| model["id"].as_str().expect("model ID"))
                .collect::<Vec<_>>();
            if actual == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("served model publication timeout");
}

/// Waits until the named route shows every member eligible and returns that route listing. Route
/// availability follows serving targets, which are published after a deployment reports ready.
async fn wait_for_eligible_route_members(
    backend: &support::RunningBackend,
    route_name: &str,
) -> Vec<InferenceRouteView> {
    let mut routes = backend.route_client();
    let mut listed = Vec::new();
    tokio::time::timeout(READY_TIMEOUT, async {
        loop {
            listed = routes
                .list_routes(ListRoutesRequest {})
                .await
                .expect("route list")
                .into_inner()
                .routes;
            let all_eligible = listed
                .iter()
                .find(|view| {
                    view.route
                        .as_ref()
                        .is_some_and(|route| route.name == route_name)
                })
                .and_then(|view| view.availability.as_ref())
                .is_some_and(|availability| {
                    availability
                        .fallback_groups
                        .iter()
                        .flat_map(|group| &group.members)
                        .all(|member| member.eligible)
                });
            if all_eligible {
                return listed.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("route {route_name} with every member eligible; last routes: {listed:?}")
    })
}

async fn wait_for_removed(client: &mut ModelClient) {
    tokio::time::timeout(READY_TIMEOUT, async {
        loop {
            if client
                .list_model_deployments(
                    dotcore_proto::dotcore::model::v1::ListModelDeploymentsRequest {},
                )
                .await
                .expect("deployment list while waiting for unload")
                .into_inner()
                .deployments
                .is_empty()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("upstream unload timeout");
}

async fn wait_for_state_release(fixture: &Path) {
    tokio::time::timeout(READY_TIMEOUT, async {
        loop {
            match dotcore::composition::model_service_for(&support::configuration(fixture)).await {
                Ok(service) => {
                    drop(service);
                    return;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("state release timeout");
}

/// One site of a two-site test: its backend on the test relay, the clock that paces its timed
/// behavior, and the fixture holding its state so the site can restart on the same state.
struct RelaySite {
    backend: support::RunningBackend,
    /// Advancing it ends a sharing site's revocation grace and runs a receiving site's next health
    /// check of its friend's models.
    clock: ManualClock,
    fixture: support::TemporaryFixture,
    simulated: bool,
}

impl RelaySite {
    /// A site that runs simulated models and shares them.
    async fn start_sharing(relay: &LocalRelay, authentication_disabled: bool) -> Self {
        Self::start_sharing_with(relay, authentication_disabled, |_| {}).await
    }

    async fn start_sharing_with(
        relay: &LocalRelay,
        authentication_disabled: bool,
        configure: impl FnOnce(&mut BackendTestOverrides),
    ) -> Self {
        let fixture = support::temporary_fast_fixture();
        if authentication_disabled {
            support::management::opt_out_site(&fixture);
        }
        fs::set_permissions(fixture.join("site.yaml"), fs::Permissions::from_mode(0o600))
            .expect("Site permissions");
        Self::start(relay, fixture, ManualClock::new(), true, configure).await
    }

    /// A site with no models of its own that adds friends' models.
    async fn start_receiving(relay: &LocalRelay) -> Self {
        Self::start(relay, upstream_fixture(), ManualClock::new(), false, |_| {}).await
    }

    /// Stops the site and starts it again on its stored state and clock.
    async fn restart(self, relay: &LocalRelay) -> Self {
        self.backend.stop().await;
        wait_for_state_release(&self.fixture).await;
        Self::start(relay, self.fixture, self.clock, self.simulated, |_| {}).await
    }

    async fn start(
        relay: &LocalRelay,
        fixture: support::TemporaryFixture,
        clock: ManualClock,
        simulated: bool,
        configure: impl FnOnce(&mut BackendTestOverrides),
    ) -> Self {
        let mut overrides = BackendTestOverrides {
            relays: Some(relay.relays()),
            clock: Some(Arc::new(clock.clone())),
            ..BackendTestOverrides::test()
        };
        if simulated {
            overrides.simulated_runtime = Some(SimulatedRuntimeTestSupport::with_stop_failures(0));
        }
        configure(&mut overrides);

        // The real relay handshake runs on wall time, outside the fixture's manual clock.
        // Keep its normal connection budget while accelerating scheduled health checks.
        let mut options = BackendOptions::test();
        options.timing.model.upstream_connect_wait =
            Timing::production().model.upstream_connect_wait;
        let backend = support::RunningBackend::start_with_overrides(
            support::configuration(&fixture),
            options,
            overrides,
        )
        .await;

        Self {
            backend,
            clock,
            fixture,
            simulated,
        }
    }
}

/// A share the sharing site created, with the route it covers.
struct CreatedShare {
    route: InferenceRoute,
    share_string: String,
    share: ShareString,
    model_share_id: String,
}

/// Creates a local model from `request` and waits until it is ready.
async fn create_ready_local_model(
    client: &mut ModelClient,
    request: CreateModelDeploymentRequest,
) -> ModelDeployment {
    let created = client
        .create_model_deployment(request)
        .await
        .expect("local model created")
        .into_inner()
        .deployment
        .expect("local deployment");

    wait_for_lifecycle(client, &created, ModelDeploymentStatus::Ready).await
}

/// Shares the route named `route_name` of `owner` as `shared_name` with `shared_with`, and guards
/// the credentials the share carries.
async fn share_route(
    owner: &RelaySite,
    route_name: &str,
    shared_name: &str,
    shared_with: &str,
) -> CreatedShare {
    let route = wait_for_eligible_route_members(&owner.backend, route_name)
        .await
        .into_iter()
        .filter_map(|view| view.route)
        .find(|route| route.name == route_name)
        .expect("route to share");
    let created = owner
        .backend
        .share_client()
        .create_model_share(CreateModelShareRequest {
            inference_route_id: route.inference_route_id.clone(),
            shared_name: shared_name.to_owned(),
            shared_with: shared_with.to_owned(),
        })
        .await
        .expect("share created")
        .into_inner();
    guard_credential(&created.share_string);
    let share = ShareString::parse(&created.share_string).expect("share string");
    guard_credential(share.address.expose());
    guard_credential(share.token.expose());
    let model_share_id = created
        .share
        .and_then(|view| view.share)
        .expect("created share")
        .model_share_id;

    CreatedShare {
        route,
        share_string: created.share_string,
        share,
        model_share_id,
    }
}

/// Checks `share_string` on a receiving site, which must accept it.
async fn check_shared_model(
    client: &mut ModelClient,
    share_string: &str,
) -> CheckSharedModelResponse {
    client
        .check_shared_model(CheckSharedModelRequest {
            share_string: share_string.to_owned(),
        })
        .await
        .expect("share string checked")
        .into_inner()
}

/// The sharing site's share `model_share_id`, as it lists it now.
async fn owner_share(
    shares: &mut ShareClient,
    model_share_id: &str,
) -> dotcore_proto::dotcore::access::v1::ModelShare {
    shares
        .list_model_shares(ListModelSharesRequest {})
        .await
        .expect("share list")
        .into_inner()
        .shares
        .into_iter()
        .filter_map(|view| view.share)
        .find(|share| share.model_share_id == model_share_id)
        .expect("listed share")
}

/// Adds the friend's model `share_string` names and waits, up to `timeout`, until it is ready.
/// Returns the deployment as added and as ready.
async fn add_friends_model_when_ready(
    client: &mut ModelClient,
    share_string: &str,
    timeout: Duration,
) -> (ModelDeployment, ModelDeployment) {
    let added = create_friends_model(client, share_string, None)
        .await
        .expect("friend's model added")
        .into_inner()
        .deployment
        .expect("friend's deployment");
    let ready =
        wait_for_lifecycle_with_timeout(client, &added, ModelDeploymentStatus::Ready, timeout)
            .await;

    (added, ready)
}

/// Adds the friend's model `share_string` names, under `exposure` or a route the site picks,
/// without waiting for it.
async fn create_friends_model(
    client: &mut ModelClient,
    share_string: &str,
    exposure: Option<ModelDeploymentExposure>,
) -> Result<tonic::Response<CreateModelDeploymentResponse>, tonic::Status> {
    client
        .create_model_deployment(CreateModelDeploymentRequest {
            source: Some(create_model_deployment_request::Source::Shared(
                CreateSharedModelDeploymentRequest {
                    share_string: share_string.to_owned(),
                },
            )),
            exposure,
            ..Default::default()
        })
        .await
}

/// The IDs of the site's model deployments, sorted.
async fn deployment_ids(client: &mut ModelClient) -> Vec<String> {
    let mut ids = client
        .list_model_deployments(dotcore_proto::dotcore::model::v1::ListModelDeploymentsRequest {})
        .await
        .expect("deployments listed")
        .into_inner()
        .deployments
        .into_iter()
        .map(|deployment| deployment.model_deployment_id)
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

/// The answer naming `deployment` as the friend's model already added, served by `route_name`.
fn already_added(
    deployment: &ModelDeployment,
    route_name: Option<&str>,
) -> AlreadyAddedSharedModel {
    AlreadyAddedSharedModel {
        model_deployment_id: deployment.model_deployment_id.clone(),
        route_name: route_name.map(str::to_owned),
    }
}

/// The names of the site's inference routes, sorted.
async fn route_names(site: &RelaySite) -> Vec<String> {
    let mut names = site
        .backend
        .route_client()
        .list_routes(ListRoutesRequest {})
        .await
        .expect("routes listed")
        .into_inner()
        .routes
        .into_iter()
        .filter_map(|view| view.route)
        .map(|route| route.name)
        .collect::<Vec<_>>();
    names.sort();
    names
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

async fn request(
    backend: &support::RunningBackend,
    method: &str,
    path: &str,
    body: &[u8],
) -> HttpResponse {
    request_at(backend.inference_address(), method, path, body).await
}

async fn request_at(
    address: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: &[u8],
) -> HttpResponse {
    request_at_with_timeout(address, method, path, body, READY_TIMEOUT).await
}

async fn request_at_with_timeout(
    address: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> HttpResponse {
    let stream = send_request_at(address, method, path, body).await;
    read_response(stream, timeout).await
}

async fn send_request_at(
    address: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: &[u8],
) -> TcpStream {
    support::inference::client(address)
        .await
        .send(method, path, body)
        .await
        .expect("inference request")
}

async fn read_response(mut stream: TcpStream, timeout: Duration) -> HttpResponse {
    let mut bytes = Vec::new();
    tokio::time::timeout(timeout, stream.read_to_end(&mut bytes))
        .await
        .expect("inference response timeout")
        .expect("inference response");
    parse_response(&bytes)
}

fn streamed_friend_request(content: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "model": SHARED_LOCAL_MODEL,
        "messages": [{"role": "user", "content": content}],
        "stream": true
    }))
    .expect("chat request JSON")
}

fn assert_simulated_friend_stream(body: &[u8]) {
    assert_eq!(
        streamed_answer(body),
        (
            vec![SHARED_LOCAL_MODEL.to_owned()],
            "Simulated response.".to_owned()
        )
    );
}

async fn read_stream_prefix(stream: &mut TcpStream) -> Vec<u8> {
    let marker = br#""content":"Simulated""#;
    tokio::time::timeout(TUNNEL_TIMEOUT, async {
        let mut bytes = Vec::new();
        while bytes.len() < 4096 {
            bytes.push(stream.read_u8().await.expect("first streamed text frame"));
            if bytes.ends_with(b"\n\n")
                && bytes.windows(marker.len()).any(|window| window == marker)
            {
                return bytes;
            }
        }
        panic!("first streamed text did not appear in the response prefix");
    })
    .await
    .expect("deadline for first streamed text")
}

async fn sleep_shared_model(
    owner: &RelaySite,
    relay: &LocalRelay,
    share: &ShareString,
    receiving: &RelaySite,
    added: &ModelDeployment,
    local: &ModelDeployment,
    runtime: &SimulatedRuntimeTestSupport,
) {
    runtime.close_readiness_gate();
    let mut owner_models = owner.backend.model_client();
    owner_models
        .pause_model(PauseModelRequest {
            model_deployment_id: local.model_deployment_id.clone(),
        })
        .await
        .expect("pause owner's model");
    wait_for_lifecycle(&mut owner_models, local, ModelDeploymentStatus::Paused).await;
    wait_for_shared_state(
        relay,
        share.address.expose(),
        share.token.expose(),
        "sleeping",
    )
    .await;
    receiving
        .clock
        .advance(Timing::test().model.upstream_healthy_interval * 2);
    wait_for_sharing_site(
        &mut receiving.backend.model_client(),
        added,
        friends_model_observation(SharedModelState::Sleeping),
    )
    .await;
}

async fn wait_for_owner_waiters(owner: &RelaySite, local: &ModelDeployment, expected: u32) {
    let mut client = owner.backend.scheduling_rule_client();
    let mut last = None;
    tokio::time::timeout(READY_TIMEOUT, async {
        loop {
            last = client
                .list_scheduling_rules(ListSchedulingRulesRequest {})
                .await
                .expect("owner scheduling rules")
                .into_inner()
                .rules
                .into_iter()
                .flat_map(|rule| rule.members)
                .find(|member| member.model_deployment_id == local.model_deployment_id)
                .map(|member| member.waiting_requests);
            if last == Some(expected) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("owner should have {expected} waiters; last was {last:?}"));
}

async fn wait_for_signal(signal: &AtomicBool, notification: &Notify, description: &str) {
    tokio::time::timeout(READY_TIMEOUT, async {
        while !signal.load(Ordering::SeqCst) {
            notification.notified().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{description} deadline"));
}

async fn serve_request(mut stream: TcpStream, state: UpstreamState) {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = stream
            .read(&mut buffer)
            .await
            .expect("upstream request read");
        if read == 0 {
            return;
        }
        bytes.extend_from_slice(&buffer[..read]);
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_end = end + 4;
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            let length = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("Content-Length: ")
                        .or_else(|| line.strip_prefix("content-length: "))
                        .and_then(|value| value.parse::<usize>().ok())
                })
                .unwrap_or(0);
            if bytes.len() >= header_end + length {
                let request = parse_upstream_request(&bytes[..header_end + length]);
                state
                    .requests
                    .lock()
                    .expect("upstream requests")
                    .push(request.clone());
                if state.requires_credential.load(Ordering::SeqCst)
                    && request.headers.get("authorization") != Some(&format!("Bearer {CREDENTIAL}"))
                {
                    let refusal = format!(r#"{{"error":"{REFUSAL_BODY}"}}"#);
                    write_http(&mut stream, 401, "application/json", refusal.as_bytes()).await;
                    return;
                }
                if request.method == "POST" && state.block_inference.load(Ordering::SeqCst) {
                    state.inference_started.store(true, Ordering::SeqCst);
                    state.inference_started_signal.notify_waiters();
                    let mut cancellation = [0_u8; 1];
                    let _ = stream.read(&mut cancellation).await;
                    state.inference_cancelled.store(true, Ordering::SeqCst);
                    state.inference_cancelled_signal.notify_waiters();
                    return;
                }
                let get_count = state
                    .requests
                    .lock()
                    .expect("upstream requests")
                    .iter()
                    .filter(|request| request.method == "GET")
                    .count();
                let outage = *state.outage.lock().expect("upstream outage")
                    || (request.method == "GET"
                        && state
                            .outage_after_get_count
                            .lock()
                            .expect("upstream delayed outage")
                            .is_some_and(|after| get_count > after));
                if request.method == "POST" && state.cut_answers.load(Ordering::SeqCst) {
                    respond_cut_short(&mut stream, &request).await;
                    return;
                }
                let listing = state
                    .shared_model
                    .lock()
                    .expect("shared model")
                    .as_ref()
                    .filter(|_| request.method == "GET" && !outage)
                    .map(|shared| {
                        serde_json::json!({"object":"list","data":[{"id":shared.model,"object":"model","created":0,"owned_by":"dotcore","context_length":shared.context_per_request,"dotcore":{"state":"ready","image_input":shared.image_input}}]}).to_string()
                    });
                if let Some(listing) = listing {
                    write_http(&mut stream, 200, "application/json", listing.as_bytes()).await;
                    return;
                }
                respond(&mut stream, request, outage).await;
                return;
            }
        }
    }
}

fn parse_upstream_request(bytes: &[u8]) -> CapturedRequest {
    let end = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("upstream headers");
    let header = String::from_utf8_lossy(&bytes[..end]);
    let mut lines = header.lines();
    let first = lines.next().expect("upstream request line");
    let mut parts = first.split_whitespace();
    let method = parts.next().expect("upstream method").to_owned();
    let path = parts.next().expect("upstream path").to_owned();
    let headers = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    CapturedRequest {
        method,
        path,
        headers,
        body: bytes[end + 4..].to_vec(),
    }
}

async fn respond(stream: &mut TcpStream, request: CapturedRequest, outage: bool) {
    if outage {
        write_http(
            stream,
            503,
            "application/json",
            format!(r#"{{"error":"{REFUSAL_BODY}"}}"#).as_bytes(),
        )
        .await;
    } else if request.method == "GET"
        && (request.path.ends_with("/models") || request.path.contains("/models/"))
    {
        let model = request
            .path
            .rsplit('/')
            .next()
            .filter(|model| *model != "models")
            .unwrap_or(PRIVATE_MODEL);
        write_http(
            stream,
            200,
            "application/json",
            format!(r#"{{"id":"{model}","object":"model"}}"#).as_bytes(),
        )
        .await;
    } else if request.method == "POST" {
        let body: serde_json::Value =
            serde_json::from_slice(&request.body).expect("upstream Chat JSON");
        if body
            .get("stream")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            let usage = body
                .get("stream_options")
                .and_then(|value| value.get("include_usage"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let has_tools = body.get("tools").is_some();
            let first_delta = if has_tools {
                "{\"role\":\"assistant\"}"
            } else {
                "{\"role\":\"assistant\",\"content\":\"Scripted response.\"}"
            };
            let mut stream_body = format!(
                "data: {{\"id\":\"chatcmpl_scripted\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"{PRIVATE_MODEL}\",\"choices\":[{{\"index\":0,\"delta\":{first_delta},\"finish_reason\":null}}]}}\n\n"
            );
            if has_tools {
                stream_body.push_str("data: {\"id\":\"chatcmpl_scripted\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_scripted\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n");
            }
            stream_body.push_str(if has_tools { "data: {\"id\":\"chatcmpl_scripted\",\"model\":\"upstream-private-model\",\"created\":0,\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n" } else { "data: {\"id\":\"chatcmpl_scripted\",\"model\":\"upstream-private-model\",\"created\":0,\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n" });
            if usage {
                stream_body.push_str("data: {\"id\":\"chatcmpl_scripted\",\"model\":\"upstream-private-model\",\"created\":0,\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n");
            }
            stream_body.push_str("data: [DONE]\n\n");
            write_http(stream, 200, "text/event-stream", stream_body.as_bytes()).await;
        } else {
            let tool_calls = body.get("tools").is_some();
            let message = if tool_calls {
                r#"{"role":"assistant","content":null,"tool_calls":[{"id":"call_scripted","type":"function","function":{"name":"read_file","arguments":"{}"}}]}"#
                    .to_owned()
            } else {
                r#"{"role":"assistant","content":"Scripted response."}"#.to_owned()
            };
            let response = format!(
                r#"{{"id":"chatcmpl_scripted","object":"chat.completion","created":0,"model":"{PRIVATE_MODEL}","choices":[{{"index":0,"message":{message},"finish_reason":"{}"}}],"usage":{{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}}}"#,
                if tool_calls { "tool_calls" } else { "stop" }
            );
            write_http(stream, 200, "application/json", response.as_bytes()).await;
        }
    } else {
        write_http(stream, 404, "application/json", br#"{"error":"not found"}"#).await;
    }
}

/// Starts a Chat answer and drops the connection partway: a completion shorter than its declared
/// length, or an event stream that ends before its terminal event.
async fn respond_cut_short(stream: &mut TcpStream, request: &CapturedRequest) {
    let body: serde_json::Value =
        serde_json::from_slice(&request.body).expect("upstream Chat JSON");
    let head = if body.get("stream").and_then(serde_json::Value::as_bool) == Some(true) {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
             data: {{\"id\":\"chatcmpl_scripted\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"{PRIVATE_MODEL}\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"Scripted\"}},\"finish_reason\":null}}]}}\n\n"
        )
    } else {
        // A whole completion, so only its declared length shows that more was coming.
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n\
             {{\"id\":\"chatcmpl_scripted\",\"object\":\"chat.completion\",\"created\":0,\"model\":\"{PRIVATE_MODEL}\",\"choices\":[{{\"index\":0,\"message\":{{\"role\":\"assistant\",\"content\":\"Scripted\"}},\"finish_reason\":\"stop\"}}]}}"
        )
    };
    stream
        .write_all(head.as_bytes())
        .await
        .expect("upstream partial answer");
}

async fn write_http(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let status_text = if status == 200 {
        "OK"
    } else {
        "Service Unavailable"
    };
    let response = format!(
        "HTTP/1.1 {status} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(response.as_bytes())
        .await
        .expect("upstream response headers");
    stream
        .write_all(body)
        .await
        .expect("upstream response body");
}

fn parse_response(bytes: &[u8]) -> HttpResponse {
    let end = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response headers");
    let header = String::from_utf8_lossy(&bytes[..end]);
    let status = header
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status")
        .parse()
        .expect("status number");
    HttpResponse {
        status,
        body: bytes[end + 4..].to_vec(),
    }
}

fn json(response: &HttpResponse) -> serde_json::Value {
    serde_json::from_slice(&response.body).expect("JSON response")
}
