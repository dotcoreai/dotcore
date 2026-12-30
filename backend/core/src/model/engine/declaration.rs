//! Engine declaration validation dispatch.

use dotcore_catalog::{
    EngineDeclarationValidator,
    options::KV_CACHE_PRECISION_PARAMETER_ID,
    shared_parameters::{CONTEXT_PER_REQUEST_PARAMETER_ID, maximum_context_tokens},
};
use dotcore_domain::Accelerator;
use dotcore_proto::dotcore::catalog::v1::{
    EngineRelease, HardwareClass, InferenceRequestKind, Model, ModelEngineConfiguration,
    model_option, model_option_parameter_definition::ParameterType, thinking_declaration,
};

use super::definition::{EngineDefinition, definition, unsigned_parameter_range};

/// Static inference-owned dispatcher for engine declaration semantics.
#[derive(Debug, Default)]
pub struct EngineFacade;

impl EngineDeclarationValidator for EngineFacade {
    fn validate_engine_release(&self, engine: &EngineRelease) -> Vec<anyhow::Error> {
        match definition(engine.engine_kind) {
            Some(definition) => definition.validate_engine_release(engine),
            None => vec![anyhow::anyhow!(
                "engine release has an unsupported engine kind"
            )],
        }
    }

    fn validate_model_configuration(
        &self,
        model: &Model,
        configuration: &ModelEngineConfiguration,
        hardware_classes: &[&HardwareClass],
        engine: &EngineRelease,
    ) -> Vec<anyhow::Error> {
        match definition(engine.engine_kind) {
            Some(definition) => {
                let mut errors =
                    definition.validate_model_configuration(model, configuration, engine);
                errors.extend(definition.validate_hardware_support(
                    configuration,
                    hardware_classes,
                    engine,
                ));
                errors.extend(configuration_maximum_context_problems(
                    model,
                    configuration,
                    engine,
                ));
                errors.extend(full_gpu_default_problem(
                    model,
                    configuration,
                    engine,
                    definition.sizes_context_per_request(
                        super::context::EngineSettings::Configuration(configuration),
                    ),
                ));
                errors.extend(unsupported_request_kinds(
                    definition.name(),
                    configuration,
                    definition.request_kinds(),
                ));
                errors.extend(uncarried_thinking(definition, configuration));
                errors
            }
            None => vec![anyhow::anyhow!(
                "configuration {:?} uses an unsupported engine kind",
                configuration.configuration_id
            )],
        }
    }
}

/// Returns an error when the configuration declares a request kind outside `allowed`, the kinds
/// its engine serves.
fn unsupported_request_kinds(
    engine_name: &str,
    configuration: &ModelEngineConfiguration,
    allowed: &[InferenceRequestKind],
) -> Option<anyhow::Error> {
    configuration
        .request_kinds
        .iter()
        .any(|value| {
            InferenceRequestKind::try_from(*value).is_ok_and(|kind| !allowed.contains(&kind))
        })
        .then(|| {
            anyhow::anyhow!(
                "configuration {:?} declares a request kind {engine_name} does not serve",
                configuration.configuration_id
            )
        })
}

/// Returns an error when the configuration's thinking effort levels name template values its
/// engine's writer can't send.
fn uncarried_thinking(
    definition: &dyn EngineDefinition,
    configuration: &ModelEngineConfiguration,
) -> Option<anyhow::Error> {
    let Some(thinking_declaration::Control::Effort(effort)) = configuration
        .thinking
        .as_ref()
        .and_then(|thinking| thinking.control.as_ref())
    else {
        return None;
    };
    let values = definition.uncarried_thinking_values(effort);
    (!values.is_empty()).then(|| {
        anyhow::anyhow!(
            "configuration {:?} thinking declares values {values:?} that {} can't take",
            configuration.configuration_id,
            definition.name()
        )
    })
}

/// Returns the ids of the hardware classes whose selector names no accelerator, or one outside
/// `vendors`, in the order given.
pub(crate) fn classes_outside_vendors<'a>(
    hardware_classes: &[&'a HardwareClass],
    vendors: &[Accelerator],
) -> Vec<&'a str> {
    hardware_classes
        .iter()
        .filter(|hardware_class| {
            let accelerators = hardware_class
                .selector
                .as_ref()
                .map(|selector| selector.accelerators.as_slice())
                .unwrap_or_default();
            accelerators.is_empty()
                || accelerators.iter().any(|name| {
                    Accelerator::from_catalog_name(name)
                        .is_none_or(|vendor| !vendors.contains(&vendor))
                })
        })
        .map(|hardware_class| hardware_class.hardware_class_id.as_str())
        .collect()
}

