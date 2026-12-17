//! A model scheduler over a real site store, a fake lifecycle and upstream serving targets that
//! stand in for ready deployments, on a virtual clock, with the router's end of its wake channel.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};

use dotcore_domain::{
    clock::{Clock, VirtualClock},
    deployment::ModelDeploymentId,
    timing::{SchedulingTiming, Timing},
};
use dotcore_proto::{
    dotcore::{
        catalog::v1::{
            UpstreamModelBoundary, UpstreamModelDataEgressClass, UpstreamModelLocality,
            UpstreamModelTemplate, UpstreamWireProtocol,
        },
        model::v1::{
            ModelDeploymentDeclaration, ModelDeploymentDesiredState,
            ModelDeploymentLifecycleTransition, ModelDeploymentSnapshot, ModelDeploymentStatus,
            OpenAiCompatibleEndpointConfiguration, UpstreamModelDeploymentSnapshot,
            UpstreamModelDesiredConfiguration, UpstreamModelInputCapabilities,
            model_deployment_snapshot::Source,
        },
        scheduling::v1::{
            CreateSchedulingRuleRequest, IdleRule, SchedulingRuleMemberStatus, SwapGroupRule,
            create_scheduling_rule_request,
        },
    },
    google::protobuf,
};
use dotcore_site::repository::SiteRepository;
use futures_util::future::BoxFuture;
use tokio::{sync::watch, task::JoinHandle, time::Instant};

use super::{
    ModelScheduler, SchedulerCapacity,
    capacity::fake::FakeCapacity,
    lifecycle::{DeploymentLifecycle, DeploymentState, LifecycleError},
};
use crate::{
    model::lifecycle::ModelLifecycleError,
    serving_state::{
        ServingTarget, ServingTargetsPublisher,
        activity::ActivityTracker,
        upstream_target_for_test,
        wake::{WakeEnd, WakeHandle, WakeInbox, WakeSignals, wake_channel},
    },
};

/// The upstream deployment every fixture site declares, which rules can't target.
pub(crate) const UPSTREAM_DEPLOYMENT: &str = "upstream-model";

/// Real-time bound on progress a test waits for; never reached when the scheduler works.
pub(crate) const PROGRESS_DEADLINE: Duration = Duration::from_secs(10);

/// A site with local deployments and one upstream deployment, and what a scheduler over it reads.
pub(crate) struct SchedulerFixture {
    pub(crate) clock: VirtualClock,
    pub(crate) activity: ActivityTracker,
    pub(crate) lifecycle: Arc<FakeLifecycle>,
    pub(crate) site: SiteRepository,

    /// Memory capacity the scheduler reads; empty until a test places deployments.
    pub(crate) capacity: FakeCapacity,

    /// The router's end of the scheduler's wake channel.
    pub(crate) signals: WakeSignals,
    inbox: Mutex<Option<WakeInbox>>,
    timing: SchedulingTiming,
    publisher: ServingTargetsPublisher,
    _directory: tempfile::TempDir,
}

impl SchedulerFixture {
    /// A fixture whose site declares `local` deployments, all running by intent and none ready.
    pub(crate) fn new(local: &[&str]) -> Self {
        Self::with_timing(local, Timing::test().scheduling)
    }

    /// Like [`Self::new`], with the scheduler and its wake channel on `timing`.
    pub(crate) fn with_timing(local: &[&str], timing: SchedulingTiming) -> Self {
        let clock = VirtualClock::starting_at(UNIX_EPOCH + Duration::from_secs(1_000));
        let mut declaration = crate::test_support::routed_site(local);
        declaration.model_deployments.push(upstream_deployment());
        let directory = dotcore_domain::test_support::canonical_tempdir().expect("site directory");
        let path = directory.path().join("site.yaml");
        std::fs::write(
            &path,
            dotcore_proto::yaml::to_string(&declaration).expect("site YAML"),
        )
        .expect("site fixture");
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .expect("owner-only site fixture");
        let site = SiteRepository::load(&path, crate::test_support::site_declaration_rules())
            .expect("validated site");

        let (publisher, source) = ServingTargetsPublisher::new();
        let activity = ActivityTracker::new(Arc::new(clock.clone()));
        activity.follow_serving_targets(&source);
        let lifecycle = Arc::new(FakeLifecycle::new(clock.clone(), publisher.clone()));
        lifecycle.set_all(
            local.iter().copied().chain([UPSTREAM_DEPLOYMENT]),
            ModelDeploymentDesiredState::Present,
        );
        let (signals, inbox) = wake_channel(Arc::new(clock.clone()), timing);
        Self {
            clock,
            activity,
            lifecycle,
            site,
            capacity: FakeCapacity::default(),
            signals,
            inbox: Mutex::new(Some(inbox)),
            timing,
            publisher,
            _directory: directory,
        }
    }

