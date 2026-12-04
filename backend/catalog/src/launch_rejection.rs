//! Why a launch rejects engine parameter values, as data rather than text.
//!
//! A rejection names the parameter that fixes it, what its value breaks and the limit involved,
//! so the console, the command line and logs all word and place it the same way. Context behavior
//! checks and engine adapters' own launch limits produce it.

use crate::shared_parameters::{
    CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID, TOTAL_CONTEXT_PARAMETER_ID,
};

/// One parameter value a launch rejects, and why.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{} {kind}", parameter_label(&self.parameter_id))]
pub struct LaunchRejection {
    /// Engine parameter whose value the launch rejects.
    pub parameter_id: String,

    /// What the value breaks, with the values involved.
    pub kind: LaunchRejectionKind,
}

impl LaunchRejection {
    pub fn new(parameter_id: &str, kind: LaunchRejectionKind) -> Self {
        Self {
            parameter_id: parameter_id.to_owned(),
            kind,
        }
    }
}

/// What a rejected value breaks. Context limits are in tokens; a step is in the parameter's unit.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LaunchRejectionKind {
    #[error("of {value} tokens is above the model's maximum context of {maximum} tokens; lower it")]
    AboveModelMaximum { value: u64, maximum: u64 },

    #[error(
        "of {value} tokens is above the {share} tokens one request can use of the total context; lower the context per request or raise the total context"
    )]
    AboveTotalContext { value: u64, share: u64 },

    #[error(
        "of {value} tokens is above the {derived_total} tokens the parallel requests use at this context per request; lower the total context, or raise the parallel requests or the context per request"
    )]
    AboveDerivedTotal { value: u64, derived_total: u64 },

    #[error("of {value} must be a multiple of {step}")]
    NotStepMultiple { value: u64, step: u64 },

    #[error("is required, since the engine can't decide it; set it")]
    Required,
}

impl LaunchRejectionKind {
    /// The rejected value; 0 for a value left empty.
    pub fn value(&self) -> u64 {
        match self {
            Self::AboveModelMaximum { value, .. }
            | Self::AboveTotalContext { value, .. }
            | Self::AboveDerivedTotal { value, .. }
            | Self::NotStepMultiple { value, .. } => *value,
            Self::Required => 0,
        }
    }

    /// The limit the value breaks: a maximum, the share one request can take, the derived total
    /// or the step; 0 for a value left empty.
    pub fn limit(&self) -> u64 {
        match self {
            Self::AboveModelMaximum { maximum: limit, .. }
            | Self::AboveTotalContext { share: limit, .. }
            | Self::AboveDerivedTotal {
                derived_total: limit,
                ..
            }
            | Self::NotStepMultiple { step: limit, .. } => *limit,
            Self::Required => 0,
        }
    }
}

/// Operator name of a parameter, for rejection messages: the shared parameters by name, others
/// by id.
fn parameter_label(parameter_id: &str) -> String {
    match parameter_id {
        TOTAL_CONTEXT_PARAMETER_ID => "total context".to_owned(),
        CONTEXT_PER_REQUEST_PARAMETER_ID => "context per request".to_owned(),
        PARALLEL_REQUESTS_PARAMETER_ID => "parallel requests".to_owned(),
        parameter_id => format!("engine parameter {parameter_id:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{LaunchRejection, LaunchRejectionKind};

    #[test]
    fn a_rejection_names_the_parameter_its_values_and_the_fix() {
        let rejection = LaunchRejection::new(
            "total-context",
            LaunchRejectionKind::AboveDerivedTotal {
                value: 40_000,
                derived_total: 32_768,
            },
        );

        assert_eq!(
            rejection.to_string(),
            "total context of 40000 tokens is above the 32768 tokens the parallel requests use at this context per request; lower the total context, or raise the parallel requests or the context per request"
        );
        assert_eq!(
            (rejection.kind.value(), rejection.kind.limit()),
            (40_000, 32_768)
        );
        let step = LaunchRejection::new(
            "chunk-tokens",
            LaunchRejectionKind::NotStepMultiple {
                value: 1000,
                step: 128,
            },
        );
        assert_eq!(
            step.to_string(),
            "engine parameter \"chunk-tokens\" of 1000 must be a multiple of 128"
        );
        assert_eq!((step.kind.value(), step.kind.limit()), (1000, 128));
    }
}