/// Whether the release's parameter schema declares the parameter.
pub(crate) fn release_declares(engine: &EngineRelease, parameter_id: &str) -> bool {
    engine.parameter_schema.as_ref().is_some_and(|schema| {
        schema
            .parameters
            .iter()
            .any(|definition| definition.parameter_id == parameter_id)
    })
}

/// Returns the ids of the configuration's options whose model option is a KV cache precision
/// option, in declaration order, for engines that do not realize the kind.
pub(crate) fn kv_cache_precision_option_ids<'a>(
    model: &Model,
    configuration: &'a ModelEngineConfiguration,
) -> Vec<&'a str> {
    configuration
        .options
        .iter()
        .filter(|option| {
            model.options.iter().any(|candidate| {
                candidate.option_id == option.option_id
                    && matches!(
                        candidate.kind,
                        Some(model_option::Kind::KvCachePrecision(_))
                    )
            })
        })
        .map(|option| option.option_id.as_str())
        .collect()
}

/// Returns the precisions a configuration's KV cache precision option offers, or `None` when the
/// option or its string-enum precision parameter is missing, which the catalog reports on its own.
pub(crate) fn offered_kv_cache_precisions<'a>(
    configuration: &'a ModelEngineConfiguration,
    option_id: &str,
) -> Option<&'a [String]> {
    configuration
        .options
        .iter()
        .find(|option| option.option_id == option_id)
        .and_then(|option| {
            option
                .parameters
                .iter()
                .find(|parameter| parameter.parameter_id == KV_CACHE_PRECISION_PARAMETER_ID)
        })
        .and_then(|parameter| match parameter.parameter_type.as_ref() {
            Some(ParameterType::StringEnum(schema)) => Some(schema.values.as_slice()),
            _ => None,
        })
}

/// A full GPU default must be a valid request limit, not a suggestion to clamp at launch.
/// Engines that choose the limit themselves leave it unset.
fn full_gpu_default_problem(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    engine: &EngineRelease,
    sizes_context_per_request: bool,
) -> Option<anyhow::Error> {
    let default = configuration.full_gpu_default_context_tokens_per_request?;
    if sizes_context_per_request {
        return Some(anyhow::anyhow!(
            "configuration {:?} sets a full GPU context per request default but its engine chooses the limit",
            configuration.configuration_id
        ));
    }
    let maximum = maximum_context_tokens(model, configuration);
    let range = unsigned_parameter_range(
        engine.parameter_schema.as_ref()?,
        CONTEXT_PER_REQUEST_PARAMETER_ID,
    )?;
    let upper = range.maximum.unwrap_or(u64::MAX).min(u64::from(maximum));
    (!(range.minimum..=upper).contains(&u64::from(default))).then(|| anyhow::anyhow!(
        "configuration {:?} full GPU context per request default of {default} tokens must be between {} and {upper} tokens",
        configuration.configuration_id, range.minimum
    ))
}

