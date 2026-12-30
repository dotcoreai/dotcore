//! Catalog source fixtures shared by the unit tests of the catalog and of its consumers: a source
//! layout with the `nvidia` and `apple` hardware classes, a minimal llama.cpp engine release, with
//! its own parameters or the shared context parameters, and a model whose configuration carries
//! caller-supplied sizing, and an engine declaration validator that accepts every declaration.
//! It also checks that a loaded catalog's sizing is linear in the total context and that no memory
//! parameter's declared estimate shrinks as its value grows, alone or, on unified memory, with the
//! other memory estimate.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};

use dotcore_domain::test_support::{canonical_temp_dir, unique_suffix};
use dotcore_proto::dotcore::{
    catalog::v1::{
        Application, EngineParameterSchema, EngineRelease, HardwareClass, HardwareSupport,
        MemoryPool, Model, ModelEngineConfiguration, ModelOptionParameterValue, ModelOptionValues,
        ModelProfile, ParameterValue, ParameterValues, Selector, UpstreamModelTemplate,
        UpstreamWireProtocol, model_option_parameter_definition, model_option_parameter_value,
        parameter_definition, parameter_value,
    },
    observation::v1::AcceleratorMemoryArchitecture,
};

use crate::{
    ACCELERATOR_MEMORY_RESOURCE, Catalog, CatalogModelId, EngineDeclarationValidator,
    HOST_MEMORY_RESOURCE, SizingKey,
    context_behavior::ContextBehavior,
    options,
    shared_parameters::{
        CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        TOTAL_CONTEXT_PARAMETER_ID, derived_context_values, maximum_context_tokens,
    },
    sizing::CompiledSizing,
    validation,
};

/// Engine declaration validator that accepts every engine release and model configuration, for
/// tests whose catalog behavior does not depend on engine-specific rules.
pub static ACCEPT_ENGINE_DECLARATIONS: AcceptEngineDeclarations = AcceptEngineDeclarations;

/// Engine declaration validator behind [`ACCEPT_ENGINE_DECLARATIONS`].
#[derive(Debug)]
pub struct AcceptEngineDeclarations;

impl EngineDeclarationValidator for AcceptEngineDeclarations {
    fn validate_engine_release(&self, _engine: &EngineRelease) -> Vec<anyhow::Error> {
        Vec::new()
    }

    fn validate_model_configuration(
        &self,
        _model: &Model,
        _configuration: &ModelEngineConfiguration,
        _hardware_classes: &[&HardwareClass],
        _engine: &EngineRelease,
    ) -> Vec<anyhow::Error> {
        Vec::new()
    }
}

/// Describes every sizing estimate and derived parameter of the catalog that isn't linear in the
/// total context for any values of the other parameters, the shape the largest fitting total
/// context relies on. Each profile's defaults are evaluated at three totals, with the context per
/// request filled as resolution fills it, so one depending on the context per request bends at the
/// maximum context. Operators may change the other values, so the defaults are also evaluated with
/// one value moved at a time: each memory parameter at its minimum and well above it, and the
/// parallel requests at one and at a larger count. Every combination of declared boolean and
/// string-enum option values and of speculative-token counts off and at their maximum that the
/// profile accepts is evaluated too, and each reports its first bending variant only.
pub fn sizing_not_linear_in_total_context(catalog: &Catalog) -> Vec<String> {
    let mut problems = Vec::new();
    for (key, sizing) in &catalog.sizing {
        let Some(sized) = sized_configuration(catalog, key) else {
            continue;
        };
        let (schema, behavior, maximum) = (&sized.schema, &sized.behavior, sized.maximum_context);
        let middle = u64::from(maximum).max(2048);
        let totals = [1024, middle, 2 * middle];
        let moved_values = moved_values(schema);
        for profile in sized.profiles() {
            for (choice, options) in option_variants(sized.model, sized.configuration, profile) {
                let options = match options {
                    Ok(options) => options,
                    Err(error) => {
                        problems.push(format!(
                            "model {:?} profile {:?}{choice} hardware class {:?} binding {:?} options don't resolve: {error:#}",
                            key.model_id, profile.profile_id, key.hardware_class_id, key.binding_id
                        ));
                        continue;
                    }
                };
                // Each choice reports its first bending variant only, the defaults before any moved value.
                let reported = problems.len();
                for moved in std::iter::once(None).chain(moved_values.iter().copied().map(Some)) {
                    if problems.len() > reported {
                        break;
                    }
                    let moved_label = moved.map_or_else(String::new, |(parameter_id, value)| {
                        format!(" with {parameter_id:?} at {value}")
                    });
                    let label = format!(
                        "model {:?} profile {:?}{choice}{moved_label} hardware class {:?} binding {:?}",
                        key.model_id, profile.profile_id, key.hardware_class_id, key.binding_id
                    );
                    let evaluated = totals.map(|total| {
                        let defaults = catalog
                            .local_configuration_defaults_for(
                                &CatalogModelId(key.model_id.clone()),
                                &profile.profile_id,
                                &key.configuration_id,
                                &crate::EngineReleasePick::default(),
                            )
                            .ok_or_else(|| anyhow::anyhow!("profile defaults don't resolve"))?;
                        let mut values = defaults;
                        values.values.retain(|value| {
                            value.parameter_id != TOTAL_CONTEXT_PARAMETER_ID
                                && value.parameter_id != CONTEXT_PER_REQUEST_PARAMETER_ID
                                && moved.is_none_or(|(parameter_id, _)| {
                                    value.parameter_id != parameter_id
                                })
                        });
                        values.values.extend(
                            moved.map(|(parameter_id, value)| unsigned_value(parameter_id, value)),
                        );
                        values.values.push(unsigned_value(
                            if super::sizes_request_cap(sized.configuration) {
                                CONTEXT_PER_REQUEST_PARAMETER_ID
                            } else {
                                TOTAL_CONTEXT_PARAMETER_ID
                            },
                            total,
                        ));
                        if !super::sizes_request_cap(sized.configuration) {
                            let derived =
                                derived_context_values(schema, &values, maximum, behavior);
                            values.values.extend(derived);
                        }
                        let derived = sizing.derive(&values, &options)?;
                        values.values.extend(
                            derived
                                .iter()
                                .map(|(parameter_id, value)| unsigned_value(parameter_id, *value)),
                        );
                        let results = derived
                            .into_iter()
                            .chain(
                                sizing
                                    .evaluate(&values, &options)?
                                    .into_iter()
                                    .map(|estimate| (estimate.resource, estimate.value)),
                            )
                            .collect::<BTreeMap<_, _>>();
                        anyhow::Ok(results)
                    });
                    let [Ok(first), Ok(second), Ok(third)] = evaluated else {
                        problems.push(format!("{label} doesn't evaluate at every total context"));
                        continue;
                    };
                    for (name, first_value) in &first {
                        let (Some(second_value), Some(third_value)) =
                            (second.get(name), third.get(name))
                        else {
                            problems.push(format!(
                                "{label} {name:?} isn't evaluated at every total context"
                            ));
                            continue;
                        };
                        let [t1, t2, t3] = totals.map(i128::from);
                        let [v1, v2, v3] =
                            [*first_value, *second_value, *third_value].map(i128::from);
                        if (v2 - v1) * (t3 - t2) != (v3 - v2) * (t2 - t1) {
                            problems.push(format!(
                            "{label} {name:?} isn't linear in the total context: {v1}, {v2} and {v3} at {t1}, {t2} and {t3} tokens"
                        ));
                        }
                    }
                }
            }
        }
    }
    problems
}

