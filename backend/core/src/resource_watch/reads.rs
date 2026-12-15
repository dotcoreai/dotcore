//! Reads each watched resource kind from the component that owns it, answering exactly what that
//! owner's list read answers.
//!
//! Site reads take the node coordinator's lock, which is held across disk writes, so they run on
//! the blocking thread pool, as do the capacity component's node memory read, which reads the
//! node registry, and the model share read; model and application reads take their owner's operation lock, so a slow
//! mutation delays only that kind.

use std::sync::Arc;

use dotcore_proto::dotcore::{
    access::v1::ListModelSharesResponse, application::v1::ListApplicationDeploymentsResponse,
    inference::v1::ListRoutesResponse, model::v1::ListModelDeploymentsResponse,
    scheduling::v1::ListSchedulingRulesResponse, watch::v1::keyed_resource::Payload,
};
use dotcore_site::service::SiteService;
use futures_util::future::BoxFuture;

use super::hub::{ResourceRead, ResourceReadError, ResourceReads};
use crate::{
    access::AccessManager, application::ApplicationLifecycleController, capacity::NodeMemoryRead,
    model::lifecycle::ModelLifecycleController, route_manager::RouteManager,
    scheduler::ModelScheduler,
};

/// The reads of every resource kind from their owners: the site inventory and console settings,
/// the inference and apps controllers, the route manager, the model scheduler, the access
/// manager's model shares, and the capacity component's node memory.
pub(crate) fn owner_reads(
    site: Arc<SiteService>,
    models: Arc<dyn ModelLifecycleController>,
    applications: Arc<dyn ApplicationLifecycleController>,
    routes: RouteManager,
    scheduler: ModelScheduler,
    access: AccessManager,
    node_memory: Arc<NodeMemoryRead>,
) -> ResourceReads {
    ResourceReads {
        machines: Arc::new(BlockingRead::new({
            let site = Arc::clone(&site);
            move || site.machines().map(Payload::Machines)
        })),
        hardware_snapshots: Arc::new(BlockingRead::new({
            let site = Arc::clone(&site);
            move || site.hardware_snapshots().map(Payload::HardwareSnapshots)
        })),
        execution_targets: Arc::new(BlockingRead::new({
            let site = Arc::clone(&site);
            move || {
                site.configured_execution_targets()
                    .map(Payload::ExecutionTargets)
            }
        })),
        model_deployments: Arc::new(ModelDeploymentsRead(models)),
        application_deployments: Arc::new(ApplicationDeploymentsRead(applications)),
        routes: Arc::new(RoutesRead(routes)),
        scheduling_rules: Arc::new(SchedulingRulesRead(scheduler)),
        model_shares: Arc::new(BlockingRead::new(move || {
            access
                .list()
                .map(|shares| Payload::ModelShares(ListModelSharesResponse { shares }))
        })),
        node_memory: Arc::new(BlockingRead::new(move || {
            node_memory.list().map(Payload::NodeMemory)
        })),
        console_settings: Arc::new(BlockingRead::new(move || {
            site.console_settings().map(Payload::ConsoleSettings)
        })),
    }
}

/// A synchronous owner read run on the blocking thread pool.
struct BlockingRead {
    read: Arc<dyn Fn() -> Result<Payload, ResourceReadError> + Send + Sync>,
}

impl BlockingRead {
    fn new<E>(read: impl Fn() -> Result<Payload, E> + Send + Sync + 'static) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        Self {
            read: Arc::new(move || read().map_err(ResourceReadError::new)),
        }
    }
}

impl ResourceRead for BlockingRead {
    fn read(&self) -> BoxFuture<'_, Result<Payload, ResourceReadError>> {
        let read = Arc::clone(&self.read);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || read())
                .await
                .map_err(ResourceReadError::new)?
        })
    }
}

/// Model deployments from the inference controller.
struct ModelDeploymentsRead(Arc<dyn ModelLifecycleController>);

impl ResourceRead for ModelDeploymentsRead {
    fn read(&self) -> BoxFuture<'_, Result<Payload, ResourceReadError>> {
        Box::pin(async move {
            self.0
                .list_deployments()
                .await
                .map(|deployments| {
                    Payload::ModelDeployments(ListModelDeploymentsResponse { deployments })
                })
                .map_err(ResourceReadError::new)
        })
    }
}

/// Application deployments from the apps controller.
struct ApplicationDeploymentsRead(Arc<dyn ApplicationLifecycleController>);

impl ResourceRead for ApplicationDeploymentsRead {
    fn read(&self) -> BoxFuture<'_, Result<Payload, ResourceReadError>> {
        Box::pin(async move {
            self.0
                .list_deployments()
                .await
                .map(|deployments| {
                    Payload::ApplicationDeployments(ListApplicationDeploymentsResponse {
                        deployments,
                    })
                })
                .map_err(ResourceReadError::new)
        })
    }
}

/// Routes from the route manager, whose in-memory projection answers without waiting.
struct RoutesRead(RouteManager);