/// Rejects a configuration maximum context outside the context per request its engine release
/// accepts, or above the model's maximum context, which a configuration may only lower. Catalog validation reports a model without a maximum on its own.
fn configuration_maximum_context_problems(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    engine: &EngineRelease,
) -> Vec<anyhow::Error> {
    let Some(maximum) = configuration.maximum_context_tokens else {
        return Vec::new();
    };
    let release_range = engine
        .parameter_schema
        .as_ref()
        .and_then(|schema| unsigned_parameter_range(schema, CONTEXT_PER_REQUEST_PARAMETER_ID));
    if let Some(release_minimum) = release_range.map(|range| range.minimum)
        && u64::from(maximum) < release_minimum
    {
        return vec![anyhow::anyhow!(
            "configuration {:?} maximum context of {maximum} tokens is below the context per request of at least {release_minimum} tokens its engine release accepts",
            configuration.configuration_id
        )];
    }
    if model.maximum_context_tokens != 0 && maximum > model.maximum_context_tokens {
        return vec![anyhow::anyhow!(
            "configuration {:?} maximum context of {maximum} tokens is above the model's maximum context of {} tokens; a configuration may only lower it",
            configuration.configuration_id,
            model.maximum_context_tokens
        )];
    }
    if let Some(release_maximum) = release_range.and_then(|range| range.maximum)
        && u64::from(maximum) > release_maximum
    {
        return vec![anyhow::anyhow!(
            "configuration {:?} maximum context of {maximum} tokens is above the context per request of up to {release_maximum} tokens its engine release accepts; lower the configuration maximum",
            configuration.configuration_id
        )];
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use dotcore_catalog::{
        EngineDeclarationValidator, shared_parameters::CONTEXT_PER_REQUEST_PARAMETER_ID,
        test_support::vendor_hardware_class,
    };
    use dotcore_proto::dotcore::{
        catalog::v1::{
            EngineParameterSchema, EngineRelease, InferenceRequestKind, Model,
            ModelEngineConfiguration, ParameterDefinition, ThinkingDeclaration, ThinkingEffort,
            ThinkingEffortLevel, ThinkingLevel, ThinkingToggle, UnsignedIntegerParameterSchema,
            parameter_definition::ParameterType, thinking_declaration::Control,
        },
        engine::v1::{EngineKind, EngineModelConfiguration},
    };

    use super::{
        EngineFacade, configuration_maximum_context_problems, full_gpu_default_problem,
        uncarried_thinking, unsupported_request_kinds,
    };
    use crate::model::engine::definition::definition;

    #[test]
    fn a_configuration_maximum_context_stays_within_the_release_range_and_the_model() {
        let model = Model {
            maximum_context_tokens: 262_144,
            ..Default::default()
        };
        let release = EngineRelease {
            parameter_schema: Some(EngineParameterSchema {
                parameters: vec![ParameterDefinition {
                    parameter_id: CONTEXT_PER_REQUEST_PARAMETER_ID.to_owned(),
                    parameter_type: Some(ParameterType::UnsignedInteger(
                        UnsignedIntegerParameterSchema {
                            minimum: 256,
                            maximum: Some(131_072),
                            unit: "tokens".to_owned(),
                            default_value: None,
                            memory_pool: None,
                        },
                    )),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let default_problem = |default, maximum_context_tokens| {
            let configuration = ModelEngineConfiguration {
                full_gpu_default_context_tokens_per_request: Some(default),
                maximum_context_tokens,
                ..Default::default()
            };
            full_gpu_default_problem(&model, &configuration, &release, false)
                .map(|error| error.to_string())
        };
        assert_eq!(default_problem(131_072, None), None);
        for (default, maximum) in [(255, None), (131_073, None), (8193, Some(8192))] {
            let problem = default_problem(default, maximum).unwrap();
            assert!(
                problem.contains(&format!(
                    "full GPU context per request default of {default} tokens"
                )),
                "{problem}"
            );
        }
        let automatic = ModelEngineConfiguration {
            full_gpu_default_context_tokens_per_request: Some(8192),
            ..Default::default()
        };
        assert!(
            full_gpu_default_problem(&model, &automatic, &release, true)
                .unwrap()
                .to_string()
                .contains("its engine chooses the limit")
        );
        let problems = |maximum_context_tokens: Option<u32>| {
            let configuration = ModelEngineConfiguration {
                configuration_id: "local".to_owned(),
                maximum_context_tokens,
                ..Default::default()
            };
            configuration_maximum_context_problems(&model, &configuration, &release)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };

        for accepted in [None, Some(256), Some(65_536), Some(131_072)] {
            assert_eq!(problems(accepted), Vec::<String>::new(), "{accepted:?}");
        }
        for (maximum, expected) in [
            (
                0,
                "configuration \"local\" maximum context of 0 tokens is below the context per request of at least 256 tokens its engine release accepts",
            ),
            (
                255,
                "configuration \"local\" maximum context of 255 tokens is below the context per request of at least 256 tokens its engine release accepts",
            ),
            (
                131_073,
                "configuration \"local\" maximum context of 131073 tokens is above the context per request of up to 131072 tokens its engine release accepts; lower the configuration maximum",
            ),
            (
                262_145,
                "configuration \"local\" maximum context of 262145 tokens is above the model's maximum context of 262144 tokens; a configuration may only lower it",
            ),
        ] {
            assert_eq!(problems(Some(maximum)), [expected], "{maximum}");
        }
    }

    #[test]
    fn engines_reject_request_kinds_they_do_not_serve() {
        let configuration = |kinds: &[InferenceRequestKind]| ModelEngineConfiguration {
            configuration_id: "local".to_owned(),
            request_kinds: kinds.iter().map(|kind| *kind as i32).collect(),
            ..Default::default()
        };
        let chat_only = [InferenceRequestKind::Chat];
        let both = [InferenceRequestKind::Chat, InferenceRequestKind::Decision];

        assert!(
            unsupported_request_kinds("vLLM", &configuration(&chat_only), &chat_only).is_none()
        );
        assert!(unsupported_request_kinds("llama.cpp", &configuration(&both), &both).is_none());
        assert_eq!(
            unsupported_request_kinds("vLLM", &configuration(&both), &chat_only)
                .expect("decision rejected")
                .to_string(),
            "configuration \"local\" declares a request kind vLLM does not serve"
        );
    }

    #[test]
    fn engines_reject_thinking_values_their_writer_cannot_send() {
        let effort = |levels: &[(ThinkingLevel, &str)], off: &str| {
            Some(Control::Effort(ThinkingEffort {
                levels: levels
                    .iter()
                    .map(|(level, value)| ThinkingEffortLevel {
                        level: *level as i32,
                        value: (*value).to_owned(),
                    })
                    .collect(),
                off: Some(off.to_owned()),
            }))
        };
        let qwen_like = effort(
            &[
                (ThinkingLevel::Low, "low"),
                (ThinkingLevel::High, "high"),
                (ThinkingLevel::Xhigh, "xhigh"),
            ],
            "off",
        );
        let own_names = effort(
            &[(ThinkingLevel::Low, "low"), (ThinkingLevel::Xhigh, "deep")],
            "quiet",
        );
        let toggle = Some(Control::Toggle(ThinkingToggle {}));
        let problem = |kind: EngineKind, control: &Option<Control>| {
            let configuration = ModelEngineConfiguration {
                configuration_id: "local".to_owned(),
                thinking: Some(ThinkingDeclaration {
                    control: control.clone(),
                }),
                ..Default::default()
            };
            let definition = definition(kind as i32).expect("engine definition");
            uncarried_thinking(definition, &configuration).map(|error| error.to_string())
        };
        let engines = [
            EngineKind::LlamaCpp,
            EngineKind::Vllm,
            EngineKind::Omlx,
            EngineKind::Ninfer,
            EngineKind::Basalt,
            EngineKind::Strata,
        ];

        for kind in engines {
            assert_eq!(problem(kind, &qwen_like), None, "{kind:?} well-known names");
            assert_eq!(problem(kind, &toggle), None, "{kind:?} toggle");
        }
        for kind in [EngineKind::LlamaCpp, EngineKind::Vllm, EngineKind::Omlx] {
            assert_eq!(problem(kind, &own_names), None, "{kind:?} own names");
        }
        assert_eq!(
            problem(EngineKind::Ninfer, &own_names).as_deref(),
            Some(
                "configuration \"local\" thinking declares values [\"deep\"] that ninfer can't take"
            )
        );
        for (kind, name) in [
            (EngineKind::Basalt, "Basalt"),
            (EngineKind::Strata, "Strata"),
        ] {
            assert_eq!(
                problem(kind, &own_names),
                Some(format!(
                    "configuration \"local\" thinking declares values [\"deep\", \"quiet\"] that {name} can't take"
                ))
            );
        }
    }

    #[test]
    fn dispatcher_rejects_unspecified_engine_kind() {
        let errors = EngineFacade.validate_engine_release(&EngineRelease::default());

        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].to_string(),
            "engine release has an unsupported engine kind"
        );
    }

    #[test]
    fn dispatcher_checks_the_engine_vendors_of_supported_hardware_classes() {
        let configuration = ModelEngineConfiguration {
            configuration_id: "default".to_owned(),
            ..Default::default()
        };
        let release = EngineRelease {
            engine_kind: EngineKind::Vllm as i32,
            ..Default::default()
        };

        let errors = EngineFacade.validate_model_configuration(
            &Model::default(),
            &configuration,
            &[&vendor_hardware_class("apple")],
            &release,
        );

        assert!(
            errors.iter().any(|error| error.to_string()
                == "configuration \"default\" hardware class \"apple\" must select only NVIDIA accelerators for vLLM"),
            "{errors:?}"
        );
    }

    #[test]
    fn llama_cpp_rejects_missing_payload() {
        let model = Model::default();
        let configuration = ModelEngineConfiguration {
            configuration_id: "default".to_owned(),
            engine_configuration: Some(EngineModelConfiguration {
                engine_kind: EngineKind::LlamaCpp as i32,
                configuration: None,
            }),
            ..Default::default()
        };
        let release = EngineRelease {
            engine_kind: EngineKind::LlamaCpp as i32,
            ..Default::default()
        };

        let errors = EngineFacade.validate_model_configuration(
            &model,
            &configuration,
            &[&vendor_hardware_class("nvidia")],
            &release,
        );

        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].to_string(),
            "configuration \"default\" has a payload that does not match llama.cpp"
        );
    }
}
