//! Validates one model declaration: its identity, artifacts, engine configurations,
//! and profiles.
//!
//! It reports every problem it finds, for example a configuration that references a
//! missing engine release or a binding whose model artifact is undeclared. The same engine
//! parameter values are also re-checked against the engine schema when a deployment
//! snapshot is captured, so the rules apply identically at load time and at snapshot
//! capture.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_domain::valid_id;
use dotcore_proto::dotcore::catalog::v1::{
    EngineRelease, HardwareClass, HuggingFaceArtifactSource, InferenceRequestKind,
    IntelligenceScore, Model, ModelArtifact, ModelConfigurationOption, ModelEngineConfiguration,
    ModelImageInputCapacity, ModelInputCapabilities, ModelInputModality,
    ModelOptionParameterDefinition, ModelOptionValues, ModelProfile, ParameterValue,
    ParameterValues, ParameterVisibility, SpeculativeDecodingMethod, ThinkingLevel,
    hugging_face_artifact_source::Content as HuggingFaceContent,
    model_option::Kind as ModelOptionKind,
    model_option_parameter_definition::ParameterType as ModelOptionParameterType,
    parameter_definition::ParameterType as EngineParameterType,
    parameter_value::Value as EngineParameterValueKind,
    thinking_declaration::Control as ThinkingControl,
};

use super::common::{lower_hex, validate_license};
use crate::{
    context_behavior::ContextBehavior,
    options::{
        KV_CACHE_PRECISION_PARAMETER_ID, SPECULATIVE_ENABLED_PARAMETER_ID,
        SPECULATIVE_TOKEN_COUNT_PARAMETER_ID, reject_multiple_active_speculative_options,
        resolve_model_option_values, valid_option_values,
    },
    selector::{SelectorRelation, selector_relation},
    shared_parameters::{
        is_shared_parameter, maximum_context_tokens, profile_may_default,
        profile_visibility_problem, resolution_applies_default,
    },
    typed_parameters::{
        check_value, default_value, is_declared_visibility, is_secret, summary_problem,
        unsigned_range_contains, unsigned_range_text,
    },
    validation::{
        EngineCatalog, EngineDeclarationValidator,
        engine_line::{check_resolvable_releases, declares, validate_configuration_line},
        release_for_configuration, values_applying_to,
    },
};

const MAX_WEIGHT_QUANTIZATION_BYTES: usize = 128;
const SPECULATIVE_TOKEN_COUNT_UNIT: &str = "tokens";
/// Speculative-decoding methods whose options are an on/off switch rather than a token count.
const SWITCH_SPECULATIVE_METHODS: [SpeculativeDecodingMethod; 2] = [
    SpeculativeDecodingMethod::Dspark,
    SpeculativeDecodingMethod::Dflash,
];

pub fn validate_model(
    model: &Model,
    engines: EngineCatalog<'_>,
    hardware_classes: &BTreeMap<String, HardwareClass>,
    engine_validator: &dyn EngineDeclarationValidator,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    if !valid_id(&model.model_id) || model.display_name.is_empty() || model.version.is_empty() {
        errors.push(anyhow::anyhow!(
            "model requires valid identity, display name, and version"
        ));
    }
    if model.maximum_context_tokens == 0 {
        errors.push(anyhow::anyhow!(
            "model {:?} requires a positive maximum context",
            model.model_id
        ));
    }
    let artifacts = validate_model_artifacts(&model.artifacts, &mut errors);
    let auxiliary = validate_auxiliary_artifacts(model, &mut errors);
    validate_model_options(model, &mut errors);
    if let Some(score) = &model.intelligence {
        validate_intelligence_score(score, &mut errors);
    }
    if let Some(license) = &model.license {
        validate_license(&format!("model {:?}", model.model_id), license, &mut errors);
    }
    let configurations = validate_configurations(
        model,
        &artifacts,
        &auxiliary,
        engines,
        hardware_classes,
        engine_validator,
        &mut errors,
    );
    validate_profiles(
        model,
        &configurations,
        engines,
        hardware_classes,
        &mut errors,
    );
    errors
}

fn validate_model_artifacts(
    artifacts: &[ModelArtifact],
    errors: &mut Vec<anyhow::Error>,
) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    if artifacts.is_empty() {
        errors.push(anyhow::anyhow!("model must contain at least one artifact"));
    }
    for artifact in artifacts {
        if !ids.insert(artifact.artifact_id.clone())
            || !valid_id(&artifact.artifact_id)
            || artifact
                .source
                .as_ref()
                .is_none_or(|value| !valid_pinned_hugging_face_artifact(value))
            || !valid_weight_quantization(&artifact.weight_quantization)
        {
            errors.push(anyhow::anyhow!(
                "model artifact {:?} is invalid",
                artifact.artifact_id
            ));
        }
    }
    ids
}

fn validate_auxiliary_artifacts(
    model: &Model,
    errors: &mut Vec<anyhow::Error>,
) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for artifact in &model.auxiliary_artifacts {
        if !ids.insert(artifact.auxiliary_artifact_id.clone())
            || !valid_id(&artifact.auxiliary_artifact_id)
            || artifact
                .source
                .as_ref()
                .is_none_or(|value| !valid_pinned_hugging_face_artifact(value))
        {
            errors.push(anyhow::anyhow!(
                "model auxiliary artifact {:?} is invalid",
                artifact.auxiliary_artifact_id
            ));
        }
    }
    ids
}

fn validate_model_options(model: &Model, errors: &mut Vec<anyhow::Error>) {
    let mut ids = BTreeSet::new();
    for option in &model.options {
        if !ids.insert(option.option_id.clone())
            || !valid_id(&option.option_id)
            || option.display_name.is_empty()
            || option.kind.is_none()
        {
            errors.push(anyhow::anyhow!(
                "model option {:?} is invalid",
                option.option_id
            ));
        }
        if option.description.trim().is_empty() {
            errors.push(anyhow::anyhow!(
                "model option {:?} requires a description",
                option.option_id
            ));
        }
        if let Some(problem) = summary_problem(&option.summary) {
            errors.push(anyhow::anyhow!(
                "model option {:?} {problem}",
                option.option_id
            ));
        }
        if !ParameterVisibility::try_from(option.visibility).is_ok_and(is_declared_visibility) {
            errors.push(anyhow::anyhow!(
                "model option {:?} requires a basic, advanced or hidden visibility",
                option.option_id
            ));
        }
        if let Some(ModelOptionKind::SpeculativeDecoding(kind)) = option.kind.as_ref()
            && matches!(
                SpeculativeDecodingMethod::try_from(kind.method),
                Ok(SpeculativeDecodingMethod::Unspecified) | Err(_)
            )
        {
            errors.push(anyhow::anyhow!(
                "model {:?} speculative decoding option {:?} must declare a known draft method",
                model.model_id,
                option.option_id
            ));
        }
    }
}

fn validate_intelligence_score(score: &IntelligenceScore, errors: &mut Vec<anyhow::Error>) {
    if !score.overall.is_finite() || !(0.0..=100.0).contains(&score.overall) {
        errors.push(anyhow::anyhow!(
            "intelligence score {} must be finite and within 0 to 100",
            score.overall
        ));
    }
}

fn validate_configurations(
    model: &Model,
    artifacts: &BTreeSet<String>,
    auxiliary: &BTreeSet<String>,
    engines: EngineCatalog<'_>,
    hardware_classes: &BTreeMap<String, HardwareClass>,
    engine_validator: &dyn EngineDeclarationValidator,
    errors: &mut Vec<anyhow::Error>,
) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    if model.configurations.is_empty() {
        errors.push(anyhow::anyhow!(
            "model must contain at least one engine configuration"
        ));
    }
    for configuration in &model.configurations {
        if !ids.insert(configuration.configuration_id.clone())
            || !valid_id(&configuration.configuration_id)
        {
            errors.push(anyhow::anyhow!(
                "engine configuration has an invalid or duplicate ID"
            ));
        }
        validate_configuration(
            model,
            configuration,
            artifacts,
            auxiliary,
            engines,
            hardware_classes,
            engine_validator,
            errors,
        );
    }
    ids
}

#[allow(clippy::too_many_arguments)]
fn validate_configuration(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    artifacts: &BTreeSet<String>,
    auxiliary: &BTreeSet<String>,
    engines: EngineCatalog<'_>,
    hardware_classes: &BTreeMap<String, HardwareClass>,
    engine_validator: &dyn EngineDeclarationValidator,
    errors: &mut Vec<anyhow::Error>,
) {
    let Some(releases) = validate_configuration_line(model, configuration, engines, errors) else {
        return;
    };
    validate_excluded_engine_parameters(configuration, &releases, errors);
    if configuration
        .engine_configuration
        .as_ref()
        .is_none_or(|payload| payload.engine_kind != releases[0].engine_kind)
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} references an incompatible engine payload",
            configuration.configuration_id
        ));
    }
    let mut binding_ids = BTreeSet::new();
    if configuration.artifact_bindings.is_empty() {
        errors.push(anyhow::anyhow!(
            "configuration {:?} requires artifact bindings",
            configuration.configuration_id
        ));
    }
    for binding in &configuration.artifact_bindings {
        let binding_auxiliary_ids = binding
            .auxiliary_artifact_ids
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        if !binding_ids.insert(binding.binding_id.clone())
            || !valid_id(&binding.binding_id)
            || !artifacts.contains(&binding.model_artifact_id)
            || binding_auxiliary_ids.len() != binding.auxiliary_artifact_ids.len()
            || binding_auxiliary_ids
                .iter()
                .any(|id| !auxiliary.contains(*id))
        {
            errors.push(anyhow::anyhow!(
                "configuration {:?} has an invalid artifact binding",
                configuration.configuration_id
            ));
        }
    }
    if configuration.hardware_support.is_empty()
        || configuration
            .execution_capabilities
            .as_ref()
            .is_none_or(|value| {
                value.supported_parallel_shapes.is_empty()
                    || value.supported_parallel_shapes.contains(&0)
            })
        || !valid_input_capabilities(configuration.input_capabilities.as_ref())
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} requires complete fixed launch inputs",
            configuration.configuration_id
        ));
    }
    if !valid_request_kinds(&configuration.request_kinds) {
        errors.push(anyhow::anyhow!(
            "configuration {:?} requires a non-empty list of unique, known request kinds",
            configuration.configuration_id
        ));
    }
    validate_thinking(configuration, errors);
    let supported_classes =
        validate_hardware_support(model, configuration, hardware_classes, errors);
    validate_configuration_options(model, configuration, &binding_ids, errors);
    errors.extend(check_resolvable_releases(&releases, |release| {
        let mut errors = Vec::new();
        validate_class_artifact_coverage(
            model,
            configuration,
            &supported_classes,
            release,
            &mut errors,
        );
        errors.extend(engine_validator.validate_model_configuration(
            model,
            configuration,
            &supported_classes,
            &release_for_configuration(release, configuration),
        ));
        errors
    }));
}

