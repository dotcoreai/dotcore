//! What a model deployment's declaration says it serves: request kinds and input modalities.
//!
//! Local deployments declare them in their snapshot; upstream deployments declare them in their
//! configured input capabilities.

use std::collections::BTreeSet;

use dotcore_proto::dotcore::{
    catalog::v1::{InferenceRequestKind, ModelInputModality},
    model::v1::{ModelDeploymentDeclaration, model_deployment_snapshot::Source},
};

/// Returns the request kinds a model deployment declares: its snapshot's kinds for a local
/// deployment, and chat only for an upstream one. Unknown wire values are ignored.
pub fn declared_request_kinds(
    declaration: &ModelDeploymentDeclaration,
) -> BTreeSet<InferenceRequestKind> {
    match declaration
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.source.as_ref())
    {
        Some(Source::Local(local)) => local
            .request_kinds
            .iter()
            .filter_map(|value| InferenceRequestKind::try_from(*value).ok())
            .filter(|kind| *kind != InferenceRequestKind::Unspecified)
            .collect(),
        Some(Source::Upstream(_)) => BTreeSet::from([InferenceRequestKind::Chat]),
        None => BTreeSet::new(),
    }
}

/// Returns whether a model deployment declares text input: its snapshot's input modalities for a
/// local deployment, and its configured input capabilities for an upstream one.
pub fn declared_text_support(declaration: &ModelDeploymentDeclaration) -> bool {
    match declaration
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.source.as_ref())
    {
        Some(Source::Local(local)) => {
            local
                .input_capabilities
                .as_ref()
                .is_some_and(|capabilities| {
                    capabilities
                        .supported_modalities
                        .contains(&(ModelInputModality::Text as i32))
                })
        }
        Some(Source::Upstream(_)) => declaration
            .upstream_desired_configuration
            .as_ref()
            .and_then(|configuration| configuration.input_capabilities.as_ref())
            .is_some_and(|capabilities| capabilities.supports_text),
        None => false,
    }
}

/// Returns whether a model deployment declares image input: its snapshot's image input capacity
/// for a local deployment, and its configured input capabilities for an upstream one.
pub fn declared_image_support(declaration: &ModelDeploymentDeclaration) -> bool {
    match declaration
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.source.as_ref())
    {
        Some(Source::Local(local)) => local
            .input_capabilities
            .as_ref()
            .is_some_and(|capabilities| capabilities.image_input_capacity.is_some()),
        Some(Source::Upstream(_)) => declaration
            .upstream_desired_configuration
            .as_ref()
            .and_then(|configuration| configuration.input_capabilities.as_ref())
            .is_some_and(|capabilities| capabilities.supports_image),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::{
        catalog::v1::{ModelImageInputCapacity, ModelInputCapabilities},
        model::v1::{
            ModelDeploymentSnapshot, UpstreamModelDeploymentSnapshot,
            UpstreamModelDesiredConfiguration, UpstreamModelInputCapabilities,
        },
    };

    use super::*;
    use crate::test_support::model::local_model_snapshot;

    #[test]
    fn declared_request_kinds_follow_the_snapshot_and_upstreams_serve_chat_only() {
        assert_eq!(
            declared_request_kinds(&local(&[
                InferenceRequestKind::Decision,
                InferenceRequestKind::Chat
            ])),
            BTreeSet::from([InferenceRequestKind::Chat, InferenceRequestKind::Decision])
        );
        assert_eq!(
            declared_request_kinds(&local(&[InferenceRequestKind::Decision])),
            BTreeSet::from([InferenceRequestKind::Decision])
        );
        assert_eq!(
            declared_request_kinds(&upstream(true, false)),
            BTreeSet::from([InferenceRequestKind::Chat])
        );
        assert_eq!(
            declared_request_kinds(&ModelDeploymentDeclaration::default()),
            BTreeSet::new()
        );
    }

    #[test]
    fn declared_input_support_follows_the_snapshot_or_the_upstream_configuration() {
        let mut text_only = local(&[]);
        let mut image = local(&[]);
        for (declaration, capabilities) in [
            (
                &mut text_only,
                ModelInputCapabilities {
                    supported_modalities: vec![ModelInputModality::Text as i32],
                    image_input_capacity: None,
                },
            ),
            (
                &mut image,
                ModelInputCapabilities {
                    supported_modalities: Vec::new(),
                    image_input_capacity: Some(ModelImageInputCapacity::default()),
                },
            ),
        ] {
            let Some(Source::Local(local)) = declaration
                .snapshot
                .as_mut()
                .and_then(|snapshot| snapshot.source.as_mut())
            else {
                panic!("local fixture snapshot");
            };
            local.input_capabilities = Some(capabilities);
        }

        assert_eq!(
            [
                declared_text_support(&text_only),
                declared_image_support(&text_only)
            ],
            [true, false]
        );
        assert_eq!(
            [
                declared_text_support(&image),
                declared_image_support(&image)
            ],
            [false, true]
        );
        assert_eq!(
            [
                declared_text_support(&upstream(true, false)),
                declared_image_support(&upstream(true, false))
            ],
            [true, false]
        );
        assert_eq!(
            [
                declared_text_support(&ModelDeploymentDeclaration::default()),
                declared_image_support(&ModelDeploymentDeclaration::default())
            ],
            [false, false]
        );
    }

    fn local(kinds: &[InferenceRequestKind]) -> ModelDeploymentDeclaration {
        let mut snapshot = local_model_snapshot("model");
        let Some(Source::Local(local)) = snapshot.source.as_mut() else {
            panic!("local fixture snapshot");
        };
        local.request_kinds = kinds.iter().map(|kind| *kind as i32).collect();
        ModelDeploymentDeclaration {
            snapshot: Some(snapshot),
            ..Default::default()
        }
    }

    fn upstream(supports_text: bool, supports_image: bool) -> ModelDeploymentDeclaration {
        ModelDeploymentDeclaration {
            snapshot: Some(ModelDeploymentSnapshot {
                source: Some(Source::Upstream(UpstreamModelDeploymentSnapshot::default())),
            }),
            upstream_desired_configuration: Some(UpstreamModelDesiredConfiguration {
                input_capabilities: Some(UpstreamModelInputCapabilities {
                    supports_text,
                    supports_image,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}
