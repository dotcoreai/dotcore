//! Unit-test fixtures for the owner tests.

use dotcore_proto::dotcore::model::v1::{
    ModelDeploymentDeclaration, OpenAiCompatibleEndpointConfiguration,
    UpstreamModelDesiredConfiguration,
};

use crate::model::test_support::valid_upstream_desired_deployment;

/// The tailcat address of the friend's model fixtures; a credential no output may show.
pub(super) const FRIEND_ADDRESS: &str = "tailcat-address-secret";

/// The share token of the friend's model fixtures; a credential no output may show.
pub(super) const FRIEND_TOKEN: &str = "share-1.token-secret";

pub(super) fn upstream_desired_deployment() -> ModelDeploymentDeclaration {
    let mut deployment = valid_upstream_desired_deployment();
    deployment.model_deployment_id = "deployment".to_owned();
    deployment
}

/// A friend's model: an upstream deployment of the shared model `gemma` at the sharing site's
/// tailcat address, with its share token.
pub(super) fn friend_desired_deployment() -> ModelDeploymentDeclaration {
    let mut deployment = valid_upstream_desired_deployment();
    deployment.model_deployment_id = "friend".to_owned();
    deployment.upstream_desired_configuration = Some(
        crate::model::repository::upstream_parts("friend", &friend_configuration(), None)
            .unwrap()
            .0,
    );
    deployment
}

/// The configuration of [`friend_desired_deployment`].
pub(super) fn friend_configuration() -> UpstreamModelDesiredConfiguration {
    let configuration = valid_upstream_desired_deployment()
        .upstream_desired_configuration
        .expect("upstream configuration");
    let mut configuration = crate::model::repository::public_upstream(&configuration);
    configuration.upstream_model_id = "gemma".to_owned();
    configuration.api_key = FRIEND_TOKEN.to_owned();
    configuration.endpoint = Some(OpenAiCompatibleEndpointConfiguration {
        base_url: String::new(),
        allow_insecure_http: false,
        tailcat_address: FRIEND_ADDRESS.to_owned(),
    });
    configuration
        .boundary
        .as_mut()
        .expect("boundary")
        .trust_domain = "home".to_owned();
    configuration
}

/// A sharing site's model listing of `gemma` in `state`, with its context and image input.
pub(super) fn share_listing(state: &str) -> Vec<u8> {
    format!(
        r#"{{"object":"list","data":[{{"id":"gemma","object":"model","created":0,"owned_by":"dotcore","context_length":32768,"dotcore":{{"state":"{state}","image_input":true}}}}]}}"#
    )
    .into_bytes()
}