/// The values the linearity check moves one at a time: each memory parameter at its minimum and
/// 65536 units above it, and the parallel requests at one and at eight, each kept within the
/// parameter's declared maximum.
fn moved_values(schema: &EngineParameterSchema) -> Vec<(&str, u64)> {
    schema
        .parameters
        .iter()
        .filter_map(|parameter| {
            let Some(parameter_definition::ParameterType::UnsignedInteger(range)) =
                &parameter.parameter_type
            else {
                return None;
            };
            let parameter_id = parameter.parameter_id.as_str();
            let samples = if parameter_id == PARALLEL_REQUESTS_PARAMETER_ID {
                [1, 8]
            } else if range.memory_pool.is_some() {
                [range.minimum, range.minimum.saturating_add(1 << 16)]
            } else {
                return None;
            };
            let maximum = range.maximum.unwrap_or(u64::MAX);
            Some(samples.map(move |value| (parameter_id, value.clamp(range.minimum, maximum))))
        })
        .flatten()
        .collect()
}

/// Describes every memory parameter of the catalog whose declared estimate shrinks as its value
/// grows, the shape the largest fit of a memory parameter relies on. Each profile's defaults are
/// evaluated with the parameter at its minimum and at growing powers of two above it, up to its
/// maximum, for every option combination the profile accepts; a value the estimate isn't
/// available at, or sizing can't evaluate, is left out of the comparison.
pub fn memory_estimates_decreasing(catalog: &Catalog) -> Vec<String> {
    let mut problems = Vec::new();
    for sweep in memory_sweeps(catalog, &mut problems) {
        let points = sweep.points.iter().filter_map(|(value, estimates)| {
            let bytes = estimates.as_ref().ok()?.get(sweep.resource)?;
            Some((*value, *bytes))
        });
        problems.extend(decreases(&sweep.label, sweep.resource, points));
    }
    problems
}

/// What the summed never-shrink check evaluated on the hardware classes that can be unified, and
/// what it found.
#[derive(Debug, Default)]
pub struct UnifiedMemoryReport {
    /// Each memory parameter sweep evaluated, with the number of values summed.
    pub evaluated: Vec<String>,

    /// Each value left out of a sweep, with the reason.
    pub skipped: Vec<String>,
    pub problems: Vec<String>,
}

/// Describes every memory parameter whose accelerator and host estimates together shrink as its
/// value grows, on each hardware class that can be unified, where one pool holds both. Values are
/// sampled as the never-shrink check does. A host estimate that isn't available counts as zero,
/// its memory being in the accelerator estimate; a value the accelerator estimate isn't available
/// at, or sizing can't evaluate, is reported as skipped.
pub fn unified_memory_estimates_decreasing(catalog: &Catalog) -> UnifiedMemoryReport {
    let mut report = UnifiedMemoryReport::default();
    let unified = unified_class_ids(catalog);
    for sweep in memory_sweeps(catalog, &mut report.problems) {
        if !unified.contains(&sweep.hardware_class_id.as_str()) {
            continue;
        }
        let mut summed = Vec::new();
        for (value, estimates) in &sweep.points {
            let estimates = match estimates {
                Ok(estimates) => estimates,
                Err(reason) => {
                    report
                        .skipped
                        .push(format!("{} at {value}: {reason}", sweep.label));
                    continue;
                }
            };
            let Some(accelerator) = estimates.get(ACCELERATOR_MEMORY_RESOURCE) else {
                report.skipped.push(format!(
                    "{} at {value}: no accelerator estimate is available",
                    sweep.label
                ));
                continue;
            };
            let host = estimates.get(HOST_MEMORY_RESOURCE).copied().unwrap_or(0);
            summed.push((*value, accelerator.saturating_add(host)));
        }
        report
            .evaluated
            .push(format!("{} at {} values", sweep.label, summed.len()));
        report
            .problems
            .extend(decreases(&sweep.label, "summed", summed));
    }
    report
}

