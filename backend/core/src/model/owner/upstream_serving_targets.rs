//! Builder of the upstream serving targets the owner publishes from upstream declarations and,
//! for a friend's model, what its sharing site last showed.

use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::{
    catalog::v1::UpstreamWireProtocol,
    model::v1::{
        ModelDeploymentDeclaration, SharingSiteObservation, UpstreamModelDeploymentSnapshot,
        UpstreamModelDesiredConfiguration, model_deployment_snapshot::Source,
    },
};
use prost::Message;
use sha2::{Digest, Sha256};

use crate::model::deployment_state::configuration;
use crate::model::lifecycle::ModelLifecycleError;
use crate::serving_state::{ServingTarget, UpstreamDispatch, UpstreamServingTarget};
use crate::upstream_endpoint::UpstreamEndpoint;

/// Builds one eligible generic remote route from generation-scoped declarations. A friend's
/// model takes image input and context per request from `sharing_site`, what its sharing site
/// last showed, and takes no image input until it has shown one.
pub(super) fn upstream_serving_targets(
    deployment: &ModelDeploymentDeclaration,
    desired: &UpstreamModelDesiredConfiguration,
    sharing_site: Option<&SharingSiteObservation>,
) -> Result<Vec<ServingTarget>, ModelLifecycleError> {
    let upstream = deployment
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.source.as_ref())
        .and_then(|source| match source {
            Source::Upstream(upstream) => Some(upstream),
            Source::Local(_) => None,
        })
        .ok_or_else(|| {
            configuration("desired deployment has no immutable upstream model snapshot")
        })?;
    let template = upstream
        .upstream_model_template
        .as_ref()
        .ok_or_else(|| configuration("Upstream model snapshot has no upstream model template"))?;
    let endpoint = desired
        .endpoint
        .as_ref()
        .ok_or_else(|| configuration("Upstream model has no endpoint configuration"))?;
    let boundary = desired
        .boundary
        .clone()
        .ok_or_else(|| configuration("Upstream model has no data-boundary metadata"))?;
    let input = desired
        .input_capabilities
        .as_ref()
        .ok_or_else(|| configuration("Upstream model has no declared input capabilities"))?;
    let wire_protocol = UpstreamWireProtocol::try_from(template.wire_protocol)
        .map_err(|_| configuration("Upstream wire protocol is invalid"))?;
    let endpoint = UpstreamEndpoint::from_configuration(endpoint)
        .map_err(|_| configuration("Upstream model dispatch endpoint is invalid"))?;
    let (supports_image, context_per_request) = match &endpoint {
        UpstreamEndpoint::BaseUrl(_) => (input.supports_image, None),
        UpstreamEndpoint::Tailcat(_) => (
            sharing_site.is_some_and(|observation| observation.image_input),
            sharing_site.and_then(|observation| observation.context_per_request),
        ),
    };
    let target = UpstreamServingTarget {
        lifecycle_generation: deployment.lifecycle_generation,
        deployment_id: ModelDeploymentId(deployment.model_deployment_id.clone()),
        reconcile_generation: upstream_reconcile_generation(deployment),
        upstream_model_template_id: template.upstream_model_template_id.clone(),
        wire_protocol,
        supports_text: input.supports_text,
        supports_image,
        context_per_request,
        boundary,
        dispatch: UpstreamDispatch {
            endpoint,
            upstream_model_id: desired.upstream_model_id.clone(),
            api_key: desired.api_key.clone(),
        },
    };
    Ok(vec![ServingTarget::Upstream(target)])
}

fn upstream_reconcile_generation(deployment: &ModelDeploymentDeclaration) -> u64 {
    let projection = UpstreamServingGenerationProjection {
        deployment_id: deployment.model_deployment_id.clone(),
        snapshot: deployment.snapshot.as_ref().and_then(|snapshot| {
            match snapshot.source.as_ref() {
                Some(Source::Upstream(upstream)) => Some(upstream.clone()),
                Some(Source::Local(_)) | None => None,
            }
        }),
        desired_configuration: deployment.upstream_desired_configuration.clone(),
    };
    let digest = Sha256::digest(projection.encode_to_vec());
    u64::from_be_bytes(
        digest[..8]
            .try_into()
            .expect("SHA-256 prefix has eight bytes"),
    )
}

/// Canonical serving-relevant projection for one upstream model deployment.
///
/// Presentation metadata is deliberately absent so name-only mutations preserve
/// the private serving target generation.
#[derive(Clone, Message)]
struct UpstreamServingGenerationProjection {
    #[prost(string, tag = "1")]
    deployment_id: String,

    #[prost(message, optional, tag = "2")]
    snapshot: Option<UpstreamModelDeploymentSnapshot>,

    #[prost(message, optional, tag = "3")]
    desired_configuration: Option<dotcore_proto::dotcore::model::v1::StoredUpstreamConfiguration>,
}

#[cfg(test)]
mod tests {
    use dotcore_domain::deployment::ModelDeploymentId;
    use dotcore_proto::dotcore::{
        catalog::v1::{
            UpstreamModelBoundary, UpstreamModelDataEgressClass, UpstreamModelLocality,
            UpstreamModelTemplate, UpstreamWireProtocol,
        },
        model::v1::{
            ModelDeploymentDeclaration, ModelDeploymentDesiredState, ModelDeploymentSnapshot,
            OpenAiCompatibleEndpointConfiguration, UpstreamModelDeploymentSnapshot,
            UpstreamModelDesiredConfiguration, UpstreamModelInputCapabilities,
            model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
        },
    };

    use super::*;
    use crate::serving_state::{ServingTargetsPublisher, ServingTargetsRevocationReason};

