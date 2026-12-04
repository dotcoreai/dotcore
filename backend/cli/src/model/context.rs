//! The server's answers about a deployment's context, in the operator's words.
//!
//! An estimate says how far each context field may go and why, what the engine does when an
//! overcommitted total context fills up, and which value a launch would reject. This module only
//! words those answers; it never works out a bound, a total or a check itself.

use dotcore_catalog::launch_rejection::{LaunchRejection as Rejection, LaunchRejectionKind};
use dotcore_proto::dotcore::model::v1::{
    ContextBound, ContextBoundReason, ContextOvercommit, ContextOvercommitConsequence,
    EstimateLocalModelResourcesResponse, LaunchRejection, LaunchRejectionReason,
};

use super::view::{CONTEXT_PER_REQUEST, TOTAL_CONTEXT};

/// A value a launch would reject: the parameter that fixes it and why, as one sentence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Rejected {
    pub(super) parameter_id: String,
    pub(super) text: String,
}

/// The first value a launch of the estimated configuration would reject, if any.
pub(super) fn rejected(estimate: &EstimateLocalModelResourcesResponse) -> Option<Rejected> {
    estimate
        .hardware_class_estimates
        .iter()
        .find_map(|entry| entry.launch_rejection.as_ref())
        .map(rejection)
}

/// One rejection in words, with the catalog's sentence for its reason.
pub(super) fn rejection(rejection: &LaunchRejection) -> Rejected {
    let (value, limit) = (rejection.value, rejection.limit);
    let kind = match rejection.reason() {
        LaunchRejectionReason::AboveModelMaximum => Some(LaunchRejectionKind::AboveModelMaximum {
            value,
            maximum: limit,
        }),
        LaunchRejectionReason::AboveTotalContext => Some(LaunchRejectionKind::AboveTotalContext {
            value,
            share: limit,
        }),
        LaunchRejectionReason::AboveDerivedTotal => Some(LaunchRejectionKind::AboveDerivedTotal {
            value,
            derived_total: limit,
        }),
        LaunchRejectionReason::NotStepMultiple => {
            Some(LaunchRejectionKind::NotStepMultiple { value, step: limit })
        }
        LaunchRejectionReason::Required => Some(LaunchRejectionKind::Required),
        LaunchRejectionReason::Unspecified => None,
    };
    let text = match kind {
        Some(kind) => sentence(&Rejection::new(&rejection.parameter_id, kind).to_string()),
        None => format!("A launch rejects {} {value}", rejection.parameter_id),
    };
    Rejected {
        parameter_id: rejection.parameter_id.clone(),
        text,
    }
}

/// How far a context field may go and why, for the field's accepted range; none when nothing
/// bounds it.
pub(super) fn bound_text(
    estimate: &EstimateLocalModelResourcesResponse,
    key: &str,
) -> Option<String> {
    bound(estimate, key).map(|(tokens, reason)| format!("up to {tokens} · {reason}"))
}

/// A context field's upper bound in tokens and its reason in words.
pub(super) fn bound(
    estimate: &EstimateLocalModelResourcesResponse,
    key: &str,
) -> Option<(u64, &'static str)> {
    let bound = match key {
        TOTAL_CONTEXT => estimate.total_context_bound.as_ref(),
        CONTEXT_PER_REQUEST => estimate.context_per_request_bound.as_ref(),
        _ => None,
    }?;
    Some((bound.tokens, bound_reason(bound)))
}

/// A note on total context when it is set above what the engine can use, from its bound's reason.
pub(super) fn unused_total(
    estimate: &EstimateLocalModelResourcesResponse,
    total: Option<u64>,
) -> Option<String> {
    let bound = estimate.total_context_bound.as_ref()?;
    (bound.reason() == ContextBoundReason::EngineCannotUseMore
        && total.is_some_and(|total| total > bound.tokens))
    .then(|| format!("The engine uses only {} of it", bound.tokens))
}

/// What happens once an overcommitted total context fills up, as a warning; none when the
/// estimate isn't overcommitted or the engine copes without a word, by moving requests to host
/// memory.
pub(super) fn overcommit_warning(estimate: &EstimateLocalModelResourcesResponse) -> Option<String> {
    overcommit_label(estimate.overcommit.as_ref()?)
        .map(|label| format!("Overcommitted: once the total context is full, {label}"))
}