/// Names each model configuration on an NVIDIA hardware class that can be unified whose measured
/// host equation is zero, or absent, at any profile's defaults with every host memory budget at its
/// minimum and every accelerator memory budget at its maximum. Those are outside the unified
/// convention, where a live host estimate holds the memory a workload takes beside its accelerator
/// allocations, its engine processes included, so a host budget, a host copy of what the GPU
/// doesn't hold, or an allowance alone doesn't count. Apple classes are left out: their measured
/// memory is the whole process tree, so the accelerator estimate already covers it.
pub fn unified_sizing_without_host_estimate(catalog: &Catalog) -> Vec<String> {
    let unified = unified_class_ids(catalog);
    let nvidia = |class_id: &str| {
        catalog
            .hardware_classes
            .get(class_id)
            .and_then(|class| class.selector.as_ref())
            .is_some_and(|selector| {
                selector
                    .accelerators
                    .iter()
                    .any(|vendor| vendor == "nvidia")
            })
    };
    let mut outside = BTreeSet::new();
    for (key, sizing) in &catalog.sizing {
        if !unified.contains(&key.hardware_class_id.as_str()) || !nvidia(&key.hardware_class_id) {
            continue;
        }
        let Some(sized) = sized_configuration(catalog, key) else {
            outside.insert(entry_label(key));
            continue;
        };
        let profiles = sized.profiles().collect::<Vec<_>>();
        let host_at_defaults = |profile: &ModelProfile| {
            let options = options::resolve_model_option_values(
                &sized.model.options,
                sized.configuration,
                profile,
                &[],
            )
            .map_err(|error| format!("options don't resolve: {error:#}"))?;
            let mut defaults = profile_defaults(catalog, key, profile)?;
            for (parameter_id, value) in sized.budget_extremes() {
                defaults
                    .values
                    .retain(|value| value.parameter_id != parameter_id);
                defaults.values.push(unsigned_value(parameter_id, value));
            }
            let values = sized.values_at(sizing, &defaults, &options, None)?;
            let equations = sizing
                .evaluate_equations(&values, &options)
                .map_err(|error| format!("sizing fails: {error:#}"))?;
            Ok::<_, String>(equations.get(HOST_MEMORY_RESOURCE).copied().unwrap_or(0))
        };
        if profiles.is_empty()
            || profiles
                .into_iter()
                .any(|profile| !matches!(host_at_defaults(profile), Ok(bytes) if bytes > 0))
        {
            outside.insert(entry_label(key));
        }
    }
    outside.into_iter().collect()
}

/// The hardware classes whose selector can match a GPU with unified memory: every class that
/// doesn't require dedicated memory.
fn unified_class_ids(catalog: &Catalog) -> Vec<&str> {
    catalog
        .hardware_classes
        .values()
        .filter(|class| {
            class.selector.as_ref().is_some_and(|selector| {
                !selector.accelerators.is_empty()
                    && selector.memory_architecture
                        != AcceleratorMemoryArchitecture::Dedicated as i32
            })
        })
        .map(|class| class.hardware_class_id.as_str())
        .collect()
}

/// Names a model configuration on one hardware class.
fn entry_label(key: &SizingKey) -> String {
    format!(
        "model {:?} configuration {:?} hardware class {:?}",
        key.model_id, key.configuration_id, key.hardware_class_id
    )
}

/// One memory parameter swept over its sampled values for one profile and option choice of a
/// sized binding, with every estimate sizing gives at each value or the reason it gives none.
struct MemorySweep {
    label: String,
    hardware_class_id: String,
    resource: &'static str,
    points: Vec<(u64, SweepEstimates)>,
}

/// Every estimate sizing gives at one swept value, by resource, or the reason it gives none.
type SweepEstimates = Result<BTreeMap<String, u64>, String>;

