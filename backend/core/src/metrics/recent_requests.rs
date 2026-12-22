//! Serves the recent request history of one inference route or one model deployment over the
//! management metrics API, and drops the rows of routes and deployments the site removes.
//!
//! A watch names one existing route or deployment and never reads across scopes. Its first message
//! is a snapshot of the scope's rows; every later message is one change, so a reader recovers
//! from any error by reopening. A watch whose scope is removed ends as not found.

use std::{collections::BTreeSet, pin::Pin, sync::Arc};

use dotcore_observability::{
    RecentRequest, RecentRequestEvent, RecentRequestHistory, RecentRequestKey,
    RecentRequestMessage, RecentRequestScope, RecentRequestState, RecentRequestWatchError,
    RecentRequestsCoverage,
};
use dotcore_proto::{
    dotcore::metrics::v1::{
        self as proto, WatchRecentInferenceRequestsRequest, WatchRecentInferenceRequestsResponse,
        watch_recent_inference_requests_request::Scope,
        watch_recent_inference_requests_response::Event,
    },
    google::protobuf::Empty,
    timestamp::timestamp_from,
};
use dotcore_site::repository::SiteRepository;
use futures_util::{Stream, StreamExt};
use tokio::task::JoinHandle;
use tonic::Status;
use tracing::warn;

use super::duration;

/// Messages of one recent inference requests watch, as the transport sends them.
pub(super) type RecentRequestsStream =
    Pin<Box<dyn Stream<Item = Result<WatchRecentInferenceRequestsResponse, Status>> + Send>>;

/// The site's recent request history, read one existing route or deployment at a time.
#[derive(Clone)]
pub(crate) struct RecentRequests {
    history: Arc<RecentRequestHistory>,
    site: SiteRepository,
    _retirement: Arc<RetirementTask>,
}

impl RecentRequests {
    /// Serves `history` for the routes and deployments `site` declares, and starts dropping the
    /// rows of each one the site removes. Must run inside a Tokio runtime.
    pub(crate) fn new(history: Arc<RecentRequestHistory>, site: SiteRepository) -> Self {
        let changes = site.register_change_listener();
        let retirement = tokio::spawn(retire_removed_scopes(
            Arc::clone(&history),
            site.clone(),
            changes,
        ));
        Self {
            history,
            site,
            _retirement: Arc::new(RetirementTask(retirement)),
        }
    }

    /// Opens the watch `request` asks for, or fails with the status the contract names.
    pub(super) async fn watch(
        &self,
        request: WatchRecentInferenceRequestsRequest,
    ) -> Result<RecentRequestsStream, Status> {
        let scope = match request.scope {
            Some(Scope::InferenceRouteId(id)) if !id.is_empty() => RecentRequestScope::Route(id),
            Some(Scope::ModelDeploymentId(id)) if !id.is_empty() => {
                RecentRequestScope::Deployment(id)
            }
            _ => {
                return Err(Status::invalid_argument(
                    "Recent inference requests need a route or deployment identity",
                ));
            }
        };
        // The watch registers before the check, so a removal after the check ends it.
        let watch = self.history.watch(scope.clone()).await.map_err(status)?;
        if !scope_exists(&self.site, &scope).await? {
            return Err(Status::not_found(match scope {
                RecentRequestScope::Route(_) => "Inference route not found",
                RecentRequestScope::Deployment(_) => "Model deployment not found",
            }));
        }
        Ok(Box::pin(
            watch.map(|message| message.map(response).map_err(status)),
        ))
    }
}

/// Aborts the retirement loop when the last reader handle goes away.
struct RetirementTask(JoinHandle<()>);

impl Drop for RetirementTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Drops the rows of every route and deployment the site no longer declares, after each site
/// change.
async fn retire_removed_scopes(
    history: Arc<RecentRequestHistory>,
    site: SiteRepository,
    changes: Arc<tokio::sync::Notify>,
) {
    loop {
        changes.notified().await;
        retire_absent_scopes(&history, declared_scopes(&site)).await;
    }
}

