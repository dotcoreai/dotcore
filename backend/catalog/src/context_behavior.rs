//! How an engine release uses total context, read from the context behavior its parameter schema
//! declares.
//!
//! It is the one source for deriving and filling the context values a deployment leaves out, for
//! the launch checks on context values, for the limit above which the engine can't use more total
//! context, and for what happens when active requests fill an overcommitted pool. Resolution,
//! launch checks and the capacity component read it instead of holding engine rules of their own;
//! an engine adapter only adds glue its declaration can't express.

use dotcore_proto::dotcore::catalog::v1::{
    ContextAboveDerivedTotal, ContextPoolFull, EngineParameterSchema, ParameterValues,
    context_behavior::Pool, parameter_definition::ParameterType, parameter_value::Value,
};

use crate::{
    launch_rejection::{LaunchRejection, LaunchRejectionKind},
    shared_parameters::{
        CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        TOTAL_CONTEXT_PARAMETER_ID,
    },
};

/// One engine release's context behavior, validated from its declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextBehavior {
    pool: ContextPool,

    /// Whether the derived total stops at the maximum context, because the engine can't use more
    /// than one request's context however many requests run.
    derived_total_capped_at_maximum: bool,
}

impl ContextBehavior {
    /// Reads the context behavior an engine parameter schema declares.
    pub fn from_schema(schema: &EngineParameterSchema) -> Result<Self, ContextBehaviorError> {
        let declared = schema
            .context_behavior
            .as_ref()
            .ok_or(ContextBehaviorError::Missing)?;
        let pool = match declared.pool.as_ref().ok_or(ContextBehaviorError::NoPool)? {
            Pool::Shared(shared) => ContextPool::Shared(SharedPool {
                above_derived_total: match shared.above_derived_total() {
                    ContextAboveDerivedTotal::Unspecified => {
                        return Err(ContextBehaviorError::Unanswered("aboveDerivedTotal"));
                    }
                    ContextAboveDerivedTotal::KeepsPrefixes => AboveDerivedTotal::KeepsPrefixes,
                    ContextAboveDerivedTotal::Unused => AboveDerivedTotal::Unused,
                },
                when_full: full_pool(shared.when_full())
                    .ok_or(ContextBehaviorError::Unanswered("whenFull"))?,
                host_cache: shared
                    .host_cache
                    .as_ref()
                    .map(|cache| {
                        if cache.parameter_id.is_empty() {
                            return Err(ContextBehaviorError::Unanswered("hostCache.parameterId"));
                        }
                        let when_full = match cache.when_full {
                            None => None,
                            Some(value) => Some(
                                ContextPoolFull::try_from(value)
                                    .ok()
                                    .and_then(full_pool)
                                    .ok_or(ContextBehaviorError::Unanswered(
                                        "hostCache.whenFull",
                                    ))?,
                            ),
                        };
                        Ok(HostCache {
                            parameter_id: cache.parameter_id.clone(),
                            when_full,
                        })
                    })
                    .transpose()?,
            }),
            Pool::RequestShares(_) => ContextPool::RequestShares,
        };
        Ok(Self {
            pool,
            derived_total_capped_at_maximum: false,
        })
    }

    /// The same behavior with the derived total stopping at the maximum context, for an engine
    /// configuration that can't use more than one request's context in total.
    pub fn with_derived_total_capped_at_maximum(self) -> Self {
        Self {
            derived_total_capped_at_maximum: true,
            ..self
        }
    }

    /// Total context derived from a context per request: room for every parallel request to hold
    /// that context at once, unless the derived total stops at the maximum context.
    pub fn derived_total(
        &self,
        context_per_request: u64,
        parallel_requests: u64,
        maximum_context: u64,
    ) -> u64 {
        let total = context_per_request.saturating_mul(parallel_requests.max(1));
        if self.derived_total_capped_at_maximum {
            total.min(maximum_context)
        } else {
            total
        }
    }

    /// Context one request can take from a total context: all of a shared pool, or one even share
    /// of a pool split among the parallel requests.
    pub fn request_share(&self, total_context: u64, parallel_requests: u64) -> u64 {
        match self.pool {
            ContextPool::Shared(_) => total_context,
            ContextPool::RequestShares => total_context / parallel_requests.max(1),
        }
    }

