//! Materializes the resolved Basalt engine selection from a model configuration.
//!
//! The retained state is the configuration's fixed settings and option realizations. Every option
//! lives in the pack, so a binding selects no auxiliary artifact and no option adds one. A vision
//! option drops image input while it is off, and every option must carry its resolved values.

use std::collections::BTreeMap;

use dotcore_catalog::options::{
    KV_CACHE_PRECISION_PARAMETER_ID, SPECULATIVE_ENABLED_PARAMETER_ID,
    SPECULATIVE_TOKEN_COUNT_PARAMETER_ID, boolean_value, string_value, unsigned_value,
};
use dotcore_proto::dotcore::{
    catalog::v1::{
        Model, ModelArtifactBinding, ModelEngineConfiguration, ModelInputModality,
        ModelOptionValues,
    },
    engine::{
        basalt::v1::{
            BasaltModelConfiguration, BasaltResolvedModelState,
            basalt_option_realization::Realization,
        },
        v1::{
            EngineKind, ResolvedEngineModelState, engine_model_configuration::Configuration,
            resolved_engine_model_state::State,
        },
    },
};

use crate::model::engine::option_realization::ResolvedEngineSelection;

pub(crate) const SEMANTICS_VERSION: u32 = 1;

pub(crate) fn realize_model(
    _model: &Model,
    configuration: &ModelEngineConfiguration,
    binding: &ModelArtifactBinding,
    option_values: &[ModelOptionValues],
) -> anyhow::Result<ResolvedEngineSelection> {
    let payload = basalt_payload(configuration)
        .ok_or_else(|| anyhow::anyhow!("configuration has no Basalt payload"))?;
    let fixed_settings = payload
        .fixed_settings
        .clone()
        .ok_or_else(|| anyhow::anyhow!("configuration has no fixed Basalt settings"))?;
    if !binding.auxiliary_artifact_ids.is_empty() {
        anyhow::bail!("Basalt binding must select no auxiliary artifact");
    }
    let mut input_capabilities = configuration
        .input_capabilities
        .clone()
        .ok_or_else(|| anyhow::anyhow!("configuration has no input capabilities"))?;

    let values = option_values
        .iter()
        .map(|values| (values.option_id.as_str(), values))
        .collect::<BTreeMap<_, _>>();
    if values.len() != payload.option_realizations.len() {
        anyhow::bail!("Basalt option values must match the configuration's option realizations");
    }
    for realization in &payload.option_realizations {
        let values = values.get(realization.option_id.as_str()).ok_or_else(|| {
            anyhow::anyhow!("resolved values omit option {:?}", realization.option_id)
        })?;
        match realization.realization.as_ref() {
            Some(Realization::Vision(vision)) => {
                let enabled =
                    boolean_value(values, &vision.enabled_parameter_id).ok_or_else(|| {
                        anyhow::anyhow!("vision option has no resolved boolean enable parameter")
                    })?;
                if !enabled {
                    input_capabilities.supported_modalities.retain(|value| {
                        ModelInputModality::try_from(*value) != Ok(ModelInputModality::Image)
                    });
                    input_capabilities.image_input_capacity = None;
                }
            }
            Some(Realization::Drafting(_)) => {
                let resolved = unsigned_value(values, SPECULATIVE_TOKEN_COUNT_PARAMETER_ID)
                    .is_some()
                    || boolean_value(values, SPECULATIVE_ENABLED_PARAMETER_ID).is_some();
                if !resolved {
                    anyhow::bail!(
                        "drafting option {:?} has no resolved token count or switch",
                        realization.option_id
                    );
                }
            }
            Some(Realization::KvCachePrecision(_)) => {
                string_value(values, KV_CACHE_PRECISION_PARAMETER_ID).ok_or_else(|| {
                    anyhow::anyhow!("KV cache precision option has no resolved precision")
                })?;
            }
            None => anyhow::bail!(
                "option {:?} has no Basalt realization",
                realization.option_id
            ),
        }
    }

    Ok(ResolvedEngineSelection {
        state: ResolvedEngineModelState {
            engine_kind: EngineKind::Basalt as i32,
            semantics_version: SEMANTICS_VERSION,
            state: Some(State::Basalt(BasaltResolvedModelState {
                fixed_settings: Some(fixed_settings),
                option_realizations: payload.option_realizations.clone(),
            })),
        },
        auxiliary_artifact_ids: Vec::new(),
        input_capabilities,
    })
}

