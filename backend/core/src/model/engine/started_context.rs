//! The context an engine holds once it started, read once before its deployment is ready.
//!
//! The adapter interprets the engine's report, and the deployment's retained context behavior
//! fills any missing value for serving. The deployment fails if the engine cannot meet its
//! required context or serving slot count. Records keep the source of each usable value separately
//! from that decision.

use dotcore_catalog::context_behavior::{ContextValues, FullPool};
use dotcore_proto::dotcore::{
    model::v1::{
        ContextOvercommit, ContextOvercommitConsequence, ResolvedLocalModelDeploymentSnapshot,
        StartedContext,
    },
    telemetry::record::v1::{
        ContextValueSource, StartedContext as RecordStartedContext, startup::EngineFigures,
    },
};
use dotcore_runtime::{RuntimeLogHistory, RuntimeLogQuery, WorkloadServiceAccess};
use tracing::warn;

use super::{EngineIntegrationRegistry, snapshot_context_behavior};
use crate::inference::{InferenceFuture, ReportedContext, StartedContextReadError};

/// Reads the context the engine behind a started service holds, from what the engine reports and
/// the deployment's snapshot, and checks it against the deployment's context per request.
///
/// Gives no started context when the engine reports nothing, or when a report it doesn't need to
/// serve can't be read, which is logged. Gives a pending read when a report the engine needs can't
/// be read yet, so the deployment keeps loading. Fails if a finished start cannot meet the
/// deployment's required context or serving slot count.
pub(crate) async fn read_started_context(
    registry: &EngineIntegrationRegistry,
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    service: &WorkloadServiceAccess,
    output: &dyn StartupOutput,
) -> Result<StartedContextRead, StartedCapacityMismatch> {
    let read = read_context_report(registry, snapshot, service, output).await;
    match read {
        StartedContextRead::Started {
            context: Some(started),
            ..
        } => check_started_context(snapshot, started)?,
        StartedContextRead::Refused(reason) => return Err(reason),
        _ => {}
    }
    Ok(read)
}

/// Reads the engine's actual context and figures before applying the deployment's context limit.
/// A measurement can retain this evidence even when there was not enough context to serve.
pub(crate) async fn read_context_report(
    registry: &EngineIntegrationRegistry,
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    service: &WorkloadServiceAccess,
    output: &dyn StartupOutput,
) -> StartedContextRead {
    read_context(registry, snapshot, service, output).await.0
}

/// Reads the context once for readiness and for records. The latter keeps each value's source
/// and preserves values the engine reported even if the release could not fill the rest.
pub(crate) async fn read_context_report_with_evidence(
    registry: &EngineIntegrationRegistry,
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    service: &WorkloadServiceAccess,
    output: &dyn StartupOutput,
) -> (StartedContextRead, Option<RecordStartedContext>) {
    let (read, reported) = read_context(registry, snapshot, service, output).await;
    let evidence = match (&read, reported) {
        (StartedContextRead::Started { context, .. }, Some(reported)) => record_context(
            reported,
            *context,
            registry.reported_total_context_source(snapshot, service),
        ),
        _ => None,
    };
    (read, evidence)
}

/// Keeps initial startup figures and fills missing Basalt cache figures with the later read.
/// Other engine figures are accepted only when there is no initial report.
pub(crate) fn merge_startup_figures(
    reported: Option<EngineFigures>,
    optional: Option<EngineFigures>,
) -> Option<EngineFigures> {
    match (reported, optional) {
        (Some(EngineFigures::Basalt(mut first)), Some(EngineFigures::Basalt(extra))) => {
            first.expert_slots = first.expert_slots.or(extra.expert_slots);
            first.expert_cache_bytes = first.expert_cache_bytes.or(extra.expert_cache_bytes);
            first.elastic_memory = first.elastic_memory.or(extra.elastic_memory);
            first.conversation_cache_bytes = first
                .conversation_cache_bytes
                .or(extra.conversation_cache_bytes);
            Some(EngineFigures::Basalt(first))
        }
        (reported, optional) => reported.or(optional),
    }
}

