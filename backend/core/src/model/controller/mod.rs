//! Temporary home of the model collaborators that have not yet moved to the owner or the realizer.

pub(crate) mod serving_targets;

#[cfg(test)]
pub(crate) mod test_support;

pub use crate::model::owner::InferenceController;
pub use crate::model::owner::logs::ModelDeploymentLogController;
pub(crate) use crate::model::owner::node_targets::NodeTargetProjectorTask;
pub(crate) use crate::model::owner::projection::DeploymentProjection;
pub(crate) use crate::model::realizer::construction::{
    ArtifactDependencies, ModelControllerDependencies, NodeModelRealizerDependencies,
};
pub(crate) use crate::model::realizer::launch_pins::NodePinnedModelInput;
pub(crate) use crate::model::realizer::realization::DurableModelRealizationResults;
pub(crate) use crate::model::realizer::{ModelRealizer, NodeModelLogs};