    /// Context per request filled from a supplied total context: the most one request can take
    /// from it, at most the maximum context.
    pub fn filled_context_per_request(
        &self,
        total_context: u64,
        parallel_requests: u64,
        maximum_context: u64,
    ) -> u64 {
        self.request_share(total_context, parallel_requests)
            .min(maximum_context)
    }

    /// Largest total context the engine can use with these values, above which the rest goes
    /// unused or a launch rejects it; none when the engine keeps a larger total busy with prompt
    /// prefixes.
    pub fn usable_total(&self, values: &ContextValues, maximum_context: u64) -> Option<u64> {
        let derived = self.derived_total(
            values.context_per_request?,
            values.parallel_requests,
            maximum_context,
        );
        match &self.pool {
            ContextPool::Shared(shared) => match shared.above_derived_total {
                AboveDerivedTotal::KeepsPrefixes => None,
                AboveDerivedTotal::Unused => Some(derived),
            },
            ContextPool::RequestShares => Some(derived),
        }
    }

    /// Rounds a total context fit down to whole steps, at least the total `floor`; none when the
    /// fit is below the floor. With per-request shares each share rounds, at least its part of the
    /// floor, and the total follows from it.
    pub fn round_total_fit(
        &self,
        total_context: u64,
        parallel_requests: u64,
        step: u64,
        floor: u64,
    ) -> Option<u64> {
        match self.pool {
            ContextPool::Shared(_) => round_fit(total_context, step, floor),
            ContextPool::RequestShares => {
                let parallel_requests = parallel_requests.max(1);
                let share = round_fit(
                    total_context / parallel_requests,
                    step,
                    floor.div_ceil(parallel_requests),
                )?;
                Some(share.saturating_mul(parallel_requests))
            }
        }
    }

    /// Rejects context values a launch can't start: a context per request above the maximum
    /// context or above what one request can take from the total context, and a total context
    /// that gives each per-request share more than the context per request. Values the schema
    /// leaves out aren't checked.
    pub fn check_launch(
        &self,
        values: &ContextValues,
        maximum_context: u64,
    ) -> Result<(), LaunchRejection> {
        if let Some(context_per_request) = values.context_per_request {
            if context_per_request > maximum_context {
                return Err(LaunchRejection::new(
                    CONTEXT_PER_REQUEST_PARAMETER_ID,
                    LaunchRejectionKind::AboveModelMaximum {
                        value: context_per_request,
                        maximum: maximum_context,
                    },
                ));
            }
            if let Some(total_context) = values.total_context {
                let share = self.request_share(total_context, values.parallel_requests);
                if context_per_request > share {
                    return Err(LaunchRejection::new(
                        CONTEXT_PER_REQUEST_PARAMETER_ID,
                        LaunchRejectionKind::AboveTotalContext {
                            value: context_per_request,
                            share,
                        },
                    ));
                }
            }
        }
        let (Some(context_per_request), Some(total_context)) =
            (values.context_per_request, values.total_context)
        else {
            return Ok(());
        };
        // Each request holds its share rounded down, so only a total giving each request more
        // than its context per request is above what the requests use.
        if matches!(self.pool, ContextPool::RequestShares)
            && self.request_share(total_context, values.parallel_requests) > context_per_request
        {
            return Err(LaunchRejection::new(
                TOTAL_CONTEXT_PARAMETER_ID,
                LaunchRejectionKind::AboveDerivedTotal {
                    value: total_context,
                    derived_total: self.derived_total(
                        context_per_request,
                        values.parallel_requests,
                        maximum_context,
                    ),
                },
            ));
        }
        Ok(())
    }

    /// Whether a total context below the derived total is possible: a shared pool can be
    /// overcommitted, a pool split into per-request shares can't.
    pub fn can_be_overcommitted(&self) -> bool {
        matches!(self.pool, ContextPool::Shared(_))
    }

    /// Whether the total context is always the derived total, because each parallel request holds
    /// one fixed share; it is then arithmetic over the context values rather than a memory input.
    pub fn total_follows_requests(&self) -> bool {
        !self.can_be_overcommitted()
    }

