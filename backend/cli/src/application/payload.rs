//! The deploy payload of one application: its name, the parameter values it sets and the storage
//! placements it picks, and the create request it becomes.
//!
//! Overrides are typed against the catalog application's parameters, so an unknown parameter or a
//! mistyped value fails before anything is sent; everything else is the server's to check. A
//! storage binding with more than one placement is picked with an override of its own, named
//! after its service and binding.

use dotcore_proto::dotcore::{
    application::v1::{ApplicationStorageChoice, CreateApplicationDeploymentRequest},
    catalog::v1::{Application, ParameterValue, StorageBinding, StoragePlacement},
};

use super::selection::Selection;
use crate::deploy::{PlainValue, Setting, SettingError, known, parameter_value};

/// The `--set` prefix that picks a storage placement rather than a parameter value.
pub(super) const STORAGE_PREFIX: &str = "storage.";

/// What an application deployment changes from its catalog defaults.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct AppPayload {
    /// Display name; the application's when left out.
    pub(super) name: Option<String>,

    /// Parameter values, in the order first set; the server fills the rest.
    pub(super) parameters: Vec<ParameterValue>,

    /// Storage placements picked, in the order first set; the rest take their first placement.
    pub(super) storage: Vec<ApplicationStorageChoice>,
}

impl AppPayload {
    /// The payload the overrides ask for, typed against the application's parameters and storage
    /// bindings. A later override of the same key replaces an earlier one.
    pub(super) fn from_settings(
        application: &Application,
        settings: &[Setting],
    ) -> Result<Self, PayloadError> {
        let definitions = application
            .graph
            .as_ref()
            .map(|graph| graph.parameters.as_slice())
            .unwrap_or_default();
        let mut payload = Self::default();
        for setting in settings {
            match setting.key.strip_prefix(STORAGE_PREFIX) {
                Some(key) => payload.set_storage(storage_choice(application, key, &setting.value)?),
                None => payload.set_parameter(parameter_value(
                    definitions,
                    &setting.key,
                    &setting.value,
                )?),
            }
        }
        Ok(payload)
    }

    /// Sets a parameter value, replacing an earlier one.
    pub(super) fn set_parameter(&mut self, value: ParameterValue) {
        match self
            .parameters
            .iter_mut()
            .find(|set| set.parameter_id == value.parameter_id)
        {
            Some(set) => *set = value,
            None => self.parameters.push(value),
        }
    }

    /// Picks a storage placement, replacing an earlier pick of the same binding.
    pub(super) fn set_storage(&mut self, choice: ApplicationStorageChoice) {
        match self.storage.iter_mut().find(|set| {
            set.service_name == choice.service_name && set.binding_name == choice.binding_name
        }) {
            Some(set) => *set = choice,
            None => self.storage.push(choice),
        }
    }
}

/// The request creating the payload's deployment of the selection; every deploy sends this one.
pub(super) fn create_request(
    selection: &Selection,
    payload: &AppPayload,
) -> CreateApplicationDeploymentRequest {
    CreateApplicationDeploymentRequest {
        application_id: selection.application.application_id.clone(),
        placement: Some(selection.target.placement.clone()),
        inference_route_id: selection.route.as_ref().map(|route| route.route_id.clone()),
        expected_inference_route_generation: selection
            .route
            .as_ref()
            .map_or(0, |route| route.generation),
        application_deployment_name: payload.name.clone(),
        parameter_values: payload.parameters.clone(),
        storage_choices: payload.storage.clone(),
    }
}

/// One storage binding an operator can place, in declaration order: a binding with more than one
/// placement.
#[derive(Clone, Copy, Debug)]
pub(super) struct StorageChoice<'a> {
    /// The service the binding belongs to.
    pub(super) service: &'a str,

    /// The binding.
    pub(super) binding: &'a StorageBinding,
}

impl StorageChoice<'_> {
    /// The override key that picks this binding's placement, without the storage prefix.
    pub(super) fn key(&self) -> String {
        format!("{}.{}", self.service, self.binding.binding_name)
    }
}

/// The storage bindings with more than one placement, across every service in declaration order.
pub(super) fn storage_choices(application: &Application) -> Vec<StorageChoice<'_>> {
    application
        .graph
        .iter()
        .flat_map(|graph| &graph.services)
        .flat_map(|service| {
            service
                .storage_bindings
                .iter()
                .filter(|binding| binding.placements.len() > 1)
                .map(|binding| StorageChoice {
                    service: &service.service_name,
                    binding,
                })
        })
        .collect()
}

/// The override word of a placement, the one `--set` takes.
pub(super) fn placement_word(placement: StoragePlacement) -> &'static str {
    match placement {
        StoragePlacement::Application => "application",
        StoragePlacement::Deployment => "deployment",
        StoragePlacement::EngineArtifact => "engine-artifact",
        StoragePlacement::Unspecified => "unspecified",
    }
}