/// What an overcommitted total context's engine does once its requests fill it; none when it
/// moves them to host memory and resumes them.
pub(super) fn overcommit_label(overcommit: &ContextOvercommit) -> Option<&'static str> {
    match overcommit.consequence() {
        ContextOvercommitConsequence::ActiveRequestsFail => Some("active requests fail"),
        ContextOvercommitConsequence::RequestsRecomputed => Some("requests are recomputed"),
        ContextOvercommitConsequence::RequestsSwapToHost
        | ContextOvercommitConsequence::Unspecified => None,
    }
}

fn bound_reason(bound: &ContextBound) -> &'static str {
    match bound.reason() {
        ContextBoundReason::ModelMaximum => "the model's maximum",
        ContextBoundReason::EngineMaximum => "the engine's maximum",
        ContextBoundReason::EngineCannotUseMore => "the engine can't use more",
        ContextBoundReason::LargestFit => "the largest that fits",
        ContextBoundReason::Unspecified => "the server's limit",
    }
}

/// A text starting with a capital letter.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::model::v1::{
        ContextBound, ContextBoundReason, ContextOvercommit, ContextOvercommitConsequence,
        EstimateLocalModelResourcesResponse, LaunchRejection, LaunchRejectionReason,
    };

    use super::{Rejected, bound_text, overcommit_warning, rejection, unused_total};

    #[test]
    fn a_rejection_reads_as_the_catalog_sentence_for_its_reason() {
        let above = LaunchRejection {
            parameter_id: "total-context".to_owned(),
            reason: LaunchRejectionReason::AboveDerivedTotal as i32,
            value: 40_000,
            limit: 32_768,
        };
        assert_eq!(
            rejection(&above),
            Rejected {
                parameter_id: "total-context".to_owned(),
                text: "Total context of 40000 tokens is above the 32768 tokens the parallel \
                       requests use at this context per request; lower the total context, or \
                       raise the parallel requests or the context per request"
                    .to_owned(),
            }
        );

        let required = LaunchRejection {
            parameter_id: "context-per-request".to_owned(),
            reason: LaunchRejectionReason::Required as i32,
            value: 0,
            limit: 0,
        };
        assert_eq!(
            rejection(&required),
            Rejected {
                parameter_id: "context-per-request".to_owned(),
                text: "Context per request is required, since the engine can't decide it; set it"
                    .to_owned(),
            }
        );
    }

    #[test]
    fn bounds_overcommit_and_unused_total_read_from_the_estimate() {
        let estimate = EstimateLocalModelResourcesResponse {
            total_context_bound: Some(ContextBound {
                tokens: 32_768,
                reason: ContextBoundReason::EngineCannotUseMore as i32,
            }),
            context_per_request_bound: Some(ContextBound {
                tokens: 262_144,
                reason: ContextBoundReason::ModelMaximum as i32,
            }),
            overcommit: Some(ContextOvercommit {
                consequence: ContextOvercommitConsequence::ActiveRequestsFail as i32,
            }),
            ..EstimateLocalModelResourcesResponse::default()
        };

        assert_eq!(
            bound_text(&estimate, "context-per-request").as_deref(),
            Some("up to 262144 · the model's maximum")
        );
        assert_eq!(
            bound_text(&estimate, "total-context").as_deref(),
            Some("up to 32768 · the engine can't use more")
        );
        assert_eq!(bound_text(&estimate, "parallel-requests"), None);
        assert_eq!(
            unused_total(&estimate, Some(65_536)).as_deref(),
            Some("The engine uses only 32768 of it")
        );
        assert_eq!(unused_total(&estimate, Some(32_768)), None);
        assert_eq!(
            overcommit_warning(&estimate).as_deref(),
            Some("Overcommitted: once the total context is full, active requests fail")
        );

        let swaps = EstimateLocalModelResourcesResponse {
            overcommit: Some(ContextOvercommit {
                consequence: ContextOvercommitConsequence::RequestsSwapToHost as i32,
            }),
            ..EstimateLocalModelResourcesResponse::default()
        };
        assert_eq!(overcommit_warning(&swaps), None);
    }
}