    /// What the engine does when active requests fill the pool of these overcommitted values,
    /// whose total context is below their derived total; none when they aren't overcommitted.
    /// `host_cache_active` says whether the release's host cache is above 0.
    pub fn overcommit(
        &self,
        values: &ContextValues,
        maximum_context: u64,
        host_cache_active: bool,
    ) -> Option<FullPool> {
        let ContextPool::Shared(shared) = &self.pool else {
            return None;
        };
        let derived_total = self.derived_total(
            values.context_per_request?,
            values.parallel_requests,
            maximum_context,
        );
        if values.total_context? >= derived_total {
            return None;
        }
        let cached = shared
            .host_cache
            .as_ref()
            .and_then(|cache| cache.when_full)
            .filter(|_| host_cache_active);
        Some(cached.unwrap_or(shared.when_full))
    }

    /// Engine parameter that sizes the release's host cache; none when it has none.
    pub fn host_cache_parameter_id(&self) -> Option<&str> {
        match &self.pool {
            ContextPool::Shared(shared) => shared
                .host_cache
                .as_ref()
                .map(|cache| cache.parameter_id.as_str()),
            ContextPool::RequestShares => None,
        }
    }

    /// Whether the values set the release's host cache above 0.
    pub fn host_cache_active(&self, values: &ParameterValues) -> bool {
        self.host_cache_parameter_id()
            .is_some_and(|parameter_id| unsigned_value(values, parameter_id).unwrap_or(0) > 0)
    }

    /// Whether the values put active requests' context in host memory: the host cache is above 0
    /// and changes what a full pool does, rather than only keeping idle conversations.
    pub fn holds_active_requests_in_host(&self, values: &ParameterValues) -> bool {
        let ContextPool::Shared(shared) = &self.pool else {
            return false;
        };
        shared
            .host_cache
            .as_ref()
            .is_some_and(|cache| cache.when_full.is_some())
            && self.host_cache_active(values)
    }

    /// A shared pool without a host cache that leaves a larger total unused and fails active
    /// requests when full.
    #[cfg(any(test, feature = "test-support"))]
    pub fn shared_unused() -> Self {
        Self {
            pool: ContextPool::Shared(SharedPool {
                above_derived_total: AboveDerivedTotal::Unused,
                when_full: FullPool::ActiveRequestsFail,
                host_cache: None,
            }),
            derived_total_capped_at_maximum: false,
        }
    }

    /// A pool split into one share per parallel request.
    #[cfg(any(test, feature = "test-support"))]
    pub fn request_shares() -> Self {
        Self {
            pool: ContextPool::RequestShares,
            derived_total_capped_at_maximum: false,
        }
    }
}

/// The context values one deployment uses together, each read from its engine parameter values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextValues {
    /// Context one request may use, in tokens; none when the schema has no context per request.
    pub context_per_request: Option<u64>,

    /// Requests generated at once, at least one.
    pub parallel_requests: u64,

    /// Context the pool holds, in tokens; none when the schema has no total context.
    pub total_context: Option<u64>,
}

impl ContextValues {
    /// Reads the context values from engine parameter values, with parallel requests left out at
    /// the schema's engine default, else one.
    pub fn read(schema: &EngineParameterSchema, values: &ParameterValues) -> Self {
        let parallel_requests = unsigned_value(values, PARALLEL_REQUESTS_PARAMETER_ID)
            .or_else(|| {
                schema
                    .parameters
                    .iter()
                    .find(|definition| definition.parameter_id == PARALLEL_REQUESTS_PARAMETER_ID)
                    .and_then(|definition| match definition.parameter_type.as_ref() {
                        Some(ParameterType::UnsignedInteger(range)) => range.default_value,
                        _ => None,
                    })
            })
            .unwrap_or(1)
            .max(1);
        Self {
            context_per_request: unsigned_value(values, CONTEXT_PER_REQUEST_PARAMETER_ID),
            parallel_requests,
            total_context: unsigned_value(values, TOTAL_CONTEXT_PARAMETER_ID),
        }
    }
}

/// What an engine does when active requests fill its context pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullPool {
    /// Every active request fails.
    ActiveRequestsFail,

    /// Requests are stopped and later processed again from their prompt.
    RequestsRecompute,

    /// Requests move to host memory and resume from it.
    RequestsSwapToHost,
}

/// A context behavior declaration that can't be read.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ContextBehaviorError {
    #[error("the parameter schema declares no context behavior")]
    Missing,

    #[error("the context behavior declares neither a shared pool nor per-request shares")]
    NoPool,

    #[error("the context behavior leaves {0} unanswered")]
    Unanswered(&'static str),
}

