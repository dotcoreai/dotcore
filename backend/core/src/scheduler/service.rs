//! The model scheduler's rule ownership, and its `SchedulingRuleService` management adapter.
//!
//! The scheduler keeps the site's rules in memory, synchronized with every accepted site change,
//! and answers reads with each target's live status, including the wakes in progress and the
//! requests waiting on them. Rule changes go through the site store and wake the scheduler's
//! decision task, so a new idle time applies at once.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, RwLock},
    time::SystemTime,
};

use dotcore_domain::{clock::Clock, timing::SchedulingTiming};
use dotcore_proto::dotcore::{
    model::v1::ModelDeploymentDesiredState,
    scheduling::v1::{
        CreateSchedulingRuleRequest, CreateSchedulingRuleResponse, DeleteSchedulingRuleRequest,
        DeleteSchedulingRuleResponse, GetSchedulingRuleRequest, GetSchedulingRuleResponse,
        ListSchedulingRulesRequest, ListSchedulingRulesResponse, ReplaceSchedulingRuleRequest,
        ReplaceSchedulingRuleResponse, SchedulingRule, SchedulingRuleMemberStatus,
        SchedulingRuleView, create_scheduling_rule_request, replace_scheduling_rule_request,
        scheduling_rule::Kind,
        scheduling_rule_service_server::{
            SchedulingRuleService as SchedulingRuleServiceContract, SchedulingRuleServiceServer,
        },
    },
};
use dotcore_site::repository::SiteRepository;
use tokio::{sync::Notify, time::Instant};
use tonic::{Request, Response, Status};
use tracing::{error, info, warn};

use super::{
    SchedulerCapacity,
    decision::SchedulerTask,
    idle::pause_deadline,
    lifecycle::{DeploymentLifecycle, DeploymentState},
    policy::SchedulingPolicy,
    repository::{SchedulingRuleError, SchedulingRuleRepository},
    wake::{WakeBoard, WakeInbox, WakeReceivers},
};
use crate::{
    model::controller::serving_targets::ServingTargetsSource,
    router::activity::{ActivityTracker, CloseOwner},
};

/// The model scheduler: owner of scheduling rules and of every automatic pause and wake
/// decision.
///
/// Clones share one state. Reads come from memory; changes go through the site store.
#[derive(Clone)]
pub(crate) struct ModelScheduler {
    shared: Arc<SchedulerShared>,
}

