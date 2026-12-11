//! The log sources of a model deployment. The owner and the node-side realizer both use them, so
//! neither imports the other.

use dotcore_runtime::RuntimeLogSource;

pub(crate) const MODEL_LOG_SOURCE_NAME: &str = "model";

pub(crate) const MODEL_LOG_SOURCE_LABEL: &str = "Model";

pub(super) fn model_source() -> RuntimeLogSource {
    RuntimeLogSource {
        name: MODEL_LOG_SOURCE_NAME.to_owned(),
        label: MODEL_LOG_SOURCE_LABEL.to_owned(),
    }
}