    #[test]
    fn upstream_generation_excludes_presentation_name() {
        let (deployment, _) = upstream_deployment("test-secret", "upstream-model");
        let generation = upstream_reconcile_generation(&deployment);
        let mut renamed = deployment;
        renamed.model_deployment_name = "Renamed upstream deployment".to_owned();

        assert_eq!(upstream_reconcile_generation(&renamed), generation);
    }

    #[test]
    fn renaming_upstream_deployment_preserves_its_target_generation_and_lease() {
        let (deployment, input) = upstream_deployment("test-secret", "upstream-model");
        let (publisher, sources) = ServingTargetsPublisher::new();
        publisher.publish(
            upstream_serving_targets(&deployment, &input, None).expect("initial upstream target"),
        );
        let mut initial = sources.snapshot();
        let target = initial.targets.remove(0);
        let lease = sources.lease_for(&target).expect("initial target lease");
        let (epoch, mut revocation) = lease.into_parts();

        let mut renamed = deployment.clone();
        renamed.model_deployment_name = "Renamed deployment".to_owned();
        assert_eq!(
            upstream_reconcile_generation(&renamed),
            upstream_reconcile_generation(&deployment)
        );
        publisher.upsert_deployment(
            &ModelDeploymentId(deployment.model_deployment_id.clone()),
            upstream_serving_targets(&renamed, &input, None).expect("renamed upstream target"),
        );

        assert_eq!(sources.snapshot().targets, vec![target.clone()]);
        let retained = sources.lease_for(&target).expect("retained target lease");
        assert_eq!(retained.into_parts().0, epoch);
        assert_eq!(*revocation.borrow(), None);

        let mut edited = renamed;
        let mut input = input;
        input.api_key = "replacement-key".into();
        edited.upstream_desired_configuration = Some(
            crate::model::repository::upstream_parts(&edited.model_deployment_id, &input, None)
                .unwrap()
                .0,
        );
        assert_ne!(
            upstream_reconcile_generation(&edited),
            upstream_reconcile_generation(&deployment)
        );
        publisher.upsert_deployment(
            &ModelDeploymentId(deployment.model_deployment_id),
            upstream_serving_targets(&edited, &input, None).expect("edited upstream target"),
        );
        assert_eq!(
            *revocation.borrow_and_update(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
    }

    #[test]
    fn upstream_target_carries_complete_metadata_and_redacts_private_dispatch() {
        let (deployment, input) = upstream_deployment("test-secret", "upstream-model");
        let targets = upstream_serving_targets(&deployment, &input, None).expect("upstream target");
        let [ServingTarget::Upstream(target)] = targets.as_slice() else {
            panic!("expected upstream target");
        };

        assert_eq!(target.deployment_id.0, "upstream-deployment");
        assert_eq!(target.upstream_model_template_id, "openai-compatible");
        assert_eq!(target.wire_protocol, UpstreamWireProtocol::OpenaiCompatible);
        assert!(target.supports_text);
        assert!(target.supports_image);
        assert_eq!(target.boundary.trust_domain, "endpoint.example");
        assert_eq!(
            target.dispatch().endpoint,
            UpstreamEndpoint::BaseUrl("https://endpoint.example/v1".parse().expect("URL"))
        );
        assert_eq!(target.dispatch().upstream_model_id, "upstream-model");
        assert_eq!(target.dispatch().api_key, "test-secret");
        assert!(!format!("{target:?}").contains("test-secret"));
        assert!(!format!("{:?}", target.dispatch()).contains("test-secret"));

        let (replacement, input) = upstream_deployment("replacement-secret", "replacement-model");
        let replacement =
            upstream_serving_targets(&replacement, &input, None).expect("replacement target");
        let [ServingTarget::Upstream(replacement)] = replacement.as_slice() else {
            panic!("expected replacement upstream target");
        };
        assert_ne!(
            target.reconcile_generation,
            replacement.reconcile_generation
        );
    }

    fn upstream_deployment(
        api_key: &str,
        upstream_model_id: &str,
    ) -> (
        ModelDeploymentDeclaration,
        UpstreamModelDesiredConfiguration,
    ) {
        let input = UpstreamModelDesiredConfiguration {
            upstream_model_id: upstream_model_id.to_owned(),
            api_key: api_key.to_owned(),
            input_capabilities: Some(UpstreamModelInputCapabilities {
                supports_text: true,
                supports_image: true,
            }),
            endpoint: Some(OpenAiCompatibleEndpointConfiguration {
                base_url: "https://endpoint.example/v1".to_owned(),
                allow_insecure_http: false,
                tailcat_address: String::new(),
            }),
            boundary: Some(UpstreamModelBoundary {
                locality: UpstreamModelLocality::PublicExternal as i32,
                trust_domain: "endpoint.example".to_owned(),
                data_egress_class: UpstreamModelDataEgressClass::PublicInternet as i32,
            }),
        };
        let config = crate::model::repository::upstream_parts("upstream-deployment", &input, None)
            .unwrap()
            .0;
        (
            ModelDeploymentDeclaration {
                model_deployment_id: "upstream-deployment".to_owned(),
                snapshot: Some(ModelDeploymentSnapshot {
                    source: Some(ModelDeploymentSnapshotSource::Upstream(
                        UpstreamModelDeploymentSnapshot {
                            upstream_model_template: Some(UpstreamModelTemplate {
                                upstream_model_template_id: "openai-compatible".to_owned(),
                                display_name: "OpenAI-compatible".to_owned(),
                                wire_protocol: UpstreamWireProtocol::OpenaiCompatible as i32,
                            }),
                        },
                    )),
                }),
                desired_state: ModelDeploymentDesiredState::Present as i32,
                upstream_desired_configuration: Some(config),
                ..Default::default()
            },
            input,
        )
    }
}
