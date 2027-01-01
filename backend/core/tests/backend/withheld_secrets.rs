//! Checks that management answers never carry a deployment's secrets.
//!
//! One site holds a provider key, a friend's share and an app's secret parameter. Every read,
//! change response and watch payload about them is searched for the values, and only the reveal
//! calls may return one.

use std::fs;

use dotcore_proto::dotcore::{
    application::v1::{
        ApplicationDeploymentMetadata, CreateApplicationDeploymentRequest,
        GetApplicationDeploymentRequest, ListApplicationDeploymentsRequest, PauseDeploymentRequest,
        RemoveApplicationDeploymentRequest, ResumeDeploymentRequest,
        RevealApplicationDeploymentSecretRequest, UpdateApplicationDeploymentMetadataRequest,
    },
    catalog::v1::{
        ParameterValue, UpstreamModelBoundary, UpstreamModelDataEgressClass, UpstreamModelLocality,
        parameter_value,
    },
    model::v1::{
        ListModelDeploymentsRequest, ModelDeploymentDeclaration, ModelDeploymentDesiredState,
        ModelDeploymentLifecycleTransition, ModelDeploymentMetadata, ModelDeploymentSecret,
        ModelDeploymentSnapshot, OpenAiCompatibleEndpointConfiguration, PauseModelRequest,
        RemoveModelDeploymentRequest, ResumeModelRequest, RevealModelDeploymentSecretRequest,
        UpdateModelDeploymentMetadataRequest, UpstreamModelDeploymentSnapshot,
        UpstreamModelDesiredConfiguration, UpstreamModelInputCapabilities, UpstreamModelSecret,
        model_deployment_secret::Secret, model_deployment_snapshot::Source,
    },
    site::v1::Site,
    watch::v1::{
        ResourceSubscription, WatchResourcesRequest, resource_subscription::Kind,
        resource_watch_service_client::ResourceWatchServiceClient, watch_resources_response::Event,
    },
};
use dotcore_proto::google::protobuf::FieldMask;
use prost::Message;

use crate::{backend_integration::application_lifecycle_configuration, support};

const PROVIDER_KEY: &str = "provider-key-do-not-return";
const SHARE_TOKEN: &str = "share-token-do-not-return";
const SHARE_ADDRESS: &str = "share-address-do-not-return";
const APP_PASSWORD: &str = "app-password-do-not-return";