impl ModelScheduler {
    /// Builds the scheduler over the site's rules, following rule and site changes, the serving
    /// targets' readiness, deployment state changes and the router's wake signals from `wakes`,
    /// and reading memory `capacity` to plan swaps. Idle time counts from now at the earliest.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is one owner's interface the scheduler depends on"
    )]
    pub(crate) fn new(
        site: SiteRepository,
        serving_targets: &ServingTargetsSource,
        activity: ActivityTracker,
        wakes: WakeInbox,
        lifecycle: Arc<dyn DeploymentLifecycle>,
        capacity: Arc<dyn SchedulerCapacity>,
        clock: Arc<dyn Clock>,
        timing: SchedulingTiming,
    ) -> Result<Self, SchedulingRuleError> {
        let repository = SchedulingRuleRepository::new(site);
        let shared = Arc::new(SchedulerShared {
            rules: RwLock::new(Arc::new(ResolvedRules::new(repository.rules()?))),
            repository,
            activity,
            wakes: wakes.board,
            signals: Mutex::new(Some(wakes.receivers)),
            lifecycle,
            capacity,
            started: clock.now(),
            clock,
            timing,
            changes: Notify::new(),
        });

        let observed = Arc::downgrade(&shared);
        shared.repository.observe_changes(move |site| {
            if let Some(shared) = observed.upgrade() {
                shared.publish_rules(&site.scheduling_rules);
                // A teardown or a pause by hand ends a wake in progress and changes which
                // deployments are wakeable.
                shared.changes.notify_one();
            }
        });
        let observed = Arc::downgrade(&shared);
        serving_targets.register_change_observer(Arc::new(move || {
            if let Some(shared) = observed.upgrade() {
                shared.changes.notify_one();
            }
        }));
        // A swap waits for the members it pauses to report paused or failed.
        let observed = Arc::downgrade(&shared);
        shared.lifecycle.register_status_observer(Arc::new(move || {
            if let Some(shared) = observed.upgrade() {
                shared.changes.notify_one();
            }
        }));
        Ok(Self { shared })
    }

    /// Starts the decision task that pauses idle deployments and wakes sleeping ones; it stops
    /// when the returned task drops. Only the first task started receives wake signals.
    pub(crate) fn start(&self) -> SchedulerTask {
        let signals = self
            .shared
            .signals
            .lock()
            .unwrap_or_else(|value| value.into_inner())
            .take()
            .unwrap_or_else(WakeReceivers::closed);
        SchedulerTask::start(Arc::clone(&self.shared), signals)
    }

    /// Lists every rule with its members' live status, sorted by display name, then identity.
    pub(crate) fn list(&self) -> Result<Vec<SchedulingRuleView>, SchedulingRuleError> {
        let rules = self.shared.rules();
        let mut sorted = rules.declared.iter().collect::<Vec<_>>();
        sorted.sort_by(|left, right| {
            (&left.display_name, &left.scheduling_rule_id)
                .cmp(&(&right.display_name, &right.scheduling_rule_id))
        });
        let status = self.status_reader(&rules)?;
        Ok(sorted.into_iter().map(|rule| status.view(rule)).collect())
    }

    /// Gets one rule with its members' live status.
    pub(crate) fn get(&self, rule_id: &str) -> Result<SchedulingRuleView, SchedulingRuleError> {
        let rules = self.shared.rules();
        let rule = rules
            .declared
            .iter()
            .find(|rule| rule.scheduling_rule_id == rule_id)
            .ok_or_else(|| SchedulingRuleError::NotFound(rule_id.to_owned()))?;
        Ok(self.status_reader(&rules)?.view(rule))
    }

    /// Creates one rule and returns it at generation one.
    pub(crate) fn create(
        &self,
        request: CreateSchedulingRuleRequest,
    ) -> Result<SchedulingRuleView, SchedulingRuleError> {
        let kind = request.kind.map(|kind| match kind {
            create_scheduling_rule_request::Kind::Idle(idle) => Kind::Idle(idle),
            create_scheduling_rule_request::Kind::SwapGroup(swap) => Kind::SwapGroup(swap),
        });
        let result =
            self.shared
                .repository
                .create(request.display_name, request.model_deployment_ids, kind);
        self.accepted("create", result)
    }

    /// Replaces one rule at its exact generation and returns it at the next one.
    pub(crate) fn replace(
        &self,
        request: ReplaceSchedulingRuleRequest,
    ) -> Result<SchedulingRuleView, SchedulingRuleError> {
        let kind = request.kind.map(|kind| match kind {
            replace_scheduling_rule_request::Kind::Idle(idle) => Kind::Idle(idle),
            replace_scheduling_rule_request::Kind::SwapGroup(swap) => Kind::SwapGroup(swap),
        });
        let result = self.shared.repository.replace(
            &request.scheduling_rule_id,
            request.expected_generation,
            request.display_name,
            request.model_deployment_ids,
            kind,
        );
        self.accepted("replace", result)
    }

    /// Deletes one rule at its exact generation.
    pub(crate) fn delete(
        &self,
        request: DeleteSchedulingRuleRequest,
    ) -> Result<(), SchedulingRuleError> {
        let result = self
            .shared
            .repository
            .delete(&request.scheduling_rule_id, request.expected_generation);
        match &result {
            Ok(()) => info!(
                event_kind = "scheduling_rule_mutation_accepted",
                operation = "delete",
                rule_id = %request.scheduling_rule_id,
                "scheduling rule mutation accepted",
            ),
            Err(error) => log_mutation_error("delete", error),
        }
        result
    }

    /// Logs a create or replace outcome and projects the accepted rule.
    fn accepted(
        &self,
        operation: &'static str,
        result: Result<SchedulingRule, SchedulingRuleError>,
    ) -> Result<SchedulingRuleView, SchedulingRuleError> {
        let rule = result.inspect_err(|error| log_mutation_error(operation, error))?;
        info!(
            event_kind = "scheduling_rule_mutation_accepted",
            operation,
            rule_id = %rule.scheduling_rule_id,
            generation = rule.generation,
            member_count = rule.model_deployment_ids.len(),
            "scheduling rule mutation accepted",
        );
        Ok(self.status_reader(&self.shared.rules())?.view(&rule))
    }

    /// Reads what member status needs once, for every view of one read.
    fn status_reader<'a>(
        &'a self,
        rules: &'a ResolvedRules,
    ) -> Result<MemberStatusReader<'a>, SchedulingRuleError> {
        let states = self
            .shared
            .lifecycle
            .deployment_states()
            .map_err(SchedulingRuleError::Lifecycle)?;
        Ok(MemberStatusReader {
            shared: &self.shared,
            policy: &rules.policy,
            states,
            now: self.shared.clock.now(),
            wall_now: self.shared.clock.wall_now(),
        })
    }
}