/// How the pool is laid out.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ContextPool {
    Shared(SharedPool),
    RequestShares,
}

/// A pool every active request draws from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SharedPool {
    above_derived_total: AboveDerivedTotal,
    when_full: FullPool,
    host_cache: Option<HostCache>,
}

/// What a total context above the derived total does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AboveDerivedTotal {
    KeepsPrefixes,
    Unused,
}

/// A host cache parameter, and what a full pool does while it is above 0 when that changes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct HostCache {
    parameter_id: String,
    when_full: Option<FullPool>,
}

fn full_pool(declared: ContextPoolFull) -> Option<FullPool> {
    match declared {
        ContextPoolFull::Unspecified => None,
        ContextPoolFull::ActiveRequestsFail => Some(FullPool::ActiveRequestsFail),
        ContextPoolFull::RequestsRecompute => Some(FullPool::RequestsRecompute),
        ContextPoolFull::RequestsSwapToHost => Some(FullPool::RequestsSwapToHost),
    }
}

/// Rounds a largest fit down to whole steps, at least `floor`; none below the floor.
pub fn round_fit(value: u64, step: u64, floor: u64) -> Option<u64> {
    if value < floor {
        return None;
    }
    Some((value - value % step.max(1)).max(floor))
}

fn unsigned_value(values: &ParameterValues, parameter_id: &str) -> Option<u64> {
    values
        .values
        .iter()
        .find(|value| value.parameter_id == parameter_id)
        .and_then(|value| match value.value {
            Some(Value::UnsignedInteger(value)) => Some(value),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::catalog::v1::{
        ContextAboveDerivedTotal, ContextHostCache, ContextPoolFull, EngineParameterSchema,
        ParameterValue, ParameterValues, RequestShareContextPool, SharedContextPool,
        context_behavior::Pool, parameter_value::Value,
    };

    use super::{ContextBehavior, ContextBehaviorError, ContextValues, FullPool};
    use crate::launch_rejection::{LaunchRejection, LaunchRejectionKind};

    // Behaviors no engine declares, so each answer is driven by the declaration alone.

    #[test]
    fn a_prefix_keeping_pool_accepts_and_uses_any_total_above_the_derived_total() {
        let behavior = shared(
            ContextAboveDerivedTotal::KeepsPrefixes,
            ContextPoolFull::ActiveRequestsFail,
        );

        assert_eq!(
            behavior.check_launch(&values(8_192, 2, Some(1_000_000)), 65_536),
            Ok(())
        );
        assert_eq!(
            behavior.usable_total(&values(8_192, 2, Some(1_000_000)), 65_536),
            None
        );
        assert_eq!(behavior.derived_total(8_192, 2, 65_536), 16_384);
        assert_eq!(
            behavior.filled_context_per_request(1_000_000, 2, 65_536),
            65_536
        );
    }

    #[test]
    fn a_shared_pool_rejects_a_context_per_request_above_the_maximum_or_the_total() {
        let behavior = shared(
            ContextAboveDerivedTotal::Unused,
            ContextPoolFull::RequestsRecompute,
        );

        assert_eq!(
            behavior.check_launch(&values(70_000, 1, None), 65_536),
            Err(LaunchRejection::new(
                "context-per-request",
                LaunchRejectionKind::AboveModelMaximum {
                    value: 70_000,
                    maximum: 65_536
                }
            ))
        );
        assert_eq!(
            behavior.check_launch(&values(16_384, 4, Some(8_192)), 65_536),
            Err(LaunchRejection::new(
                "context-per-request",
                LaunchRejectionKind::AboveTotalContext {
                    value: 16_384,
                    share: 8_192
                }
            ))
        );
        // An unused total above the derived total still launches; it only costs memory.
        assert_eq!(
            behavior.check_launch(&values(4_096, 2, Some(65_536)), 65_536),
            Ok(())
        );
        assert_eq!(
            behavior.usable_total(&values(4_096, 2, Some(65_536)), 65_536),
            Some(8_192)
        );
    }

    #[test]
    fn per_request_shares_split_the_total_and_reject_any_other_split() {
        let behavior = request_shares();

        assert_eq!(behavior.request_share(30_000, 3), 10_000);
        assert_eq!(
            behavior.filled_context_per_request(300_000, 3, 65_536),
            65_536
        );
        assert_eq!(
            behavior.check_launch(&values(10_000, 3, Some(30_000)), 65_536),
            Ok(())
        );
        // A share rounded down within one token per request still holds the context per request.
        assert_eq!(
            behavior.check_launch(&values(10_000, 3, Some(30_002)), 65_536),
            Ok(())
        );
        assert_eq!(
            behavior.check_launch(&values(10_000, 3, Some(30_003)), 65_536),
            Err(LaunchRejection::new(
                "total-context",
                LaunchRejectionKind::AboveDerivedTotal {
                    value: 30_003,
                    derived_total: 30_000
                }
            ))
        );
        assert_eq!(
            behavior.check_launch(&values(10_001, 3, Some(30_000)), 65_536),
            Err(LaunchRejection::new(
                "context-per-request",
                LaunchRejectionKind::AboveTotalContext {
                    value: 10_001,
                    share: 10_000
                }
            ))
        );
        assert_eq!(
            behavior.usable_total(&values(10_000, 3, Some(30_000)), 65_536),
            Some(30_000)
        );
        assert_eq!(
            behavior.overcommit(&values(10_000, 3, Some(20_000)), 65_536, false),
            None
        );
    }

    #[test]
    fn per_request_shares_round_the_share_and_derive_the_total() {
        let behavior = request_shares();

        // The floor is the smallest total: here every request at the 512-token floor.
        assert_eq!(
            behavior.round_total_fit(10_000, 3, 1_024, 1_536),
            Some(9_216)
        );
        assert_eq!(
            behavior.round_total_fit(1_200, 2, 1_024, 1_024),
            Some(1_024)
        );
        // A share below the floor is no fit.
        assert_eq!(behavior.round_total_fit(1_000, 2, 1_024, 1_024), None);
        let shared = shared(
            ContextAboveDerivedTotal::Unused,
            ContextPoolFull::RequestsRecompute,
        );
        assert_eq!(
            shared.round_total_fit(249_203, 4, 1_024, 512),
            Some(248_832)
        );
        assert_eq!(shared.round_total_fit(800, 4, 1_024, 512), Some(512));
        assert_eq!(shared.round_total_fit(500, 4, 1_024, 512), None);
    }

    #[test]
    fn a_capped_derived_total_stops_at_the_maximum_context_and_bounds_an_unused_pool() {
        let behavior = shared(
            ContextAboveDerivedTotal::Unused,
            ContextPoolFull::ActiveRequestsFail,
        )
        .with_derived_total_capped_at_maximum();

        assert_eq!(behavior.derived_total(16_384, 4, 16_384), 16_384);
        assert_eq!(
            behavior.usable_total(&values(16_384, 4, Some(65_536)), 16_384),
            Some(16_384)
        );
        // The engine can't use more, but the excess only costs memory, so it launches.
        assert_eq!(
            behavior.check_launch(&values(16_384, 4, Some(65_536)), 16_384),
            Ok(())
        );
        assert_eq!(
            behavior.overcommit(&values(16_384, 4, Some(16_384)), 16_384, false),
            None
        );
    }

    #[test]
    fn overcommit_takes_the_host_cache_answer_only_while_the_cache_is_above_zero() {
        let behavior = with_host_cache(Some(ContextPoolFull::RequestsSwapToHost));
        let overcommitted = values(8_192, 4, Some(16_384));

        assert_eq!(
            behavior.overcommit(&values(8_192, 4, Some(32_768)), 65_536, true),
            None
        );
        assert_eq!(
            behavior.overcommit(&overcommitted, 65_536, false),
            Some(FullPool::ActiveRequestsFail)
        );
        assert_eq!(
            behavior.overcommit(&overcommitted, 65_536, true),
            Some(FullPool::RequestsSwapToHost)
        );
        let unchanged = with_host_cache(None);
        assert_eq!(
            unchanged.overcommit(&overcommitted, 65_536, true),
            Some(FullPool::ActiveRequestsFail)
        );
    }

    #[test]
    fn only_a_host_cache_that_changes_a_full_pool_holds_active_requests_in_host_memory() {
        let cache = |value| ParameterValues {
            values: vec![ParameterValue {
                parameter_id: "host-cache-mib".to_owned(),
                value: Some(Value::UnsignedInteger(value)),
            }],
        };
        let swapping = with_host_cache(Some(ContextPoolFull::RequestsSwapToHost));
        let idle_only = with_host_cache(None);

        assert!(swapping.host_cache_active(&cache(1)));
        assert!(swapping.holds_active_requests_in_host(&cache(1)));
        assert!(!swapping.holds_active_requests_in_host(&cache(0)));
        assert!(!swapping.holds_active_requests_in_host(&ParameterValues::default()));
        assert!(idle_only.host_cache_active(&cache(1)));
        assert!(!idle_only.holds_active_requests_in_host(&cache(1)));
        assert_eq!(idle_only.host_cache_parameter_id(), Some("host-cache-mib"));
        assert_eq!(request_shares().host_cache_parameter_id(), None);
    }

    #[test]
    fn a_declaration_must_answer_every_field() {
        let schema = |behavior| EngineParameterSchema {
            context_behavior: behavior,
            ..Default::default()
        };
        let pool =
            |pool| Some(dotcore_proto::dotcore::catalog::v1::ContextBehavior { pool: Some(pool) });

        assert_eq!(
            ContextBehavior::from_schema(&schema(None)),
            Err(ContextBehaviorError::Missing)
        );
        assert_eq!(
            ContextBehavior::from_schema(&schema(Some(Default::default()))),
            Err(ContextBehaviorError::NoPool)
        );
        assert_eq!(
            ContextBehavior::from_schema(&schema(pool(Pool::Shared(SharedContextPool {
                when_full: ContextPoolFull::RequestsRecompute as i32,
                ..Default::default()
            })))),
            Err(ContextBehaviorError::Unanswered("aboveDerivedTotal"))
        );
        assert_eq!(
            ContextBehavior::from_schema(&schema(pool(Pool::Shared(SharedContextPool {
                above_derived_total: ContextAboveDerivedTotal::Unused as i32,
                ..Default::default()
            })))),
            Err(ContextBehaviorError::Unanswered("whenFull"))
        );
        assert_eq!(
            ContextBehavior::from_schema(&schema(pool(Pool::Shared(SharedContextPool {
                above_derived_total: ContextAboveDerivedTotal::Unused as i32,
                when_full: ContextPoolFull::RequestsRecompute as i32,
                host_cache: Some(ContextHostCache {
                    parameter_id: "host-cache-mib".to_owned(),
                    when_full: Some(ContextPoolFull::Unspecified as i32),
                }),
            })))),
            Err(ContextBehaviorError::Unanswered("hostCache.whenFull"))
        );
        assert_eq!(
            ContextBehavior::from_schema(&schema(pool(Pool::RequestShares(
                RequestShareContextPool {}
            )))),
            Ok(request_shares())
        );
    }

    fn shared(above: ContextAboveDerivedTotal, when_full: ContextPoolFull) -> ContextBehavior {
        behavior(Pool::Shared(SharedContextPool {
            above_derived_total: above as i32,
            when_full: when_full as i32,
            host_cache: None,
        }))
    }

    fn with_host_cache(when_full: Option<ContextPoolFull>) -> ContextBehavior {
        behavior(Pool::Shared(SharedContextPool {
            above_derived_total: ContextAboveDerivedTotal::Unused as i32,
            when_full: ContextPoolFull::ActiveRequestsFail as i32,
            host_cache: Some(ContextHostCache {
                parameter_id: "host-cache-mib".to_owned(),
                when_full: when_full.map(|answer| answer as i32),
            }),
        }))
    }

    fn request_shares() -> ContextBehavior {
        behavior(Pool::RequestShares(RequestShareContextPool {}))
    }

    fn behavior(pool: Pool) -> ContextBehavior {
        ContextBehavior::from_schema(&EngineParameterSchema {
            context_behavior: Some(dotcore_proto::dotcore::catalog::v1::ContextBehavior {
                pool: Some(pool),
            }),
            ..Default::default()
        })
        .expect("declared context behavior")
    }

    fn values(
        context_per_request: u64,
        parallel_requests: u64,
        total_context: Option<u64>,
    ) -> ContextValues {
        ContextValues {
            context_per_request: Some(context_per_request),
            parallel_requests,
            total_context,
        }
    }
}