#[tokio::test]
async fn no_answer_or_stream_carries_a_secret_except_the_reveal() {
    let root = support::temporary_fast_fixture();
    let site_path = root.join("site.yaml");
    let mut site: Site = dotcore_proto::yaml::from_file(&site_path).expect("site fixture");
    let entries = vec![
        upstream(
            "provider",
            PROVIDER_KEY,
            OpenAiCompatibleEndpointConfiguration {
                // Nothing listens on the discard port, so the check fails without leaving the machine.
                base_url: "http://127.0.0.1:9/v1".to_owned(),
                allow_insecure_http: true,
                ..Default::default()
            },
        ),
        upstream(
            "friend",
            SHARE_TOKEN,
            OpenAiCompatibleEndpointConfiguration {
                tailcat_address: SHARE_ADDRESS.to_owned(),
                ..Default::default()
            },
        ),
    ];
    let (deployments, models) = entries.into_iter().unzip();
    site.model_deployments = deployments;
    dotcore::testing::write_site_pair(
        &site_path,
        &site,
        Some(dotcore_proto::dotcore::site::manager::v1::SiteSecrets {
            models,
            ..Default::default()
        }),
    );
    let backend = support::RunningBackend::start(application_lifecycle_configuration(&root)).await;
    let mut applications = backend.application_client();
    let mut answers = Answers::default();

    let created = applications
        .create_application_deployment(CreateApplicationDeploymentRequest {
            application_id: "open-webui".to_owned(),
            placement: Some(support::exact_placement(
                "fixture-node",
                "fixture-application-target",
            )),
            parameter_values: vec![ParameterValue {
                parameter_id: "admin-password".to_owned(),
                value: Some(parameter_value::Value::String(APP_PASSWORD.to_owned())),
            }],
            ..Default::default()
        })
        .await
        .expect("create app")
        .into_inner();
    answers.record("create app", &created);
    let app = created.deployment.expect("created app");
    assert_eq!(app.set_secret_parameter_ids, ["admin-password"]);
    let app_id = app.application_deployment_id;

    answers.search(
        "site.yaml",
        &fs::read(&site_path).expect("public declaration"),
    );
    answers.search(
        "state.pb",
        &fs::read(root.join("state.pb")).expect("owner state"),
    );
    let before = dotcore_site::validation::decode_site(&site_path).expect("saved declarations");
    backend.stop().await;
    let backend = support::RunningBackend::start(application_lifecycle_configuration(&root)).await;
    assert_eq!(
        dotcore_site::validation::decode_site(&site_path).unwrap(),
        before
    );
    let mut models = backend.model_client();
    let mut applications = backend.application_client();
    let mut watch = ResourceWatchServiceClient::new(
        support::management::management_channel(backend.management_address()).await,
    )
    .watch_resources(WatchResourcesRequest {
        subscriptions: [
            Kind::ModelDeployments(Default::default()),
            Kind::ApplicationDeployments(Default::default()),
            Kind::Routes(Default::default()),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, kind)| ResourceSubscription {
            key: index.to_string(),
            kind: Some(kind),
        })
        .collect(),
    })
    .await
    .expect("open watch")
    .into_inner();
    let mut resources = 0;
    loop {
        let event = watch.message().await.expect("watch").expect("open watch");
        answers.record("watch", &event);
        match event.event {
            Some(Event::Resource(_)) => resources += 1,
            Some(Event::SnapshotComplete(_)) => break,
            _ => {}
        }
    }
    assert_eq!(resources, 3, "every subscription delivered its read");

    let listed = models
        .list_model_deployments(ListModelDeploymentsRequest {})
        .await
        .expect("list models")
        .into_inner();
    answers.record("list models", &listed);
    let secrets_of = |id: &str| {
        let deployment = listed
            .deployments
            .iter()
            .find(|deployment| deployment.model_deployment_id == id)
            .expect("listed deployment");
        (
            deployment.friend_model,
            deployment
                .set_secrets
                .iter()
                .map(|secret| secret.secret.clone().expect("named secret"))
                .collect::<Vec<_>>(),
        )
    };
    let api_key = Secret::Upstream(UpstreamModelSecret::ApiKey as i32);
    let address = Secret::Upstream(UpstreamModelSecret::TailcatAddress as i32);
    assert_eq!(secrets_of("provider"), (false, vec![api_key.clone()]));
    assert_eq!(
        secrets_of("friend"),
        (true, vec![api_key.clone(), address.clone()])
    );

    for id in ["provider", "friend"] {
        let id = id.to_owned();
        answers.record(
            "rename model",
            &models
                .update_model_deployment_metadata(UpdateModelDeploymentMetadataRequest {
                    model_deployment_id: id.clone(),
                    metadata: Some(ModelDeploymentMetadata {
                        display_name: Some("Renamed".to_owned()),
                    }),
                    update_mask: Some(mask()),
                })
                .await
                .expect("rename model")
                .into_inner(),
        );
        answers.record(
            "pause model",
            &models
                .pause_model(PauseModelRequest {
                    model_deployment_id: id.clone(),
                })
                .await
                .expect("pause model")
                .into_inner(),
        );
        answers.record(
            "resume model",
            &models
                .resume_model(ResumeModelRequest {
                    model_deployment_id: id,
                })
                .await
                .expect("resume model")
                .into_inner(),
        );
    }
    answers.record(
        "list apps",
        &applications
            .list_application_deployments(ListApplicationDeploymentsRequest {})
            .await
            .expect("list apps")
            .into_inner(),
    );
    answers.record(
        "get app",
        &applications
            .get_application_deployment(GetApplicationDeploymentRequest {
                application_deployment_id: app_id.clone(),
            })
            .await
            .expect("get app")
            .into_inner(),
    );
    answers.record(
        "rename app",
        &applications
            .update_application_deployment_metadata(UpdateApplicationDeploymentMetadataRequest {
                application_deployment_id: app_id.clone(),
                metadata: Some(ApplicationDeploymentMetadata {
                    display_name: Some("Renamed".to_owned()),
                }),
                update_mask: Some(mask()),
            })
            .await
            .expect("rename app")
            .into_inner(),
    );
    answers.record(
        "pause app",
        &applications
            .pause_deployment(PauseDeploymentRequest {
                application_deployment_id: app_id.clone(),
            })
            .await
            .expect("pause app")
            .into_inner(),
    );

    let mut reveal_model = async |id: &str, secret: Secret| {
        models
            .reveal_model_deployment_secret(RevealModelDeploymentSecretRequest {
                model_deployment_id: id.to_owned(),
                secret: Some(ModelDeploymentSecret {
                    secret: Some(secret),
                }),
            })
            .await
            .map(|response| response.into_inner().value)
    };
    assert_eq!(
        reveal_model("provider", api_key.clone())
            .await
            .expect("provider key"),
        PROVIDER_KEY
    );
    for secret in [api_key, address] {
        let refused = reveal_model("friend", secret)
            .await
            .expect_err("a friend's secret");
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        answers.record_text("friend reveal", refused.message());
    }
    let mut reveal_app = async |parameter_id: &str| {
        applications
            .reveal_application_deployment_secret(RevealApplicationDeploymentSecretRequest {
                application_deployment_id: app_id.clone(),
                parameter_id: parameter_id.to_owned(),
            })
            .await
            .map(|response| response.into_inner().value)
    };
    assert_eq!(
        reveal_app("admin-password").await.expect("app password"),
        APP_PASSWORD
    );
    assert_eq!(
        reveal_app("admin-email")
            .await
            .expect_err("a parameter that isn't a secret")
            .code(),
        tonic::Code::NotFound
    );

    answers.record(
        "resume app",
        &applications
            .resume_deployment(ResumeDeploymentRequest {
                application_deployment_id: app_id.clone(),
            })
            .await
            .expect("resume app")
            .into_inner(),
    );
    answers.record(
        "remove app",
        &applications
            .remove_application_deployment(RemoveApplicationDeploymentRequest {
                application_deployment_id: app_id,
            })
            .await
            .expect("remove app")
            .into_inner(),
    );
    for id in ["provider", "friend"] {
        answers.record(
            "remove model",
            &models
                .remove_model_deployment(RemoveModelDeploymentRequest {
                    model_deployment_id: id.to_owned(),
                })
                .await
                .expect("remove model")
                .into_inner(),
        );
    }
    backend.stop().await;

    assert_eq!(answers.leaks, Vec::<String>::new());
}