/// Management API adapter for the model scheduler's rules.
#[derive(Clone)]
pub(crate) struct SchedulingRuleService {
    scheduler: ModelScheduler,
}

impl SchedulingRuleService {
    pub(crate) fn new(scheduler: ModelScheduler) -> Self {
        Self { scheduler }
    }

    /// Wraps the service for route assembly.
    pub(crate) fn into_server(self) -> SchedulingRuleServiceServer<Self> {
        SchedulingRuleServiceServer::new(self)
    }
}

#[tonic::async_trait]
impl SchedulingRuleServiceContract for SchedulingRuleService {
    async fn list_scheduling_rules(
        &self,
        _request: Request<ListSchedulingRulesRequest>,
    ) -> Result<Response<ListSchedulingRulesResponse>, Status> {
        self.scheduler
            .list()
            .map(|rules| Response::new(ListSchedulingRulesResponse { rules }))
            .map_err(status)
    }

    async fn get_scheduling_rule(
        &self,
        request: Request<GetSchedulingRuleRequest>,
    ) -> Result<Response<GetSchedulingRuleResponse>, Status> {
        self.scheduler
            .get(&request.into_inner().scheduling_rule_id)
            .map(|rule| Response::new(GetSchedulingRuleResponse { rule: Some(rule) }))
            .map_err(status)
    }

    async fn create_scheduling_rule(
        &self,
        request: Request<CreateSchedulingRuleRequest>,
    ) -> Result<Response<CreateSchedulingRuleResponse>, Status> {
        self.scheduler
            .create(request.into_inner())
            .map(|rule| Response::new(CreateSchedulingRuleResponse { rule: Some(rule) }))
            .map_err(status)
    }

    async fn replace_scheduling_rule(
        &self,
        request: Request<ReplaceSchedulingRuleRequest>,
    ) -> Result<Response<ReplaceSchedulingRuleResponse>, Status> {
        self.scheduler
            .replace(request.into_inner())
            .map(|rule| Response::new(ReplaceSchedulingRuleResponse { rule: Some(rule) }))
            .map_err(status)
    }

    async fn delete_scheduling_rule(
        &self,
        request: Request<DeleteSchedulingRuleRequest>,
    ) -> Result<Response<DeleteSchedulingRuleResponse>, Status> {
        self.scheduler
            .delete(request.into_inner())
            .map(|()| Response::new(DeleteSchedulingRuleResponse {}))
            .map_err(status)
    }
}

