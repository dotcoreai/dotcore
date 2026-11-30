//! A model scheduler over a real site store, a fake lifecycle and upstream serving targets that
//! stand in for ready deployments, on a virtual clock.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};

use dotcore_domain::{
    clock::{Clock, VirtualClock},
    timing::Timing,
};
use dotcore_proto::{
    dotcore::{
        catalog::v1::{
            UpstreamModelBoundary, UpstreamModelDataEgressClass, UpstreamModelLocality,
            UpstreamModelTemplate, UpstreamWireProtocol,
        },
        model::v1::{
            ModelDeploymentDeclaration, ModelDeploymentDesiredState,
            ModelDeploymentLifecycleTransition, ModelDeploymentSnapshot,
            OpenAiCompatibleEndpointConfiguration, UpstreamModelDeploymentSnapshot,
            UpstreamModelDesiredConfiguration, UpstreamModelInputCapabilities,
            model_deployment_snapshot::Source,
        },
        scheduling::v1::{CreateSchedulingRuleRequest, IdleRule, create_scheduling_rule_request},
    },
    google::protobuf,
};
use dotcore_site::repository::SiteRepository;
use futures_util::future::BoxFuture;
use tokio::{sync::watch, time::Instant};

use super::{
    ModelScheduler,
    lifecycle::{DeploymentLifecycle, DeploymentState, LifecycleError},
};
use crate::{
    model::controller::{
        ModelLifecycleError,
        serving_targets::{ServingTarget, ServingTargetsPublisher, upstream_target_for_test},
    },
    router::activity::ActivityTracker,
};

/// The upstream deployment every fixture site declares, which rules can't target.
pub(crate) const UPSTREAM_DEPLOYMENT: &str = "upstream-model";

/// Real-time bound on progress a test waits for; never reached when the scheduler works.
const PROGRESS_DEADLINE: Duration = Duration::from_secs(10);

/// A site with local deployments and one upstream deployment, and what a scheduler over it reads.
pub(crate) struct SchedulerFixture {
    pub(crate) clock: VirtualClock,
    pub(crate) activity: ActivityTracker,
    pub(crate) lifecycle: Arc<FakeLifecycle>,
    pub(crate) site: SiteRepository,
    publisher: ServingTargetsPublisher,
    _directory: tempfile::TempDir,
}

impl SchedulerFixture {
    /// A fixture whose site declares `local` deployments, all running by intent and none ready.
    pub(crate) fn new(local: &[&str]) -> Self {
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
        let lifecycle = Arc::new(FakeLifecycle::new(clock.clone()));
        lifecycle.set_all(
            local.iter().copied().chain([UPSTREAM_DEPLOYMENT]),
            ModelDeploymentDesiredState::Present,
        );
        Self {
            clock,
            activity,
            lifecycle,
            site,
            publisher,
            _directory: directory,
        }
    }

    /// A scheduler over this fixture on the test timing, starting now.
    pub(crate) fn scheduler(&self) -> ModelScheduler {
        ModelScheduler::new(
            self.site.clone(),
            &self.publisher.source(),
            self.activity.clone(),
            Arc::clone(&self.lifecycle) as Arc<dyn DeploymentLifecycle>,
            Arc::new(self.clock.clone()),
            Timing::test().scheduling,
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

/// Lifecycle that keeps desired states in memory and records each pause it is asked for.
pub(crate) struct FakeLifecycle {
    clock: VirtualClock,
    states: Mutex<BTreeMap<String, DeploymentState>>,

    /// Every pause request, refused or not, with the deployment and when it was asked.
    pauses: watch::Sender<Vec<(String, Instant)>>,

    /// Whether pause requests are refused.
    refuses: Mutex<bool>,
}

impl FakeLifecycle {
    fn new(clock: VirtualClock) -> Self {
        Self {
            clock,
            states: Mutex::new(BTreeMap::new()),
            pauses: watch::Sender::new(Vec::new()),
            refuses: Mutex::new(false),
        }
    }

    /// Sets the desired state of every deployment in `deployment_ids`.
    pub(crate) fn set_all<'a>(
        &self,
        deployment_ids: impl IntoIterator<Item = &'a str>,
        desired: ModelDeploymentDesiredState,
    ) {
        let mut states = self.states.lock().expect("states");
        for deployment_id in deployment_ids {
            states.insert(deployment_id.to_owned(), DeploymentState { desired });
        }
    }

    /// Makes later pause requests be refused or accepted.
    pub(crate) fn refuse_pauses(&self, refuses: bool) {
        *self.refuses.lock().expect("refusal") = refuses;
    }

    /// Every pause request so far.
    pub(crate) fn pauses(&self) -> Vec<(String, Instant)> {
        self.pauses.borrow().clone()
    }

    /// Waits until `count` pauses were requested and returns them.
    pub(crate) async fn until_pauses(&self, count: usize) -> Vec<(String, Instant)> {
        let mut pauses = self.pauses.subscribe();
        let reached = tokio::time::timeout(
            PROGRESS_DEADLINE,
            pauses.wait_for(|pauses| pauses.len() >= count),
        )
        .await
        .map(|pauses| pauses.expect("pause record").clone());
        reached.unwrap_or_else(|_| panic!("{count} pauses requested, saw {:?}", self.pauses()))
    }
}

impl DeploymentLifecycle for FakeLifecycle {
    fn deployment_states(&self) -> Result<BTreeMap<String, DeploymentState>, LifecycleError> {
        Ok(self.states.lock().expect("states").clone())
    }

    fn pause<'a>(&'a self, deployment_id: &'a str) -> BoxFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            let refused = *self.refuses.lock().expect("refusal");
            if !refused {
                self.set_all([deployment_id], ModelDeploymentDesiredState::Paused);
            }
            self.pauses
                .send_modify(|pauses| pauses.push((deployment_id.to_owned(), self.clock.now())));
            if refused {
                return Err(LifecycleError(ModelLifecycleError::FailedPrecondition));
            }
            Ok(())
        })
    }

    fn resume<'a>(&'a self, deployment_id: &'a str) -> BoxFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            self.set_all([deployment_id], ModelDeploymentDesiredState::Present);
            Ok(())
        })
    }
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