/// Why overrides can't become an application's payload.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PayloadError {
    /// A parameter override names no parameter, or its value is mistyped.
    #[error(transparent)]
    Setting(#[from] SettingError),

    /// A storage override names no binding with a choice of placement.
    #[error("unknown storage choice {key:?}; {known}")]
    UnknownStorage { key: String, known: String },

    /// A storage override names no placement of its binding.
    #[error("storage choice {key:?} expects {accepts}")]
    Placement { key: String, accepts: String },
}

fn storage_choice(
    application: &Application,
    key: &str,
    value: &PlainValue,
) -> Result<ApplicationStorageChoice, PayloadError> {
    let choices = storage_choices(application);
    let choice = choices
        .iter()
        .find(|choice| choice.key() == key)
        .ok_or_else(|| PayloadError::UnknownStorage {
            key: format!("{STORAGE_PREFIX}{key}"),
            known: if choices.is_empty() {
                "this application has none".to_owned()
            } else {
                let keys = choices
                    .iter()
                    .map(|choice| format!("{STORAGE_PREFIX}{}", choice.key()))
                    .collect::<Vec<_>>();
                format!("the storage choices are: {}", known(keys.iter()))
            },
        })?;
    let text = match value {
        PlainValue::Text(text) => text.as_str(),
        PlainValue::Boolean(_) | PlainValue::Number(_) => "",
    };
    let placement = choice
        .binding
        .placements()
        .find(|placement| placement_word(*placement) == text)
        .ok_or_else(|| PayloadError::Placement {
            key: format!("{STORAGE_PREFIX}{key}"),
            accepts: choice
                .binding
                .placements()
                .map(placement_word)
                .collect::<Vec<_>>()
                .join(" or "),
        })?;
    Ok(ApplicationStorageChoice {
        service_name: choice.service.to_owned(),
        binding_name: choice.binding.binding_name.clone(),
        placement: placement as i32,
    })
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::catalog::v1::{
        ApplicationGraph, ApplicationService, BooleanParameterSchema, ParameterDefinition,
        UnsignedIntegerParameterSchema, parameter_definition, parameter_value,
    };

    use super::*;

    #[test]
    fn overrides_become_typed_values_and_storage_picks_in_the_order_first_set() {
        let settings = [
            "workers=2",
            "storage.web.data=application",
            "search=true",
            "workers=4",
        ]
        .map(|text| Setting::parse(text).expect("setting"));

        let payload = AppPayload::from_settings(&application(), &settings).expect("payload");

        assert_eq!(
            payload,
            AppPayload {
                name: None,
                parameters: vec![
                    ParameterValue {
                        parameter_id: "workers".into(),
                        value: Some(parameter_value::Value::UnsignedInteger(4)),
                    },
                    ParameterValue {
                        parameter_id: "search".into(),
                        value: Some(parameter_value::Value::Boolean(true)),
                    },
                ],
                storage: vec![ApplicationStorageChoice {
                    service_name: "web".into(),
                    binding_name: "data".into(),
                    placement: StoragePlacement::Application as i32,
                }],
            }
        );
    }

    #[test]
    fn a_storage_override_must_name_a_binding_with_a_choice_and_one_of_its_placements() {
        let failure = |text: &str| {
            AppPayload::from_settings(&application(), &[Setting::parse(text).expect("setting")])
                .expect_err(text)
                .to_string()
        };

        assert_eq!(
            failure("storage.web.cache=application"),
            "unknown storage choice \"storage.web.cache\"; the storage choices are: \
             storage.web.data"
        );
        assert_eq!(
            failure("storage.web.data=shared"),
            "storage choice \"storage.web.data\" expects deployment or application"
        );
        assert_eq!(
            failure("port=1"),
            "unknown parameter \"port\"; the parameters are: workers, search"
        );
    }

    fn application() -> Application {
        Application {
            application_id: "chat".into(),
            graph: Some(ApplicationGraph {
                login: Some(
                    dotcore_proto::dotcore::catalog::v1::application_graph::Login::NoLogin(
                        dotcore_proto::google::protobuf::Empty {},
                    ),
                ),
                services: vec![ApplicationService {
                    service_name: "web".into(),
                    storage_bindings: vec![
                        StorageBinding {
                            binding_name: "data".into(),
                            placements: vec![
                                StoragePlacement::Deployment as i32,
                                StoragePlacement::Application as i32,
                            ],
                            ..StorageBinding::default()
                        },
                        StorageBinding {
                            binding_name: "cache".into(),
                            placements: vec![StoragePlacement::Deployment as i32],
                            ..StorageBinding::default()
                        },
                    ],
                    ..ApplicationService::default()
                }],
                parameters: vec![
                    ParameterDefinition {
                        parameter_id: "workers".into(),
                        parameter_type: Some(parameter_definition::ParameterType::UnsignedInteger(
                            UnsignedIntegerParameterSchema::default(),
                        )),
                        ..ParameterDefinition::default()
                    },
                    ParameterDefinition {
                        parameter_id: "search".into(),
                        parameter_type: Some(parameter_definition::ParameterType::Boolean(
                            BooleanParameterSchema::default(),
                        )),
                        ..ParameterDefinition::default()
                    },
                ],
                ..ApplicationGraph::default()
            }),
            ..Application::default()
        }
    }
}
