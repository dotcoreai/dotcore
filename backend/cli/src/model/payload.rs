//! The deploy payload of one local model: what to deploy, where, under which name and route, and
//! the parameter and option values to change.
//!
//! Every way of deploying builds this payload, from flags or step by step, and sends the request
//! it becomes. It lists only the values it changes: the server fills everything left out from the
//! profile's defaults and catalog sizing, and validates the result. Values get their parameter's
//! type here, so an unknown or mistyped value fails before anything is sent.

use std::collections::BTreeMap;

use crate::deploy::{
    PlainValue, Setting, SettingError, TypedValue, ValueKind, known, parameter_value, typed,
};
use dotcore_proto::dotcore::{
    catalog::v1::{
        ModelConfigurationOption, ModelOptionParameterDefinition, ModelOptionParameterValue,
        ModelOptionValues, ParameterDefinition, ParameterValues, model_option_parameter_definition,
        model_option_parameter_value,
    },
    model::v1::{
        DeploymentMemoryMode, DirectRouteExposure, FullGpuMemoryMode, HiddenDeploymentExposure,
        LocalModelDeploymentConfiguration, ModelDeploymentExposure, deployment_memory_mode,
        model_deployment_exposure,
    },
};

/// The `--set` prefix that addresses an option parameter rather than an engine parameter.
const OPTION_PREFIX: &str = "option.";

/// One local model deployment as a payload describes it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct ModelPayload {
    /// Catalog model reference.
    pub(super) model: String,

    /// Profile ID; the first that fits the target when left out.
    pub(super) profile: Option<String>,

    /// Node reference; the first node that fits when left out.
    pub(super) node: Option<String>,

    /// Execution target ID on the node; needed only when the node has several.
    pub(super) target: Option<String>,

    /// Display name of the deployment.
    pub(super) name: Option<String>,

    /// Name of the route created with the deployment; none keeps it hidden.
    pub(super) route: Option<String>,

    pub(super) allow_anonymous: bool,

    /// Engine parameter values by parameter ID.
    pub(super) parameters: BTreeMap<String, PlainValue>,

    /// Option parameter values by option ID, then option parameter ID.
    pub(super) options: BTreeMap<String, BTreeMap<String, PlainValue>>,

    /// Engine arguments appended to the launch as is.
    pub(super) custom_arguments: Vec<String>,

    /// Asks for full GPU; otherwise no mode is named and the server picks.
    pub(super) full_gpu: bool,

    /// Engine release to run instead of the one the server picks; none leaves it to the server.
    pub(super) engine_release: Option<String>,
}

impl ModelPayload {
    /// Applies `--set` overrides in order: `option.<option-id>.<parameter-id>` sets an option
    /// parameter, any other key an engine parameter.
    pub(super) fn apply(&mut self, settings: &[Setting]) -> Result<(), PayloadError> {
        for setting in settings {
            match setting.key.strip_prefix(OPTION_PREFIX) {
                Some(rest) => {
                    let (option, parameter) = rest
                        .split_once('.')
                        .filter(|(option, parameter)| !option.is_empty() && !parameter.is_empty())
                        .ok_or_else(|| PayloadError::OptionKey(setting.key.clone()))?;
                    self.options
                        .entry(option.to_owned())
                        .or_default()
                        .insert(parameter.to_owned(), setting.value.clone());
                }
                None => {
                    self.parameters
                        .insert(setting.key.clone(), setting.value.clone());
                }
            }
        }
        Ok(())
    }

    /// Drops the engine parameter values the schema doesn't declare, returning their IDs.
    pub(super) fn drop_undeclared(&mut self, schema: &ParameterSchema<'_>) -> Vec<String> {
        let mut dropped = Vec::new();
        self.parameters.retain(|id, _| {
            let declared = schema
                .parameters
                .iter()
                .any(|definition| definition.parameter_id == *id);
            if !declared {
                dropped.push(id.clone());
            }
            declared
        });
        dropped
    }

    /// The configuration the payload asks for, typed by the profile's schema. Values it leaves out
    /// stay out, for the server to fill.
    pub(super) fn configuration(
        &self,
        schema: &ParameterSchema<'_>,
    ) -> Result<LocalModelDeploymentConfiguration, PayloadError> {
        let values = self
            .parameters
            .iter()
            .map(|(id, value)| parameter_value(schema.parameters, id, value))
            .collect::<Result<Vec<_>, _>>()?;
        let option_overrides = self
            .options
            .iter()
            .map(|(id, values)| option_values(schema.options, id, values))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(LocalModelDeploymentConfiguration {
            model_artifact_binding_id: String::new(),
            engine_parameter_values: (!values.is_empty()).then_some(ParameterValues { values }),
            custom_argument_tokens: self.custom_arguments.clone(),
            option_overrides,
            memory_mode: self.full_gpu.then_some(DeploymentMemoryMode {
                mode: Some(deployment_memory_mode::Mode::FullGpu(FullGpuMemoryMode {})),
            }),
            engine_release_id: self.engine_release.clone().unwrap_or_default(),
        })
    }