/// Sweeps every memory parameter of every sized binding at its minimum and at growing powers of
/// two above it, up to its maximum, from each profile's defaults and for every option combination
/// the profile accepts. A profile whose options or defaults don't resolve is a problem.
fn memory_sweeps(catalog: &Catalog, problems: &mut Vec<String>) -> Vec<MemorySweep> {
    let mut sweeps = Vec::new();
    for (key, sizing) in &catalog.sizing {
        let Some(sized) = sized_configuration(catalog, key) else {
            continue;
        };
        let memory_parameters = sized.schema.parameters.iter().filter_map(|parameter| {
            let Some(parameter_definition::ParameterType::UnsignedInteger(range)) =
                &parameter.parameter_type
            else {
                return None;
            };
            let resource = match range.memory_pool? {
                pool if pool == MemoryPool::Accelerator as i32 => ACCELERATOR_MEMORY_RESOURCE,
                pool if pool == MemoryPool::Host as i32 => HOST_MEMORY_RESOURCE,
                _ => return None,
            };
            Some((parameter.parameter_id.as_str(), range, resource))
        });
        for (parameter_id, range, resource) in memory_parameters {
            let maximum = range.maximum.unwrap_or(u64::MAX);
            let samples = std::iter::once(range.minimum)
                .chain((0..64).map(|power| range.minimum.saturating_add(1 << power)))
                .take_while(|value| *value <= maximum)
                .collect::<Vec<_>>();
            for profile in sized.profiles() {
                for (choice, options) in option_variants(sized.model, sized.configuration, profile)
                {
                    let label = format!(
                        "model {:?} profile {:?}{choice} hardware class {:?} binding {:?} parameter {parameter_id:?}",
                        key.model_id, profile.profile_id, key.hardware_class_id, key.binding_id
                    );
                    let options = match options {
                        Ok(options) => options,
                        Err(error) => {
                            problems.push(format!("{label} options don't resolve: {error:#}"));
                            continue;
                        }
                    };
                    let defaults = match profile_defaults(catalog, key, profile) {
                        Ok(defaults) => defaults,
                        Err(reason) => {
                            problems.push(format!("{label} {reason}"));
                            continue;
                        }
                    };
                    let estimates_at = |value: u64| {
                        let values = sized.values_at(
                            sizing,
                            &defaults,
                            &options,
                            Some((parameter_id, value)),
                        )?;
                        let estimates = sizing
                            .evaluate(&values, &options)
                            .map_err(|error| format!("sizing fails: {error:#}"))?;
                        Ok(estimates
                            .into_iter()
                            .map(|estimate| (estimate.resource, estimate.value))
                            .collect())
                    };
                    sweeps.push(MemorySweep {
                        label,
                        hardware_class_id: key.hardware_class_id.clone(),
                        resource,
                        points: samples
                            .iter()
                            .map(|value| (*value, estimates_at(*value)))
                            .collect(),
                    });
                }
            }
        }
    }
    sweeps
}

/// Describes each step of a sweep where the bytes drop as the value grows.
fn decreases(
    label: &str,
    resource: &str,
    points: impl IntoIterator<Item = (u64, u64)>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut previous: Option<(u64, u64)> = None;
    for (value, bytes) in points {
        if let Some((previous_value, previous_bytes)) = previous
            && bytes < previous_bytes
        {
            problems.push(format!(
                "{label} {resource:?} shrinks from {previous_bytes} at {previous_value} to {bytes} at {value}"
            ));
        }
        previous = Some((value, bytes));
    }
    problems
}

/// One sized binding's model configuration, with the engine schema and context behavior its
/// sizing evaluates against.
struct SizedConfiguration<'a> {
    model: &'a Model,
    configuration: &'a ModelEngineConfiguration,
    schema: EngineParameterSchema,
    behavior: ContextBehavior,
    maximum_context: u32,
}

impl SizedConfiguration<'_> {
    /// The model's profiles that run this configuration.
    fn profiles(&self) -> impl Iterator<Item = &ModelProfile> {
        self.model.profiles.iter().filter(|profile| {
            profile
                .configuration_ids
                .contains(&self.configuration.configuration_id)
        })
    }

    /// Each memory budget the configuration offers, at the extreme that leaves the host estimate
    /// least: a host budget at its minimum, and an accelerator budget at its maximum, or beyond any
    /// GPU when it has none.
    fn budget_extremes(&self) -> Vec<(&str, u64)> {
        self.schema
            .parameters
            .iter()
            .filter(|parameter| {
                !self
                    .configuration
                    .excluded_engine_parameter_ids
                    .contains(&parameter.parameter_id)
            })
            .filter_map(|parameter| {
                let Some(parameter_definition::ParameterType::UnsignedInteger(range)) =
                    &parameter.parameter_type
                else {
                    return None;
                };
                let value = match range.memory_pool? {
                    pool if pool == MemoryPool::Host as i32 => range.minimum,
                    // Large in any unit without overflowing when sizing converts it to bytes.
                    pool if pool == MemoryPool::Accelerator as i32 => {
                        range.maximum.unwrap_or(u64::MAX >> 30)
                    }
                    _ => return None,
                };
                Some((parameter.parameter_id.as_str(), value))
            })
            .collect()
    }

    /// The engine values sizing evaluates at, from a profile's `defaults` with `moved` replacing
    /// one value: the context values resolution derives, then the binding's derived parameters.
    fn values_at(
        &self,
        sizing: &CompiledSizing,
        defaults: &ParameterValues,
        options: &[ModelOptionValues],
        moved: Option<(&str, u64)>,
    ) -> Result<ParameterValues, String> {
        let mut values = defaults.clone();
        if let Some((parameter_id, value)) = moved {
            values
                .values
                .retain(|value| value.parameter_id != parameter_id);
            values.values.push(unsigned_value(parameter_id, value));
        }
        let derived =
            derived_context_values(&self.schema, &values, self.maximum_context, &self.behavior);
        values.values.extend(derived);
        let derived = sizing
            .derive(&values, options)
            .map_err(|error| format!("derived values fail: {error:#}"))?;
        values.values.extend(
            derived
                .iter()
                .map(|(parameter_id, value)| unsigned_value(parameter_id, *value)),
        );
        Ok(values)
    }
}

