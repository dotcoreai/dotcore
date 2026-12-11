//! The log sources of a model deployment and the selection of the ones a caller asks for. The
//! owner and the node-side realizer both use them, so neither imports the other.

use dotcore_runtime::{RuntimeLogSource, RuntimeLogSourceSelection};

use crate::management_logs::DeploymentLogError;

pub(crate) const MODEL_LOG_SOURCE_NAME: &str = "model";

pub(crate) const MODEL_LOG_SOURCE_LABEL: &str = "Model";

pub(in crate::model) fn model_source() -> RuntimeLogSource {
    RuntimeLogSource {
        name: MODEL_LOG_SOURCE_NAME.to_owned(),
        label: MODEL_LOG_SOURCE_LABEL.to_owned(),
    }
}

pub(in crate::model) fn select_sources(
    requested: &[String],
    declared: &[RuntimeLogSource],
) -> Result<RuntimeLogSourceSelection, DeploymentLogError> {
    let selected = if requested.is_empty() {
        declared.to_vec()
    } else {
        requested
            .iter()
            .map(|name| {
                declared
                    .iter()
                    .find(|source| source.name == *name)
                    .cloned()
                    .ok_or(DeploymentLogError::InvalidSource)
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    RuntimeLogSourceSelection::new(selected).map_err(DeploymentLogError::configuration)
}