/// Runs one retirement pass against a fresh read of the site.
async fn retire_absent_scopes(
    history: &RecentRequestHistory,
    read_declared: impl Future<Output = Result<BTreeSet<RecentRequestScope>, anyhow::Error>>,
) {
    // Scopes that start being tracked during the site read may not be in its snapshot.
    let candidates = history.tracked_scopes();
    match read_declared.await {
        Ok(declared) => {
            let removed = candidates
                .into_iter()
                .filter(|scope| !declared.contains(scope));
            history.retire_scopes(removed);
        }
        Err(error) => warn!(
            event_kind = "recent_request_scopes_unread",
            error = %error,
            "site routes and deployments could not be read; recent request rows kept"
        ),
    }
}

/// Whether the site declares `scope`'s route or deployment now.
async fn scope_exists(site: &SiteRepository, scope: &RecentRequestScope) -> Result<bool, Status> {
    declared_scopes(site)
        .await
        .map(|declared| declared.contains(scope))
        .map_err(|_| Status::unavailable("Site routes and deployments could not be read"))
}

/// Every route and deployment the site declares, read off the async executor because the site
/// lock is held across its file writes.
async fn declared_scopes(
    site: &SiteRepository,
) -> Result<BTreeSet<RecentRequestScope>, anyhow::Error> {
    let site = site.clone();
    tokio::task::spawn_blocking(move || {
        site.with_site(|site| {
            site.inference_routes
                .iter()
                .map(|route| RecentRequestScope::Route(route.inference_route_id.clone()))
                .chain(site.model_deployments.iter().map(|deployment| {
                    RecentRequestScope::Deployment(deployment.model_deployment_id.clone())
                }))
                .collect()
        })
    })
    .await
    .map_err(anyhow::Error::new)?
    .map_err(anyhow::Error::new)
}

fn status(error: RecentRequestWatchError) -> Status {
    match error {
        RecentRequestWatchError::TooManyWatches { .. } => {
            Status::resource_exhausted(error.to_string())
        }
        RecentRequestWatchError::Lagged => Status::aborted(error.to_string()),
        RecentRequestWatchError::ScopeRetired => Status::not_found(error.to_string()),
        RecentRequestWatchError::Stopped => Status::unavailable(error.to_string()),
    }
}

fn response(message: RecentRequestMessage) -> WatchRecentInferenceRequestsResponse {
    WatchRecentInferenceRequestsResponse {
        sent_at: Some(timestamp_from(message.sent_at)),
        event: Some(match message.event {
            RecentRequestEvent::Snapshot(snapshot) => {
                Event::Snapshot(proto::RecentInferenceRequestsSnapshot {
                    requests: snapshot.requests.into_iter().map(recent_request).collect(),
                    coverage: Some(coverage(snapshot.coverage)),
                })
            }
            RecentRequestEvent::Upsert(row) => Event::Upsert(recent_request(row)),
            RecentRequestEvent::Removed(key) => Event::Removed(request_key(key)),
            RecentRequestEvent::Coverage(value) => Event::Coverage(coverage(value)),
            RecentRequestEvent::Heartbeat => Event::Heartbeat(Empty {}),
        }),
    }
}

fn recent_request(row: RecentRequest) -> proto::RecentInferenceRequest {
    proto::RecentInferenceRequest {
        key: Some(request_key(row.key)),
        state: state(row.state) as i32,
        streaming: row.streaming,
        started_at: Some(timestamp_from(row.started_at)),
        finished_at: row.finished_at.map(timestamp_from),
        inference_route_id: row.inference_route_id,
        model_deployment_id: row.model_deployment_id.unwrap_or_default(),
        attempt_count: row.attempt_count,
        waited: row.waited.map(duration),
        elapsed: row.elapsed.map(duration),
        first_token_latency: row.first_token_latency.map(duration),
        input_tokens: row.input_tokens,
        cached_input_tokens: row.cached_input_tokens,
        output_tokens: row.output_tokens,
        prompt_tokens_per_second: row.prompt_tokens_per_second,
        generation_tokens_per_second: row.generation_tokens_per_second,
    }
}