/// State the scheduler's reads, mutations and decision task share.
pub(super) struct SchedulerShared {
    repository: SchedulingRuleRepository,

    /// The site's rules and their policy, replaced whole on every accepted change.
    rules: RwLock<Arc<ResolvedRules>>,

    pub(super) activity: ActivityTracker,

    /// What is waking and how many requests wait, shared with the router's wake handles.
    pub(super) wakes: Arc<WakeBoard>,

    /// Wake signals from the router, until the decision task takes them.
    signals: Mutex<Option<WakeReceivers>>,

    pub(super) lifecycle: Arc<dyn DeploymentLifecycle>,

    /// Memory capacity, read to plan which swap group members pause.
    pub(super) capacity: Arc<dyn SchedulerCapacity>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) timing: SchedulingTiming,

    /// When the scheduler started; idle time never counts from before it.
    pub(super) started: Instant,

    /// Signalled when the rules, the site, the serving targets or a deployment's observed state
    /// change, so the decision task decides again.
    pub(super) changes: Notify,
}

impl SchedulerShared {
    /// Returns the current rules and their policy.
    pub(super) fn rules(&self) -> Arc<ResolvedRules> {
        Arc::clone(&self.rules.read().unwrap_or_else(|value| value.into_inner()))
    }

    /// Replaces the rules and resolves their policy when they changed, and wakes the decision
    /// task.
    fn publish_rules(&self, rules: &[SchedulingRule]) {
        let mut current = self
            .rules
            .write()
            .unwrap_or_else(|value| value.into_inner());
        if current.declared != rules {
            *current = Arc::new(ResolvedRules::new(rules.to_vec()));
            self.changes.notify_one();
        }
    }
}

/// The site's rules with the policy they resolve to, so every read of one sees both alike.
pub(super) struct ResolvedRules {
    /// The rules as declared, in site order.
    pub(super) declared: Vec<SchedulingRule>,

    /// What the rules ask of each deployment they target.
    pub(super) policy: SchedulingPolicy,
}

impl ResolvedRules {
    fn new(declared: Vec<SchedulingRule>) -> Self {
        let policy = SchedulingPolicy::resolve(&declared);
        Self { declared, policy }
    }
}

/// Projects rules with their members' live status from one read of deployment states.
struct MemberStatusReader<'a> {
    shared: &'a SchedulerShared,
    policy: &'a SchedulingPolicy,
    states: BTreeMap<String, DeploymentState>,
    now: Instant,
    wall_now: SystemTime,
}

impl MemberStatusReader<'_> {
    fn view(&self, rule: &SchedulingRule) -> SchedulingRuleView {
        SchedulingRuleView {
            rule: Some(rule.clone()),
            members: rule
                .model_deployment_ids
                .iter()
                .map(|deployment_id| self.member(deployment_id))
                .collect(),
        }
    }

    fn member(&self, deployment_id: &str) -> SchedulingRuleMemberStatus {
        let desired = self
            .states
            .get(deployment_id)
            .map(|state| state.desired)
            .unwrap_or(ModelDeploymentDesiredState::Unspecified);
        let activity = self.shared.activity.activity(deployment_id);
        let pauses_at = self
            .policy
            .idle_time(deployment_id)
            .filter(|_| desired == ModelDeploymentDesiredState::Present)
            .and_then(|idle_time| pause_deadline(&activity, idle_time, self.shared.started))
            .map(|deadline| crate::metrics::timestamp(self.wall_time(deadline)));
        SchedulingRuleMemberStatus {
            model_deployment_id: deployment_id.to_owned(),
            sleeping: desired == ModelDeploymentDesiredState::Paused
                && self.policy.wakes_on_request(deployment_id),
            waking: self.shared.wakes.is_waking(deployment_id),
            waiting_requests: u32::try_from(self.shared.wakes.waiting(deployment_id))
                .unwrap_or(u32::MAX),
            pauses_at,
            draining: desired == ModelDeploymentDesiredState::Present
                && activity.closed_by.contains(&CloseOwner::Swap),
        }
    }

    /// The wall time at which the monotonic `deadline` falls.
    fn wall_time(&self, deadline: Instant) -> SystemTime {
        if deadline >= self.now {
            self.wall_now + (deadline - self.now)
        } else {
            self.wall_now - (self.now - deadline)
        }
    }
}