    /// The route the deployment is created with: a route of the payload's name, or none.
    pub(super) fn exposure(&self) -> ModelDeploymentExposure {
        ModelDeploymentExposure {
            kind: Some(match &self.route {
                Some(route_name) => model_deployment_exposure::Kind::Direct(DirectRouteExposure {
                    route_name: route_name.clone(),
                    allow_anonymous: self.allow_anonymous,
                    ..Default::default()
                }),
                None => model_deployment_exposure::Kind::Hidden(HiddenDeploymentExposure {}),
            }),
        }
    }
}

/// The engine parameter and option values `--set` overrides ask for, typed by the schema. Values
/// they leave out stay out.
pub(crate) fn typed_settings(
    settings: &[Setting],
    schema: &ParameterSchema<'_>,
) -> Result<LocalModelDeploymentConfiguration, PayloadError> {
    let mut payload = ModelPayload::default();
    payload.apply(settings)?;
    payload.configuration(schema)
}

/// The parameters a payload's values are typed against: the profile's engine parameters and its
/// configuration's options.
pub(crate) struct ParameterSchema<'a> {
    /// Engine parameters of the profile's engine configuration.
    pub(crate) parameters: &'a [ParameterDefinition],

    /// Options of the profile's engine configuration.
    pub(crate) options: &'a [ModelConfigurationOption],
}

/// Why a payload can't become a deployment request.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PayloadError {
    /// An option override doesn't name an option and one of its parameters.
    #[error("option override {0:?} must be option.<option-id>.<parameter-id>")]
    OptionKey(String),

    /// The configuration has no option with this ID.
    #[error("unknown option {id:?}; this profile's options are: {known}")]
    UnknownOption { id: String, known: String },

    /// The option has no parameter with this ID.
    #[error("unknown parameter {id:?} of option {option:?}; its parameters are: {known}")]
    UnknownOptionParameter {
        option: String,
        id: String,
        known: String,
    },

    /// An engine parameter override names no parameter, or an override's value is mistyped.
    #[error(transparent)]
    Setting(#[from] SettingError),
}

fn option_values(
    options: &[ModelConfigurationOption],
    id: &str,
    values: &BTreeMap<String, PlainValue>,
) -> Result<ModelOptionValues, PayloadError> {
    let option = options
        .iter()
        .find(|option| option.option_id == id)
        .ok_or_else(|| PayloadError::UnknownOption {
            id: id.to_owned(),
            known: known(options.iter().map(|option| &option.option_id)),
        })?;
    let values = values
        .iter()
        .map(|(parameter_id, value)| option_value(option, parameter_id, value))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ModelOptionValues {
        option_id: id.to_owned(),
        values,
    })
}

fn option_value(
    option: &ModelConfigurationOption,
    id: &str,
    value: &PlainValue,
) -> Result<ModelOptionParameterValue, PayloadError> {
    let definition = option
        .parameters
        .iter()
        .find(|definition| definition.parameter_id == id)
        .ok_or_else(|| PayloadError::UnknownOptionParameter {
            option: option.option_id.clone(),
            id: id.to_owned(),
            known: known(
                option
                    .parameters
                    .iter()
                    .map(|parameter| &parameter.parameter_id),
            ),
        })?;
    let typed = typed(
        &format!("{}.{id}", option.option_id),
        value,
        option_kind(definition),
    )?;
    Ok(ModelOptionParameterValue {
        parameter_id: id.to_owned(),
        value: Some(match typed {
            TypedValue::Boolean(value) => model_option_parameter_value::Value::Boolean(value),
            TypedValue::UnsignedInteger(value) => {
                model_option_parameter_value::Value::UnsignedInteger(value)
            }
            TypedValue::Text(value) => model_option_parameter_value::Value::String(value),
        }),
    })
}