/// Whether parallel requests compete for context without a reported pool size.
pub(crate) fn shared_context_contention(snapshot: &ResolvedLocalModelDeploymentSnapshot) -> bool {
    super::context::request_cap_only(snapshot) && context_values(snapshot).parallel_requests > 1
}
/// What the engine does when its active requests fill the context it `started` with, when that
/// total is below the derived total of the started context per request at the deployment's parallel
/// requests; none when it isn't overcommitted or the snapshot's context behavior can't be read.
pub(crate) fn started_overcommit(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    started: &StartedContext,
) -> Option<FullPool> {
    let behavior = snapshot_context_behavior(snapshot).ok()?;
    let values = context_values(snapshot);
    behavior.overcommit(
        &ContextValues {
            context_per_request: started.context_tokens_per_request,
            total_context: started.total_context_tokens,
            ..values
        },
        snapshot.maximum_context_tokens,
        behavior.host_cache_active(&snapshot.engine_parameter_values.clone().unwrap_or_default()),
    )
}

/// The transport answer of an overcommitted start or configuration: what the engine then does.
pub(crate) fn overcommit_message(full_pool: FullPool) -> ContextOvercommit {
    let mut overcommit = ContextOvercommit::default();
    overcommit.set_consequence(match full_pool {
        FullPool::ActiveRequestsFail => ContextOvercommitConsequence::ActiveRequestsFail,
        FullPool::RequestsRecompute => ContextOvercommitConsequence::RequestsRecomputed,
        FullPool::RequestsSwapToHost => ContextOvercommitConsequence::RequestsSwapToHost,
    });
    overcommit
}

/// The output history of one started workload, read a page at a time from its newest entries.
pub(crate) trait StartupOutput: Send + Sync {
    fn read_page<'a>(
        &'a self,
        query: RuntimeLogQuery,
    ) -> InferenceFuture<'a, anyhow::Result<RuntimeLogHistory>>;
}

/// What a read of a started engine's context gives, short of a failure.
#[derive(Debug)]
pub(crate) enum StartedContextRead {
    /// What the engine started with, none when it reports nothing or serves without it, and the
    /// figures about itself it gave in the same answers.
    Started {
        context: Option<StartedContext>,
        engine_figures: Option<EngineFigures>,
    },

    /// A report the engine needs to serve can't be read yet, for this reason, so the deployment
    /// keeps loading and the read runs again.
    Pending(anyhow::Error),

    /// The engine finished starting but cannot honor the deployment's requested capacity.
    Refused(StartedCapacityMismatch),
}

/// An engine whose started context or serving slots do not meet the deployment's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum StartedCapacityMismatch {
    #[error(
        "the engine started with a context per request of {started} tokens, below the \
         deployment's {context_per_request} tokens; lower the context per request or free \
         accelerator memory"
    )]
    PerRequest {
        started: u64,
        context_per_request: u64,
    },

    #[error(
        "the engine started with a request limit of {started} tokens, not the requested {requested}"
    )]
    RequestLimit { started: u64, requested: u64 },

    #[error(
        "the engine started with a total context of {started} tokens, below the deployment's \
         context per request of {context_per_request} tokens; lower the context per request or \
         free accelerator memory"
    )]
    Total {
        started: u64,
        context_per_request: u64,
    },

    #[error(
        "the engine started with {started} serving slots, but the deployment requests {requested}; \
         adjust parallel requests or free accelerator memory"
    )]
    ServingSlots { started: u64, requested: u64 },
}