    /// The scheduler over this fixture, starting now; a fixture builds one only.
    pub(crate) fn scheduler(&self) -> ModelScheduler {
        let inbox = self
            .inbox
            .lock()
            .expect("wake inbox")
            .take()
            .expect("one scheduler per fixture");
        ModelScheduler::new(
            self.site.clone(),
            &self.publisher.source(),
            self.activity.clone(),
            inbox,
            Arc::clone(&self.lifecycle) as Arc<dyn DeploymentLifecycle>,
            Arc::new(self.capacity.clone()) as Arc<dyn SchedulerCapacity>,
            Arc::new(self.clock.clone()),
            self.timing,
        )
        .expect("model scheduler")
    }

    /// Makes exactly `deployment_ids` ready, as published serving targets.
    pub(crate) fn ready(&self, deployment_ids: &[&str]) {
        self.publisher.publish(
            deployment_ids
                .iter()
                .map(|id| ServingTarget::Upstream(upstream_target_for_test(id)))
                .collect(),
        );
    }

    /// The current monotonic time.
    pub(crate) fn now(&self) -> Instant {
        self.clock.now()
    }
}

/// A request creating an idle rule named `name` over `targets`, pausing after `pause_after` when
/// set.
pub(crate) fn idle_rule_request(
    name: &str,
    targets: &[&str],
    pause_after: Option<Duration>,
    wake_on_request: bool,
) -> CreateSchedulingRuleRequest {
    CreateSchedulingRuleRequest {
        display_name: name.to_owned(),
        model_deployment_ids: targets.iter().map(|id| (*id).to_owned()).collect(),
        kind: Some(create_scheduling_rule_request::Kind::Idle(idle_settings(
            pause_after,
            wake_on_request,
        ))),
    }
}

/// A request creating a swap group named `name` over `members`.
pub(crate) fn swap_group_request(name: &str, members: &[&str]) -> CreateSchedulingRuleRequest {
    CreateSchedulingRuleRequest {
        display_name: name.to_owned(),
        model_deployment_ids: members.iter().map(|id| (*id).to_owned()).collect(),
        kind: Some(create_scheduling_rule_request::Kind::SwapGroup(
            SwapGroupRule {},
        )),
    }
}

/// The candidate members of a wake signal, in fallback order.
pub(crate) fn candidates(deployment_ids: &[&str]) -> Vec<ModelDeploymentId> {
    deployment_ids
        .iter()
        .map(|id| ModelDeploymentId((*id).to_owned()))
        .collect()
}

/// Waits for `handle` to end, as a held request does.
pub(crate) async fn ended(mut handle: WakeHandle) -> WakeEnd {
    tokio::time::timeout(PROGRESS_DEADLINE, handle.ended())
        .await
        .expect("wake end deadline")
}

/// Follows `handle` beside the test, as a held request does, until it ends.
pub(crate) fn wait_in_background(mut handle: WakeHandle) -> JoinHandle<WakeEnd> {
    tokio::spawn(async move { handle.ended().await })
}

/// Waits for a request followed beside the test to end, and returns how.
pub(crate) async fn join(waiter: JoinHandle<WakeEnd>) -> WakeEnd {
    tokio::time::timeout(PROGRESS_DEADLINE, waiter)
        .await
        .expect("wake end deadline")
        .expect("waiting request")
}