/// The configuration a sized binding belongs to, absent when its model, configuration, engine
/// release, schema or context behavior doesn't resolve.
fn sized_configuration<'a>(
    catalog: &'a Catalog,
    key: &SizingKey,
) -> Option<SizedConfiguration<'a>> {
    let model = catalog.models.get(&key.model_id)?;
    let configuration = model
        .configurations
        .iter()
        .find(|configuration| configuration.configuration_id == key.configuration_id)?;
    let engine = validation::configuration_engine_release(configuration, catalog.engine_catalog())?;
    let schema = engine.parameter_schema.clone()?;
    let behavior = ContextBehavior::from_schema(&schema).ok()?;
    Some(SizedConfiguration {
        model,
        configuration,
        schema,
        behavior,
        maximum_context: maximum_context_tokens(model, configuration),
    })
}

/// A profile's default engine values for a sized binding's configuration.
fn profile_defaults(
    catalog: &Catalog,
    key: &SizingKey,
    profile: &ModelProfile,
) -> Result<ParameterValues, String> {
    catalog
        .local_configuration_defaults_for(
            &CatalogModelId(key.model_id.clone()),
            &profile.profile_id,
            &key.configuration_id,
            &crate::EngineReleasePick::default(),
        )
        .ok_or_else(|| "profile defaults don't resolve".to_owned())
}

/// Hardware class whose selector names exactly the given accelerator vendor, with the vendor as
/// its id, such as the `nvidia` class.
pub fn vendor_hardware_class(vendor: &str) -> HardwareClass {
    HardwareClass {
        hardware_class_id: vendor.to_owned(),
        display_name: vendor.to_uppercase(),
        description: String::new(),
        selector: Some(Selector {
            platform: None,
            accelerators: vec![vendor.to_owned()],
            minimum_nvidia_driver_major_version: 0,
            ..Default::default()
        }),
    }
}

/// Hardware support for one class without memory minimums.
pub fn hardware_support(hardware_class_id: &str) -> Vec<HardwareSupport> {
    vec![HardwareSupport {
        hardware_class_id: hardware_class_id.to_owned(),
        hardware_requirements: None,
    }]
}

/// Minimal valid application: one `web` service pinned by digest with one literal configuration
/// binding, an HTTP port and its primary endpoint.
pub fn application() -> Application {
    dotcore_proto::yaml::from_str(
        r#"applicationId: "fixture-application"
displayName: "Fixture application"
version: "1"
graph:
  services:
    - serviceName: "web"
      artifact:
        oci:
          repository:
            registry:
              host: "example.invalid"
            name: "fixture/web"
          digest:
            algorithm: "sha256"
            encoded: "1111111111111111111111111111111111111111111111111111111111111111"
        supportedPlatforms:
          - operatingSystem: "linux"
            architecture: "amd64"
      ports:
        - portName: "http"
          portNumber: 8080
      configurationBindings:
        - bindingName: "fixture-flag"
          environmentVariable: "FIXTURE_FLAG"
          literalValue: "false"
  noLogin: {}
  primaryEndpoint:
    serviceName: "web"
    portName: "http"
    protocol: "APPLICATION_ENDPOINT_PROTOCOL_HTTP"
"#,
    )
    .expect("synthetic application")
}

/// The one upstream model template catalogs accept: the OpenAI-compatible wire protocol.
pub fn openai_compatible_template() -> UpstreamModelTemplate {
    UpstreamModelTemplate {
        upstream_model_template_id: "openai-compatible".to_owned(),
        display_name: "OpenAI-compatible".to_owned(),
        wire_protocol: UpstreamWireProtocol::OpenaiCompatible as i32,
    }
}

pub fn temporary_catalog_root() -> PathBuf {
    canonical_temp_dir().join(format!("dotcore-catalog-error-{}", unique_suffix()))
}

pub fn create_empty_catalog_source(root: &std::path::Path) {
    for directory in ["models", "engines", "applications"] {
        fs::create_dir_all(root.join(directory)).expect("Catalog source directory");
    }
}

/// Adds a `fast` profile to the sizing fixture model, defaulting to its second binding, for
/// fixtures that need two profiles of one configuration.
pub fn add_fast_sizing_profile(root: &std::path::Path) {
    let path = root.join("models/fixture.yaml");
    let mut model = fs::read_to_string(&path).expect("sizing model fixture");
    model.push_str(&format!(
        r#"
  - profileId: "fast"
    configurationIds: ["local"]
    defaultModelArtifactBindingId: "second"
    engineParameterDefaults:
      values:
{SIZING_ENGINE_CACHE_DEFAULT}"#
    ));
    fs::write(&path, model).expect("sizing model fixture with a fast profile");
}

/// Writes one hardware class's model recommendations file with the given YAML body.
pub fn write_recommendations(root: &std::path::Path, file_name: &str, body: &str) {
    let directory = root.join("recommendations");
    fs::create_dir_all(&directory).expect("recommendation directory");
    fs::write(directory.join(format!("{file_name}.yaml")), body).expect("recommendation fixture");
}

/// Writes the `nvidia` and `apple` hardware classes, each matching one accelerator vendor.
pub fn write_hardware_classes(root: &std::path::Path) {
    let directory = root.join("hardware-classes");
    fs::create_dir_all(&directory).expect("hardware class directory");
    for (vendor, display_name) in [("nvidia", "NVIDIA"), ("apple", "Apple Silicon")] {
        fs::write(
            directory.join(format!("{vendor}.yaml")),
            format!(
                "hardwareClassId: \"{vendor}\"\ndisplayName: \"{display_name}\"\nselector:\n  accelerators: [\"{vendor}\"]\n"
            ),
        )
        .expect("hardware class fixture");
    }
}