/// The value type of an option parameter; a definition without a type takes text, for the
/// server to reject.
pub(super) fn option_kind(definition: &ModelOptionParameterDefinition) -> ValueKind {
    match definition.parameter_type {
        Some(model_option_parameter_definition::ParameterType::Boolean(_)) => ValueKind::Boolean,
        Some(model_option_parameter_definition::ParameterType::UnsignedInteger(_)) => {
            ValueKind::UnsignedInteger
        }
        Some(model_option_parameter_definition::ParameterType::StringEnum(_)) | None => {
            ValueKind::Text
        }
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::catalog::v1::{
        BooleanParameterSchema, ParameterValue, StringEnumModelOptionParameterSchema,
        StringEnumParameterSchema, UnsignedIntegerModelOptionParameterSchema,
        UnsignedIntegerParameterSchema, parameter_definition, parameter_value,
    };

    use super::*;

    #[test]
    fn a_payload_becomes_the_sparse_configuration_it_lists() {
        let mut payload = ModelPayload {
            model: "qwen".into(),
            route: Some("qwen".into()),
            custom_arguments: vec!["--verbose".into()],
            ..ModelPayload::default()
        };
        payload
            .apply(&[
                Setting::parse("context-per-request=32768").expect("setting"),
                Setting::parse("flash-attention=true").expect("setting"),
                Setting::parse("cache-type=q8_0").expect("setting"),
                Setting::parse("option.kv-cache-precision.precision=f16").expect("setting"),
            ])
            .expect("apply");

        assert_eq!(
            payload.configuration(&schema()).expect("configuration"),
            LocalModelDeploymentConfiguration {
                model_artifact_binding_id: String::new(),
                engine_parameter_values: Some(ParameterValues {
                    values: vec![
                        engine("cache-type", parameter_value::Value::String("q8_0".into())),
                        engine(
                            "context-per-request",
                            parameter_value::Value::UnsignedInteger(32768)
                        ),
                        engine("flash-attention", parameter_value::Value::Boolean(true)),
                    ],
                }),
                custom_argument_tokens: vec!["--verbose".into()],
                option_overrides: vec![ModelOptionValues {
                    option_id: "kv-cache-precision".into(),
                    values: vec![ModelOptionParameterValue {
                        parameter_id: "precision".into(),
                        value: Some(model_option_parameter_value::Value::String("f16".into())),
                    }],
                }],
                memory_mode: None,
                engine_release_id: String::new(),
            }
        );
        assert_eq!(
            payload.exposure(),
            ModelDeploymentExposure {
                kind: Some(model_deployment_exposure::Kind::Direct(
                    DirectRouteExposure {
                        route_name: "qwen".into(),
                        ..Default::default()
                    }
                )),
            }
        );
    }

    #[test]
    fn a_payload_without_values_or_route_leaves_them_to_the_server_and_stays_hidden() {
        let payload = ModelPayload {
            model: "qwen".into(),
            ..ModelPayload::default()
        };

        assert_eq!(
            payload.configuration(&schema()).expect("configuration"),
            LocalModelDeploymentConfiguration::default()
        );
        assert_eq!(
            payload.exposure(),
            ModelDeploymentExposure {
                kind: Some(model_deployment_exposure::Kind::Hidden(
                    HiddenDeploymentExposure {}
                )),
            }
        );
    }

    #[test]
    fn later_settings_override_earlier_ones_and_reach_option_parameters() {
        let mut payload = ModelPayload::default();
        payload
            .apply(&[
                Setting::parse("context-per-request=8192").expect("setting"),
                Setting::parse("context-per-request=65536").expect("setting"),
                Setting::parse("option.speculative.token-count=3").expect("setting"),
            ])
            .expect("apply");

        let configuration = payload.configuration(&schema()).expect("configuration");
        assert_eq!(
            configuration.engine_parameter_values,
            Some(ParameterValues {
                values: vec![engine(
                    "context-per-request",
                    parameter_value::Value::UnsignedInteger(65536)
                )],
            })
        );
        assert_eq!(
            configuration.option_overrides,
            vec![ModelOptionValues {
                option_id: "speculative".into(),
                values: vec![ModelOptionParameterValue {
                    parameter_id: "token-count".into(),
                    value: Some(model_option_parameter_value::Value::UnsignedInteger(3)),
                }],
            }]
        );
    }

    #[test]
    fn unknown_or_mistyped_values_fail_naming_the_parameter() {
        let cases = [
            (
                "total=1",
                "unknown parameter \"total\"; the parameters are: \
                 context-per-request, flash-attention, cache-type",
            ),
            (
                "flash-attention=yes",
                "parameter \"flash-attention\" expects true or false",
            ),
            (
                "option.vision.enabled=true",
                "unknown option \"vision\"; this profile's options are: kv-cache-precision, speculative",
            ),
            (
                "option.speculative.depth=1",
                "unknown parameter \"depth\" of option \"speculative\"; its parameters are: token-count",
            ),
            (
                "option.speculative.token-count=many",
                "parameter \"speculative.token-count\" expects a whole number",
            ),
        ];
        for (setting, message) in cases {
            let mut payload = ModelPayload {
                model: "qwen".into(),
                ..ModelPayload::default()
            };
            payload
                .apply(&[Setting::parse(setting).expect("setting")])
                .expect("apply");
            let error = payload.configuration(&schema()).expect_err(setting);
            assert_eq!(error.to_string(), message, "{setting}");
        }
    }

    #[test]
    fn a_named_engine_release_is_carried_in_the_configuration() {
        let payload = ModelPayload {
            engine_release: Some("2026-11-13".into()),
            ..ModelPayload::default()
        };

        assert_eq!(
            payload.configuration(&schema()).expect("configuration"),
            LocalModelDeploymentConfiguration {
                engine_release_id: "2026-11-13".into(),
                ..LocalModelDeploymentConfiguration::default()
            }
        );
    }

    #[test]
    fn values_the_schema_does_not_declare_are_dropped_and_named() {
        let mut payload = ModelPayload::default();
        payload
            .apply(&[
                Setting::parse("context-per-request=8192").expect("setting"),
                Setting::parse("cache-type=q8_0").expect("setting"),
                Setting::parse("option.speculative.token-count=3").expect("setting"),
            ])
            .expect("apply");
        let mut schema = schema();
        let parameters = schema
            .parameters
            .iter()
            .filter(|definition| definition.parameter_id != "cache-type")
            .cloned()
            .collect::<Vec<_>>();
        schema.parameters = &parameters;

        assert_eq!(payload.drop_undeclared(&schema), ["cache-type"]);
        assert_eq!(
            payload.parameters.keys().collect::<Vec<_>>(),
            ["context-per-request"]
        );
        assert_eq!(payload.options.len(), 1);
    }

    #[test]
    fn an_option_override_must_name_its_parameter() {
        let mut payload = ModelPayload::default();
        let error = payload
            .apply(&[Setting::parse("option.speculative=3").expect("setting")])
            .expect_err("no parameter");
        assert_eq!(
            error.to_string(),
            "option override \"option.speculative\" must be option.<option-id>.<parameter-id>"
        );
    }

    fn schema() -> ParameterSchema<'static> {
        use std::sync::LazyLock;

        static PARAMETERS: LazyLock<Vec<ParameterDefinition>> = LazyLock::new(|| {
            vec![
                definition(
                    "context-per-request",
                    parameter_definition::ParameterType::UnsignedInteger(
                        UnsignedIntegerParameterSchema::default(),
                    ),
                ),
                definition(
                    "flash-attention",
                    parameter_definition::ParameterType::Boolean(BooleanParameterSchema::default()),
                ),
                definition(
                    "cache-type",
                    parameter_definition::ParameterType::StringEnum(
                        StringEnumParameterSchema::default(),
                    ),
                ),
            ]
        });
        static OPTIONS: LazyLock<Vec<ModelConfigurationOption>> = LazyLock::new(|| {
            vec![
                option(
                    "kv-cache-precision",
                    "precision",
                    model_option_parameter_definition::ParameterType::StringEnum(
                        StringEnumModelOptionParameterSchema::default(),
                    ),
                ),
                option(
                    "speculative",
                    "token-count",
                    model_option_parameter_definition::ParameterType::UnsignedInteger(
                        UnsignedIntegerModelOptionParameterSchema::default(),
                    ),
                ),
            ]
        });
        ParameterSchema {
            parameters: &PARAMETERS,
            options: &OPTIONS,
        }
    }

    fn definition(id: &str, kind: parameter_definition::ParameterType) -> ParameterDefinition {
        ParameterDefinition {
            parameter_id: id.into(),
            parameter_type: Some(kind),
            ..ParameterDefinition::default()
        }
    }

    fn option(
        id: &str,
        parameter: &str,
        kind: model_option_parameter_definition::ParameterType,
    ) -> ModelConfigurationOption {
        ModelConfigurationOption {
            option_id: id.into(),
            parameters: vec![ModelOptionParameterDefinition {
                parameter_id: parameter.into(),
                parameter_type: Some(kind),
                ..ModelOptionParameterDefinition::default()
            }],
            ..ModelConfigurationOption::default()
        }
    }

    fn engine(id: &str, value: parameter_value::Value) -> ParameterValue {
        ParameterValue {
            parameter_id: id.into(),
            value: Some(value),
        }
    }
}