/// Checks that a configuration excludes each engine parameter at most once, only parameters one
/// of its releases declares, and never a shared engine parameter, which every configuration keeps,
/// nor the host cache the context behavior of any of its releases reads.
fn validate_excluded_engine_parameters(
    configuration: &ModelEngineConfiguration,
    releases: &[&EngineRelease],
    errors: &mut Vec<anyhow::Error>,
) {
    let host_caches = releases
        .iter()
        .filter_map(|release| {
            let behavior = ContextBehavior::from_schema(release.parameter_schema.as_ref()?).ok()?;
            Some((
                release.engine_release_id.as_str(),
                behavior.host_cache_parameter_id()?.to_owned(),
            ))
        })
        .collect::<Vec<_>>();
    let mut excluded = BTreeSet::new();
    for parameter_id in &configuration.excluded_engine_parameter_ids {
        let problem = if !excluded.insert(parameter_id.as_str()) {
            "more than once".to_owned()
        } else if !releases
            .iter()
            .any(|release| declares(release, parameter_id))
        {
            "which its engine releases don't declare".to_owned()
        } else if is_shared_parameter(parameter_id) {
            "which every configuration keeps".to_owned()
        } else if let Some((release_id, _)) = host_caches
            .iter()
            .find(|(_, host_cache)| host_cache == parameter_id)
        {
            format!(
                "which engine release {release_id:?} names as its host cache in its context behavior"
            )
        } else {
            continue;
        };
        errors.push(anyhow::anyhow!(
            "configuration {:?} excludes engine parameter {parameter_id:?} {problem}",
            configuration.configuration_id
        ));
    }
}

/// Checks a configuration's thinking declaration: it is effort levels or an on and off switch, and
/// effort levels are known well-known levels, strictly weakest to strongest, each with a non-empty
/// template value, and a non-empty off value, distinct from every level's, when one is declared.
fn validate_thinking(configuration: &ModelEngineConfiguration, errors: &mut Vec<anyhow::Error>) {
    let Some(thinking) = &configuration.thinking else {
        return;
    };
    let configuration_id = &configuration.configuration_id;
    let effort = match &thinking.control {
        Some(ThinkingControl::Effort(effort)) => effort,
        Some(ThinkingControl::Toggle(_)) => return,
        None => {
            errors.push(anyhow::anyhow!(
                "configuration {configuration_id:?} thinking declares neither effort levels nor a toggle"
            ));
            return;
        }
    };

    if effort.levels.is_empty() {
        errors.push(anyhow::anyhow!(
            "configuration {configuration_id:?} thinking effort levels are empty; declare at least one"
        ));
    }
    let mut previous = None;
    for (index, entry) in effort.levels.iter().enumerate() {
        let position = index + 1;
        if entry.value.is_empty() {
            errors.push(anyhow::anyhow!(
                "configuration {configuration_id:?} thinking effort level {position} has an empty value"
            ));
        }
        let level = match ThinkingLevel::try_from(entry.level) {
            Ok(ThinkingLevel::Unspecified) | Err(_) => {
                errors.push(anyhow::anyhow!(
                    "configuration {configuration_id:?} thinking effort level {position} names no known level"
                ));
                continue;
            }
            Ok(level) => level,
        };
        if previous.is_some_and(|previous| level <= previous) {
            errors.push(anyhow::anyhow!(
                "configuration {configuration_id:?} thinking effort level {position} ({}) is not stronger than the one before it; list levels weakest to strongest, each once",
                level.as_str_name()
            ));
        }
        previous = Some(level);
    }
    if let Some(off) = &effort.off {
        if off.is_empty() {
            errors.push(anyhow::anyhow!(
                "configuration {configuration_id:?} thinking effort off value is empty; leave it out when the model can't turn thinking off"
            ));
        } else if effort.levels.iter().any(|entry| &entry.value == off) {
            errors.push(anyhow::anyhow!(
                "configuration {configuration_id:?} thinking effort off value {off:?} is also a level's value; a request naming it couldn't tell them apart"
            ));
        }
    }
}

/// Validates a configuration's hardware support and returns the classes it references, in entry
/// order. Each entry references a known class at most once, and supported classes are disjoint or
/// strictly nested, so the most specific match is always unique.
fn validate_hardware_support<'a>(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    hardware_classes: &'a BTreeMap<String, HardwareClass>,
    errors: &mut Vec<anyhow::Error>,
) -> Vec<&'a HardwareClass> {
    let mut supported: Vec<&HardwareClass> = Vec::new();
    for support in &configuration.hardware_support {
        let hardware_class_id = &support.hardware_class_id;
        let Some(hardware_class) = hardware_classes.get(hardware_class_id) else {
            errors.push(anyhow::anyhow!(
                "model {:?} configuration {:?} references unknown hardware class {hardware_class_id:?}",
                model.model_id,
                configuration.configuration_id
            ));
            continue;
        };
        if supported
            .iter()
            .any(|known| &known.hardware_class_id == hardware_class_id)
        {
            errors.push(anyhow::anyhow!(
                "model {:?} configuration {:?} supports hardware class {hardware_class_id:?} more than once",
                model.model_id,
                configuration.configuration_id
            ));
            continue;
        }
        supported.push(hardware_class);
    }
    if let Some((first, second)) = non_nested_classes(&supported) {
        errors.push(anyhow::anyhow!(
            "model {:?} configuration {:?} supports hardware classes {first:?} and {second:?}, whose selectors overlap without one nesting in the other",
            model.model_id,
            configuration.configuration_id
        ));
    }
    supported
}

/// Checks that a release can run on every hardware class a configuration supports: some artifact of
/// the release can match a target the class describes. A class without an artifact could never be
/// launched.
fn validate_class_artifact_coverage(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    classes: &[&HardwareClass],
    release: &EngineRelease,
    errors: &mut Vec<anyhow::Error>,
) {
    for class in classes {
        let Some(class_selector) = class.selector.as_ref() else {
            continue;
        };
        if !release.artifacts.iter().any(|artifact| {
            artifact.selectors.iter().any(|artifact_selector| {
                selector_relation(class_selector, artifact_selector).can_match_same_target()
            })
        }) {
            errors.push(anyhow::anyhow!(
                "model {:?} configuration {:?} supports hardware class {:?}, which no artifact of engine release {:?} can run on",
                model.model_id,
                configuration.configuration_id,
                class.hardware_class_id,
                release.engine_release_id
            ));
        }
    }
}

/// Returns the first two classes whose selectors can match one target without one being strictly
/// more specific, which would leave the most specific match ambiguous.
pub(super) fn non_nested_classes<'a>(classes: &[&'a HardwareClass]) -> Option<(&'a str, &'a str)> {
    classes.iter().enumerate().find_map(|(index, first)| {
        classes[index + 1..].iter().find_map(|second| {
            let relation = match (first.selector.as_ref(), second.selector.as_ref()) {
                (Some(left), Some(right)) => selector_relation(left, right),
                _ => SelectorRelation::Disjoint,
            };
            matches!(
                relation,
                SelectorRelation::Equal | SelectorRelation::Overlapping
            )
            .then_some((
                first.hardware_class_id.as_str(),
                second.hardware_class_id.as_str(),
            ))
        })
    })
}

fn validate_configuration_options(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    binding_ids: &BTreeSet<String>,
    errors: &mut Vec<anyhow::Error>,
) {
    let mut option_ids = BTreeSet::new();
    for option in &configuration.options {
        let model_option = model
            .options
            .iter()
            .find(|candidate| candidate.option_id == option.option_id);
        if !option_ids.insert(option.option_id.clone())
            || model_option.is_none()
            || !valid_configuration_option(option, binding_ids)
        {
            errors.push(anyhow::anyhow!(
                "configuration {:?} has invalid option {:?}",
                configuration.configuration_id,
                option.option_id
            ));
        }
        match model_option.and_then(|option| option.kind.as_ref()) {
            Some(ModelOptionKind::SpeculativeDecoding(kind)) => {
                if let Some(problem) =
                    speculative_parameter_problem(kind.method, &option.parameters)
                {
                    errors.push(anyhow::anyhow!(
                        "model {:?} configuration {:?} speculative decoding option {:?} {problem}",
                        model.model_id,
                        configuration.configuration_id,
                        option.option_id
                    ));
                }
            }
            Some(ModelOptionKind::KvCachePrecision(_)) => {
                if let Some(problem) = kv_cache_precision_parameter_problem(&option.parameters) {
                    errors.push(anyhow::anyhow!(
                        "model {:?} configuration {:?} KV cache precision option {:?} {problem}",
                        model.model_id,
                        configuration.configuration_id,
                        option.option_id
                    ));
                }
            }
            Some(ModelOptionKind::Vision(_)) | None => {}
        }
    }
    let default_values = configuration
        .options
        .iter()
        .filter_map(|option| option.default_values.clone())
        .collect::<Vec<_>>();
    if let Err(error) = reject_multiple_active_speculative_options(&model.options, &default_values)
    {
        errors.push(anyhow::anyhow!(
            "model {:?} configuration {:?} has invalid option defaults: {error}",
            model.model_id,
            configuration.configuration_id
        ));
    }
    if let Err(error) = crate::sizing::validate_compatibility(configuration) {
        errors.push(anyhow::anyhow!(
            "configuration {:?} has invalid option compatibility: {error}",
            configuration.configuration_id
        ));
    }
}