async fn read_context(
    registry: &EngineIntegrationRegistry,
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    service: &WorkloadServiceAccess,
    output: &dyn StartupOutput,
) -> (StartedContextRead, Option<ReportedContext>) {
    let reported = match registry
        .report_started_context(snapshot, service, output)
        .await
    {
        Ok(reported) => Ok(reported),
        Err(error @ StartedContextReadError::Required(_)) => {
            return (StartedContextRead::Pending(anyhow::Error::new(error)), None);
        }
        Err(StartedContextReadError::ServingSlotsMismatch { started, requested }) => {
            return (
                StartedContextRead::Refused(StartedCapacityMismatch::ServingSlots {
                    started,
                    requested,
                }),
                None,
            );
        }
        Err(StartedContextReadError::Unavailable(error)) => Err(error),
    };
    // Simulated providers can report a synthetic pool total. It has no meaning on a
    // request-only path, either for serving or as evidence.
    let reported = reported.map(|mut report| {
        if super::context::request_cap_only(snapshot) {
            report.total_context_tokens = None;
        }
        report
    });
    let raw = reported.as_ref().ok().copied();
    let context = reported
        .and_then(|reported| started_context(snapshot, reported))
        .unwrap_or_else(|error| {
            warn!(
                event_kind = "model_started_context_unavailable",
                model_id = %snapshot.model_id,
                configuration_id = %snapshot.configuration_id,
                error = %format!("{error:#}"),
                "engine started context could not be read; the deployment serves without it"
            );
            None
        });
    (
        StartedContextRead::Started {
            context,
            engine_figures: raw.and_then(|reported| reported.engine_figures),
        },
        raw,
    )
}

/// The operational context, with each missing value filled by the release's context behavior.
fn started_context(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    reported: ReportedContext,
) -> anyhow::Result<Option<StartedContext>> {
    if reported.total_context_tokens.is_none() && reported.context_tokens_per_request.is_none() {
        return Ok(None);
    }
    if super::context::request_cap_only(snapshot) {
        return Ok(Some(StartedContext {
            context_tokens_per_request: reported.context_tokens_per_request,
            ..Default::default()
        }));
    }
    let behavior = snapshot_context_behavior(snapshot)?;
    let parallel_requests = context_values(snapshot).parallel_requests;
    let maximum_context = snapshot.maximum_context_tokens;
    anyhow::ensure!(
        maximum_context > 0,
        "the deployment retains no maximum context"
    );
    Ok(Some(StartedContext {
        total_context_tokens: reported.total_context_tokens.or_else(|| {
            reported
                .context_tokens_per_request
                .map(|context_per_request| {
                    behavior.derived_total(context_per_request, parallel_requests, maximum_context)
                })
        }),
        context_tokens_per_request: reported.context_tokens_per_request.or_else(|| {
            reported.total_context_tokens.map(|total_context| {
                behavior.filled_context_per_request(
                    total_context,
                    parallel_requests,
                    maximum_context,
                )
            })
        }),
        shared_context_contention: false,
        overcommit: None,
    }))
}

/// Keeps positive reported counts even if the operational fill failed. A zero is not sizing
/// evidence and cannot support a derived value, even if serving generated one from it.
fn record_context(
    reported: ReportedContext,
    started: Option<StartedContext>,
    reported_total_source: ContextValueSource,
) -> Option<RecordStartedContext> {
    let (total_context_tokens, total_source) = recorded_value(
        reported.total_context_tokens,
        reported_total_source,
        started.and_then(|context| context.total_context_tokens),
        reported.context_tokens_per_request,
    );
    let (context_tokens_per_request, per_request_source) = recorded_value(
        reported.context_tokens_per_request,
        ContextValueSource::EngineReported,
        started.and_then(|context| context.context_tokens_per_request),
        reported.total_context_tokens,
    );

    (total_context_tokens.is_some() || context_tokens_per_request.is_some()).then_some(
        RecordStartedContext {
            total_context_tokens,
            context_tokens_per_request,
            total_source: total_source.into(),
            per_request_source: per_request_source.into(),
        },
    )
}

fn recorded_value(
    reported: Option<u64>,
    source: ContextValueSource,
    filled: Option<u64>,
    basis: Option<u64>,
) -> (Option<u64>, ContextValueSource) {
    match (reported, filled, basis) {
        (Some(value @ 1..), _, _) => (Some(value), source),
        (None, Some(value @ 1..), Some(1..)) => (Some(value), ContextValueSource::Derived),
        _ => (None, ContextValueSource::Unspecified),
    }
}