/// Profile default value for the sizing engine's prompt cache, which neither has an engine
/// default nor is derived.
pub const SIZING_ENGINE_CACHE_DEFAULT: &str = r#"        - parameterId: "prompt-cache-memory-mib"
          unsignedInteger: "0"
"#;

/// Writes the master declarations the sizing fixture model needs: its llama.cpp engine release,
/// with the shared context parameters and their engine defaults, 8192 tokens of context per request
/// and 4 parallel requests, beside the prompt cache, a linux/amd64 NVIDIA and a darwin/arm64 Apple
/// artifact, and the `nvidia` and `apple` hardware classes.
pub fn write_sizing_engine(root: &std::path::Path) {
    write_sizing_engine_with(
        root,
        r#"  parameters:
    - parameterId: "total-context"
      displayName: "Total context"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger:
        minimum: "512"
        maximum: "16777216"
        unit: "tokens"
      summary: "Summary."
    - parameterId: "context-per-request"
      displayName: "Context per request"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger:
        minimum: "512"
        maximum: "16777216"
        unit: "tokens"
        defaultValue: "8192"
      summary: "Summary."
    - parameterId: "parallel-requests"
      displayName: "Parallel requests"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger:
        minimum: "1"
        maximum: "64"
        unit: "requests"
        defaultValue: "4"
      summary: "Summary."
    - parameterId: "prompt-cache-memory-mib"
      displayName: "Prompt cache memory"
      visibility: "PARAMETER_VISIBILITY_HIDDEN"
      groupId: "prompt-cache"
      unsignedInteger:
        minimum: "0"
        maximum: "65536"
        unit: "MiB"
      summary: "Summary."
  parameterGroups:
    - groupId: "prompt-cache"
      displayName: "Prompt cache"
      description: "Memory that keeps recent prompts for reuse."
      summary: "Summary."
  contextBehavior:
    shared:
      aboveDerivedTotal: "CONTEXT_ABOVE_DERIVED_TOTAL_UNUSED"
      whenFull: "CONTEXT_POOL_FULL_ACTIVE_REQUESTS_FAIL"
"#,
    );
}

/// Makes the sizing engine release list its prompt cache among the parameters the engine sizes
/// itself, so sizing may derive it where a profile leaves it out.
pub fn size_sizing_engine_cache_itself(root: &std::path::Path) {
    let path = root.join("engines/fixture.yaml");
    let release = fs::read_to_string(&path).expect("sizing engine fixture");
    fs::write(
        &path,
        release.replace(
            "parameterSchema:\n",
            "parameterSchema:\n  engineSizedParameterIds: [\"prompt-cache-memory-mib\"]\n",
        ),
    )
    .expect("sizing engine fixture sizing its cache");
}

/// Writes the sizing engine release with the given parameter schema body (two-space indent), the
/// `fixture-engine` engine line it is the default of, and the hardware classes it runs on.
fn write_sizing_engine_with(root: &std::path::Path, parameter_schema: &str) {
    write_hardware_classes(root);
    write_engine_line(root, "fixture-engine", "fixture-engine");
    fs::write(
        root.join("engines/fixture.yaml"),
        format!(
            r#"engineReleaseId: "fixture-engine"
engineKind: "ENGINE_KIND_LLAMA_CPP"
version: "fixture"
releasedOn: "2026-11-01"
parameterSchema:
{parameter_schema}artifacts:
  - artifactId: "linux-amd64"
    oci:
      repository:
        registry:
          host: "example.invalid"
        name: "fixture/engine"
      digest:
        algorithm: "sha256"
        encoded: "1111111111111111111111111111111111111111111111111111111111111111"
    selectors:
      - platform: {{ operatingSystem: "linux", architecture: "amd64" }}
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
  - artifactId: "darwin-arm64"
    nix:
      flake: "self"
      package: "engines.llama-cpp.native"
      executable: "llama-server"
    selectors:
      - platform: {{ operatingSystem: "darwin", architecture: "arm64" }}
        accelerators: ["apple"]
"#
        ),
    )
    .expect("sizing engine fixture");
}

/// Writes the sizing fixture model with the configuration-level `sizing` block (four-space
/// indent, or empty for an unsized configuration), whose `nvidia` support entry sizes both
/// bindings without constants of their own.
pub fn write_sizing_model(root: &std::path::Path, sizing: &str) {
    let support_sizing = if sizing.is_empty() {
        ""
    } else {
        FITTED_BINDING_SIZING
    };
    write_sizing_model_with(
        root,
        sizing,
        support_sizing,
        &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
    );
}