fn valid_configuration_option(
    option: &ModelConfigurationOption,
    binding_ids: &BTreeSet<String>,
) -> bool {
    let mut parameter_ids = BTreeSet::new();
    let parameters_valid = !option.parameters.is_empty()
        && option.parameters.iter().all(|parameter| {
            parameter_ids.insert(parameter.parameter_id.clone())
                && valid_id(&parameter.parameter_id)
                && !parameter.display_name.is_empty()
                && valid_option_parameter(parameter)
        });
    let supported_bindings = option.supported_binding_ids.iter().collect::<BTreeSet<_>>();
    parameters_valid
        && option
            .default_values
            .as_ref()
            .is_some_and(|values| valid_option_values(values, option, true))
        && supported_bindings.len() == option.supported_binding_ids.len()
        && supported_bindings
            .iter()
            .all(|id| binding_ids.contains(*id))
}

/// Describes how a speculative-decoding option's parameters depart from its method's shape. A
/// DSpark or DFlash option declares a single boolean switch, since its drafter proposes a
/// fixed-length block. Other methods declare a single speculative-token count in tokens whose
/// range starts at 0, which is off, and reaches at least 1.
fn speculative_parameter_problem(
    method: i32,
    parameters: &[ModelOptionParameterDefinition],
) -> Option<String> {
    let parameter_id = if SWITCH_SPECULATIVE_METHODS
        .iter()
        .any(|switch| *switch as i32 == method)
    {
        SPECULATIVE_ENABLED_PARAMETER_ID
    } else {
        SPECULATIVE_TOKEN_COUNT_PARAMETER_ID
    };
    let [parameter] = parameters else {
        return Some(format!(
            "must declare exactly one parameter {parameter_id:?}"
        ));
    };
    if parameter.parameter_id != parameter_id {
        return Some(format!("must name its parameter {parameter_id:?}"));
    }
    if parameter_id == SPECULATIVE_ENABLED_PARAMETER_ID {
        return (!matches!(
            parameter.parameter_type,
            Some(ModelOptionParameterType::Boolean(_))
        ))
        .then(|| format!("parameter {parameter_id:?} must be a boolean"));
    }
    let Some(ModelOptionParameterType::UnsignedInteger(range)) = parameter.parameter_type.as_ref()
    else {
        return Some(format!(
            "parameter {parameter_id:?} must be an unsigned integer"
        ));
    };
    if range.minimum != 0 || range.maximum < 1 {
        return Some(format!(
            "parameter {parameter_id:?} must range from 0 to at least 1"
        ));
    }
    if range.unit != SPECULATIVE_TOKEN_COUNT_UNIT {
        return Some(format!(
            "parameter {parameter_id:?} must use unit {SPECULATIVE_TOKEN_COUNT_UNIT:?}"
        ));
    }
    None
}

/// Describes how a KV cache precision option's parameters depart from the fixed shape: a single
/// string-enum precision. The generic checks require at least one value and a default among them.
fn kv_cache_precision_parameter_problem(
    parameters: &[ModelOptionParameterDefinition],
) -> Option<String> {
    let [parameter] = parameters else {
        return Some(format!(
            "must declare exactly one parameter {KV_CACHE_PRECISION_PARAMETER_ID:?}"
        ));
    };
    if parameter.parameter_id != KV_CACHE_PRECISION_PARAMETER_ID {
        return Some(format!(
            "must name its parameter {KV_CACHE_PRECISION_PARAMETER_ID:?}"
        ));
    }
    if !matches!(
        parameter.parameter_type,
        Some(ModelOptionParameterType::StringEnum(_))
    ) {
        return Some(format!(
            "parameter {KV_CACHE_PRECISION_PARAMETER_ID:?} must be a string enum"
        ));
    }
    None
}

fn valid_option_parameter(parameter: &ModelOptionParameterDefinition) -> bool {
    match parameter.parameter_type.as_ref() {
        Some(ModelOptionParameterType::Boolean(_)) => true,
        Some(ModelOptionParameterType::UnsignedInteger(range)) => range.minimum <= range.maximum,
        Some(ModelOptionParameterType::StringEnum(schema)) => {
            let values = schema.values.iter().collect::<BTreeSet<_>>();
            !schema.values.is_empty()
                && values.len() == schema.values.len()
                && values.iter().all(|value| {
                    !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
                })
        }
        None => false,
    }
}

fn validate_profiles(
    model: &Model,
    configurations: &BTreeSet<String>,
    engines: EngineCatalog<'_>,
    hardware_classes: &BTreeMap<String, HardwareClass>,
    errors: &mut Vec<anyhow::Error>,
) {
    let mut ids = BTreeSet::new();
    if model.profiles.is_empty() {
        errors.push(anyhow::anyhow!(
            "model must contain at least one nested profile"
        ));
    }
    for profile in &model.profiles {
        let mut variant_ids = BTreeSet::new();
        if !ids.insert(profile.profile_id.clone())
            || !valid_id(&profile.profile_id)
            || profile.configuration_ids.is_empty()
            || !profile
                .configuration_ids
                .iter()
                .all(|id| configurations.contains(id) && variant_ids.insert(id))
        {
            errors.push(anyhow::anyhow!(
                "profile {:?} has invalid provenance",
                profile.profile_id
            ));
        }
        if profile.engine_parameter_defaults.is_none() {
            errors.push(anyhow::anyhow!(
                "profile {:?} requires engine parameter defaults",
                profile.profile_id
            ));
        }
        let variants = profile
            .configuration_ids
            .iter()
            .filter_map(|id| {
                model
                    .configurations
                    .iter()
                    .find(|configuration| &configuration.configuration_id == id)
            })
            .collect::<Vec<_>>();
        for configuration in &variants {
            validate_profile_configuration(model, profile, configuration, engines, errors);
        }
        if variants.len() > 1 {
            validate_profile_variants(model, profile, &variants, hardware_classes, errors);
        }
    }
}

/// Validates one profile against one configuration it names: its default binding, option defaults,
/// and its visibility overrides and engine parameter defaults on every release the configuration
/// can resolve to.
fn validate_profile_configuration(
    model: &Model,
    profile: &ModelProfile,
    configuration: &ModelEngineConfiguration,
    engines: EngineCatalog<'_>,
    errors: &mut Vec<anyhow::Error>,
) {
    if !configuration
        .artifact_bindings
        .iter()
        .any(|binding| binding.binding_id == profile.default_model_artifact_binding_id)
    {
        errors.push(anyhow::anyhow!(
            "profile {:?} references a missing default artifact binding in configuration {:?}",
            profile.profile_id,
            configuration.configuration_id
        ));
    }
    let releases = engines.resolvable_releases(model, configuration);
    let narrowed = releases
        .iter()
        .map(|release| release_for_configuration(release, configuration))
        .collect::<Vec<_>>();
    let narrowed = narrowed
        .iter()
        .map(|release| &**release)
        .collect::<Vec<_>>();
    errors.extend(check_resolvable_releases(&narrowed, |engine| {
        let mut errors = Vec::new();
        validate_visibility_overrides(profile, engine, &narrowed, &mut errors);
        if let Some(values) = profile.engine_parameter_defaults.as_ref() {
            let values = values_applying_to(values, engine, &narrowed);
            validate_supplied_parameter_values(&values, engine, &profile.profile_id, &mut errors);
            for value in values
                .values
                .iter()
                .filter(|value| !profile_may_default(&value.parameter_id))
            {
                errors.push(anyhow::anyhow!(
                    "profile {:?} sets engine parameter {:?}, which profiles leave to the engine default and the deployment",
                    profile.profile_id,
                    value.parameter_id
                ));
            }
            // A secret default would be a literal every deployment shares.
            for value in values
                .values
                .iter()
                .filter(|value| is_secret_parameter(engine, &value.parameter_id))
            {
                errors.push(anyhow::anyhow!(
                    "profile {:?} sets secret engine parameter {:?}, which each deployment generates or receives",
                    profile.profile_id,
                    value.parameter_id
                ));
            }
        }
        errors
    }));
    validate_profile_option_defaults(profile, configuration, errors);
    if let Err(error) = resolve_model_option_values(&model.options, configuration, profile, &[]) {
        errors.push(anyhow::anyhow!(
            "profile {:?} has invalid resolved model options: {error}",
            profile.profile_id
        ));
    }
}