/// Applies the failure rule: a deployment that sets a context per request fails when the engine
/// started with less per request, or with a smaller total; one that leaves it empty never fails.
pub(crate) fn check_started_context(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    started: StartedContext,
) -> Result<(), StartedCapacityMismatch> {
    let Some(context_per_request) = context_values(snapshot).context_per_request else {
        return Ok(());
    };
    if let Some(started) = started.context_tokens_per_request
        && super::context::request_cap_only(snapshot)
        && started != context_per_request
    {
        return Err(StartedCapacityMismatch::RequestLimit {
            started,
            requested: context_per_request,
        });
    }
    if let Some(started) = started.context_tokens_per_request
        && started < context_per_request
    {
        return Err(StartedCapacityMismatch::PerRequest {
            started,
            context_per_request,
        });
    }
    if let Some(started) = started.total_context_tokens
        && started < context_per_request
    {
        return Err(StartedCapacityMismatch::Total {
            started,
            context_per_request,
        });
    }
    Ok(())
}

fn context_values(snapshot: &ResolvedLocalModelDeploymentSnapshot) -> ContextValues {
    ContextValues::read(
        &snapshot.engine_parameter_schema.clone().unwrap_or_default(),
        &snapshot.engine_parameter_values.clone().unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dotcore_domain::diagnostic::diagnostic_chain;
    use dotcore_proto::dotcore::{
        catalog::v1::{ContextBehavior, RequestShareContextPool, context_behavior::Pool},
        model::v1::model_deployment_snapshot::Source,
    };

    use super::*;
    use crate::{
        inference::{
            EngineBinding, EngineBindingError, EngineBindingIdentity, NativeInferenceProvider,
        },
        model::engine::EngineTransportFactories,
    };

    #[tokio::test]
    async fn a_reported_total_fills_each_requests_share_up_to_the_maximum_context() {
        // Four parallel requests share one pool, and each can use all of it up to the maximum.
        assert_eq!(
            read(&snapshot(), total(65_536))
                .await
                .expect("started context"),
            Some(started(65_536, 32_768))
        );
    }

    #[tokio::test]
    async fn a_reported_context_per_request_derives_the_total_of_per_request_shares() {
        let mut snapshot = snapshot();
        request_shares(&mut snapshot);
        leave_out(&mut snapshot, "context-per-request");

        assert_eq!(
            read(&snapshot, per_request(8_192))
                .await
                .expect("started context"),
            Some(started(32_768, 8_192))
        );
    }

    #[tokio::test]
    async fn both_reported_values_are_kept_and_none_reported_is_no_started_context() {
        assert_eq!(
            read(
                &snapshot(),
                Ok(ReportedContext {
                    total_context_tokens: Some(98_304),
                    context_tokens_per_request: Some(32_768),
                    engine_figures: None,
                })
            )
            .await
            .expect("started context"),
            Some(started(98_304, 32_768))
        );
        assert_eq!(
            read(&snapshot(), Ok(ReportedContext::default()))
                .await
                .expect("nothing reported"),
            None
        );
    }

    #[test]
    fn record_context_distinguishes_an_engine_value_from_a_release_derivation() {
        let mut request_shares_snapshot = snapshot();
        request_shares(&mut request_shares_snapshot);
        let mut missing_maximum = snapshot();
        missing_maximum.maximum_context_tokens = 0;

        for (snapshot, report, total, per_request) in [
            (
                request_shares_snapshot,
                per_request(8_192).expect("report"),
                (Some(32_768), ContextValueSource::Derived),
                (Some(8_192), ContextValueSource::EngineReported),
            ),
            (
                snapshot(),
                total(65_536).expect("report"),
                (Some(65_536), ContextValueSource::EngineReported),
                (Some(32_768), ContextValueSource::Derived),
            ),
            (
                missing_maximum,
                total(65_536).expect("report"),
                (Some(65_536), ContextValueSource::EngineReported),
                (None, ContextValueSource::Unspecified),
            ),
        ] {
            let operational = started_context(&snapshot, report);
            assert_eq!(operational.is_ok(), snapshot.maximum_context_tokens > 0);
            let evidence = record_context(
                report,
                operational.ok().flatten(),
                ContextValueSource::EngineReported,
            )
            .expect("reported context");
            assert_eq!(
                (evidence.total_context_tokens, evidence.total_source()),
                total
            );
            assert_eq!(
                (
                    evidence.context_tokens_per_request,
                    evidence.per_request_source()
                ),
                per_request
            );
        }
        assert_eq!(
            record_context(
                ReportedContext::default(),
                None,
                ContextValueSource::EngineReported
            ),
            None
        );
    }

    #[tokio::test]
    async fn a_zero_report_keeps_the_operational_check_but_produces_no_context_evidence() {
        let mut no_required_context = snapshot();
        leave_out(&mut no_required_context, "context-per-request");

        for report in [per_request(0).unwrap(), total(0).unwrap()] {
            let (read, evidence) = read_context_report_with_evidence(
                &fixed_registry(Ok(report)),
                &snapshot(),
                &WorkloadServiceAccess::Native,
                &NoOutput,
            )
            .await;
            let StartedContextRead::Started {
                context: Some(context),
                ..
            } = read
            else {
                panic!("expected the legacy operational context, got {read:?}");
            };
            assert_eq!(context, started(0, 0));
            assert_eq!(evidence, None);
            assert_eq!(
                check_started_context(&snapshot(), context),
                Err(StartedCapacityMismatch::PerRequest {
                    started: 0,
                    context_per_request: 32_768,
                }),
            );
            assert_eq!(check_started_context(&no_required_context, context), Ok(()));
        }
    }

    #[test]
    fn context_evidence_keeps_a_positive_peer_but_does_not_fill_from_zero() {
        let report = per_request(0).unwrap();
        assert_eq!(
            record_context(
                report,
                Some(started(65_536, 0)),
                ContextValueSource::EngineReported,
            ),
            None,
        );

        let report = ReportedContext {
            total_context_tokens: Some(65_536),
            ..report
        };
        let evidence = record_context(
            report,
            Some(started(65_536, 0)),
            ContextValueSource::EngineReported,
        )
        .expect("the independent total is still reported");
        assert_eq!(evidence.total_context_tokens, Some(65_536));
        assert_eq!(evidence.total_source(), ContextValueSource::EngineReported);
        assert_eq!(evidence.context_tokens_per_request, None);
        assert_eq!(
            evidence.per_request_source(),
            ContextValueSource::Unspecified
        );
    }

    #[tokio::test]
    async fn a_set_context_per_request_fails_when_the_engine_started_below_it() {
        let (observation, evidence) = read_context_report_with_evidence(
            &fixed_registry(per_request(16_384)),
            &snapshot(),
            &WorkloadServiceAccess::Native,
            &NoOutput,
        )
        .await;
        let StartedContextRead::Started {
            context: Some(context),
            ..
        } = observation
        else {
            panic!("expected a context observation before the check, got {observation:?}");
        };
        let evidence = evidence.expect("below-request context evidence");
        assert_eq!(evidence.context_tokens_per_request, Some(16_384));
        assert_eq!(
            evidence.per_request_source(),
            ContextValueSource::EngineReported
        );
        let error = check_started_context(&snapshot(), context)
            .expect_err("a context per request below the deployment's");
        assert_eq!(
            error,
            StartedCapacityMismatch::PerRequest {
                started: 16_384,
                context_per_request: 32_768,
            }
        );
        assert_eq!(
            error.to_string(),
            "the engine started with a context per request of 16384 tokens, below the \
             deployment's 32768 tokens; lower the context per request or free accelerator memory"
        );

        let error = read(
            &snapshot(),
            Ok(ReportedContext {
                total_context_tokens: Some(16_384),
                context_tokens_per_request: Some(32_768),
                engine_figures: None,
            }),
        )
        .await
        .expect_err("a total below the deployment's context per request");
        assert_eq!(
            error.to_string(),
            "the engine started with a total context of 16384 tokens, below the deployment's \
             context per request of 32768 tokens; lower the context per request or free \
             accelerator memory"
        );

        assert_eq!(
            read(&snapshot(), per_request(32_768))
                .await
                .expect("exactly the deployment's context per request"),
            Some(started(131_072, 32_768))
        );
    }

    #[tokio::test]
    async fn an_empty_context_per_request_never_fails() {
        let mut snapshot = snapshot();
        leave_out(&mut snapshot, "context-per-request");

        assert_eq!(
            read(&snapshot, total(1_024))
                .await
                .expect("started context"),
            Some(started(1_024, 1_024))
        );
    }

    #[tokio::test]
    async fn an_unavailable_report_serves_without_one_and_a_required_one_keeps_loading() {
        assert_eq!(
            read(
                &snapshot(),
                Err(StartedContextReadError::Unavailable(anyhow::anyhow!(
                    "no metrics"
                )))
            )
            .await
            .expect("an unavailable report"),
            None
        );

        let Some(StartedContextRead::Pending(reason)) = read_outcome(
            &snapshot(),
            Err(StartedContextReadError::Required(anyhow::anyhow!(
                "no health"
            ))),
        )
        .await
        .ok() else {
            panic!("a required report keeps the read pending");
        };
        assert_eq!(
            diagnostic_chain(reason.as_ref()),
            "engine started context is unavailable and the engine needs it to serve: no health"
        );
    }

    #[tokio::test]
    async fn a_snapshot_without_a_maximum_context_serves_without_a_started_context() {
        let mut snapshot = snapshot();
        snapshot.maximum_context_tokens = 0;

        assert_eq!(
            read(&snapshot, total(65_536))
                .await
                .expect("an unfillable report"),
            None
        );
    }

    #[tokio::test]
    async fn the_record_keeps_reported_context_and_figures_when_context_cannot_be_filled() {
        let figures = EngineFigures::Strata(
            dotcore_proto::dotcore::telemetry::record::v1::StrataFigures {
                reported_maximum_context_tokens: Some(32_768),
                ..dotcore_proto::dotcore::telemetry::record::v1::StrataFigures::default()
            },
        );
        let mut unfillable = snapshot();
        unfillable.maximum_context_tokens = 0;

        for (snapshot, context) in [
            (snapshot(), Some(started(131_072, 32_768))),
            (unfillable, None),
        ] {
            let reported = Ok(ReportedContext {
                engine_figures: Some(figures),
                ..per_request(32_768).expect("report")
            });
            let (read, evidence) = read_context_report_with_evidence(
                &fixed_registry(reported),
                &snapshot,
                &WorkloadServiceAccess::Native,
                &NoOutput,
            )
            .await;

            let StartedContextRead::Started {
                context: started,
                engine_figures,
            } = read
            else {
                panic!("a read that isn't pending");
            };
            assert_eq!((started, engine_figures), (context, Some(figures)));

            let evidence = evidence.expect("reported per-request context");
            assert_eq!(evidence.context_tokens_per_request, Some(32_768));
            assert_eq!(
                evidence.per_request_source(),
                ContextValueSource::EngineReported
            );
            assert_eq!(
                (evidence.total_context_tokens, evidence.total_source()),
                context.map_or((None, ContextValueSource::Unspecified), |answer| {
                    (answer.total_context_tokens, ContextValueSource::Derived)
                }),
            );
        }
    }

    /// Reads the started context of `snapshot` from a native engine that reports `reported`, which
    /// isn't pending.
    async fn read(
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
        reported: Result<ReportedContext, StartedContextReadError>,
    ) -> Result<Option<StartedContext>, StartedCapacityMismatch> {
        match read_outcome(snapshot, reported).await? {
            StartedContextRead::Started { context, .. } => Ok(context),
            StartedContextRead::Refused(reason) => Err(reason),
            StartedContextRead::Pending(reason) => panic!("unexpected pending read: {reason:#}"),
        }
    }

    /// Reads the started context of `snapshot` from a native engine that reports `reported`.
    async fn read_outcome(
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
        reported: Result<ReportedContext, StartedContextReadError>,
    ) -> Result<StartedContextRead, StartedCapacityMismatch> {
        let registry = fixed_registry(reported);
        read_started_context(
            &registry,
            snapshot,
            &WorkloadServiceAccess::Native,
            &NoOutput,
        )
        .await
    }

    fn fixed_registry(
        reported: Result<ReportedContext, StartedContextReadError>,
    ) -> EngineIntegrationRegistry {
        EngineIntegrationRegistry::with_native_provider_and_transports(
            Arc::new(FixedReport(std::sync::Mutex::new(Some(reported)))),
            EngineTransportFactories::default(),
        )
    }

    /// The fixture snapshot: a shared pool, four parallel requests, a context per request and a
    /// maximum context of 32,768 tokens.
    fn snapshot() -> ResolvedLocalModelDeploymentSnapshot {
        match dotcore_domain::test_support::model::local_model_snapshot("fixture-model").source {
            Some(Source::Local(local)) => local,
            _ => panic!("fixture snapshot is local"),
        }
    }

    fn request_shares(snapshot: &mut ResolvedLocalModelDeploymentSnapshot) {
        snapshot
            .engine_parameter_schema
            .as_mut()
            .expect("schema")
            .context_behavior = Some(ContextBehavior {
            pool: Some(Pool::RequestShares(RequestShareContextPool {})),
        });
    }

    fn leave_out(snapshot: &mut ResolvedLocalModelDeploymentSnapshot, parameter_id: &str) {
        snapshot
            .engine_parameter_values
            .as_mut()
            .expect("values")
            .values
            .retain(|value| value.parameter_id != parameter_id);
    }

    fn total(tokens: u64) -> Result<ReportedContext, StartedContextReadError> {
        Ok(ReportedContext {
            total_context_tokens: Some(tokens),
            context_tokens_per_request: None,
            engine_figures: None,
        })
    }

    fn per_request(tokens: u64) -> Result<ReportedContext, StartedContextReadError> {
        Ok(ReportedContext {
            total_context_tokens: None,
            context_tokens_per_request: Some(tokens),
            engine_figures: None,
        })
    }

    fn started(total: u64, per_request: u64) -> StartedContext {
        StartedContext {
            total_context_tokens: Some(total),
            context_tokens_per_request: Some(per_request),
            shared_context_contention: false,
            overcommit: None,
        }
    }

    /// A native engine that answers one fixed started context report.
    struct FixedReport(std::sync::Mutex<Option<Result<ReportedContext, StartedContextReadError>>>);

    impl NativeInferenceProvider for FixedReport {
        fn bind(
            &self,
            _identity: EngineBindingIdentity,
            _served_model_id: String,
        ) -> Result<EngineBinding, EngineBindingError> {
            Err(EngineBindingError::Unavailable(
                "not bound in this test".to_owned(),
            ))
        }

        fn started_context(
            &self,
            _snapshot: &ResolvedLocalModelDeploymentSnapshot,
        ) -> Result<ReportedContext, StartedContextReadError> {
            self.0
                .lock()
                .expect("report")
                .take()
                .expect("one started context read")
        }
    }

    /// Output of a workload that printed nothing.
    struct NoOutput;

    impl StartupOutput for NoOutput {
        fn read_page<'a>(
            &'a self,
            _query: RuntimeLogQuery,
        ) -> InferenceFuture<'a, anyhow::Result<RuntimeLogHistory>> {
            Box::pin(std::future::ready(Ok(RuntimeLogHistory {
                entries: Vec::new(),
                has_older_output: false,
                candidate_budget_truncated: false,
            })))
        }
    }
}