/// Reads the Basalt payload of a configuration, or none for another engine kind.
pub(super) fn basalt_payload(
    configuration: &ModelEngineConfiguration,
) -> Option<&BasaltModelConfiguration> {
    configuration
        .engine_configuration
        .as_ref()
        .and_then(|payload| payload.configuration.as_ref())
        .and_then(|payload| match payload {
            Configuration::Basalt(payload) => Some(payload),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::catalog::v1::model_option_parameter_value::Value;

    use super::*;
    use crate::model::engine::test_support::basalt::{
        Drafting, configuration, model, option_values,
    };

    #[test]
    fn state_keeps_the_fixed_settings_and_realizations_and_selects_no_file() {
        let configuration = configuration();

        let selection = realize_model(
            &model(),
            &configuration,
            &configuration.artifact_bindings[0],
            &option_values(&configuration, true, "int8", Drafting::Off),
        )
        .expect("Basalt selection");

        let payload = basalt_payload(&configuration)
            .expect("Basalt payload")
            .clone();
        assert_eq!(
            selection.state,
            ResolvedEngineModelState {
                engine_kind: EngineKind::Basalt as i32,
                semantics_version: SEMANTICS_VERSION,
                state: Some(State::Basalt(BasaltResolvedModelState {
                    fixed_settings: payload.fixed_settings,
                    option_realizations: payload.option_realizations,
                })),
            }
        );
        assert_eq!(
            Some(selection.input_capabilities),
            configuration.input_capabilities
        );
        assert!(selection.auxiliary_artifact_ids.is_empty());
    }

    #[test]
    fn vision_off_drops_image_input() {
        let configuration = configuration();

        let selection = realize_model(
            &model(),
            &configuration,
            &configuration.artifact_bindings[0],
            &option_values(&configuration, false, "int8", Drafting::Off),
        )
        .expect("Basalt selection");

        assert_eq!(
            selection.input_capabilities.supported_modalities,
            [ModelInputModality::Text as i32]
        );
        assert_eq!(selection.input_capabilities.image_input_capacity, None);
    }

    #[test]
    fn rejects_auxiliary_artifacts_and_unmatched_option_values() {
        let configuration = configuration();
        let values = option_values(&configuration, false, "int8", Drafting::Off);

        let mut binding = configuration.artifact_bindings[0].clone();
        binding.auxiliary_artifact_ids.push("drafter".to_owned());
        assert_eq!(
            realize_model(&model(), &configuration, &binding, &values)
                .err()
                .expect("auxiliary artifact")
                .to_string(),
            "Basalt binding must select no auxiliary artifact"
        );

        assert_eq!(
            realize_model(
                &model(),
                &configuration,
                &configuration.artifact_bindings[0],
                &values[1..],
            )
            .err()
            .expect("missing option values")
            .to_string(),
            "Basalt option values must match the configuration's option realizations"
        );

        let mut no_switch = values.clone();
        let dflash = no_switch
            .iter_mut()
            .find(|values| values.option_id == "dflash")
            .expect("DFlash values");
        dflash.values[0].value = Some(Value::String("on".to_owned()));
        assert_eq!(
            realize_model(
                &model(),
                &configuration,
                &configuration.artifact_bindings[0],
                &no_switch,
            )
            .err()
            .expect("unresolved switch")
            .to_string(),
            "drafting option \"dflash\" has no resolved token count or switch"
        );
    }
}
