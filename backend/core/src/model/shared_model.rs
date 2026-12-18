//! How a friend's model is declared: the upstream deployment a share string turns into, and how
//! its configuration tells the share it was added from.

use dotcore_catalog::OPENAI_COMPATIBLE_TEMPLATE_ID;
use dotcore_proto::dotcore::{
    catalog::v1::{UpstreamModelBoundary, UpstreamModelDataEgressClass, UpstreamModelLocality},
    model::v1::{
        CreateUpstreamModelDeploymentRequest, OpenAiCompatibleEndpointConfiguration,
        UpstreamModelDesiredConfiguration, UpstreamModelInputCapabilities,
    },
};

use subtle::ConstantTimeEq;

use crate::{access::ShareString, upstream_transport::UpstreamEndpoint};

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

/// The name a friend's model is shared as, which its configuration keeps as the upstream model
/// id. A friend's model added without a route name is routed under it.
pub(crate) fn shared_name(configuration: &UpstreamModelDesiredConfiguration) -> &str {
    &configuration.upstream_model_id
}

/// The share a friend's model was added from, as its configuration records it: the sharing
/// site's tailcat address and the share token. Two friend's models with the same ones come from
/// the same share.
pub(crate) struct AddedShareKey<'a> {
    address: &'a str,
    token: &'a str,
}

impl<'a> AddedShareKey<'a> {
    /// The share `configuration` comes from, when it declares a friend's model with a token.
    pub(crate) fn of(configuration: &'a UpstreamModelDesiredConfiguration) -> Option<Self> {
        let endpoint = configuration.endpoint.as_ref()?;
        let reaches_share = UpstreamEndpoint::from_configuration(endpoint)
            .is_ok_and(|endpoint| endpoint.is_share());
        (reaches_share && !configuration.api_key.is_empty()).then_some(Self {
            address: &endpoint.tailcat_address,
            token: &configuration.api_key,
        })
    }

    /// Whether `other` is the same share. Address and token are credentials, so both are always
    /// compared, each in time that depends only on their lengths.
    pub(crate) fn is_same_share(&self, other: &AddedShareKey<'_>) -> bool {
        let address = self.address.as_bytes().ct_eq(other.address.as_bytes());
        let token = self.token.as_bytes().ct_eq(other.token.as_bytes());
        bool::from(address & token)
    }
}

#[cfg(test)]
mod tests {
    use dotcore_domain::deployment::secret::SecretValue;

    use super::*;

    #[test]
    fn a_share_is_the_same_only_with_the_same_address_and_token() {
        let configuration = |address: &str, token: &str| {
            shared_model_request(ShareString {
                address: SecretValue::new(address),
                token: SecretValue::new(token),
                shared_name: "gemma".to_owned(),
                shared_by: "home".to_owned(),
            })
            .desired_configuration
            .expect("configuration")
        };
        let added = configuration("friend.example.ts.net:443", "share-1.secret");
        let added = AddedShareKey::of(&added).expect("a friend's model");
        let same = |other: &UpstreamModelDesiredConfiguration| {
            AddedShareKey::of(other).map(|other| added.is_same_share(&other))
        };

        assert_eq!(
            same(&configuration(
                "friend.example.ts.net:443",
                "share-1.secret"
            )),
            Some(true)
        );
        assert_eq!(
            same(&configuration(
                "friend.example.ts.net:443",
                "share-2.secret"
            )),
            Some(false)
        );
        assert_eq!(
            same(&configuration("other.example.ts.net:443", "share-1.secret")),
            Some(false)
        );
        assert_eq!(
            same(&configuration("friend.example.ts.net:443", "")),
            None,
            "a model without a token holds no share"
        );
        let mut plain = configuration("friend.example.ts.net:443", "share-1.secret");
        if let Some(endpoint) = plain.endpoint.as_mut() {
            endpoint.tailcat_address.clear();
            endpoint.base_url = "https://api.example.com/v1".to_owned();
        }
        assert_eq!(same(&plain), None, "a plain upstream model holds no share");
    }
}