/// Validates that the configurations one profile names are variants of one launch recipe, so the
/// profile reads the same on every target and only the configuration resolution picks changes.
/// They share the engine line and pinned release, request kinds, input modalities, thinking
/// declaration, maximum context, execution capabilities, and option schemas and defaults; a binding
/// they share names the same artifacts, and their hardware classes are distinct and disjoint or
/// strictly nested, so a target picks at most one of them. Sharing the profile and the release
/// keeps their engine parameter defaults equal, except that one may leave out a parameter that
/// makes no sense on its hardware.
fn validate_profile_variants(
    model: &Model,
    profile: &ModelProfile,
    variants: &[&ModelEngineConfiguration],
    hardware_classes: &BTreeMap<String, HardwareClass>,
    errors: &mut Vec<anyhow::Error>,
) {
    let profile_id = &profile.profile_id;
    let first = variants[0];
    for other in &variants[1..] {
        let mut differ = |what: &str| {
            errors.push(anyhow::anyhow!(
                "profile {profile_id:?} configurations {:?} and {:?} differ in {what}; the configurations of one profile share it",
                first.configuration_id,
                other.configuration_id
            ));
        };
        if (&first.engine_line_id, &first.pinned_engine_release_id)
            != (&other.engine_line_id, &other.pinned_engine_release_id)
        {
            differ("engine line or pinned release");
        }
        if as_set(&first.request_kinds) != as_set(&other.request_kinds) {
            differ("request kinds");
        }
        if input_modalities(first) != input_modalities(other) {
            differ("input modalities");
        }
        if image_input_capacity(first) != image_input_capacity(other) {
            differ("image input limits");
        }
        if maximum_context_tokens(model, first) != maximum_context_tokens(model, other) {
            differ("maximum context");
        }
        if first.full_gpu_default_context_tokens_per_request
            != other.full_gpu_default_context_tokens_per_request
        {
            differ("full GPU context per request default");
        }
        if first.execution_capabilities != other.execution_capabilities {
            differ("execution capabilities");
        }
        if first.thinking != other.thinking {
            differ("thinking declaration");
        }
        if option_schemas(first) != option_schemas(other) {
            differ("options");
        }
    }

    let mut bindings = BTreeMap::new();
    for configuration in variants {
        for binding in &configuration.artifact_bindings {
            if let Some(known) = bindings.insert(&binding.binding_id, binding)
                && (known.model_artifact_id != binding.model_artifact_id
                    || known.auxiliary_artifact_ids != binding.auxiliary_artifact_ids)
            {
                errors.push(anyhow::anyhow!(
                    "profile {profile_id:?} configurations name binding {:?} with different artifacts",
                    binding.binding_id
                ));
            }
        }
    }

    let mut class_ids = BTreeSet::new();
    let mut classes = Vec::new();
    for support in variants
        .iter()
        .flat_map(|configuration| &configuration.hardware_support)
    {
        if !class_ids.insert(&support.hardware_class_id) {
            errors.push(anyhow::anyhow!(
                "profile {profile_id:?} configurations support hardware class {:?} more than once",
                support.hardware_class_id
            ));
            continue;
        }
        if let Some(class) = hardware_classes.get(&support.hardware_class_id) {
            classes.push(class);
        }
    }
    if let Some((first, second)) = non_nested_classes(&classes) {
        errors.push(anyhow::anyhow!(
            "profile {profile_id:?} configurations support hardware classes {first:?} and {second:?}, whose selectors overlap without one nesting in the other"
        ));
    }
}

fn input_modalities(configuration: &ModelEngineConfiguration) -> BTreeSet<i32> {
    configuration
        .input_capabilities
        .iter()
        .flat_map(|capabilities| capabilities.supported_modalities.iter().copied())
        .collect()
}

fn image_input_capacity(
    configuration: &ModelEngineConfiguration,
) -> Option<&ModelImageInputCapacity> {
    configuration
        .input_capabilities
        .as_ref()
        .and_then(|capabilities| capabilities.image_input_capacity.as_ref())
}

/// Each option's identifier with its parameter schemas and defaults, leaving out how the engine
/// realizes it.
fn option_schemas(
    configuration: &ModelEngineConfiguration,
) -> BTreeMap<
    &str,
    (
        &[ModelOptionParameterDefinition],
        Option<&ModelOptionValues>,
    ),
> {
    configuration
        .options
        .iter()
        .map(|option| {
            (
                option.option_id.as_str(),
                (option.parameters.as_slice(), option.default_values.as_ref()),
            )
        })
        .collect()
}

fn as_set(values: &[i32]) -> BTreeSet<i32> {
    values.iter().copied().collect()
}

/// Validates a profile's engine parameter visibility overrides on one release: each names a
/// parameter of the release once, with a visibility the shared parameter rules allow for profiles.
/// An override naming a parameter only another of `releases` declares doesn't apply here.
fn validate_visibility_overrides(
    profile: &ModelProfile,
    engine: &EngineRelease,
    releases: &[&EngineRelease],
    errors: &mut Vec<anyhow::Error>,
) {
    let profile_id = &profile.profile_id;
    let mut ids = BTreeSet::new();
    for visibility_override in &profile.engine_parameter_visibility_overrides {
        let parameter_id = &visibility_override.parameter_id;
        if !declares(engine, parameter_id) {
            if releases
                .iter()
                .any(|release| declares(release, parameter_id))
            {
                continue;
            }
            errors.push(anyhow::anyhow!(
                "profile {profile_id:?} overrides the visibility of engine parameter {parameter_id:?}, which is not a parameter of the configuration's engine release"
            ));
            continue;
        }
        if !ids.insert(parameter_id) {
            errors.push(anyhow::anyhow!(
                "profile {profile_id:?} overrides the visibility of engine parameter {parameter_id:?} more than once"
            ));
            continue;
        }
        if let Some(problem) =
            profile_visibility_problem(parameter_id, visibility_override.visibility())
        {
            errors.push(anyhow::anyhow!(
                "profile {profile_id:?} engine parameter {parameter_id:?} {problem}"
            ));
        }
    }
}

fn validate_profile_option_defaults(
    profile: &dotcore_proto::dotcore::catalog::v1::ModelProfile,
    configuration: &ModelEngineConfiguration,
    errors: &mut Vec<anyhow::Error>,
) {
    let mut ids = BTreeSet::new();
    for values in &profile.option_defaults {
        let option = configuration
            .options
            .iter()
            .find(|option| option.option_id == values.option_id);
        if !ids.insert(values.option_id.clone())
            || option.is_none_or(|option| !valid_option_values(values, option, false))
        {
            errors.push(anyhow::anyhow!(
                "profile {:?} has invalid option defaults",
                profile.profile_id
            ));
        }
    }
}

/// Validates engine parameter values against the engine schema: every parameter has a valid
/// value, except that secrets may be missing, since their values exist only once a deployment is
/// created, and so may the `may_leave_to_engine` parameters, which the engine sets itself.
pub fn validate_parameter_values(
    values: &ParameterValues,
    engine: &EngineRelease,
    profile_id: &str,
    may_leave_to_engine: &[&str],
    errors: &mut Vec<anyhow::Error>,
) {
    let missing = missing_parameter_ids(values, engine)
        .into_iter()
        .filter(|parameter_id| {
            !is_secret_parameter(engine, parameter_id)
                && !may_leave_to_engine.contains(&parameter_id.as_str())
        })
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        errors.push(anyhow::anyhow!(
            "profile {profile_id:?} engine parameter values are incomplete; missing {}",
            missing.join(", ")
        ));
        return;
    }
    validate_supplied_parameter_values(values, engine, profile_id, errors);
}

/// Whether the engine release declares `parameter_id` as a secret.
pub(super) fn is_secret_parameter(engine: &EngineRelease, parameter_id: &str) -> bool {
    engine
        .parameter_schema
        .iter()
        .flat_map(|schema| &schema.parameters)
        .any(|definition| definition.parameter_id == parameter_id && is_secret(definition))
}

/// Validates supplied engine parameter values, which may omit parameters that sizing derives.
/// Completeness is checked once derivations are known.
pub fn validate_supplied_parameter_values(
    values: &ParameterValues,
    engine: &EngineRelease,
    profile_id: &str,
    errors: &mut Vec<anyhow::Error>,
) {
    let Some(schema) = engine.parameter_schema.as_ref() else {
        return;
    };
    let mut ids = BTreeSet::new();
    for value in &values.values {
        let parameter_id = &value.parameter_id;
        let Some(definition) = schema
            .parameters
            .iter()
            .find(|definition| &definition.parameter_id == parameter_id)
        else {
            errors.push(anyhow::anyhow!(
                "profile {profile_id:?} engine parameter {parameter_id:?} is not a parameter of the configuration's engine release"
            ));
            continue;
        };
        if !ids.insert(parameter_id.clone()) {
            errors.push(anyhow::anyhow!(
                "profile {profile_id:?} engine parameter {parameter_id:?} has more than one value"
            ));
            continue;
        }
        match (definition.parameter_type.as_ref(), value.value.as_ref()) {
            (
                Some(EngineParameterType::UnsignedInteger(range)),
                Some(EngineParameterValueKind::UnsignedInteger(value)),
            ) => {
                if !unsigned_range_contains(range, *value) {
                    errors.push(anyhow::anyhow!(
                        "profile {profile_id:?} engine parameter {parameter_id:?} value {value} is outside its range {}",
                        unsigned_range_text(range)
                    ));
                }
            }
            (
                Some(EngineParameterType::Boolean(_)),
                Some(EngineParameterValueKind::Boolean(_)),
            ) => {}
            (
                Some(EngineParameterType::Secret(_)),
                Some(value @ EngineParameterValueKind::String(_)),
            ) => {
                if let Err(error) = check_value(definition, value) {
                    errors.push(anyhow::anyhow!(
                        "profile {profile_id:?} engine parameter {parameter_id:?} value is invalid: {error}"
                    ));
                }
            }
            _ => errors.push(anyhow::anyhow!(
                "profile {profile_id:?} engine parameter {parameter_id:?} has a value of the wrong type"
            )),
        }
    }
}

/// Overlays defaults on supplied engine parameter values, per parameter: the supplied values
/// keep their order, followed by each default whose parameter they leave out.
pub fn overlay_parameter_defaults(
    values: &ParameterValues,
    defaults: &ParameterValues,
) -> ParameterValues {
    let mut overlaid = values.clone();
    overlaid.values.extend(
        defaults
            .values
            .iter()
            .filter(|default| {
                !values
                    .values
                    .iter()
                    .any(|value| value.parameter_id == default.parameter_id)
            })
            .cloned(),
    );
    overlaid
}

/// Engine defaults the release declares for its parameters, in schema order, that the default
/// merge applies: resolution applies the others itself.
pub(super) fn engine_default_values(engine: &EngineRelease) -> ParameterValues {
    ParameterValues {
        values: engine
            .parameter_schema
            .iter()
            .flat_map(|schema| &schema.parameters)
            .filter(|definition| !resolution_applies_default(&definition.parameter_id))
            .filter_map(|definition| {
                default_value(definition).map(|default| ParameterValue {
                    parameter_id: definition.parameter_id.clone(),
                    value: Some(default),
                })
            })
            .collect(),
    }
}

