//! Unit-test fixtures for the owner tests.

use dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration;

use crate::model::test_support::valid_upstream_desired_deployment;

pub(in crate::model) fn upstream_desired_deployment() -> ModelDeploymentDeclaration {
    let mut deployment = valid_upstream_desired_deployment();
    deployment.model_deployment_id = "deployment".to_owned();
    deployment
}