/// Polls `condition` until it holds.
pub(crate) async fn until(description: &str, condition: impl Fn() -> bool) {
    let reached = tokio::time::timeout(PROGRESS_DEADLINE, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    assert!(reached.is_ok(), "{description}");
}

/// Polls the scheduler's status of `deployment_id` until `expected` holds, and returns it.
pub(crate) async fn until_member(
    scheduler: &ModelScheduler,
    deployment_id: &str,
    expected: impl Fn(&SchedulingRuleMemberStatus) -> bool,
) -> SchedulingRuleMemberStatus {
    let read = || {
        scheduler
            .list()
            .expect("rules")
            .into_iter()
            .flat_map(|view| view.members)
            .find(|member| member.model_deployment_id == deployment_id)
            .expect("rule member")
    };
    let reached = tokio::time::timeout(PROGRESS_DEADLINE, async {
        loop {
            let member = read();
            if expected(&member) {
                return member;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    reached.unwrap_or_else(|_| panic!("member status not reached; last: {:?}", read()))
}

/// Idle rule settings pausing after `pause_after` when set.
pub(crate) fn idle_settings(pause_after: Option<Duration>, wake_on_request: bool) -> IdleRule {
    IdleRule {
        pause_after_idle: pause_after.map(|duration| protobuf::Duration {
            seconds: i64::try_from(duration.as_secs()).expect("seconds"),
            nanos: i32::try_from(duration.subsec_nanos()).expect("nanoseconds"),
        }),
        wake_on_request,
    }
}

/// Lifecycle that keeps desired and observed states in memory and records each pause and resume
/// it is asked for. An accepted pause withdraws the deployment's serving target before it
/// returns, as the controller does.
pub(crate) struct FakeLifecycle {
    clock: VirtualClock,
    states: Mutex<BTreeMap<String, DeploymentState>>,

    /// The serving targets an accepted pause withdraws from.
    targets: ServingTargetsPublisher,

    /// Every pause request, refused or not, with the deployment and when it was asked.
    pauses: watch::Sender<Vec<(String, Instant)>>,

    /// Every resume request, refused or not, with the deployment and when it was asked.
    resumes: watch::Sender<Vec<(String, Instant)>>,

    /// Whether pause requests are refused.
    refuses: Mutex<bool>,

    /// Whether resume requests are refused.
    refuses_resumes: Mutex<bool>,

    /// Whether pause requests settle; a held one waits until this opens.
    pauses_settle: watch::Sender<bool>,

    /// Whether resume requests settle; a held one waits until this opens.
    resumes_settle: watch::Sender<bool>,

    /// Whether lifecycle requests panic once recorded.
    panics: Mutex<bool>,

    /// Whether an accepted pause also reports the deployment paused, as its node would.
    reports_paused: Mutex<bool>,

    /// Observers told when an observed status changes.
    status_observers: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>,
}

impl FakeLifecycle {
    fn new(clock: VirtualClock, targets: ServingTargetsPublisher) -> Self {
        Self {
            clock,
            states: Mutex::new(BTreeMap::new()),
            targets,
            pauses: watch::Sender::new(Vec::new()),
            resumes: watch::Sender::new(Vec::new()),
            refuses: Mutex::new(false),
            refuses_resumes: Mutex::new(false),
            pauses_settle: watch::Sender::new(true),
            resumes_settle: watch::Sender::new(true),
            panics: Mutex::new(false),
            reports_paused: Mutex::new(false),
            status_observers: Mutex::new(Vec::new()),
        }
    }

    /// Sets the desired state of every deployment in `deployment_ids`, keeping its observed
    /// status. A changed intent is a new generation its node hasn't confirmed a stop of.
    pub(crate) fn set_all<'a>(
        &self,
        deployment_ids: impl IntoIterator<Item = &'a str>,
        desired: ModelDeploymentDesiredState,
    ) {
        let mut states = self.states.lock().expect("states");
        for deployment_id in deployment_ids {
            states
                .entry(deployment_id.to_owned())
                .and_modify(|state| {
                    if state.desired != desired {
                        state.desired = desired;
                        state.stopped = false;
                    }
                })
                .or_insert(DeploymentState {
                    desired,
                    status: ModelDeploymentStatus::Unspecified,
                    stopped: false,
                });
        }
    }

    /// Sets the observed status of `deployment_id` and tells status observers, as a node report
    /// would: a reported failure, or a reported pause of a paused deployment, confirms its stop.
    pub(crate) fn set_status(&self, deployment_id: &str, status: ModelDeploymentStatus) {
        if let Some(state) = self.states.lock().expect("states").get_mut(deployment_id) {
            state.status = status;
            state.stopped = match status {
                ModelDeploymentStatus::Failed => true,
                ModelDeploymentStatus::Paused => {
                    state.desired == ModelDeploymentDesiredState::Paused
                }
                _ => false,
            };
        }
        self.notify_status_observers();
    }

    /// Makes `deployment_id`'s node silent: its status reads unavailable, and a stop the node
    /// confirmed stays confirmed.
    pub(crate) fn silence(&self, deployment_id: &str) {
        if let Some(state) = self.states.lock().expect("states").get_mut(deployment_id) {
            state.status = ModelDeploymentStatus::Unavailable;
        }
        self.notify_status_observers();
    }

    /// Removes `deployment_id`, as a finished teardown does.
    pub(crate) fn remove(&self, deployment_id: &str) {
        self.states.lock().expect("states").remove(deployment_id);
    }

    /// The desired state of `deployment_id`.
    pub(crate) fn desired(&self, deployment_id: &str) -> Option<ModelDeploymentDesiredState> {
        self.states
            .lock()
            .expect("states")
            .get(deployment_id)
            .map(|state| state.desired)
    }

    /// Makes later pause requests be refused or accepted.
    pub(crate) fn refuse_pauses(&self, refuses: bool) {
        *self.refuses.lock().expect("refusal") = refuses;
    }

    /// Makes later resume requests be refused or accepted.
    pub(crate) fn refuse_resumes(&self, refuses: bool) {
        *self.refuses_resumes.lock().expect("refusal") = refuses;
    }

    /// Makes pause requests settle only once `settle` opens again; they are recorded at once.
    pub(crate) fn settle_pauses(&self, settle: bool) {
        self.pauses_settle.send_replace(settle);
    }

    /// Makes resume requests settle only once `settle` opens again; they are recorded at once.
    pub(crate) fn settle_resumes(&self, settle: bool) {
        self.resumes_settle.send_replace(settle);
    }

    /// Makes later accepted pauses also report the deployment paused at once.
    pub(crate) fn report_paused(&self, reports: bool) {
        *self.reports_paused.lock().expect("reports paused") = reports;
    }

    /// Makes later pause and resume requests panic once recorded.
    pub(crate) fn panic_requests(&self, panics: bool) {
        *self.panics.lock().expect("panics") = panics;
    }

    /// Every pause request so far.
    pub(crate) fn pauses(&self) -> Vec<(String, Instant)> {
        self.pauses.borrow().clone()
    }

    /// Every resume request so far.
    pub(crate) fn resumes(&self) -> Vec<(String, Instant)> {
        self.resumes.borrow().clone()
    }

    /// Waits until `count` pauses were requested and returns them.
    pub(crate) async fn until_pauses(&self, count: usize) -> Vec<(String, Instant)> {
        until_recorded(&self.pauses, count, "pauses").await
    }

    /// Waits until `count` resumes were requested and returns them.
    pub(crate) async fn until_resumes(&self, count: usize) -> Vec<(String, Instant)> {
        until_recorded(&self.resumes, count, "resumes").await
    }

    fn notify_status_observers(&self) {
        let observers = self.status_observers.lock().expect("observers").clone();
        for observer in observers {
            observer();
        }
    }

    /// Withdraws `deployment_id`'s serving target, keeping every other one.
    fn withdraw(&self, deployment_id: &str) {
        let remaining = self
            .targets
            .source()
            .snapshot()
            .targets
            .into_iter()
            .filter(|target| target.deployment_id().0 != deployment_id)
            .collect();
        self.targets.publish(remaining);
    }
}

impl DeploymentLifecycle for FakeLifecycle {
    fn deployment_states(
        &self,
    ) -> Result<BTreeMap<ModelDeploymentId, DeploymentState>, LifecycleError> {
        Ok(self
            .states
            .lock()
            .expect("states")
            .iter()
            .map(|(deployment_id, state)| (ModelDeploymentId(deployment_id.clone()), *state))
            .collect())
    }

    fn pause<'a>(
        &'a self,
        deployment_id: &'a ModelDeploymentId,
    ) -> BoxFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            let deployment_id = deployment_id.as_str();
            self.pauses
                .send_modify(|pauses| pauses.push((deployment_id.to_owned(), self.clock.now())));
            settle(&self.pauses_settle, &self.panics).await;
            if *self.refuses.lock().expect("refusal") {
                return Err(LifecycleError::Controller(
                    ModelLifecycleError::FailedPrecondition,
                ));
            }
            self.set_all([deployment_id], ModelDeploymentDesiredState::Paused);
            self.withdraw(deployment_id);
            if *self.reports_paused.lock().expect("reports paused") {
                self.set_status(deployment_id, ModelDeploymentStatus::Paused);
            }
            Ok(())
        })
    }

    fn resume<'a>(
        &'a self,
        deployment_id: &'a ModelDeploymentId,
    ) -> BoxFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            let deployment_id = deployment_id.as_str();
            self.resumes
                .send_modify(|resumes| resumes.push((deployment_id.to_owned(), self.clock.now())));
            settle(&self.resumes_settle, &self.panics).await;
            let refused = *self.refuses_resumes.lock().expect("refusal");
            if !refused {
                self.set_all([deployment_id], ModelDeploymentDesiredState::Present);
            }
            if refused {
                return Err(LifecycleError::Controller(
                    ModelLifecycleError::FailedPrecondition,
                ));
            }
            Ok(())
        })
    }

    fn register_status_observer(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        self.status_observers
            .lock()
            .expect("observers")
            .push(observer);
    }
}

