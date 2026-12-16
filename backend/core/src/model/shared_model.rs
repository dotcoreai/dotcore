//! How a friend's model is declared: the upstream deployment a share string turns into.

use dotcore_catalog::OPENAI_COMPATIBLE_TEMPLATE_ID;
use dotcore_proto::dotcore::{
    catalog::v1::{UpstreamModelBoundary, UpstreamModelDataEgressClass, UpstreamModelLocality},
    model::v1::{
        CreateUpstreamModelDeploymentRequest, OpenAiCompatibleEndpointConfiguration,
        UpstreamModelDesiredConfiguration, UpstreamModelInputCapabilities,
    },
};

use crate::access::ShareString;

/// The upstream deployment of a friend's model: the OpenAI-compatible template reaching the
/// sharing site's tailcat address with the share token, external and trusted as the sharing site.
/// It declares no image input: routing takes image input and context per request from what the
/// sharing site shows on each health check.
pub(crate) fn shared_model_request(share: ShareString) -> CreateUpstreamModelDeploymentRequest {
    CreateUpstreamModelDeploymentRequest {
        upstream_model_template_id: OPENAI_COMPATIBLE_TEMPLATE_ID.to_owned(),
        desired_configuration: Some(UpstreamModelDesiredConfiguration {
            upstream_model_id: share.shared_name,
            api_key: share.token.expose().to_owned(),
            input_capabilities: Some(UpstreamModelInputCapabilities {
                supports_text: true,
                supports_image: false,
            }),
            endpoint: Some(OpenAiCompatibleEndpointConfiguration {
                base_url: String::new(),
                allow_insecure_http: false,
                tailcat_address: share.address.expose().to_owned(),
            }),
            boundary: Some(UpstreamModelBoundary {
                locality: UpstreamModelLocality::PublicExternal as i32,
                trust_domain: share.shared_by,
                data_egress_class: UpstreamModelDataEgressClass::PublicInternet as i32,
            }),
        }),
    }
}