/// Writes, for each engine release file of a catalog root, an engine line named after the release
/// whose default it is, for synthetic catalogs whose configurations name their release's line.
/// A release that already belongs to a written line keeps it.
pub fn write_single_release_lines(root: &std::path::Path) {
    let Ok(entries) = fs::read_dir(root.join("engines")) else {
        return;
    };
    let lines = root.join("engine-lines");
    fs::create_dir_all(&lines).expect("engine line directory");
    let named = fs::read_dir(&lines)
        .expect("engine line directory")
        .map(|entry| fs::read_to_string(entry.expect("engine line").path()).expect("engine line"))
        .collect::<Vec<_>>();
    for entry in entries {
        let path = entry.expect("engine release file").path();
        let release = dotcore_proto::yaml::value_from_file(&path).expect("engine release yaml");
        let Some(release_id) = release
            .get("engineReleaseId")
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        if named
            .iter()
            .any(|line| line.contains(&format!("\"{release_id}\"")))
        {
            continue;
        }
        write_engine_line(root, release_id, release_id);
    }
}

/// Writes engine line `line_id` with `default` as its default release and no other release.
pub fn write_engine_line(root: &std::path::Path, line_id: &str, default: &str) {
    fs::create_dir_all(root.join("engine-lines")).expect("engine line directory");
    fs::write(
        root.join(format!("engine-lines/{line_id}.yaml")),
        format!("engineLineId: \"{line_id}\"\ndefault: \"{default}\"\n"),
    )
    .expect("engine line fixture");
}

/// Makes the sizing fixture model's `balanced` profile name two configurations, the shape of one
/// profile across two hosts: `local`, and `unified`, a copy of it on an `nvidia-unified` class
/// nested in `nvidia`. The helper adds a linux/arm64 NVIDIA artifact for unified memory to the
/// engine.
pub fn add_unified_sizing_variant(root: &std::path::Path) {
    let engine_path = root.join("engines/fixture.yaml");
    let engine = fs::read_to_string(&engine_path).expect("sizing engine fixture");
    let arm64 = r#"  - artifactId: "linux-arm64"
    oci:
      repository:
        registry:
          host: "example.invalid"
        name: "fixture/engine"
      digest:
        algorithm: "sha256"
        encoded: "4444444444444444444444444444444444444444444444444444444444444444"
    selectors:
      - platform: { operatingSystem: "linux", architecture: "arm64" }
        accelerators: ["nvidia"]
        memoryArchitecture: "ACCELERATOR_MEMORY_ARCHITECTURE_UNIFIED"
        minimumNvidiaDriverMajorVersion: 580
"#;
    fs::write(
        &engine_path,
        engine.replacen("artifacts:\n", &format!("artifacts:\n{arm64}"), 1),
    )
    .expect("sizing engine fixture with an arm64 artifact");
    fs::write(
        root.join("hardware-classes/nvidia-unified.yaml"),
        "hardwareClassId: \"nvidia-unified\"\ndisplayName: \"NVIDIA unified\"\nselector:\n  accelerators: [\"nvidia\"]\n  memoryArchitecture: \"ACCELERATOR_MEMORY_ARCHITECTURE_UNIFIED\"\n",
    )
    .expect("unified hardware class fixture");

    let model_path = root.join("models/fixture.yaml");
    let model = fs::read_to_string(&model_path).expect("sizing model fixture");
    let start = model
        .find("  - configurationId: \"local\"\n")
        .expect("local configuration");
    let end = model.find("profiles:\n").expect("profiles");
    let unified = model[start..end]
        .replace("configurationId: \"local\"", "configurationId: \"unified\"")
        .replace(
            "hardwareClassId: \"nvidia\"",
            "hardwareClassId: \"nvidia-unified\"",
        );
    let model = format!("{}{unified}{}", &model[..end], &model[end..]).replacen(
        "    configurationIds: [\"local\"]\n",
        "    configurationIds: [\"local\", \"unified\"]\n",
        1,
    );
    fs::write(&model_path, model).expect("sizing model fixture with a unified variant");
}

/// Support entry sizing that lists both fixture bindings without binding constants, for a
/// fixture that marks the entry itself.
pub const UNPARAMETERIZED_BINDING_SIZING: &str = r#"        bindingSizing:
          - bindingId: "sized"
          - bindingId: "second"
"#;

/// Support entry sizing marked fitted that lists both fixture bindings without binding constants.
pub const FITTED_BINDING_SIZING: &str = r#"        evidence: { level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }
        bindingSizing:
          - bindingId: "sized"
          - bindingId: "second"
"#;

/// Writes the sizing fixture model: one llama.cpp configuration `local` with bindings `sized` and
/// `second` that runs on the `nvidia` class. `sizing` is the configuration-level sizing block,
/// `support_sizing` the `nvidia` support entry's evidence mark and constants (eight-space indent),
/// and `profile_defaults` the `balanced` profile's engine parameter defaults.
pub fn write_sizing_model_with(
    root: &std::path::Path,
    sizing: &str,
    support_sizing: &str,
    profile_defaults: &str,
) {
    let model = format!(
        r#"modelId: "fixture-model"
displayName: "Fixture model"
version: "fixture"
maximumContextTokens: 262144
artifacts:
  - artifactId: "sized-weights"
    weightQuantization: "SIZED"
    source:
      repository: "fixture/model"
      revision: "1111111111111111111111111111111111111111"
      file:
        path: "sized.gguf"
        provenanceDigest: "2222222222222222222222222222222222222222222222222222222222222222"
  - artifactId: "second-weights"
    weightQuantization: "SECOND"
    source:
      repository: "fixture/model"
      revision: "1111111111111111111111111111111111111111"
      file:
        path: "second.gguf"
        provenanceDigest: "3333333333333333333333333333333333333333333333333333333333333333"
configurations:
  - configurationId: "local"
    engineLineId: "fixture-engine"
    artifactBindings:
      - bindingId: "sized"
        modelArtifactId: "sized-weights"
      - bindingId: "second"
        modelArtifactId: "second-weights"
{sizing}    hardwareSupport:
      - hardwareClassId: "nvidia"
{support_sizing}    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp:
        fixedSettings:
          gpuLayers: 1
          flashAttention: true
    executionCapabilities:
      supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"]
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities:
      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"]
profiles:
  - profileId: "balanced"
    configurationIds: ["local"]
    defaultModelArtifactBindingId: "sized"
    engineParameterDefaults:
{profile_defaults}"#
    );

    fs::write(root.join("models/fixture.yaml"), model).expect("sizing model fixture");
}