impl ResourceRead for RoutesRead {
    fn read(&self) -> BoxFuture<'_, Result<Payload, ResourceReadError>> {
        Box::pin(async move {
            Ok(Payload::Routes(ListRoutesResponse {
                routes: self.0.list(),
            }))
        })
    }
}

/// Scheduling rules from the model scheduler, whose in-memory rules and member status answer
/// without waiting for a lifecycle operation.
struct SchedulingRulesRead(ModelScheduler);

impl ResourceRead for SchedulingRulesRead {
    fn read(&self) -> BoxFuture<'_, Result<Payload, ResourceReadError>> {
        Box::pin(async move {
            self.0
                .list()
                .map(|rules| Payload::SchedulingRules(ListSchedulingRulesResponse { rules }))
                .map_err(ResourceReadError::new)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dotcore_domain::timing::Timing;
    use dotcore_proto::dotcore::{
        scheduling::v1::{
            DeleteSchedulingRuleRequest, ReplaceSchedulingRuleRequest, SchedulingRule,
            replace_scheduling_rule_request,
        },
        watch::v1::{
            ResourceSubscription, WatchResourcesRequest, resource_subscription,
            resource_watch_service_server::ResourceWatchService as _, watch_resources_response,
        },
    };
    use futures_util::StreamExt;
    use tonic::Request;

    use super::*;
    use crate::{
        resource_watch::{ResourceWatchConfig, ResourceWatchHub, ResourceWatchService},
        scheduler::test_support::{SchedulerFixture, idle_rule_request, idle_settings},
    };

    #[tokio::test]
    async fn a_scheduling_rules_watch_delivers_each_create_replace_and_delete() {
        let fixture = SchedulerFixture::new(&["model-a"]);
        let scheduler = fixture.scheduler();
        let timing = Timing::test().watch;
        let unwatched = || Arc::new(Unwatched) as Arc<dyn ResourceRead>;
        let hub = ResourceWatchHub::new(
            "a".repeat(32),
            ResourceReads {
                machines: unwatched(),
                hardware_snapshots: unwatched(),
                model_deployments: unwatched(),
                application_deployments: unwatched(),
                routes: unwatched(),
                scheduling_rules: Arc::new(SchedulingRulesRead(scheduler.clone())),
                model_shares: unwatched(),
                execution_targets: unwatched(),
                node_memory: unwatched(),
                console_settings: unwatched(),
            },
            Arc::new(fixture.clock.clone()),
            ResourceWatchConfig::new(timing),
        );
        let mut events = ResourceWatchService::new(hub)
            .watch_resources(Request::new(WatchResourcesRequest {
                subscriptions: vec![ResourceSubscription {
                    key: "rules".to_owned(),
                    kind: Some(resource_subscription::Kind::SchedulingRules(
                        Default::default(),
                    )),
                }],
            }))
            .await
            .expect("watch")
            .into_inner();
        let mut next_rules = async || loop {
            let event = tokio::time::timeout(Duration::from_secs(10), events.next())
                .await
                .expect("event within the progress deadline")
                .expect("open stream")
                .expect("event")
                .event;
            if let Some(watch_resources_response::Event::Resource(resource)) = event {
                let Some(Payload::SchedulingRules(response)) = resource.payload else {
                    panic!("scheduling rules payload");
                };
                break response
                    .rules
                    .into_iter()
                    .filter_map(|view| view.rule)
                    .collect::<Vec<SchedulingRule>>();
            }
        };
        let tick = || {
            fixture
                .clock
                .advance_to_next_wake_within(timing.tick_interval + timing.tick_read_delay)
        };
        assert_eq!(next_rules().await, []);

        let created = scheduler
            .create(idle_rule_request("Night", &["model-a"], None, true))
            .expect("created")
            .rule
            .expect("rule");
        tick().await;
        assert_eq!(next_rules().await, std::slice::from_ref(&created));

        let replaced = scheduler
            .replace(ReplaceSchedulingRuleRequest {
                scheduling_rule_id: created.scheduling_rule_id.clone(),
                expected_generation: 1,
                display_name: "Day".to_owned(),
                model_deployment_ids: created.model_deployment_ids.clone(),
                kind: Some(replace_scheduling_rule_request::Kind::Idle(idle_settings(
                    None, true,
                ))),
            })
            .expect("replaced")
            .rule
            .expect("rule");
        tick().await;
        assert_eq!(next_rules().await, [replaced]);

        scheduler
            .delete(DeleteSchedulingRuleRequest {
                scheduling_rule_id: created.scheduling_rule_id,
                expected_generation: 2,
            })
            .expect("deleted");
        tick().await;
        assert_eq!(next_rules().await, []);
    }

    /// A read of a kind the test never watches.
    struct Unwatched;

    impl ResourceRead for Unwatched {
        fn read(&self) -> BoxFuture<'_, Result<Payload, ResourceReadError>> {
            Box::pin(async { Err(ResourceReadError::new("kind is not watched")) })
        }
    }
}