/// Engine schema parameter ids without a supplied value, in schema order.
pub fn missing_parameter_ids(values: &ParameterValues, engine: &EngineRelease) -> Vec<String> {
    engine
        .parameter_schema
        .as_ref()
        .map(|schema| {
            schema
                .parameters
                .iter()
                .filter(|definition| {
                    !values
                        .values
                        .iter()
                        .any(|value| value.parameter_id == definition.parameter_id)
                })
                .map(|definition| definition.parameter_id.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn valid_weight_quantization(value: &str) -> bool {
    value.is_empty()
        || (value.len() <= MAX_WEIGHT_QUANTIZATION_BYTES
            && !value
                .chars()
                .any(|character| character.is_whitespace() || character.is_control()))
}

fn valid_input_capabilities(capabilities: Option<&ModelInputCapabilities>) -> bool {
    capabilities.is_some_and(|capabilities| {
        capabilities
            .supported_modalities
            .contains(&(ModelInputModality::Text as i32))
            && capabilities.supported_modalities.iter().all(|value| {
                matches!(
                    ModelInputModality::try_from(*value),
                    Ok(ModelInputModality::Text | ModelInputModality::Image)
                )
            })
            && (capabilities
                .supported_modalities
                .contains(&(ModelInputModality::Image as i32))
                == capabilities.image_input_capacity.is_some())
            && capabilities
                .image_input_capacity
                .as_ref()
                .is_none_or(|capacity| {
                    capacity
                        .maximum_total_pixels
                        .is_none_or(|total| total > 0 && total >= capacity.maximum_pixels)
                })
    })
}

fn valid_request_kinds(kinds: &[i32]) -> bool {
    !kinds.is_empty()
        && kinds.iter().all(|value| {
            matches!(
                InferenceRequestKind::try_from(*value),
                Ok(InferenceRequestKind::Chat | InferenceRequestKind::Decision)
            )
        })
        && kinds.iter().collect::<BTreeSet<_>>().len() == kinds.len()
}

pub fn valid_pinned_hugging_face_artifact(artifact: &HuggingFaceArtifactSource) -> bool {
    let mut repository = artifact.repository.split('/');
    let coordinates_valid = repository.next().is_some_and(valid_repository_component)
        && repository.next().is_some_and(valid_repository_component)
        && repository.next().is_none()
        && lower_hex(&artifact.revision, 40);
    coordinates_valid
        && match artifact.content.as_ref() {
            Some(HuggingFaceContent::File(file)) => {
                valid_hugging_face_repository_path(&file.path)
                    && (file.provenance_digest.is_empty() || lower_hex(&file.provenance_digest, 64))
            }
            Some(HuggingFaceContent::Snapshot(snapshot)) => {
                valid_hugging_face_snapshot(&snapshot.files)
            }
            None => false,
        }
}

fn valid_hugging_face_snapshot(
    files: &[dotcore_proto::dotcore::catalog::v1::HuggingFaceSnapshotFile],
) -> bool {
    let paths = files
        .iter()
        .map(|file| file.path.as_str())
        .collect::<BTreeSet<_>>();
    !files.is_empty()
        && paths.len() == files.len()
        && files.iter().all(|file| {
            valid_hugging_face_repository_path(&file.path) && lower_hex(&file.provenance_digest, 64)
        })
        && paths.iter().all(|path| {
            let mut ancestor = String::new();
            let segments = path.split('/').collect::<Vec<_>>();
            segments[..segments.len() - 1].iter().all(|segment| {
                if !ancestor.is_empty() {
                    ancestor.push('/');
                }
                ancestor.push_str(segment);
                !paths.contains(ancestor.as_str())
            })
        })
}

fn valid_hugging_face_repository_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.contains('\\')
        && path.split('/').all(valid_hugging_face_path_segment)
}

fn valid_hugging_face_path_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && !matches!(value, "." | "..")
        && !value.chars().any(char::is_control)
}

fn valid_repository_component(value: &str) -> bool {
    !value.is_empty()
        && !value.contains("..")
        && value
            .bytes()
            .all(|value| value.is_ascii_alphanumeric() || matches!(value, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use dotcore_proto::dotcore::{
        catalog::v1::{
            BooleanModelOptionParameterSchema, BooleanParameterSchema, EngineArtifact, EngineLine,
            EngineParameterSchema, EngineRelease, HardwareClass, HardwareSupport,
            InferenceRequestKind, KvCachePrecisionModelOption, Model, ModelArtifactBinding,
            ModelConfigurationOption, ModelEngineConfiguration, ModelImageInputCapacity,
            ModelInputCapabilities, ModelInputModality, ModelOption,
            ModelOptionParameterDefinition, ModelOptionParameterValue, ModelOptionValues,
            ModelProfile, OciPlatform, ParameterDefinition, ParameterValues, ParameterVisibility,
            Selector, SpeculativeDecodingMethod, SpeculativeDecodingModelOption,
            StringEnumModelOptionParameterSchema, ThinkingDeclaration, ThinkingEffort,
            ThinkingEffortLevel, ThinkingLevel, ThinkingToggle,
            UnsignedIntegerModelOptionParameterSchema, model_option,
            model_option_parameter_definition::ParameterType, model_option_parameter_value::Value,
            parameter_definition::ParameterType as EngineParameterType,
            thinking_declaration::Control as ThinkingControl,
        },
        observation::v1::AcceleratorMemoryArchitecture,
    };

    use super::{
        EngineCatalog, engine_default_values, valid_request_kinds,
        validate_class_artifact_coverage, validate_configuration_options, validate_model_options,
        validate_profiles, validate_thinking,
    };
    use crate::test_support::vendor_hardware_class;

    #[test]
    fn image_pixel_budget_must_allow_one_maximum_image() {
        let mut capabilities = ModelInputCapabilities {
            supported_modalities: vec![
                ModelInputModality::Text as i32,
                ModelInputModality::Image as i32,
            ],
            image_input_capacity: Some(ModelImageInputCapacity {
                maximum_pixels: 4,
                ..Default::default()
            }),
        };
        for (budget, valid) in [
            (None, true),
            (Some(0), false),
            (Some(3), false),
            (Some(4), true),
        ] {
            capabilities
                .image_input_capacity
                .as_mut()
                .expect("image capacity")
                .maximum_total_pixels = budget;
            assert_eq!(super::valid_input_capabilities(Some(&capabilities)), valid);
        }
    }

    #[test]
    fn engine_defaults_cover_every_parameter_declaring_one_booleans_included_but_not_the_context_per_request()
     {
        use dotcore_proto::dotcore::catalog::v1::{
            BooleanParameterSchema, EngineParameterSchema, ParameterDefinition, ParameterValue,
            UnsignedIntegerParameterSchema, parameter_definition::ParameterType as Type,
            parameter_value::Value as ParameterValueKind,
        };

        let definition = |parameter_id: &str, parameter_type| ParameterDefinition {
            parameter_id: parameter_id.to_owned(),
            parameter_type: Some(parameter_type),
            ..Default::default()
        };
        let unsigned = |default_value| {
            Type::UnsignedInteger(UnsignedIntegerParameterSchema {
                minimum: 0,
                maximum: Some(64),
                unit: "requests".to_owned(),
                default_value,
                memory_pool: None,
            })
        };
        let boolean = |default_value| Type::Boolean(BooleanParameterSchema { default_value });
        let engine = EngineRelease {
            parameter_schema: Some(EngineParameterSchema {
                parameters: vec![
                    definition("parallel-requests", unsigned(Some(4))),
                    definition("context-per-request", unsigned(Some(32))),
                    definition("flash-attention", boolean(Some(false))),
                    definition("cache-mib", unsigned(None)),
                    definition("mlock", boolean(None)),
                ],
                parameter_groups: Vec::new(),
                context_behavior: Some(
                    dotcore_domain::test_support::model::shared_context_behavior(),
                ),
                engine_sized_parameter_ids: Vec::new(),
            }),
            ..Default::default()
        };
        let value = |parameter_id: &str, value| ParameterValue {
            parameter_id: parameter_id.to_owned(),
            value: Some(value),
        };

        assert_eq!(
            engine_default_values(&engine),
            ParameterValues {
                values: vec![
                    value("parallel-requests", ParameterValueKind::UnsignedInteger(4)),
                    value("flash-attention", ParameterValueKind::Boolean(false)),
                ],
            }
        );
    }

    #[test]
    fn request_kinds_must_be_non_empty_known_and_unique() {
        let chat = InferenceRequestKind::Chat as i32;
        let decision = InferenceRequestKind::Decision as i32;

        assert!(valid_request_kinds(&[chat]));
        assert!(valid_request_kinds(&[chat, decision]));
        assert!(!valid_request_kinds(&[]));
        assert!(!valid_request_kinds(&[chat, chat]));
        assert!(!valid_request_kinds(&[
            InferenceRequestKind::Unspecified as i32
        ]));
        assert!(!valid_request_kinds(&[chat, 99]));
    }

    #[test]
    fn every_supported_class_needs_an_artifact_of_the_release() {
        let artifact =
            |artifact_id: &str, operating_system: &str, accelerator: &str| EngineArtifact {
                artifact_id: artifact_id.to_owned(),
                selectors: vec![Selector {
                    platform: Some(OciPlatform {
                        operating_system: operating_system.to_owned(),
                        architecture: "arm64".to_owned(),
                        variant: None,
                    }),
                    accelerators: vec![accelerator.to_owned()],
                    ..Default::default()
                }],
                ..Default::default()
            };
        let cuda = artifact("cuda", "linux", "nvidia");
        let metal = artifact("metal", "darwin", "apple");
        let nvidia = vendor_hardware_class("nvidia");
        let apple = vendor_hardware_class("apple");
        let errors = |classes: &[&HardwareClass], artifacts: Vec<EngineArtifact>| {
            let model = Model {
                model_id: "fixture-model".to_owned(),
                ..Default::default()
            };
            let configuration = ModelEngineConfiguration {
                configuration_id: "fixture-configuration".to_owned(),
                ..Default::default()
            };
            let release = EngineRelease {
                engine_release_id: "fixture-engine".to_owned(),
                artifacts,
                ..Default::default()
            };
            let mut errors = Vec::new();
            validate_class_artifact_coverage(
                &model,
                &configuration,
                classes,
                &release,
                &mut errors,
            );
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        };

        assert_eq!(
            errors(&[&nvidia, &apple], vec![cuda.clone(), metal.clone()]),
            Vec::<String>::new()
        );
        assert_eq!(
            errors(&[&nvidia, &apple], vec![cuda.clone()]),
            [
                "model \"fixture-model\" configuration \"fixture-configuration\" supports hardware class \"apple\", which no artifact of engine release \"fixture-engine\" can run on"
            ]
        );
        // An artifact no supported class describes stays: other configurations of the line use it.
        assert_eq!(errors(&[&nvidia], vec![cuda, metal]), Vec::<String>::new());
    }

    #[test]
    fn option_without_a_visibility_is_rejected() {
        for visibility in [ParameterVisibility::Unspecified as i32, i32::MAX] {
            let mut model = speculative_model();
            model.options[0].visibility = visibility;

            assert_eq!(
                option_errors(&model),
                vec!["model option \"mtp\" requires a basic, advanced or hidden visibility"],
                "{visibility}"
            );
        }
    }

    #[test]
    fn option_with_every_declared_visibility_is_accepted() {
        for visibility in [
            ParameterVisibility::Basic,
            ParameterVisibility::Advanced,
            ParameterVisibility::Hidden,
        ] {
            let mut model = speculative_model();
            model.options[0].visibility = visibility as i32;

            assert_eq!(option_errors(&model), Vec::<String>::new());
        }
    }

    #[test]
    fn option_without_a_description_is_rejected() {
        for description in ["", "  "] {
            let mut model = speculative_model();
            model.options[0].description = description.to_owned();

            assert_eq!(
                option_errors(&model),
                vec!["model option \"mtp\" requires a description"],
                "{description:?}"
            );
        }
    }

    #[test]
    fn option_summary_must_be_one_non_blank_line_within_the_limit() {
        for (summary, expected) in [
            (String::new(), "model option \"mtp\" requires a summary"),
            ("  ".to_owned(), "model option \"mtp\" requires a summary"),
            (
                "First.\nSecond.".to_owned(),
                "model option \"mtp\" summary must be one line of at most 100 characters",
            ),
            (
                "x".repeat(101),
                "model option \"mtp\" summary must be one line of at most 100 characters",
            ),
        ] {
            let mut model = speculative_model();
            model.options[0].summary = summary.clone();

            assert_eq!(option_errors(&model), vec![expected], "{summary:?}");
        }

        let mut model = speculative_model();
        model.options[0].summary = "x".repeat(100);

        assert_eq!(option_errors(&model), Vec::<String>::new());
    }

    #[test]
    fn speculative_options_with_the_fixed_shape_are_accepted() {
        assert_eq!(option_errors(&speculative_model()), Vec::<String>::new());
    }

    #[test]
    fn speculative_option_without_a_known_draft_method_is_rejected() {
        for method in [SpeculativeDecodingMethod::Unspecified as i32, i32::MAX] {
            let mut model = speculative_model();
            model.options[0].kind = Some(model_option::Kind::SpeculativeDecoding(
                SpeculativeDecodingModelOption { method },
            ));

            assert_eq!(
                option_errors(&model),
                vec![
                    "model \"fixture-model\" speculative decoding option \"mtp\" must declare a known draft method"
                ],
                "{method}"
            );
        }
    }

    #[test]
    fn speculative_option_parameters_must_match_the_fixed_shape() {
        let speculative_error = |problem: &str| {
            format!(
                "model \"fixture-model\" configuration \"local\" speculative decoding option \"mtp\" {problem}"
            )
        };
        let cases: [(&str, OptionMutation, Vec<String>); 7] = [
            (
                "missing parameter",
                |option| {
                    option.parameters.clear();
                    option.default_values = Some(ModelOptionValues {
                        option_id: "mtp".to_owned(),
                        values: Vec::new(),
                    });
                },
                vec![
                    "configuration \"local\" has invalid option \"mtp\"".to_owned(),
                    speculative_error("must declare exactly one parameter \"token-count\""),
                ],
            ),
            (
                "extra parameter",
                |option| {
                    option
                        .parameters
                        .push(unsigned_parameter("draft-minimum", 0, 8));
                    option
                        .default_values
                        .as_mut()
                        .expect("defaults")
                        .values
                        .push(unsigned_value("draft-minimum", 0));
                },
                vec![speculative_error(
                    "must declare exactly one parameter \"token-count\"",
                )],
            ),
            (
                "renamed parameter",
                |option| {
                    option.parameters = vec![unsigned_parameter("draft-maximum", 0, 8)];
                    option.default_values = Some(ModelOptionValues {
                        option_id: "mtp".to_owned(),
                        values: vec![unsigned_value("draft-maximum", 0)],
                    });
                },
                vec![speculative_error("must name its parameter \"token-count\"")],
            ),
            (
                "boolean parameter",
                |option| {
                    option.parameters[0].parameter_type =
                        Some(ParameterType::Boolean(BooleanModelOptionParameterSchema {}));
                    option.default_values = Some(ModelOptionValues {
                        option_id: "mtp".to_owned(),
                        values: vec![ModelOptionParameterValue {
                            parameter_id: "token-count".to_owned(),
                            value: Some(Value::Boolean(false)),
                        }],
                    });
                },
                vec![speculative_error(
                    "parameter \"token-count\" must be an unsigned integer",
                )],
            ),
            (
                "zero maximum",
                |option| option.parameters = vec![unsigned_parameter("token-count", 0, 0)],
                vec![speculative_error(
                    "parameter \"token-count\" must range from 0 to at least 1",
                )],
            ),
            (
                "nonzero minimum",
                |option| {
                    option.parameters = vec![unsigned_parameter("token-count", 7, 7)];
                    option.default_values = Some(ModelOptionValues {
                        option_id: "mtp".to_owned(),
                        values: vec![unsigned_value("token-count", 7)],
                    });
                },
                vec![speculative_error(
                    "parameter \"token-count\" must range from 0 to at least 1",
                )],
            ),
            (
                "unitless parameter",
                |option| {
                    let Some(ParameterType::UnsignedInteger(range)) =
                        option.parameters[0].parameter_type.as_mut()
                    else {
                        unreachable!("fixture token count is unsigned");
                    };
                    range.unit.clear();
                },
                vec![speculative_error(
                    "parameter \"token-count\" must use unit \"tokens\"",
                )],
            ),
        ];

        for (case, mutate, expected) in cases {
            let mut model = speculative_model();
            mutate(&mut model.configurations[0].options[0]);

            assert_eq!(option_errors(&model), expected, "{case}");
        }
    }

    #[test]
    fn switch_methods_declare_a_switch_instead_of_a_count() {
        for method in [
            SpeculativeDecodingMethod::Dspark,
            SpeculativeDecodingMethod::Dflash,
        ] {
            let mut model = speculative_model();
            model.options[0].kind = Some(model_option::Kind::SpeculativeDecoding(
                SpeculativeDecodingModelOption {
                    method: method as i32,
                },
            ));

            assert_eq!(
                option_errors(&model),
                vec![
                    "model \"fixture-model\" configuration \"local\" speculative decoding option \"mtp\" must name its parameter \"enabled\""
                ],
                "{method:?} with a count"
            );

            set_switch(&mut model.configurations[0].options[0]);

            assert_eq!(option_errors(&model), Vec::<String>::new(), "{method:?}");
        }

        let mut mtp_switch = speculative_model();
        set_switch(&mut mtp_switch.configurations[0].options[0]);
        assert_eq!(
            option_errors(&mtp_switch),
            vec![
                "model \"fixture-model\" configuration \"local\" speculative decoding option \"mtp\" must name its parameter \"token-count\""
            ]
        );

        fn set_switch(option: &mut ModelConfigurationOption) {
            option.parameters = vec![ModelOptionParameterDefinition {
                parameter_id: "enabled".to_owned(),
                display_name: "Enabled".to_owned(),
                parameter_type: Some(ParameterType::Boolean(BooleanModelOptionParameterSchema {})),
            }];
            option.default_values = Some(ModelOptionValues {
                option_id: "mtp".to_owned(),
                values: vec![ModelOptionParameterValue {
                    parameter_id: "enabled".to_owned(),
                    value: Some(Value::Boolean(true)),
                }],
            });
        }
    }

    #[test]
    fn configuration_defaults_activating_two_speculative_options_are_rejected() {
        let mut model = speculative_model();
        model.profiles.clear();
        model.configurations[0].options[0].default_values = Some(token_count("mtp", 3));
        model.configurations[0].options[1].default_values = Some(token_count("dflash", 2));

        assert_eq!(
            option_errors(&model),
            vec![
                "model \"fixture-model\" configuration \"local\" has invalid option defaults: at most one speculative decoding option may be on, but \"mtp\", \"dflash\" are active"
            ]
        );
    }

    #[test]
    fn profile_defaults_activating_two_speculative_options_are_rejected() {
        let mut model = speculative_model();
        model.profiles[0].option_defaults = vec![token_count("mtp", 3), token_count("dflash", 2)];

        assert_eq!(option_errors(&model), Vec::<String>::new());
        assert_eq!(
            profile_errors(&model),
            vec![
                "profile \"balanced\" has invalid resolved model options: at most one speculative decoding option may be on, but \"mtp\", \"dflash\" are active"
            ]
        );
    }

    #[test]
    fn kv_cache_precision_option_with_the_fixed_shape_is_accepted() {
        assert_eq!(option_errors(&kv_cache_model()), Vec::<String>::new());
    }

    #[test]
    fn kv_cache_precision_option_parameters_must_match_the_fixed_shape() {
        let shape_error = |problem: &str| {
            format!(
                "model \"fixture-model\" configuration \"local\" KV cache precision option \"kv-cache\" {problem}"
            )
        };
        let invalid_option = "configuration \"local\" has invalid option \"kv-cache\"".to_owned();
        let cases: [(&str, OptionMutation, Vec<String>); 6] = [
            (
                "missing parameter",
                |option| {
                    option.parameters.clear();
                    option.default_values = Some(ModelOptionValues {
                        option_id: "kv-cache".to_owned(),
                        values: Vec::new(),
                    });
                },
                vec![
                    invalid_option.clone(),
                    shape_error("must declare exactly one parameter \"precision\""),
                ],
            ),
            (
                "extra parameter",
                |option| {
                    option
                        .parameters
                        .push(string_enum_parameter("layout", &["paged"]));
                    option
                        .default_values
                        .as_mut()
                        .expect("defaults")
                        .values
                        .push(string_value("layout", "paged"));
                },
                vec![shape_error(
                    "must declare exactly one parameter \"precision\"",
                )],
            ),
            (
                "renamed parameter",
                |option| {
                    option.parameters = vec![string_enum_parameter("type", &["f16"])];
                    option.default_values = Some(ModelOptionValues {
                        option_id: "kv-cache".to_owned(),
                        values: vec![string_value("type", "f16")],
                    });
                },
                vec![shape_error("must name its parameter \"precision\"")],
            ),
            (
                "boolean parameter",
                |option| {
                    option.parameters[0].parameter_type =
                        Some(ParameterType::Boolean(BooleanModelOptionParameterSchema {}));
                    option.default_values = Some(ModelOptionValues {
                        option_id: "kv-cache".to_owned(),
                        values: vec![ModelOptionParameterValue {
                            parameter_id: "precision".to_owned(),
                            value: Some(Value::Boolean(false)),
                        }],
                    });
                },
                vec![shape_error("parameter \"precision\" must be a string enum")],
            ),
            (
                "no precisions",
                |option| option.parameters = vec![string_enum_parameter("precision", &[])],
                vec![invalid_option.clone()],
            ),
            (
                "default outside the precisions",
                |option| {
                    option.default_values = Some(precision("kv-cache", "q4_0"));
                },
                vec![invalid_option],
            ),
        ];

        for (case, mutate, expected) in cases {
            let mut model = kv_cache_model();
            mutate(&mut model.configurations[0].options[0]);

            assert_eq!(option_errors(&model), expected, "{case}");
        }
    }

    #[test]
    fn thinking_declarations_need_one_control_and_ordered_named_levels_with_values() {
        let error = |problem: &str| format!("configuration \"local\" thinking {problem}");
        let cases: [(&str, ThinkingMutation, Vec<String>); 10] = [
            ("valid effort levels", |_| {}, Vec::new()),
            (
                "valid toggle",
                |thinking| thinking.control = Some(ThinkingControl::Toggle(ThinkingToggle {})),
                Vec::new(),
            ),
            (
                "no control",
                |thinking| thinking.control = None,
                vec![error("declares neither effort levels nor a toggle")],
            ),
            (
                "no levels",
                |thinking| effort(thinking).levels.clear(),
                vec![error("effort levels are empty; declare at least one")],
            ),
            (
                "unspecified level",
                |thinking| effort(thinking).levels[1].level = ThinkingLevel::Unspecified as i32,
                vec![error("effort level 2 names no known level")],
            ),
            (
                "repeated level",
                |thinking| effort(thinking).levels[1].level = ThinkingLevel::Low as i32,
                vec![error(
                    "effort level 2 (THINKING_LEVEL_LOW) is not stronger than the one before it; list levels weakest to strongest, each once",
                )],
            ),
            (
                "strongest first",
                |thinking| effort(thinking).levels.reverse(),
                vec![error(
                    "effort level 2 (THINKING_LEVEL_LOW) is not stronger than the one before it; list levels weakest to strongest, each once",
                )],
            ),
            (
                "empty level value",
                |thinking| effort(thinking).levels[0].value.clear(),
                vec![error("effort level 1 has an empty value")],
            ),
            (
                "empty off value",
                |thinking| effort(thinking).off = Some(String::new()),
                vec![error(
                    "effort off value is empty; leave it out when the model can't turn thinking off",
                )],
            ),
            (
                "off value shared with a level",
                |thinking| effort(thinking).off = Some("deep".to_owned()),
                vec![error(
                    "effort off value \"deep\" is also a level's value; a request naming it couldn't tell them apart",
                )],
            ),
        ];

        for (case, mutate, expected) in cases {
            let mut thinking = ThinkingDeclaration {
                control: Some(ThinkingControl::Effort(ThinkingEffort {
                    levels: vec![
                        ThinkingEffortLevel {
                            level: ThinkingLevel::Low as i32,
                            value: "low".to_owned(),
                        },
                        ThinkingEffortLevel {
                            level: ThinkingLevel::Xhigh as i32,
                            value: "deep".to_owned(),
                        },
                    ],
                    off: Some("off".to_owned()),
                })),
            };
            mutate(&mut thinking);
            let configuration = ModelEngineConfiguration {
                configuration_id: "local".to_owned(),
                thinking: Some(thinking),
                ..Default::default()
            };
            let mut errors = Vec::new();

            validate_thinking(&configuration, &mut errors);

            assert_eq!(
                errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn profile_variants_must_share_their_launch_recipe_and_split_the_hardware() {
        let differ = |what: &str| {
            format!(
                "profile \"balanced\" configurations \"dedicated\" and \"unified\" differ in {what}; the configurations of one profile share it"
            )
        };
        let cases: [(&str, VariantMutation, Vec<String>); 13] = [
            ("valid variants", |_| {}, Vec::new()),
            (
                "engine line",
                |model| model.configurations[1].engine_line_id = "other-line".to_owned(),
                vec![differ("engine line or pinned release")],
            ),
            (
                "request kinds",
                |model| {
                    model.configurations[1]
                        .request_kinds
                        .push(InferenceRequestKind::Decision as i32);
                },
                vec![differ("request kinds")],
            ),
            (
                "input modalities",
                |model| {
                    model.configurations[1].input_capabilities = Some(ModelInputCapabilities {
                        supported_modalities: vec![
                            ModelInputModality::Text as i32,
                            ModelInputModality::Image as i32,
                        ],
                        ..Default::default()
                    });
                },
                vec![differ("input modalities")],
            ),
            (
                "image input limits",
                |model| {
                    let capabilities = |count| {
                        Some(ModelInputCapabilities {
                            supported_modalities: vec![
                                ModelInputModality::Text as i32,
                                ModelInputModality::Image as i32,
                            ],
                            image_input_capacity: Some(ModelImageInputCapacity {
                                maximum_image_count: count,
                                ..Default::default()
                            }),
                        })
                    };
                    model.configurations[0].input_capabilities = capabilities(4);
                    model.configurations[1].input_capabilities = capabilities(8);
                },
                vec![differ("image input limits")],
            ),
            (
                "maximum context",
                |model| model.configurations[1].maximum_context_tokens = Some(4096),
                vec![differ("maximum context")],
            ),
            (
                "full GPU context per request default",
                |model| model.configurations[1].full_gpu_default_context_tokens_per_request = Some(4096),
                vec![differ("full GPU context per request default")],
            ),
            (
                "thinking declaration",
                |model| {
                    model.configurations[1].thinking = Some(ThinkingDeclaration {
                        control: Some(ThinkingControl::Toggle(ThinkingToggle {})),
                    });
                },
                vec![differ("thinking declaration")],
            ),
            (
                "options",
                |model| {
                    model.configurations[1].options[0].default_values = Some(token_count("mtp", 2));
                },
                vec![differ("options")],
            ),
            (
                "a defaulted parameter one variant leaves out",
                |model| {
                    model.configurations[1].excluded_engine_parameter_ids =
                        vec!["fixture-flag".to_owned()];
                },
                Vec::new(),
            ),
            (
                "binding artifacts",
                |model| {
                    model.configurations[1].artifact_bindings[0].model_artifact_id =
                        "other-weights".to_owned();
                },
                vec![
                    "profile \"balanced\" configurations name binding \"weights\" with different artifacts"
                        .to_owned(),
                ],
            ),
            (
                "shared class",
                |model| {
                    model.configurations[1].hardware_support[0].hardware_class_id =
                        "nvidia-dedicated".to_owned();
                },
                vec![
                    "profile \"balanced\" configurations support hardware class \"nvidia-dedicated\" more than once"
                        .to_owned(),
                ],
            ),
            (
                "overlapping classes",
                |model| {
                    model.configurations[1].hardware_support[0].hardware_class_id =
                        "nvidia-amd64".to_owned();
                },
                vec![
                    "profile \"balanced\" configurations support hardware classes \"nvidia-dedicated\" and \"nvidia-amd64\", whose selectors overlap without one nesting in the other"
                        .to_owned(),
                ],
            ),
        ];
        for (case, mutate, expected) in cases {
            let mut model = variant_model();
            mutate(&mut model);
            assert_eq!(variant_errors(&model), expected, "{case}");
        }
    }

    #[test]
    fn a_nested_class_and_a_binding_only_one_variant_holds_are_accepted() {
        let mut model = variant_model();
        model.configurations[1].hardware_support[0].hardware_class_id = "nvidia".to_owned();
        model.configurations[0]
            .artifact_bindings
            .push(ModelArtifactBinding {
                binding_id: "small".to_owned(),
                model_artifact_id: "small-weights".to_owned(),
                ..Default::default()
            });

        assert_eq!(variant_errors(&model), Vec::<String>::new());
    }

    /// Edit applied to a valid speculative configuration option.
    type OptionMutation = fn(&mut ModelConfigurationOption);

    /// Model-level and configuration option errors of a model.
    fn option_errors(model: &Model) -> Vec<String> {
        let mut errors = Vec::new();
        validate_model_options(model, &mut errors);
        validate_configuration_options(
            model,
            &model.configurations[0],
            &BTreeSet::from(["weights".to_owned()]),
            &mut errors,
        );
        errors.iter().map(ToString::to_string).collect()
    }

    /// Profile errors of a model whose configurations use an engine without a parameter schema.
    fn profile_errors(model: &Model) -> Vec<String> {
        let mut errors = Vec::new();
        let engines = BTreeMap::from([(
            "fixture-engine".to_owned(),
            EngineRelease {
                engine_release_id: "fixture-engine".to_owned(),
                ..Default::default()
            },
        )]);
        validate_profiles(
            model,
            &BTreeSet::from(["local".to_owned()]),
            EngineCatalog {
                releases: &engines,
                lines: &fixture_lines(&["fixture"]),
            },
            &BTreeMap::new(),
            &mut errors,
        );
        errors.iter().map(ToString::to_string).collect()
    }

    /// One line per name, `<name>-line`, whose default is release `<name>-engine`.
    fn fixture_lines(names: &[&str]) -> BTreeMap<String, EngineLine> {
        names
            .iter()
            .map(|name| {
                (
                    format!("{name}-line"),
                    EngineLine {
                        engine_line_id: format!("{name}-line"),
                        default: format!("{name}-engine"),
                        ..Default::default()
                    },
                )
            })
            .collect()
    }

    /// Edit applied to a valid two-configuration profile.
    type VariantMutation = fn(&mut Model);

    /// Edit applied to a valid thinking declaration with effort levels and an off value.
    type ThinkingMutation = fn(&mut ThinkingDeclaration);

    /// The effort levels of a declaration that declares them.
    fn effort(thinking: &mut ThinkingDeclaration) -> &mut ThinkingEffort {
        match &mut thinking.control {
            Some(ThinkingControl::Effort(effort)) => effort,
            _ => panic!("declaration has effort levels"),
        }
    }

    /// Profile errors of a model whose configurations use the variant fixture's engines and
    /// hardware classes.
    fn variant_errors(model: &Model) -> Vec<String> {
        let flag = ParameterDefinition {
            parameter_id: "fixture-flag".to_owned(),
            display_name: "Fixture flag".to_owned(),
            visibility: ParameterVisibility::Advanced as i32,
            parameter_type: Some(EngineParameterType::Boolean(BooleanParameterSchema {
                default_value: Some(true),
            })),
            ..Default::default()
        };
        let engines = ["fixture-engine", "other-engine"]
            .map(|engine_release_id| {
                (
                    engine_release_id.to_owned(),
                    EngineRelease {
                        engine_release_id: engine_release_id.to_owned(),
                        parameter_schema: Some(EngineParameterSchema {
                            parameters: vec![flag.clone()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
            })
            .into_iter()
            .collect();
        let nvidia = |hardware_class_id: &str, selector: Selector| {
            (
                hardware_class_id.to_owned(),
                HardwareClass {
                    hardware_class_id: hardware_class_id.to_owned(),
                    selector: Some(Selector {
                        accelerators: vec!["nvidia".to_owned()],
                        ..selector
                    }),
                    ..Default::default()
                },
            )
        };
        let hardware_classes = BTreeMap::from([
            nvidia("nvidia", Selector::default()),
            nvidia(
                "nvidia-dedicated",
                Selector {
                    memory_architecture: AcceleratorMemoryArchitecture::Dedicated as i32,
                    ..Default::default()
                },
            ),
            nvidia(
                "nvidia-unified",
                Selector {
                    memory_architecture: AcceleratorMemoryArchitecture::Unified as i32,
                    ..Default::default()
                },
            ),
            nvidia(
                "nvidia-amd64",
                Selector {
                    platform: Some(OciPlatform {
                        operating_system: "linux".to_owned(),
                        architecture: "amd64".to_owned(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
        ]);
        let configurations = model
            .configurations
            .iter()
            .map(|configuration| configuration.configuration_id.clone())
            .collect();
        let mut errors = Vec::new();
        validate_profiles(
            model,
            &configurations,
            EngineCatalog {
                releases: &engines,
                lines: &fixture_lines(&["fixture", "other"]),
            },
            &hardware_classes,
            &mut errors,
        );
        errors.iter().map(ToString::to_string).collect()
    }

    /// Model whose `balanced` profile names a dedicated-memory and a unified-memory configuration
    /// of one engine line, alike but for their hardware class.
    fn variant_model() -> Model {
        let mut model = speculative_model();
        model.options.truncate(1);
        model.maximum_context_tokens = 8192;
        let mut dedicated = model.configurations.remove(0);
        dedicated.options.truncate(1);
        dedicated.request_kinds = vec![InferenceRequestKind::Chat as i32];
        dedicated.input_capabilities = Some(ModelInputCapabilities {
            supported_modalities: vec![ModelInputModality::Text as i32],
            ..Default::default()
        });
        dedicated.configuration_id = "dedicated".to_owned();
        dedicated.hardware_support = vec![HardwareSupport {
            hardware_class_id: "nvidia-dedicated".to_owned(),
            hardware_requirements: None,
        }];
        let mut unified = dedicated.clone();
        unified.configuration_id = "unified".to_owned();
        unified.hardware_support[0].hardware_class_id = "nvidia-unified".to_owned();
        model.configurations = vec![dedicated, unified];
        model.profiles[0].configuration_ids = vec!["dedicated".to_owned(), "unified".to_owned()];
        model
    }

    /// Model with two speculative options, both off by default in its only configuration.
    fn speculative_model() -> Model {
        let option_ids = ["mtp", "dflash"];
        Model {
            model_id: "fixture-model".to_owned(),
            options: option_ids
                .into_iter()
                .map(|option_id| ModelOption {
                    summary: "Summary.".into(),
                    option_id: option_id.to_owned(),
                    display_name: option_id.to_uppercase(),
                    description: "Drafts tokens ahead.".to_owned(),
                    visibility: ParameterVisibility::Advanced as i32,
                    kind: Some(model_option::Kind::SpeculativeDecoding(
                        SpeculativeDecodingModelOption {
                            method: SpeculativeDecodingMethod::Mtp as i32,
                        },
                    )),
                })
                .collect(),
            configurations: vec![ModelEngineConfiguration {
                configuration_id: "local".to_owned(),
                engine_line_id: "fixture-line".to_owned(),
                artifact_bindings: vec![ModelArtifactBinding {
                    binding_id: "weights".to_owned(),
                    ..Default::default()
                }],
                options: option_ids
                    .into_iter()
                    .map(|option_id| ModelConfigurationOption {
                        option_id: option_id.to_owned(),
                        parameters: vec![unsigned_parameter("token-count", 0, 8)],
                        default_values: Some(token_count(option_id, 0)),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            profiles: vec![ModelProfile {
                profile_id: "balanced".to_owned(),
                configuration_ids: vec!["local".to_owned()],
                default_model_artifact_binding_id: "weights".to_owned(),
                engine_parameter_defaults: Some(ParameterValues::default()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// Model with one KV cache precision option offering f16 and q8_0, f16 by default.
    fn kv_cache_model() -> Model {
        let mut model = speculative_model();
        model.options = vec![ModelOption {
            summary: "Summary.".into(),
            option_id: "kv-cache".to_owned(),
            display_name: "KV cache precision".to_owned(),
            description: "Stores the cache at lower precision.".to_owned(),
            visibility: ParameterVisibility::Advanced as i32,
            kind: Some(model_option::Kind::KvCachePrecision(
                KvCachePrecisionModelOption {},
            )),
        }];
        model.configurations[0].options = vec![ModelConfigurationOption {
            option_id: "kv-cache".to_owned(),
            parameters: vec![string_enum_parameter("precision", &["f16", "q8_0"])],
            default_values: Some(precision("kv-cache", "f16")),
            ..Default::default()
        }];
        model
    }

    fn unsigned_parameter(
        parameter_id: &str,
        minimum: u64,
        maximum: u64,
    ) -> ModelOptionParameterDefinition {
        ModelOptionParameterDefinition {
            parameter_id: parameter_id.to_owned(),
            display_name: parameter_id.to_owned(),
            parameter_type: Some(ParameterType::UnsignedInteger(
                UnsignedIntegerModelOptionParameterSchema {
                    minimum,
                    maximum,
                    unit: "tokens".to_owned(),
                },
            )),
        }
    }

    fn token_count(option_id: &str, count: u64) -> ModelOptionValues {
        ModelOptionValues {
            option_id: option_id.to_owned(),
            values: vec![unsigned_value("token-count", count)],
        }
    }

    fn string_enum_parameter(
        parameter_id: &str,
        values: &[&str],
    ) -> ModelOptionParameterDefinition {
        ModelOptionParameterDefinition {
            parameter_id: parameter_id.to_owned(),
            display_name: parameter_id.to_owned(),
            parameter_type: Some(ParameterType::StringEnum(
                StringEnumModelOptionParameterSchema {
                    values: values.iter().map(|&value| value.to_owned()).collect(),
                },
            )),
        }
    }

    fn precision(option_id: &str, value: &str) -> ModelOptionValues {
        ModelOptionValues {
            option_id: option_id.to_owned(),
            values: vec![string_value("precision", value)],
        }
    }

    fn string_value(parameter_id: &str, value: &str) -> ModelOptionParameterValue {
        ModelOptionParameterValue {
            parameter_id: parameter_id.to_owned(),
            value: Some(Value::String(value.to_owned())),
        }
    }

    fn unsigned_value(parameter_id: &str, value: u64) -> ModelOptionParameterValue {
        ModelOptionParameterValue {
            parameter_id: parameter_id.to_owned(),
            value: Some(Value::UnsignedInteger(value)),
        }
    }
}