fn log_mutation_error(operation: &'static str, error: &SchedulingRuleError) {
    match error {
        SchedulingRuleError::Persistence(_)
        | SchedulingRuleError::Unavailable
        | SchedulingRuleError::Repository(_)
        | SchedulingRuleError::Lifecycle(_) => error!(
            event_kind = "scheduling_rule_mutation_failed",
            operation,
            error = %dotcore_domain::diagnostic::diagnostic_chain(error),
            "scheduling rule mutation failed",
        ),
        _ => warn!(
            event_kind = "scheduling_rule_mutation_rejected",
            operation,
            reason = %error,
            "scheduling rule mutation rejected",
        ),
    }
}

/// Projects a rule error as a transport status: refusals carry their actionable message, which
/// names only what the caller sent; failures carry a fixed message.
fn status(error: SchedulingRuleError) -> Status {
    match error {
        SchedulingRuleError::NotFound(_) => Status::not_found(error.to_string()),
        SchedulingRuleError::InvalidShape(_)
        | SchedulingRuleError::UnknownDeployment(_)
        | SchedulingRuleError::UpstreamDeployment(_)
        | SchedulingRuleError::MissingGeneration => Status::invalid_argument(error.to_string()),
        SchedulingRuleError::TearingDown(_)
        | SchedulingRuleError::AlreadyTargeted { .. }
        | SchedulingRuleError::StaleGeneration { .. } => {
            Status::failed_precondition(error.to_string())
        }
        SchedulingRuleError::Persistence(_) => Status::unavailable(
            "Scheduling rule change was accepted but site persistence failed; inspect current \
             state before retrying.",
        ),
        SchedulingRuleError::Unavailable => {
            Status::unavailable("Scheduling rule site store is unavailable")
        }
        SchedulingRuleError::Repository(_) => {
            Status::internal("Scheduling rule site repository failed")
        }
        SchedulingRuleError::Lifecycle(_) => {
            Status::unavailable("Model deployment states are unavailable")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use tonic::Code;

    use super::*;
    use crate::scheduler::test_support::{
        SchedulerFixture, UPSTREAM_DEPLOYMENT, idle_rule_request, idle_settings, swap_group_request,
    };

    #[tokio::test]
    async fn rules_are_replaced_and_deleted_only_at_the_generation_read() {
        let fixture = SchedulerFixture::new(&["model-a", "model-b"]);
        let service = SchedulingRuleService::new(fixture.scheduler());

        let created = create(
            &service,
            idle_rule_request("Night", &["model-a"], None, true),
        )
        .await
        .expect("created");
        assert_eq!(created.scheduling_rule_id, "rule-1");
        assert_eq!(created.generation, 1);

        let replaced = service
            .replace_scheduling_rule(Request::new(replace(&created, &["model-a", "model-b"], 1)))
            .await
            .expect("replaced")
            .into_inner()
            .rule
            .and_then(|view| view.rule)
            .expect("rule");
        assert_eq!(replaced.generation, 2);
        assert_eq!(replaced.model_deployment_ids, ["model-a", "model-b"]);

        let stale = service
            .replace_scheduling_rule(Request::new(replace(&created, &["model-a"], 1)))
            .await
            .expect_err("stale replace");
        assert_eq!(stale.code(), Code::FailedPrecondition);
        assert_eq!(
            stale.message(),
            "scheduling rule \"rule-1\" is at generation 2, not 1; read it again and retry"
        );
        let stale_delete = service
            .delete_scheduling_rule(Request::new(DeleteSchedulingRuleRequest {
                scheduling_rule_id: "rule-1".to_owned(),
                expected_generation: 1,
            }))
            .await
            .expect_err("stale delete");
        assert_eq!(stale_delete.code(), Code::FailedPrecondition);
        assert_eq!(list(&service).await, [replaced]);

        service
            .delete_scheduling_rule(Request::new(DeleteSchedulingRuleRequest {
                scheduling_rule_id: "rule-1".to_owned(),
                expected_generation: 2,
            }))
            .await
            .expect("deleted");
        let missing = service
            .get_scheduling_rule(Request::new(GetSchedulingRuleRequest {
                scheduling_rule_id: "rule-1".to_owned(),
            }))
            .await
            .expect_err("deleted rule");
        assert_eq!(missing.code(), Code::NotFound);
        assert_eq!(list(&service).await, []);

        let next = create(
            &service,
            idle_rule_request("Again", &["model-a"], None, true),
        )
        .await
        .expect("created");
        assert_eq!(next.scheduling_rule_id, "rule-2");
    }

    #[tokio::test]
    async fn invalid_rules_are_refused_with_actionable_errors() {
        let fixture = SchedulerFixture::new(&["model-a", "model-b"]);
        let service = SchedulingRuleService::new(fixture.scheduler());
        let existing = create(&service, idle_rule_request("Day", &["model-a"], None, true))
            .await
            .expect("created");
        let other = create(
            &service,
            idle_rule_request("Other", &["model-b"], None, true),
        )
        .await
        .expect("created");
        let minute = Some(Duration::from_secs(60));
        let cases = [
            (
                idle_rule_request("Unknown", &["missing"], minute, true),
                Code::InvalidArgument,
                "model deployment \"missing\" does not exist; target an existing local model \
                 deployment",
            ),
            (
                idle_rule_request("Upstream", &[UPSTREAM_DEPLOYMENT], minute, true),
                Code::InvalidArgument,
                "model deployment \"upstream-model\" is an upstream deployment; scheduling rules \
                 target local model deployments only",
            ),
            (
                idle_rule_request("Zero", &["model-b"], Some(Duration::ZERO), true),
                Code::InvalidArgument,
                "idle rule idle time must be positive",
            ),
            (
                idle_rule_request("Nothing", &["model-b"], None, false),
                Code::InvalidArgument,
                "idle rule must pause after an idle time, wake on request, or both",
            ),
            (
                idle_rule_request("Twice", &["model-a"], minute, true),
                Code::FailedPrecondition,
                "model deployment \"model-a\" is already targeted by idle rule \"rule-1\"; remove \
                 it from that rule first",
            ),
        ];

        for (request, code, message) in cases {
            let name = request.display_name.clone();
            let status = create(&service, request).await.expect_err(&name);
            assert_eq!((status.code(), status.message()), (code, message), "{name}");
        }
        let taken = service
            .replace_scheduling_rule(Request::new(replace(&other, &["model-b", "model-a"], 1)))
            .await
            .expect_err("deployment in another idle rule");
        assert_eq!(taken.code(), Code::FailedPrecondition);
        assert_eq!(
            taken.message(),
            "model deployment \"model-a\" is already targeted by idle rule \"rule-1\"; remove it \
             from that rule first"
        );
        assert_eq!(list(&service).await, [existing, other]);
    }

    #[tokio::test]
    async fn a_deployment_joins_at_most_one_rule_of_each_kind() {
        let fixture = SchedulerFixture::new(&["model-a", "model-b", "model-c"]);
        let service = SchedulingRuleService::new(fixture.scheduler());
        let idle = create(
            &service,
            idle_rule_request("Idle", &["model-a"], None, true),
        )
        .await
        .expect("idle rule");
        let group = create(
            &service,
            swap_group_request("Group", &["model-a", "model-b"], true),
        )
        .await
        .expect("swap group beside an idle rule");

        let twice = create(
            &service,
            swap_group_request("Twice", &["model-c", "model-b"], false),
        )
        .await
        .expect_err("deployment in two swap groups");
        assert_eq!(
            (twice.code(), twice.message()),
            (
                Code::FailedPrecondition,
                "model deployment \"model-b\" is already targeted by swap group \"rule-2\"; \
                 remove it from that rule first"
            )
        );
        let unknown = create(
            &service,
            CreateSchedulingRuleRequest {
                kind: Some(create_scheduling_rule_request::Kind::SwapGroup(
                    dotcore_proto::dotcore::scheduling::v1::SwapGroupRule { background_wake: 9 },
                )),
                ..swap_group_request("Unknown", &["model-c"], false)
            },
        )
        .await
        .expect_err("unknown background wake");
        assert_eq!(
            (unknown.code(), unknown.message()),
            (
                Code::InvalidArgument,
                "swap group background wake 9 is unknown"
            )
        );
        assert_eq!(list(&service).await, [group, idle]);
    }

    #[tokio::test]
    async fn member_status_shows_sleeping_members_and_when_ready_ones_pause() {
        let fixture = SchedulerFixture::new(&["ready", "paused", "starting", "paused-no-wake"]);
        fixture.ready(&["ready"]);
        fixture.lifecycle.set_all(
            ["paused", "paused-no-wake"],
            ModelDeploymentDesiredState::Paused,
        );
        let scheduler = fixture.scheduler();
        let minute = Duration::from_secs(60);
        scheduler
            .create(idle_rule_request(
                "Wakes",
                &["ready", "paused", "starting"],
                Some(minute),
                true,
            ))
            .expect("rule");
        scheduler
            .create(idle_rule_request(
                "Pauses only",
                &["paused-no-wake"],
                Some(minute),
                false,
            ))
            .expect("rule");

        let members = scheduler
            .list()
            .expect("rules")
            .into_iter()
            .flat_map(|view| view.members)
            .collect::<Vec<_>>();

        let member = |id: &str, sleeping, pauses_at: Option<u64>| SchedulingRuleMemberStatus {
            model_deployment_id: id.to_owned(),
            sleeping,
            waking: false,
            waiting_requests: 0,
            pauses_at: pauses_at.map(|seconds| {
                crate::metrics::timestamp(UNIX_EPOCH + Duration::from_secs(seconds))
            }),
            draining: false,
        };
        assert_eq!(
            fixture.clock.wall_now(),
            UNIX_EPOCH + Duration::from_secs(1_000)
        );
        assert_eq!(
            members,
            [
                member("paused-no-wake", false, None),
                member("ready", false, Some(1_060)),
                member("paused", true, None),
                member("starting", false, None),
            ]
        );
    }

    async fn create(
        service: &SchedulingRuleService,
        request: CreateSchedulingRuleRequest,
    ) -> Result<SchedulingRule, Status> {
        service
            .create_scheduling_rule(Request::new(request))
            .await
            .map(|response| {
                response
                    .into_inner()
                    .rule
                    .and_then(|view| view.rule)
                    .expect("rule")
            })
    }

    async fn list(service: &SchedulingRuleService) -> Vec<SchedulingRule> {
        service
            .list_scheduling_rules(Request::new(ListSchedulingRulesRequest {}))
            .await
            .expect("rules")
            .into_inner()
            .rules
            .into_iter()
            .filter_map(|view| view.rule)
            .collect()
    }

    fn replace(
        rule: &SchedulingRule,
        targets: &[&str],
        expected_generation: u64,
    ) -> ReplaceSchedulingRuleRequest {
        ReplaceSchedulingRuleRequest {
            scheduling_rule_id: rule.scheduling_rule_id.clone(),
            expected_generation,
            display_name: rule.display_name.clone(),
            model_deployment_ids: targets.iter().map(|id| (*id).to_owned()).collect(),
            kind: Some(replace_scheduling_rule_request::Kind::Idle(idle_settings(
                None, true,
            ))),
        }
    }
}