/// The planted secrets found in the answers recorded so far, each with the call that returned it.
#[derive(Default)]
struct Answers {
    leaks: Vec<String>,
}

impl Answers {
    fn record(&mut self, call: &str, answer: &impl Message) {
        self.search(call, &answer.encode_to_vec());
    }

    fn record_text(&mut self, call: &str, text: &str) {
        self.search(call, text.as_bytes());
    }

    fn search(&mut self, call: &str, bytes: &[u8]) {
        for secret in [PROVIDER_KEY, SHARE_TOKEN, SHARE_ADDRESS, APP_PASSWORD] {
            if bytes
                .windows(secret.len())
                .any(|window| window == secret.as_bytes())
            {
                self.leaks.push(format!("{call}: {secret}"));
            }
        }
    }
}

fn mask() -> FieldMask {
    FieldMask {
        paths: vec!["display_name".to_owned()],
    }
}

fn upstream(
    id: &str,
    api_key: &str,
    endpoint: OpenAiCompatibleEndpointConfiguration,
) -> (
    ModelDeploymentDeclaration,
    dotcore_proto::dotcore::site::manager::v1::ModelSecrets,
) {
    let (stored, private) = dotcore::testing::upstream_fixture_parts(
        id,
        &UpstreamModelDesiredConfiguration {
            upstream_model_id: "model".to_owned(),
            api_key: api_key.to_owned(),
            input_capabilities: Some(UpstreamModelInputCapabilities {
                supports_text: true,
                supports_image: false,
            }),
            endpoint: Some(endpoint),
            boundary: Some(UpstreamModelBoundary {
                locality: UpstreamModelLocality::Private as i32,
                trust_domain: "fixture".to_owned(),
                data_egress_class: UpstreamModelDataEgressClass::PrivateNetwork as i32,
            }),
        },
    );
    (
        ModelDeploymentDeclaration {
            model_deployment_id: id.to_owned(),
            model_deployment_name: id.to_owned(),
            snapshot: Some(ModelDeploymentSnapshot {
                source: Some(Source::Upstream(UpstreamModelDeploymentSnapshot {
                    upstream_model_template: Some(
                        dotcore_catalog::test_support::openai_compatible_template(),
                    ),
                })),
            }),
            desired_state: ModelDeploymentDesiredState::Present as i32,
            upstream_desired_configuration: Some(stored),
            lifecycle_generation: 1,
            lifecycle_transition: ModelDeploymentLifecycleTransition::Create as i32,
            ..Default::default()
        },
        private,
    )
}