/// Waits until `gate` lets a recorded request settle, then panics when `panics` is set.
async fn settle(gate: &watch::Sender<bool>, panics: &Mutex<bool>) {
    gate.subscribe()
        .wait_for(|settle| *settle)
        .await
        .expect("settlement gate retained");
    assert!(
        !*panics.lock().expect("panics"),
        "lifecycle request panics as the test asked"
    );
}

/// Waits until `record` holds `count` requests and returns them.
async fn until_recorded(
    record: &watch::Sender<Vec<(String, Instant)>>,
    count: usize,
    name: &str,
) -> Vec<(String, Instant)> {
    let mut requests = record.subscribe();
    let reached = tokio::time::timeout(
        PROGRESS_DEADLINE,
        requests.wait_for(|requests| requests.len() >= count),
    )
    .await
    .map(|requests| requests.expect("request record").clone());
    reached.unwrap_or_else(|_| panic!("{count} {name} requested, saw {:?}", record.borrow()))
}

fn upstream_deployment() -> ModelDeploymentDeclaration {
    ModelDeploymentDeclaration {
        model_deployment_id: UPSTREAM_DEPLOYMENT.to_owned(),
        desired_state: ModelDeploymentDesiredState::Present as i32,
        lifecycle_generation: 1,
        lifecycle_transition: ModelDeploymentLifecycleTransition::Create as i32,
        snapshot: Some(ModelDeploymentSnapshot {
            source: Some(Source::Upstream(UpstreamModelDeploymentSnapshot {
                upstream_model_template: Some(UpstreamModelTemplate {
                    upstream_model_template_id: "openai-compatible".to_owned(),
                    display_name: "OpenAI-compatible".to_owned(),
                    wire_protocol: UpstreamWireProtocol::OpenaiCompatible as i32,
                }),
            })),
        }),
        upstream_desired_configuration: Some(UpstreamModelDesiredConfiguration {
            upstream_model_id: "gpt-4o".to_owned(),
            api_key: "test-key".to_owned(),
            input_capabilities: Some(UpstreamModelInputCapabilities {
                supports_text: true,
                supports_image: false,
            }),
            endpoint: Some(OpenAiCompatibleEndpointConfiguration {
                base_url: "https://example.test/v1".to_owned(),
                allow_insecure_http: false,
                tailcat_address: String::new(),
            }),
            boundary: Some(UpstreamModelBoundary {
                locality: UpstreamModelLocality::PublicExternal as i32,
                trust_domain: "example.test".to_owned(),
                data_egress_class: UpstreamModelDataEgressClass::PublicInternet as i32,
            }),
        }),
        ..Default::default()
    }
}