/// Option value sets the linearity guard evaluates for one profile, each with a label naming its
/// choice: the profile's resolved defaults first, unlabeled, then each distinct resolution of every
/// combination of declared boolean and string-enum values. Combinations that turn on more than one
/// speculative-decoding option, or that the configuration's compatibility rule rejects, can't be
/// deployed and are left out; any other resolution failure is kept as an error.
fn option_variants(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    profile: &ModelProfile,
) -> Vec<(String, anyhow::Result<Vec<ModelOptionValues>>)> {
    let defaults =
        options::resolve_model_option_values(&model.options, configuration, profile, &[]);
    let mut resolved = defaults.iter().cloned().collect::<Vec<_>>();
    let mut variants = vec![(String::new(), defaults)];
    for combination in choice_combinations(configuration) {
        let mut overrides = BTreeMap::<&str, Vec<ModelOptionParameterValue>>::new();
        for (option_id, value) in &combination {
            overrides.entry(option_id).or_default().push(value.clone());
        }
        let overrides = overrides
            .into_iter()
            .map(|(option_id, values)| ModelOptionValues {
                option_id: option_id.to_owned(),
                values,
            })
            .collect::<Vec<_>>();
        if options::reject_multiple_active_speculative_options(&model.options, &overrides).is_err()
        {
            continue;
        }
        let values = options::overlay_model_option_values(
            &model.options,
            configuration,
            profile,
            &overrides,
        )
        .and_then(|values| {
            let compatible =
                crate::sizing::compatible(configuration, &values).map_err(anyhow::Error::new)?;
            Ok(compatible.then_some(values))
        });
        let values = match values {
            Ok(Some(values)) => values,
            Ok(None) => continue,
            Err(error) => {
                variants.push((format!(" with {}", choice_label(&combination)), Err(error)));
                continue;
            }
        };
        if resolved.contains(&values) {
            continue;
        }
        resolved.push(values.clone());
        variants.push((format!(" with {}", choice_label(&combination)), Ok(values)));
    }
    variants
}

/// Names one combination of option choices, such as `kv-cache.precision = "q8_0"`.
fn choice_label(combination: &[(String, ModelOptionParameterValue)]) -> String {
    combination
        .iter()
        .map(|(option_id, value)| {
            let shown = match value.value.as_ref() {
                Some(model_option_parameter_value::Value::Boolean(value)) => value.to_string(),
                Some(model_option_parameter_value::Value::String(value)) => format!("{value:?}"),
                Some(model_option_parameter_value::Value::UnsignedInteger(value)) => {
                    value.to_string()
                }
                _ => String::new(),
            };
            format!("{option_id}.{} = {shown}", value.parameter_id)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every combination of one value for each declared boolean and string-enum option parameter and
/// each speculative-token count, off or at its maximum, of the configuration, keyed by option id;
/// other unsigned parameters keep their resolved value.
fn choice_combinations(
    configuration: &ModelEngineConfiguration,
) -> Vec<Vec<(String, ModelOptionParameterValue)>> {
    let mut combinations = vec![Vec::new()];
    for option in &configuration.options {
        for parameter in &option.parameters {
            let choices = match parameter.parameter_type.as_ref() {
                Some(model_option_parameter_definition::ParameterType::Boolean(_)) => vec![
                    model_option_parameter_value::Value::Boolean(false),
                    model_option_parameter_value::Value::Boolean(true),
                ],
                Some(model_option_parameter_definition::ParameterType::StringEnum(schema)) => {
                    schema
                        .values
                        .iter()
                        .cloned()
                        .map(model_option_parameter_value::Value::String)
                        .collect()
                }
                Some(model_option_parameter_definition::ParameterType::UnsignedInteger(range))
                    if parameter.parameter_id == options::SPECULATIVE_TOKEN_COUNT_PARAMETER_ID =>
                {
                    vec![
                        model_option_parameter_value::Value::UnsignedInteger(0),
                        model_option_parameter_value::Value::UnsignedInteger(range.maximum),
                    ]
                }
                _ => continue,
            };
            combinations = combinations
                .into_iter()
                .flat_map(|combination| {
                    choices.iter().map(move |choice| {
                        let mut next = combination.clone();
                        next.push((
                            option.option_id.clone(),
                            ModelOptionParameterValue {
                                parameter_id: parameter.parameter_id.clone(),
                                value: Some(choice.clone()),
                            },
                        ));
                        next
                    })
                })
                .collect();
        }
    }
    combinations
}

fn unsigned_value(parameter_id: &str, value: u64) -> ParameterValue {
    ParameterValue {
        parameter_id: parameter_id.to_owned(),
        value: Some(parameter_value::Value::UnsignedInteger(value)),
    }
}