fn request_key(key: RecentRequestKey) -> proto::RecentInferenceRequestKey {
    proto::RecentInferenceRequestKey {
        request_id: key.request_id,
        attempt: key.attempt,
    }
}

fn coverage(coverage: RecentRequestsCoverage) -> proto::RecentInferenceRequestsCoverage {
    proto::RecentInferenceRequestsCoverage {
        retained_since: Some(timestamp_from(coverage.retained_since)),
        lost_updates: coverage.lost_updates,
    }
}

fn state(state: RecentRequestState) -> proto::RecentInferenceRequestState {
    match state {
        RecentRequestState::Waiting => proto::RecentInferenceRequestState::Waiting,
        RecentRequestState::Processing => proto::RecentInferenceRequestState::Processing,
        RecentRequestState::Generating => proto::RecentInferenceRequestState::Generating,
        RecentRequestState::Succeeded => proto::RecentInferenceRequestState::Succeeded,
        RecentRequestState::Failed => proto::RecentInferenceRequestState::Failed,
        RecentRequestState::Cancelled => proto::RecentInferenceRequestState::Cancelled,
        RecentRequestState::Rejected => proto::RecentInferenceRequestState::Rejected,
        RecentRequestState::TimedOutWaiting => proto::RecentInferenceRequestState::TimedOutWaiting,
        RecentRequestState::Unknown => proto::RecentInferenceRequestState::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use dotcore_domain::{clock::VirtualClock, timing::Timing};
    use dotcore_observability::{RecentRequestHistoryConfig, RecentRequestRecorder, TrackedRow};
    use dotcore_proto::dotcore::inference::v1::{
        CreateRouteRequest, DeleteRouteRequest, FallbackGroup, FallbackGroupSelection,
    };

    use super::*;

    #[tokio::test]
    async fn a_watch_names_one_scope_the_site_declares() {
        let fixture = Fixture::start(RecentRequestHistoryConfig::default());
        let code = |scope: Option<Scope>| {
            let requests = fixture.requests.clone();
            async move {
                requests
                    .watch(WatchRecentInferenceRequestsRequest { scope })
                    .await
                    .err()
                    .map(|status| status.code())
            }
        };

        assert_eq!(code(None).await, Some(tonic::Code::InvalidArgument));
        assert_eq!(
            code(Some(Scope::InferenceRouteId(String::new()))).await,
            Some(tonic::Code::InvalidArgument)
        );
        assert_eq!(
            code(Some(Scope::InferenceRouteId("unknown".to_owned()))).await,
            Some(tonic::Code::NotFound)
        );
        assert_eq!(
            code(Some(Scope::ModelDeploymentId("unknown".to_owned()))).await,
            Some(tonic::Code::NotFound)
        );
        assert_eq!(
            code(Some(Scope::ModelDeploymentId(DEPLOYMENT.to_owned()))).await,
            None
        );
        // Refused watches hold no place.
        assert_eq!(fixture.history.open_watches(), 0);
    }

    #[tokio::test]
    async fn a_watch_sends_only_its_scopes_rows_then_ends_not_found_once_its_route_is_deleted() {
        let fixture = Fixture::start(RecentRequestHistoryConfig::default());
        let mut request = TrackedRow::new(measured_row(&fixture.route_id));
        let mut attempt = TrackedRow::new(RecentRequest {
            key: RecentRequestKey {
                request_id: "request".to_owned(),
                attempt: 1,
            },
            attempt_count: 0,
            waited: None,
            ..measured_row(&fixture.route_id)
        });
        fixture
            .recorder
            .publish(vec![attempt.update(), request.update()]);
        let mut watch = fixture.watch_route(&fixture.route_id).await;

        let snapshot = watch.next_event().await.expect("snapshot");
        assert_eq!(
            snapshot,
            Event::Snapshot(proto::RecentInferenceRequestsSnapshot {
                requests: vec![proto::RecentInferenceRequest {
                    key: Some(proto::RecentInferenceRequestKey {
                        request_id: "request".to_owned(),
                        attempt: 0,
                    }),
                    state: proto::RecentInferenceRequestState::Succeeded as i32,
                    streaming: true,
                    started_at: Some(timestamp_from(origin())),
                    finished_at: Some(timestamp_from(origin() + Duration::from_secs(9))),
                    inference_route_id: fixture.route_id.clone(),
                    model_deployment_id: DEPLOYMENT.to_owned(),
                    attempt_count: 2,
                    waited: Some(duration(Duration::from_secs(3))),
                    elapsed: Some(duration(Duration::from_secs(6))),
                    first_token_latency: Some(duration(Duration::from_millis(1500))),
                    input_tokens: Some(12),
                    cached_input_tokens: Some(4),
                    output_tokens: Some(13),
                    prompt_tokens_per_second: Some(2.0),
                    generation_tokens_per_second: None,
                }],
                coverage: Some(proto::RecentInferenceRequestsCoverage {
                    retained_since: Some(timestamp_from(origin())),
                    lost_updates: 0,
                }),
            })
        );
        let mut deployment_watch = fixture
            .watch_scope(Scope::ModelDeploymentId(DEPLOYMENT.to_owned()))
            .await;
        assert!(matches!(
            deployment_watch.next_event().await,
            Ok(Event::Snapshot(snapshot)) if snapshot.requests == [recent_request(attempt.row.clone())]
        ));
        let mut fresh_attempt = TrackedRow::new(RecentRequest {
            key: RecentRequestKey {
                request_id: "next".to_owned(),
                attempt: 1,
            },
            state: RecentRequestState::Failed,
            ..attempt.row.clone()
        });
        let mut next = TrackedRow::new(RecentRequest {
            key: RecentRequestKey {
                request_id: "next".to_owned(),
                attempt: 0,
            },
            ..measured_row(&fixture.route_id)
        });
        fixture
            .recorder
            .publish(vec![fresh_attempt.update(), next.update()]);
        assert_eq!(
            deployment_watch.next_event().await.expect("attempt update"),
            Event::Upsert(recent_request(fresh_attempt.row.clone()))
        );
        assert_eq!(
            watch.next_event().await.expect("route update"),
            Event::Upsert(recent_request(next.row.clone()))
        );

        fixture
            .routes
            .delete(DeleteRouteRequest {
                inference_route_id: fixture.route_id.clone(),
                expected_generation: 1,
            })
            .expect("deleted route");

        assert_eq!(
            watch.next_event().await.map_err(|status| status.code()),
            Err(tonic::Code::NotFound)
        );
        assert!(watch.0.next().await.is_none());
        assert_eq!(
            fixture
                .history
                .snapshot(&RecentRequestScope::Route(fixture.route_id.clone()))
                .await
                .requests,
            []
        );
    }

    #[tokio::test]
    async fn retirement_keeps_a_route_added_after_the_site_read() {
        let fixture = Fixture::start(RecentRequestHistoryConfig::default());
        // Drive one pass directly so the background loop cannot retire the deleted route first.
        fixture.requests._retirement.0.abort();
        let old_route_id = fixture.route_id.as_str();
        let mut old_row = TrackedRow::new(measured_row(old_route_id));
        fixture.recorder.publish(vec![old_row.update()]);
        let mut old_watch = fixture.watch_route(old_route_id).await;
        assert!(matches!(
            old_watch.next_event().await,
            Ok(Event::Snapshot(snapshot)) if snapshot.requests == [recent_request(old_row.row.clone())]
        ));
        fixture
            .routes
            .delete(DeleteRouteRequest {
                inference_route_id: old_route_id.to_owned(),
                expected_generation: 1,
            })
            .expect("deleted route");

        let mut created = None;
        retire_absent_scopes(&fixture.history, async {
            let declared = declared_scopes(&fixture.requests.site).await?;
            let route_id = create_route(&fixture.routes, "replacement");
            let mut row = TrackedRow::new(RecentRequest::new(
                RecentRequestKey {
                    request_id: "request".to_owned(),
                    attempt: 0,
                },
                RecentRequestState::Processing,
                true,
                origin(),
                route_id.clone(),
            ));
            fixture.recorder.publish(vec![row.update()]);
            let watch = fixture.watch_route(&route_id).await;
            created = Some((route_id, row, watch));
            Ok(declared)
        })
        .await;

        assert_eq!(
            old_watch.next_event().await.map_err(|status| status.code()),
            Err(tonic::Code::NotFound)
        );
        let old_scope = RecentRequestScope::Route(old_route_id.to_owned());
        assert_eq!(fixture.history.snapshot(&old_scope).await.requests, []);

        let (route_id, mut row, mut watch) = created.expect("replacement route and watch");
        let scope = RecentRequestScope::Route(route_id.clone());
        assert_eq!(
            fixture.history.snapshot(&scope).await.requests,
            [row.row.clone()]
        );
        assert!(matches!(
            watch.next_event().await,
            Ok(Event::Snapshot(snapshot)) if snapshot.requests == [recent_request(row.row.clone())]
        ));
        row.row = measured_row(&route_id);
        fixture.recorder.publish(vec![row.update()]);
        assert_eq!(
            watch.next_event().await.expect("replacement row finished"),
            Event::Upsert(recent_request(row.row.clone()))
        );
    }

    #[tokio::test]
    async fn a_route_recreated_with_the_same_name_starts_with_an_empty_history() {
        let fixture = Fixture::start(RecentRequestHistoryConfig::default());
        // Without the background loop, the deleted route's rows are still held at recreation.
        fixture.requests._retirement.0.abort();
        let mut old_row = TrackedRow::new(measured_row(&fixture.route_id));
        fixture.recorder.publish(vec![old_row.update()]);
        fixture
            .routes
            .delete(DeleteRouteRequest {
                inference_route_id: fixture.route_id.clone(),
                expected_generation: 1,
            })
            .expect("deleted route");

        let recreated = create_route(&fixture.routes, "route");
        let mut watch = fixture.watch_route(&recreated).await;

        assert_eq!(
            fixture
                .history
                .snapshot(&RecentRequestScope::Route(fixture.route_id.clone()))
                .await
                .requests,
            [old_row.row.clone()]
        );
        let Ok(Event::Snapshot(snapshot)) = watch.next_event().await else {
            panic!("a watch starts with a snapshot");
        };
        assert_eq!(snapshot.requests, []);
        assert_eq!(
            (fixture.route_id.as_str(), recreated.as_str()),
            ("route-1", "route-2")
        );
    }

    #[tokio::test]
    async fn a_slow_watcher_ends_aborted_and_an_ended_watch_frees_its_place() {
        let fixture = Fixture::start(RecentRequestHistoryConfig {
            changes_capacity: 2,
            max_watches: 1,
            ..RecentRequestHistoryConfig::default()
        });
        let mut slow = fixture.watch_route(&fixture.route_id).await;
        assert!(matches!(slow.next_event().await, Ok(Event::Snapshot(_))));
        assert_eq!(
            fixture
                .requests
                .watch(WatchRecentInferenceRequestsRequest {
                    scope: Some(Scope::InferenceRouteId(fixture.route_id.clone())),
                })
                .await
                .err()
                .map(|status| status.code()),
            Some(tonic::Code::ResourceExhausted)
        );

        for index in 0..10 {
            let mut row = TrackedRow::new(RecentRequest {
                key: RecentRequestKey {
                    request_id: format!("{index}"),
                    attempt: 0,
                },
                ..measured_row(&fixture.route_id)
            });
            fixture.recorder.publish(vec![row.update()]);
        }
        let route = RecentRequestScope::Route(fixture.route_id.clone());
        assert_eq!(fixture.history.snapshot(&route).await.requests.len(), 10);

        assert_eq!(
            slow.next_event().await.map_err(|status| status.code()),
            Err(tonic::Code::Aborted)
        );
        drop(slow);
        let mut reopened = fixture.watch_route(&fixture.route_id).await;
        let Ok(Event::Snapshot(snapshot)) = reopened.next_event().await else {
            panic!("a reopened watch starts with a snapshot");
        };
        assert_eq!(snapshot.requests.len(), 10);
    }

    const DEPLOYMENT: &str = "deployment";

    /// Recent requests of a site with one route over one deployment, on a virtual clock.
    struct Fixture {
        requests: RecentRequests,
        history: Arc<RecentRequestHistory>,
        recorder: Arc<dyn RecentRequestRecorder>,
        routes: crate::route_manager::RouteManager,
        route_id: String,
        _site: tempfile::TempDir,
    }

    impl Fixture {
        fn start(config: RecentRequestHistoryConfig) -> Self {
            let (site, directory) = crate::test_support::routed_site_repository(&[DEPLOYMENT]);
            let (_, targets) = crate::serving_state::ServingTargetsPublisher::new();
            let routes = crate::route_manager::RouteManager::new(
                crate::route_manager::RouteDeclarationRepository::new(site.clone()),
                crate::route_manager::RouteAvailabilityTargetsSource::new(targets),
            )
            .expect("route manager");
            let route_id = create_route(&routes, "route");
            let history = Arc::new(RecentRequestHistory::start(
                config,
                Timing::test().metrics,
                Timing::test().watch,
                Arc::new(VirtualClock::starting_at(origin())),
            ));
            Self {
                requests: RecentRequests::new(Arc::clone(&history), site),
                recorder: history.recorder(),
                history,
                routes,
                route_id,
                _site: directory,
            }
        }

        async fn watch_route(&self, route_id: &str) -> Watch {
            self.watch_scope(Scope::InferenceRouteId(route_id.to_owned()))
                .await
        }

        async fn watch_scope(&self, scope: Scope) -> Watch {
            Watch(
                self.requests
                    .watch(WatchRecentInferenceRequestsRequest { scope: Some(scope) })
                    .await
                    .expect("recent requests watch"),
            )
        }
    }

    struct Watch(RecentRequestsStream);

    impl Watch {
        async fn next_event(&mut self) -> Result<Event, Status> {
            dotcore_domain::real_time::bound(Duration::from_secs(10), self.0.next())
                .await
                .expect("watch message deadline")
                .expect("watch message")
                .map(|response| response.event.expect("event"))
        }
    }

    fn create_route(routes: &crate::route_manager::RouteManager, name: &str) -> String {
        routes
            .create(CreateRouteRequest {
                name: name.to_owned(),
                enabled: true,
                fallback_groups: vec![FallbackGroup {
                    selection: FallbackGroupSelection::Single as i32,
                    model_deployment_ids: vec![DEPLOYMENT.to_owned()],
                }],
                ..Default::default()
            })
            .expect("created route")
            .route
            .expect("route declaration")
            .inference_route_id
    }

    fn origin() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    /// A finished request on `route_id` whose second attempt ran on the deployment, with every
    /// measurement but a generation speed.
    fn measured_row(route_id: &str) -> RecentRequest {
        RecentRequest {
            state: RecentRequestState::Succeeded,
            finished_at: Some(origin() + Duration::from_secs(9)),
            model_deployment_id: Some(DEPLOYMENT.to_owned()),
            attempt_count: 2,
            waited: Some(Duration::from_secs(3)),
            elapsed: Some(Duration::from_secs(6)),
            first_token_latency: Some(Duration::from_millis(1500)),
            input_tokens: Some(12),
            cached_input_tokens: Some(4),
            output_tokens: Some(13),
            prompt_tokens_per_second: Some(2.0),
            ..RecentRequest::new(
                RecentRequestKey {
                    request_id: "request".to_owned(),
                    attempt: 0,
                },
                RecentRequestState::Processing,
                true,
                origin(),
                route_id.to_owned(),
            )
        }
    }
}
