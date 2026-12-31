//! Sizes catalog model profiles for an operator's sizing scenario, a context per request,
//! parallel requests and a total context, each optional, and judges the advisory memory fit of
//! each profile on a target.
//!
//! The scenario sets its values over each profile's defaults, and the usual resolution then
//! derives the context values left out and evaluates sizing, so estimates match what a launch with
//! those values would get. Each estimate is judged against the target's total memory and against
//! its free memory less a headroom, and each running target also gets the largest total context
//! and the context per request every parallel request can use at once within that same
//! free-memory line, each rounded down to whole steps, and the context values a deployment starts
//! from there. A scenario a profile can't serve reads as unsupported with a reason instead of
//! failing, and nothing here admits, reserves, or places a deployment.

use dotcore_catalog::{
    ACCELERATOR_MEMORY_RESOURCE, Catalog, CatalogLocalModelDeclarations, CatalogModelId,
    EngineReleasePick, HOST_MEMORY_RESOURCE, SizingStatus,
    context_behavior::round_fit,
    shared_parameters::{
        CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        TOTAL_CONTEXT_PARAMETER_ID, is_shared_parameter,
    },
    typed_parameters::unsigned_range_contains,
};
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineParameterSchema, HardwareRequirements, Model, ModelProfile, ParameterValue,
        ParameterValues, parameter_value::Value as EngineParameterValueKind,
    },
    deployment::v1::MemoryFit,
    model::v1::{
        HardwareClassResourceEstimate, LocalModelDeploymentConfiguration, ModelProfileSizing,
        ResolvedLocalModelDeploymentSnapshot, SizingLevel, SizingScenarioUnsupportedReason,
    },
};
use tracing::debug;

mod context_bounds;

pub(crate) use context_bounds::context_answers;
use context_bounds::values_context_answers;

use crate::inference::memory_mode::MemoryMode;
use crate::{
    capacity::{
        Estimate, LargestTotalContext, Policy, StartingContext, StartingContextRequest,
        TargetCapacity, combined_minimums, demand, fit, largest_total_context, starting_context,
        steps_within,
    },
    hardware::selection::SelectedTargetCapabilities,
    inference::unsigned_parameter_value,
    model::{
        engine::{EngineContext, unsigned_parameter_range},
        resolution::{
            HardwareClassResolution, ModelLaunchResolutionError, ResolvedLocalModelValues,
            apply_profile_defaults, picked_engine_release, resolve_local_values_each_class,
            resolve_local_values_for_target, select_profile_configuration,
        },
    },
};

/// Step, in tokens, the largest fits of total context and context per request round down to, so
/// operators see round values; every engine's own token step divides it.
const CONTEXT_FIT_STEP_TOKENS: u64 = 1024;

/// A validated sizing scenario: a context per request, the requests generated at once, and a total
/// context they share, each optional. Resolution derives the context values left out, and parallel
/// requests left out keep each profile's defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizingScenario {
    total_context_tokens: Option<u64>,
    context_tokens_per_request: Option<u64>,
    parallel_requests: Option<u64>,

    /// Whether a starting deployment's total context follows its context per request rather than
    /// the scenario's total, which then only sizes the estimate.
    starting_total_follows: bool,
}

impl SizingScenario {
    /// Validates a requested scenario: a context per request no larger than the total context. Each
    /// profile checks the values against its engine's ranges, so a value one engine refuses stays a
    /// valid scenario for the others.
    pub fn new(
        total_context_tokens: Option<u64>,
        context_tokens_per_request: Option<u64>,
        parallel_requests: Option<u64>,
    ) -> Result<Self, InvalidSizingScenario> {
        if let (Some(total_context_tokens), Some(context_tokens_per_request)) =
            (total_context_tokens, context_tokens_per_request)
            && context_tokens_per_request > total_context_tokens
        {
            return Err(InvalidSizingScenario::ContextPerRequestAboveTotal {
                total_context_tokens,
                context_tokens_per_request,
            });
        }
        Ok(Self {
            total_context_tokens,
            context_tokens_per_request,
            parallel_requests,
            starting_total_follows: false,
        })
    }

    /// A scenario sized at the smallest total context one request of `context_tokens_per_request`
    /// starts from, at each profile's parallel requests, whose starting deployment still takes the
    /// total context following its context per request. Its memory fits tell whether a new
    /// deployment would start at that context per request.
    pub(crate) fn one_request(
        total_context_tokens: u64,
        context_tokens_per_request: u64,
    ) -> Result<Self, InvalidSizingScenario> {
        Ok(Self {
            starting_total_follows: true,
            ..Self::new(
                Some(total_context_tokens),
                Some(context_tokens_per_request),
                None,
            )?
        })
    }

    /// Context every request shares, in tokens; none leaves it to resolution to derive.
    pub fn total_context_tokens(&self) -> Option<u64> {
        self.total_context_tokens
    }

    /// Context one request may use, in tokens; none leaves it to resolution to fill.
    pub fn context_tokens_per_request(&self) -> Option<u64> {
        self.context_tokens_per_request
    }

    /// Requests generated at once; none keeps the profile's.
    pub fn parallel_requests(&self) -> Option<u64> {
        self.parallel_requests
    }
}

/// A requested sizing scenario whose values contradict each other.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidSizingScenario {
    #[error(
        "sizing scenario context per request of {context_tokens_per_request} tokens is above its total context of {total_context_tokens} tokens"
    )]
    ContextPerRequestAboveTotal {
        total_context_tokens: u64,
        context_tokens_per_request: u64,
    },
}

/// One profile's target-independent sizing, plus the configuration its targets' memory fit
/// resolves again on each target.
pub(crate) struct ProfileSizing {
    /// Sizing reported for the profile.
    pub(crate) sizing: ModelProfileSizing,

    /// Scenario the profile was sized for; none sizes its defaults.
    scenario: Option<SizingScenario>,

    /// Profile and engine defaults with the scenario's values applied; absent when the scenario
    /// is unsupported for the whole profile or can't be applied, or the defaults don't resolve.
    configuration: Option<LocalModelDeploymentConfiguration>,

    /// Declarations of each profile configuration holding the configuration's binding; present
    /// with the configuration.
    declarations: Vec<SizingDeclarations>,
}

impl ProfileSizing {
    /// Declarations of the profile configuration the snapshot resolved to.
    fn declarations_for(
        &self,
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
    ) -> Option<&SizingDeclarations> {
        self.declarations.iter().find(|declarations| {
            declarations.catalog.configuration.configuration_id == snapshot.configuration_id
        })
    }
}

/// A profile's advisory memory fit on one running target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TargetMemoryFit {
    /// Fit of the scenario's estimate, or the defaults' without one, against the target's total
    /// memory; unspecified, not evaluated, when the scenario is unsupported.
    pub(crate) memory_fit: MemoryFit,

    /// Fit of the same estimate against the target's free memory less a headroom, the line the
    /// largest fit fills; unspecified when the total fit is.
    pub(crate) free_memory_fit: MemoryFit,

    /// Why the profile can't serve the scenario there; unspecified when it can.
    pub(crate) unsupported_reason: SizingScenarioUnsupportedReason,

    /// Largest total context whose estimate fits the target's free memory less a headroom, in
    /// tokens; none when free memory or the estimate is unknown, or nothing fits.
    pub(crate) largest_total_context_tokens: Option<u64>,

    /// Largest context per request every one of the scenario's parallel requests can use at once,
    /// its derived total fitting the same line, in tokens; none under the same conditions.
    pub(crate) all_at_once_context_tokens_per_request: Option<u64>,

    /// Context values a deployment of the scenario starts from there; none when the scenario is
    /// unsupported or the profile isn't sized.
    pub(crate) starting_context: Option<StartingContext>,
}

/// One estimate's memory fits on a target, against its total and against its free memory.
#[derive(Clone, Copy, Debug)]
struct MemoryFits {
    on_total: MemoryFit,
    on_free: MemoryFit,
}

impl MemoryFits {
    const UNKNOWN: Self = Self {
        on_total: MemoryFit::Unknown,
        on_free: MemoryFit::Unknown,
    };

    const UNSPECIFIED: Self = Self {
        on_total: MemoryFit::Unspecified,
        on_free: MemoryFit::Unspecified,
    };
}

/// Sizes one profile with its default binding and options under the scenario, or under its
/// engine parameter defaults without one, once per hardware class each of its configurations
/// supports. When several reasons make the scenario unsupported, the first in maximum context, parameter range, then derived
/// range order wins; a derived value out of range on some classes marks only those classes. A
/// scenario the declarations can't take leaves the profile without estimates.
pub(crate) fn size_profile(
    catalog: &Catalog,
    model: &Model,
    profile: &ModelProfile,
    scenario: Option<&SizingScenario>,
) -> ProfileSizing {
    let mut sizing = ModelProfileSizing {
        model_id: model.model_id.clone(),
        profile_id: profile.profile_id.clone(),
        engine_release_id: catalog
            .profile_engine_release_id(&CatalogModelId(model.model_id.clone()), &profile.profile_id)
            .unwrap_or_default()
            .to_owned(),
        ..Default::default()
    };
    let unsized_profile = |sizing| ProfileSizing {
        sizing,
        scenario: scenario.copied(),
        configuration: None,
        declarations: Vec::new(),
    };
    let Some((defaults, variants)) = profile_defaults(catalog, model, profile) else {
        return unsized_profile(sizing);
    };
    let shared = &variants[0];
    let configuration = match scenario {
        Some(scenario) => match with_scenario_values(shared, defaults, scenario) {
            Some(Ok(configuration)) => configuration,
            Some(Err(reason)) => {
                sizing.set_unsupported_reason(reason);
                return unsized_profile(sizing);
            }
            None => {
                debug!(
                    model_id = %model.model_id,
                    profile_id = %profile.profile_id,
                    "profile declarations can't take a sizing scenario"
                );
                return unsized_profile(sizing);
            }
        },
        None => defaults,
    };
    let model_id = CatalogModelId(model.model_id.clone());
    // A profile is sized from its context values, which only by context uses.
    let by_context = LocalModelDeploymentConfiguration {
        memory_mode: Some(MemoryMode::ByContext.to_proto()),
        ..configuration.clone()
    };
    let classes =
        resolve_local_values_each_class(catalog, &model_id, &profile.profile_id, &by_context)
            .inspect_err(|error| log_sizing_failure(model, profile, None, error))
            .unwrap_or_default();
    // Only classes whose sizing produced a result count toward an unsupported profile.
    let mut sized_classes = 0;
    let mut out_of_range_classes = Vec::new();
    for class in classes {
        let HardwareClassResolution {
            hardware_class_id,
            sizing_status,
            resolved,
        } = class;
        match resolved {
            Ok(resolved) => {
                sized_classes += 1;
                sizing
                    .hardware_class_estimates
                    .push(resolved.into_hardware_class_estimate(true));
            }
            Err(ModelLaunchResolutionError::DerivedParameterOutOfRange { .. }) => {
                sized_classes += 1;
                out_of_range_classes.push(hardware_class_id);
            }
            // A class the catalog doesn't size is still listed, with its status and no estimates.
            Err(error) if sizing_status == SizingStatus::NotSized => {
                log_sizing_failure(model, profile, Some(&hardware_class_id), &error);
                sizing
                    .hardware_class_estimates
                    .push(HardwareClassResourceEstimate {
                        hardware_class_id,
                        sizing_status: Some(sizing_status.to_proto()),
                        ..Default::default()
                    });
            }
            Err(error) => log_sizing_failure(model, profile, Some(&hardware_class_id), &error),
        }
    }
    if scenario.is_some() && sized_classes > 0 && out_of_range_classes.len() == sized_classes {
        sizing.set_unsupported_reason(SizingScenarioUnsupportedReason::DerivedParameterOutOfRange);
    } else {
        let values = with_derived_context_values(
            &shared.context,
            configuration
                .engine_parameter_values
                .clone()
                .unwrap_or_default(),
        );
        // Sizing is by context and machine-free here, so the total's bound holds no largest fit.
        if !shared.context.request_cap_only
            && let Some(schema) = engine_parameter_schema(shared)
        {
            let answers = values_context_answers(
                &shared.context,
                schema,
                &values,
                MemoryMode::ByContext,
                &LargestContexts::default(),
            );
            sizing.derived_total_context_tokens = answers.derived_total_context_tokens;
            sizing.total_context_bound = answers.total_context_bound;
        }
        sizing.engine_parameter_values = Some(values);
    }
    if scenario.is_some() {
        sizing.unsupported_hardware_class_ids = out_of_range_classes;
    }
    ProfileSizing {
        sizing,
        scenario: scenario.copied(),
        configuration: Some(configuration),
        declarations: variants,
    }
}

/// Context per request a profile's defaults resolve to: the engine default, capped at the
/// configuration's maximum context. Returns none when the defaults don't resolve or the engine
/// declares no default.
pub(crate) fn default_context_per_request(
    catalog: &Catalog,
    model: &Model,
    profile: &ModelProfile,
) -> Option<u64> {
    let (defaults, variants) = profile_defaults(catalog, model, profile)?;
    let values = with_derived_context_values(
        &variants[0].context,
        defaults.engine_parameter_values.unwrap_or_default(),
    );
    unsigned_parameter_value(&values, CONTEXT_PER_REQUEST_PARAMETER_ID)
}

/// Smallest total context at which one request of `context_tokens_per_request` can start under the
/// profile's defaults: the smallest total the engine's context behavior fills that context per
/// request from at the profile's parallel requests. A deployment starts at the derived total capped
/// at the largest fit, so its context per request stands exactly when this total fits. Returns none
/// when the defaults don't resolve or no such total exists.
pub(crate) fn smallest_total_serving(
    catalog: &Catalog,
    model: &Model,
    profile: &ModelProfile,
    context_tokens_per_request: u64,
) -> Option<u64> {
    let (defaults, variants) = profile_defaults(catalog, model, profile)?;
    smallest_serving_total(
        &variants[0],
        &defaults.engine_parameter_values.unwrap_or_default(),
        context_tokens_per_request,
    )
}

/// Smallest total context at which one request of `context_tokens_per_request` can start at the
/// values' parallel requests, by the engine's context behavior, at most the derived total; none
/// when no total serves it.
fn smallest_serving_total(
    declarations: &SizingDeclarations,
    values: &ParameterValues,
    context_tokens_per_request: u64,
) -> Option<u64> {
    let behavior = declarations.context.behavior();
    let parallel_requests = declarations.context.values(values).parallel_requests;
    let maximum = declarations.context.maximum_context_tokens();
    let serves = |total_context| {
        behavior.filled_context_per_request(total_context, parallel_requests, maximum)
            >= context_tokens_per_request
    };
    let (mut rejected, mut accepted) = (
        context_tokens_per_request.saturating_sub(1),
        behavior.derived_total(context_tokens_per_request, parallel_requests, maximum),
    );
    if !serves(accepted) {
        return None;
    }
    // The fill grows with the total context, so the totals that serve form one interval.
    while accepted - rejected > 1 {
        let middle = rejected + (accepted - rejected) / 2;
        if serves(middle) {
            accepted = middle;
        } else {
            rejected = middle;
        }
    }
    Some(accepted)
}

/// Judges the memory fit of a profile that runs with its defaults, resolved as `snapshot`, on the
/// target capabilities `selected_target` the compatibility read selected, the largest context
/// values that fit there, and the context values a deployment of the scenario starts from. Both
/// fits compare one estimate, of the profile's sizing scenario on the target's hardware class or
/// the snapshot's own without a scenario: one with the target's total memory, the other with its
/// free memory less a headroom. The minimums judged are the resolved hardware support's, raised by
/// `extra_minimums` when a caller adds its own. A profile the catalog doesn't size on the target
/// has no estimate: its fits judge its declared minimums alone, and it gets no context fits or
/// starting values.
pub(crate) fn target_memory_fit(
    catalog: &Catalog,
    profile_sizing: &ProfileSizing,
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    selected_target: &SelectedTargetCapabilities,
    extra_minimums: Option<&HardwareRequirements>,
) -> TargetMemoryFit {
    let minimums = combined_minimums(hardware_requirements(snapshot), extra_minimums);
    if !snapshot_sized(snapshot) {
        return not_sized_memory_fit(profile_sizing, selected_target, minimums.as_ref());
    }
    let (fits, unsupported_reason) = scenario_memory_fit(
        catalog,
        profile_sizing,
        snapshot,
        selected_target,
        minimums.as_ref(),
    );
    // An unsupported scenario is not evaluated, but the totals that fit still guide the operator.
    let evaluated_or_unsupported = matches!(fits.on_total, MemoryFit::Fits | MemoryFit::Exceeds)
        || unsupported_reason != SizingScenarioUnsupportedReason::Unspecified;
    let model_id = CatalogModelId(profile_sizing.sizing.model_id.clone());
    let base = profile_sizing
        .configuration
        .as_ref()
        .zip(profile_sizing.declarations_for(snapshot))
        .map(|(configuration, declarations)| ContextFitBase {
            model_id: &model_id,
            profile_id: &profile_sizing.sizing.profile_id,
            configuration,
            declarations,
        });
    let largest = base
        .filter(|_| evaluated_or_unsupported)
        .map(|base| largest_contexts(catalog, &base, selected_target, minimums.as_ref()))
        .unwrap_or_default();
    let starting_context = base
        .filter(|_| unsupported_reason == SizingScenarioUnsupportedReason::Unspecified)
        .and_then(|base| {
            starting_context_on_target(
                &base,
                largest.floating_total_context_tokens,
                profile_sizing
                    .scenario
                    .is_some_and(|scenario| scenario.starting_total_follows),
            )
        });
    TargetMemoryFit {
        memory_fit: fits.on_total,
        free_memory_fit: fits.on_free,
        unsupported_reason,
        largest_total_context_tokens: largest.total_context_tokens,
        all_at_once_context_tokens_per_request: largest.all_at_once_context_tokens_per_request,
        starting_context,
    }
}

/// The memory fit of a profile the catalog doesn't size on the target: its declared per-device
/// minimum, taken on each of the target's accelerators, judged against the target's total and free
/// memory, unknown without one; or unevaluated with the reason the profile's scenario is
/// unsupported.
fn not_sized_memory_fit(
    profile_sizing: &ProfileSizing,
    selected_target: &SelectedTargetCapabilities,
    minimums: Option<&HardwareRequirements>,
) -> TargetMemoryFit {
    let unsupported_reason = profile_sizing.sizing.unsupported_reason();
    let fits = if unsupported_reason != SizingScenarioUnsupportedReason::Unspecified {
        MemoryFits::UNSPECIFIED
    } else {
        let capacity = &selected_target.capacity;
        let devices = capacity.accelerator_pools().count() as u64;
        let demand = minimums
            .map(|minimums| minimums.minimum_memory_bytes_per_device)
            .filter(|per_device| *per_device > 0)
            .and_then(|per_device| {
                demand(
                    &Estimate {
                        accelerator_bytes: Some(per_device.saturating_mul(devices)),
                        host_bytes: None,
                    },
                    capacity,
                )
            });
        MemoryFits {
            on_total: fit(demand.as_ref(), capacity, minimums, Policy::TOTAL),
            on_free: fit(demand.as_ref(), capacity, minimums, Policy::FREE_NOW),
        }
    };
    TargetMemoryFit {
        memory_fit: fits.on_total,
        free_memory_fit: fits.on_free,
        unsupported_reason,
        largest_total_context_tokens: None,
        all_at_once_context_tokens_per_request: None,
        starting_context: None,
    }
}

/// Returns the memory fits of the profile's scenario on the target under `minimums`, or
/// unevaluated fits with the reason the scenario is unsupported there, and an unspecified reason
/// otherwise.
fn scenario_memory_fit(
    catalog: &Catalog,
    profile_sizing: &ProfileSizing,
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    selected_target: &SelectedTargetCapabilities,
    minimums: Option<&HardwareRequirements>,
) -> (MemoryFits, SizingScenarioUnsupportedReason) {
    let supported = |fits| (fits, SizingScenarioUnsupportedReason::Unspecified);
    let capacity = &selected_target.capacity;
    let judge = |accelerator_bytes, host_bytes| {
        let demand = demand(
            &Estimate {
                accelerator_bytes,
                host_bytes,
            },
            capacity,
        );
        MemoryFits {
            on_total: fit(demand.as_ref(), capacity, minimums, Policy::TOTAL),
            on_free: fit(demand.as_ref(), capacity, minimums, Policy::FREE_NOW),
        }
    };
    if profile_sizing.scenario.is_none() {
        let sizing = snapshot.sizing.as_ref();
        return supported(judge(
            sizing.and_then(|sizing| sizing.accelerator_memory_bytes),
            sizing.and_then(|sizing| sizing.host_memory_bytes),
        ));
    }
    let Some(configuration) = profile_sizing.configuration.as_ref() else {
        return match profile_sizing.sizing.unsupported_reason() {
            SizingScenarioUnsupportedReason::Unspecified => supported(MemoryFits::UNKNOWN),
            reason => (MemoryFits::UNSPECIFIED, reason),
        };
    };

    // A scenario that leaves the total out fits where a deployment would start at its context per
    // request, its total capped at the largest fit: one request needs the smallest total serving
    // it. A total the scenario sets is judged as set.
    let one_request = profile_sizing
        .scenario
        .filter(|scenario| scenario.total_context_tokens().is_none())
        .and_then(|_| {
            one_request_configuration(profile_sizing.declarations_for(snapshot)?, configuration)
        });
    let model_id = CatalogModelId(profile_sizing.sizing.model_id.clone());
    match resolve_local_values_for_target(
        catalog,
        &model_id,
        &profile_sizing.sizing.profile_id,
        one_request.as_ref().unwrap_or(configuration),
        selected_target,
    ) {
        Ok(resolved) => supported(judge(
            estimate(&resolved, ACCELERATOR_MEMORY_RESOURCE),
            estimate(&resolved, HOST_MEMORY_RESOURCE),
        )),
        Err(ModelLaunchResolutionError::DerivedParameterOutOfRange { .. }) => (
            MemoryFits::UNSPECIFIED,
            SizingScenarioUnsupportedReason::DerivedParameterOutOfRange,
        ),
        Err(error) => {
            debug!(
                model_id = %model_id.0,
                profile_id = %profile_sizing.sizing.profile_id,
                hardware_class_id = %snapshot
                    .hardware_support
                    .as_ref()
                    .map(|support| support.hardware_class_id.as_str())
                    .unwrap_or_default(),
                error = %format!("{error:#}"),
                "sizing scenario doesn't resolve on the target"
            );
            supported(MemoryFits::UNKNOWN)
        }
    }
}

/// The configuration with its context per request, as resolution derives it, and the smallest
/// total context one request of it starts from at its parallel requests. Returns none when the
/// configuration resolves no context per request or no total serves it.
fn one_request_configuration(
    declarations: &SizingDeclarations,
    configuration: &LocalModelDeploymentConfiguration,
) -> Option<LocalModelDeploymentConfiguration> {
    let values = with_derived_context_values(
        &declarations.context,
        configuration
            .engine_parameter_values
            .clone()
            .unwrap_or_default(),
    );
    let context_tokens = unsigned_parameter_value(&values, CONTEXT_PER_REQUEST_PARAMETER_ID)?;
    if declarations.context.request_cap_only {
        return None;
    }
    let total_context = smallest_serving_total(declarations, &values, context_tokens)?;
    let mut configuration = configuration.clone();
    let values = configuration
        .engine_parameter_values
        .get_or_insert_with(ParameterValues::default);
    set_unsigned_value(values, CONTEXT_PER_REQUEST_PARAMETER_ID, context_tokens);
    set_unsigned_value(values, TOTAL_CONTEXT_PARAMETER_ID, total_context);
    Some(configuration)
}

/// Returns the largest context values of a complete configuration, with every other value as
/// given, whose estimate fits the target `selected_target`'s free memory less a headroom, as
/// `largest_contexts` judges them for a profile's scenario. The minimums judged are the hardware
/// support's the configuration selects on the target. Returns no values when the configuration's
/// declarations don't resolve or the fit has no answer.
pub(crate) fn configuration_largest_contexts(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
    selected_target: &SelectedTargetCapabilities,
    minimums: Option<&HardwareRequirements>,
) -> LargestContexts {
    let Some(declarations) = picked_engine_release(catalog, model_id, profile_id, configuration)
        .and_then(|picked| {
            select_profile_configuration(
                catalog,
                model_id,
                profile_id,
                &configuration.model_artifact_binding_id,
                &picked,
                selected_target,
            )
        })
        .map_err(anyhow::Error::new)
        .and_then(SizingDeclarations::new)
        .map_err(|error| {
            debug!(
                model_id = %model_id.0,
                profile_id,
                error = %format!("{error:#}"),
                "configuration declarations don't resolve for the context's largest fit"
            );
        })
        .ok()
    else {
        return LargestContexts::default();
    };
    largest_contexts(
        catalog,
        &ContextFitBase {
            model_id,
            profile_id,
            configuration,
            declarations: &declarations,
        },
        selected_target,
        minimums,
    )
}

/// The largest context values whose estimate fits a target's free memory less a headroom.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LargestContexts {
    /// Largest fitting request cap on a path without an aggregate guarantee.
    request_cap: Option<u64>,
    /// Largest total context at the configuration's context per request, in tokens.
    pub(crate) total_context_tokens: Option<u64>,

    /// Largest context per request every one of the configuration's parallel requests can use at
    /// once, its derived total fitting, in tokens.
    pub(crate) all_at_once_context_tokens_per_request: Option<u64>,

    /// Largest total context with the context per request following it, the cap a starting
    /// deployment takes; the same as `total_context_tokens` when the configuration leaves the
    /// context per request out.
    floating_total_context_tokens: Option<u64>,
}

/// Finds the base's largest context values. The all-at-once context per request comes from the
/// largest total with the context per request following it: the largest value whose derived total
/// stays within it, rounded down to whole steps and stepped down to one the engine accepts, then
/// confirmed by its own estimate. Sizing reads the context per request only through the total
/// context it derives, so the search needs no estimate of its own.
fn largest_contexts(
    catalog: &Catalog,
    base: &ContextFitBase<'_>,
    selected_target: &SelectedTargetCapabilities,
    minimums: Option<&HardwareRequirements>,
) -> LargestContexts {
    if base.declarations.context.request_cap_only {
        return LargestContexts {
            request_cap: largest_fitting_context(catalog, base, selected_target, minimums),
            ..Default::default()
        };
    }
    let total_context_tokens = largest_fitting_context(catalog, base, selected_target, minimums);
    let supplied_context_per_request = base
        .configuration
        .engine_parameter_values
        .as_ref()
        .and_then(|values| unsigned_parameter_value(values, CONTEXT_PER_REQUEST_PARAMETER_ID));
    let floating = without_context_values(base.configuration);
    let floating_base = ContextFitBase {
        configuration: &floating,
        ..*base
    };
    let floating_total_context_tokens = match supplied_context_per_request {
        Some(_) => largest_fitting_context(catalog, &floating_base, selected_target, minimums),
        None => total_context_tokens,
    };
    let all_at_once_context_tokens_per_request =
        floating_total_context_tokens.and_then(|largest_total| {
            all_at_once_context_per_request(
                catalog,
                &floating_base,
                selected_target,
                minimums,
                largest_total,
            )
        });
    LargestContexts {
        total_context_tokens,
        all_at_once_context_tokens_per_request,
        floating_total_context_tokens,
        request_cap: None,
    }
}

/// Returns the largest context per request whose derived total at the base's parallel requests
/// stays within `largest_total`, rounded down to whole steps, that the engine accepts, once its own
/// estimate is confirmed to fit. Returns none when even the smallest accepted context per request
/// derives more, or the confirmation doesn't fit.
fn all_at_once_context_per_request(
    catalog: &Catalog,
    base: &ContextFitBase<'_>,
    selected_target: &SelectedTargetCapabilities,
    minimums: Option<&HardwareRequirements>,
    largest_total: u64,
) -> Option<u64> {
    let declarations = base.declarations;
    let schema = engine_parameter_schema(declarations)?;
    let range = unsigned_parameter_range(schema, CONTEXT_PER_REQUEST_PARAMETER_ID)?;
    let behavior = declarations.context.behavior();
    let maximum = declarations.context.maximum_context_tokens();
    let values = base
        .configuration
        .engine_parameter_values
        .clone()
        .unwrap_or_default();
    let parallel_requests = declarations.context.values(&values).parallel_requests;
    let within = |context_tokens| {
        behavior.derived_total(context_tokens, parallel_requests, maximum) <= largest_total
    };

    let lowest = range.minimum.max(1);
    let highest = range.maximum.unwrap_or(u64::MAX).min(maximum);
    if lowest > highest || !within(lowest) {
        return None;
    }
    let (mut accepted, mut rejected) = (lowest, highest.saturating_add(1));
    while rejected - accepted > 1 {
        let middle = accepted + (rejected - accepted) / 2;
        if within(middle) {
            accepted = middle;
        } else {
            rejected = middle;
        }
    }
    let with_context = |context_tokens: u64| {
        let mut configuration = base.configuration.clone();
        set_unsigned_value(
            configuration
                .engine_parameter_values
                .get_or_insert_with(ParameterValues::default),
            CONTEXT_PER_REQUEST_PARAMETER_ID,
            context_tokens,
        );
        configuration
    };
    // An engine may refuse some contexts per request below the bound, as it may refuse totals, so
    // the fit steps down whole steps until it accepts one.
    let largest = std::iter::successors(
        round_fit(accepted, CONTEXT_FIT_STEP_TOKENS, lowest),
        |context_tokens| {
            round_fit(context_tokens - 1, CONTEXT_FIT_STEP_TOKENS, lowest)
                .filter(|next| next < context_tokens)
        },
    )
    .find(|context_tokens| {
        let values = with_context(*context_tokens)
            .engine_parameter_values
            .unwrap_or_default();
        accepts_context_values(
            &declarations.context,
            schema,
            &with_derived_context_values(&declarations.context, values),
        ) == Some(true)
    })?;

    let capacity = &selected_target.capacity;
    let fits = resolve_local_values_for_target(
        catalog,
        base.model_id,
        base.profile_id,
        &with_context(largest),
        selected_target,
    )
    .is_ok_and(|resolved| {
        let demand = demand(
            &Estimate {
                accelerator_bytes: estimate(&resolved, ACCELERATOR_MEMORY_RESOURCE),
                host_bytes: estimate(&resolved, HOST_MEMORY_RESOURCE),
            },
            capacity,
        );
        fit(demand.as_ref(), capacity, minimums, Policy::FREE_NOW) == MemoryFit::Fits
    });
    if !fits {
        debug!(
            model_id = %base.model_id.0,
            profile_id = base.profile_id,
            context_tokens_per_request = largest,
            "the largest context per request doesn't fit on its own estimate"
        );
        return None;
    }
    Some(largest)
}

/// Returns the context values a deployment of the base starts from on the target: its own context
/// per request, as resolution derives it, at its parallel requests, and its total context when it
/// sets one and `total_follows` doesn't ask for the derived one, capped by
/// `floating_total_context`, the largest total that fits with the context per request following
/// it, with whether that start is overcommitted. Returns none when the base resolves no context
/// per request.
fn starting_context_on_target(
    base: &ContextFitBase<'_>,
    floating_total_context: Option<u64>,
    total_follows: bool,
) -> Option<StartingContext> {
    let declarations = base.declarations;
    let values = with_derived_context_values(
        &declarations.context,
        base.configuration
            .engine_parameter_values
            .clone()
            .unwrap_or_default(),
    );
    let behavior = declarations.context.behavior();
    // A starting total would be sent back as an unsupported operator setting.
    if declarations.context.request_cap_only {
        return None;
    }
    let requested = StartingContextRequest {
        context_tokens_per_request: unsigned_parameter_value(
            &values,
            CONTEXT_PER_REQUEST_PARAMETER_ID,
        )?,
        parallel_requests: declarations.context.values(&values).parallel_requests,
        total_context_tokens: base
            .configuration
            .engine_parameter_values
            .as_ref()
            .and_then(|values| unsigned_parameter_value(values, TOTAL_CONTEXT_PARAMETER_ID))
            .filter(|_| !total_follows),
        maximum_context_tokens: declarations.context.maximum_context_tokens(),
        host_cache_active: behavior.host_cache_active(&values),
    };
    Some(starting_context(
        requested,
        floating_total_context,
        behavior,
    ))
}

/// Returns the largest total context whose estimate fits the target's free memory less a headroom,
/// at the base's context per request, or with the context per request filled from the maximum
/// context as the total context grows, and the base's other values. The capacity component finds
/// the memory bound from the estimates at the two smallest valid totals, which is exact because
/// sizing is linear in the total context for any values of the other parameters. The result is
/// clamped to the totals the engine accepts and that keep derived values in range, rounded down to
/// whole steps by the engine's context behavior, then stepped down to the nearest total the engine
/// accepts with the other values. Returns none when the
/// target's free memory is unknown, the target is below one of the declared `minimums`, nothing
/// fits, or nothing bounds it: memory never binds and neither the engine nor a derived value
/// declares a maximum.
fn largest_fitting_context(
    catalog: &Catalog,
    base: &ContextFitBase<'_>,
    selected_target: &SelectedTargetCapabilities,
    minimums: Option<&HardwareRequirements>,
) -> Option<u64> {
    let capacity = &selected_target.capacity;
    let schema = engine_parameter_schema(base.declarations)?;
    let values = base.configuration.engine_parameter_values.as_ref();
    let evaluate = |values: ParameterValues| {
        let configuration = LocalModelDeploymentConfiguration {
            engine_parameter_values: Some(values),
            ..base.configuration.clone()
        };
        match resolve_local_values_for_target(
            catalog,
            base.model_id,
            base.profile_id,
            &configuration,
            selected_target,
        ) {
            Ok(resolved) => Ok((
                Estimate {
                    accelerator_bytes: estimate(&resolved, ACCELERATOR_MEMORY_RESOURCE),
                    host_bytes: estimate(&resolved, HOST_MEMORY_RESOURCE),
                },
                resolved.derived_engine_parameter_values,
            )),
            Err(ModelLaunchResolutionError::DerivedParameterOutOfRange { .. }) => {
                Err(ContextProbeError::DerivedOutOfRange)
            }
            Err(error) => Err(ContextProbeError::Evaluation(error)),
        }
    };
    if base.declarations.context.request_cap_only {
        return solve_request_cap(
            &base.declarations.context,
            schema,
            values.unwrap_or(&ParameterValues::default()),
            capacity,
            minimums,
            Policy::FREE_NOW,
            evaluate,
        )
        .ok()
        .flatten();
    }
    match solve_total_context(
        &base.declarations.context,
        schema,
        values.unwrap_or(&ParameterValues::default()),
        capacity,
        minimums,
        Policy::FREE_NOW,
        evaluate,
    )
    .ok()?
    {
        Some(LargestTotalContext::Bounded(tokens)) => Some(tokens),
        _ => None,
    }
}

/// Why an estimate for an engine-accepted context could not be produced.
pub(crate) enum ContextProbeError<E> {
    DerivedOutOfRange,
    Evaluation(E),
}

/// Finds the largest fitting request cap for a shared pool with no aggregate setting.
/// Each probe evaluates the loaded estimate at the selected parallel count.
pub(crate) fn solve_request_cap<E>(
    context: &EngineContext,
    schema: &EngineParameterSchema,
    values: &ParameterValues,
    capacity: &TargetCapacity,
    minimums: Option<&HardwareRequirements>,
    policy: Policy,
    evaluate: impl Fn(ParameterValues) -> Result<(Estimate, ParameterValues), ContextProbeError<E>>,
) -> Result<Option<u64>, E> {
    let Some(range) = unsigned_parameter_range(schema, CONTEXT_PER_REQUEST_PARAMETER_ID) else {
        return Ok(None);
    };
    let mut low = range.minimum;
    let mut high = context
        .maximum_context_tokens()
        .min(range.maximum.unwrap_or(u64::MAX));
    let mut best = None;
    while low <= high {
        let cap = low + (high - low) / 2;
        let mut probe = values.clone();
        set_unsigned_value(&mut probe, CONTEXT_PER_REQUEST_PARAMETER_ID, cap);
        let fits = match evaluate(probe) {
            Ok((estimate, _)) => {
                fit(
                    demand(&estimate, capacity).as_ref(),
                    capacity,
                    minimums,
                    policy,
                ) == MemoryFit::Fits
            }
            Err(ContextProbeError::DerivedOutOfRange) => false,
            Err(ContextProbeError::Evaluation(error)) => return Err(error),
        };
        if fits {
            best = Some(cap);
            low = cap + 1;
        } else if cap == 0 {
            break;
        } else {
            high = cap - 1;
        }
    }
    Ok(best)
}
/// Finds the rounded total accepted by the engine under a capacity policy and a supplied estimator.
/// The estimator receives the validated base values with only the total changed, before derivation.
pub(crate) fn solve_total_context<E>(
    context: &EngineContext,
    schema: &EngineParameterSchema,
    values: &ParameterValues,
    capacity: &TargetCapacity,
    minimums: Option<&HardwareRequirements>,
    policy: Policy,
    evaluate: impl Fn(ParameterValues) -> Result<(Estimate, ParameterValues), ContextProbeError<E>>,
) -> Result<Option<LargestTotalContext>, E> {
    let Some(total_range) = unsigned_parameter_range(schema, TOTAL_CONTEXT_PARAMETER_ID) else {
        return Ok(None);
    };
    let with_total = |total_context| {
        let mut values = values.clone();
        set_unsigned_value(&mut values, TOTAL_CONTEXT_PARAMETER_ID, total_context);
        values
    };
    let accepts = |total_context| {
        accepts_context_values(
            context,
            schema,
            &with_derived_context_values(context, with_total(total_context)),
        ) == Some(true)
    };
    let lowest = match unsigned_parameter_value(values, CONTEXT_PER_REQUEST_PARAMETER_ID) {
        Some(context_tokens) => context_tokens.max(total_range.minimum),
        // An engine that splits the total among the parallel requests can require more than
        // the schema's minimum when each request takes a share.
        None if !accepts(total_range.minimum) => {
            let Some(per_request) =
                unsigned_parameter_range(schema, CONTEXT_PER_REQUEST_PARAMETER_ID)
            else {
                return Ok(None);
            };
            context
                .behavior()
                .derived_total(
                    per_request.minimum,
                    context.values(values).parallel_requests,
                    context.maximum_context_tokens(),
                )
                .max(total_range.minimum)
        }
        None => total_range.minimum,
    };
    if !accepts(lowest) {
        return Ok(None);
    }
    let highest = highest_accepted(lowest, total_range.maximum, accepts);

    let (first, first_derived) = match evaluate(with_total(lowest)) {
        Ok(first) => first,
        Err(ContextProbeError::Evaluation(error)) => return Err(error),
        Err(_) => return Ok(None),
    };
    let Some(first) = demand(&first, capacity) else {
        return Ok(None);
    };
    if fit(Some(&first), capacity, minimums, policy) != MemoryFit::Fits {
        return Ok(None);
    }
    if highest == Some(lowest) {
        return Ok(Some(LargestTotalContext::Bounded(lowest)));
    }
    // The second probe must also be a total the engine can launch.
    let Some(second_total) =
        (lowest.saturating_add(1)..=highest.unwrap_or(u64::MAX)).find(|total| accepts(*total))
    else {
        return Ok(Some(LargestTotalContext::Bounded(lowest)));
    };
    let (second, second_derived) = match evaluate(with_total(second_total)) {
        Ok(second) => second,
        Err(ContextProbeError::DerivedOutOfRange) => {
            return Ok(Some(LargestTotalContext::Bounded(lowest)));
        }
        Err(ContextProbeError::Evaluation(error)) => return Err(error),
    };

    let Some(second) = demand(&second, capacity) else {
        return Ok(None);
    };
    let mut largest = match largest_total_context(
        capacity,
        minimums,
        policy,
        highest,
        (lowest, &first),
        (second_total, &second),
    ) {
        Some(LargestTotalContext::Bounded(largest)) => Some(largest),
        Some(LargestTotalContext::Unbounded) => None,
        None => return Ok(None),
    };
    // A derived parameter can bind the context even when neither memory nor the engine does.
    for value in &first_derived.values {
        if is_shared_parameter(&value.parameter_id) {
            continue;
        }
        let (Some(first_value), Some(second_value), Some(maximum)) = (
            unsigned_parameter_value(&first_derived, &value.parameter_id),
            unsigned_parameter_value(&second_derived, &value.parameter_id),
            unsigned_parameter_range(schema, &value.parameter_id).and_then(|range| range.maximum),
        ) else {
            continue;
        };
        let Some(derived_growth) = second_value.checked_sub(first_value) else {
            return Ok(None);
        };
        if let Some(steps) = steps_within(
            maximum.saturating_sub(first_value),
            second_total - lowest,
            derived_growth,
        ) {
            let bound = lowest.saturating_add(steps);
            largest = Some(largest.map_or(bound, |largest| largest.min(bound)));
        }
    }
    let behavior = context.behavior();
    let parallel_requests = context.values(values).parallel_requests;
    let round =
        |total| behavior.round_total_fit(total, parallel_requests, CONTEXT_FIT_STEP_TOKENS, lowest);
    Ok(Some(largest.map_or(
        LargestTotalContext::Unbounded,
        |largest| {
            let total = std::iter::successors(round(largest), |total| {
                round(total - 1).filter(|next| next < total)
            })
            .find(|total| accepts(*total))
            .unwrap_or(lowest);
            LargestTotalContext::Bounded(total)
        },
    )))
}

/// A local selection's catalog declarations, with its configuration's context behavior read once.
pub(crate) struct SizingDeclarations {
    catalog: CatalogLocalModelDeclarations,
    context: EngineContext,
}

impl SizingDeclarations {
    /// Reads the context behavior of the declarations' configuration on their engine release.
    pub(crate) fn new(catalog: CatalogLocalModelDeclarations) -> anyhow::Result<Self> {
        let schema = catalog
            .engine_release
            .parameter_schema
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the configuration's engine release has no schema"))?;
        let context = EngineContext::for_configuration(
            catalog.engine_release.engine_kind,
            &catalog.model,
            &catalog.configuration,
            schema,
        )?;
        Ok(Self { catalog, context })
    }
}

/// The complete configuration a context's largest fit varies the total context of, and the
/// declarations it selects.
#[derive(Clone, Copy)]
struct ContextFitBase<'a> {
    model_id: &'a CatalogModelId,
    profile_id: &'a str,
    configuration: &'a LocalModelDeploymentConfiguration,
    declarations: &'a SizingDeclarations,
}

/// Completes the profile's default configuration with its profile and engine defaults, and reads
/// the declarations of each profile configuration holding its binding, never empty. The profile's
/// configurations share the engine release, maximum context and defaults, so target-independent
/// sizing reads the first. Returns none, logging why, when either doesn't resolve.
fn profile_defaults(
    catalog: &Catalog,
    model: &Model,
    profile: &ModelProfile,
) -> Option<(LocalModelDeploymentConfiguration, Vec<SizingDeclarations>)> {
    let model_id = CatalogModelId(model.model_id.clone());
    let log = |error: anyhow::Error| {
        debug!(
            model_id = %model.model_id,
            profile_id = %profile.profile_id,
            error = %format!("{error:#}"),
            "profile defaults don't resolve for sizing"
        );
    };
    let mut defaults = apply_profile_defaults(
        catalog,
        &model_id,
        &profile.profile_id,
        &LocalModelDeploymentConfiguration::default(),
    )
    .map_err(|error| log(anyhow::Error::new(error)))
    .ok()?;
    let declarations: Vec<SizingDeclarations> = catalog
        .local_model_declarations(
            &model_id,
            &profile.profile_id,
            &defaults.model_artifact_binding_id,
            &EngineReleasePick::default(),
        )
        .map_err(anyhow::Error::new)
        .and_then(|variants| variants.into_iter().map(SizingDeclarations::new).collect())
        .map_err(log)
        .ok()?;
    // The profile previews the implicit launch cap, even when we price it by context.
    let context = &declarations.first()?.context;
    if context.request_cap_only {
        let values = defaults.engine_parameter_values.get_or_insert_default();
        let derived = context.full_gpu_context_values(values);
        values.values.extend(derived);
        defaults.memory_mode = Some(MemoryMode::ByContext.to_proto());
    }
    Some((defaults, declarations))
}

/// Sets the scenario's context values and parallel requests it holds over the configuration, after
/// checking the context per request against the maximum context, then every value the scenario
/// sets or fills against its parameter range and the launch checks for values used together.
/// Returns none when a shared context parameter the scenario sets has no unsigned definition to
/// check it against.
fn with_scenario_values(
    declarations: &SizingDeclarations,
    mut configuration: LocalModelDeploymentConfiguration,
    scenario: &SizingScenario,
) -> Option<Result<LocalModelDeploymentConfiguration, SizingScenarioUnsupportedReason>> {
    let maximum_context_tokens = declarations.context.maximum_context_tokens();
    if scenario
        .context_tokens_per_request()
        .is_some_and(|context_tokens| context_tokens > maximum_context_tokens)
    {
        return Some(Err(SizingScenarioUnsupportedReason::ContextAboveMaximum));
    }
    let schema = engine_parameter_schema(declarations)?;

    let values = configuration
        .engine_parameter_values
        .get_or_insert_with(ParameterValues::default);
    if let Some(total_context_tokens) = scenario.total_context_tokens() {
        if declarations.context.request_cap_only {
            return Some(Err(SizingScenarioUnsupportedReason::ParameterOutOfRange));
        }
        set_unsigned_value(values, TOTAL_CONTEXT_PARAMETER_ID, total_context_tokens);
    }
    if let Some(context_tokens) = scenario.context_tokens_per_request() {
        set_unsigned_value(values, CONTEXT_PER_REQUEST_PARAMETER_ID, context_tokens);
    }
    if let Some(parallel_requests) = scenario.parallel_requests() {
        set_unsigned_value(values, PARALLEL_REQUESTS_PARAMETER_ID, parallel_requests);
    }
    let complete = with_derived_context_values(&declarations.context, values.clone());
    if !accepts_context_values(&declarations.context, schema, &complete)? {
        return Some(Err(SizingScenarioUnsupportedReason::ParameterOutOfRange));
    }
    Some(Ok(configuration))
}

/// Adds the context values resolution derives when the values leave them out, so the reported
/// values are the ones a launch would resolve before sizing derivations.
fn with_derived_context_values(
    context: &EngineContext,
    mut values: ParameterValues,
) -> ParameterValues {
    let derived = context.derived_context_values(&values);
    values.values.extend(derived);
    values
}

/// Whether complete values hold a total context, a context per request and parallel requests within
/// their ranges that the engine accepts together with the other values. Returns none when one is
/// set without an unsigned definition to check it against.
fn accepts_context_values(
    context: &EngineContext,
    schema: &EngineParameterSchema,
    complete: &ParameterValues,
) -> Option<bool> {
    let mut in_range = true;
    for parameter_id in [
        TOTAL_CONTEXT_PARAMETER_ID,
        CONTEXT_PER_REQUEST_PARAMETER_ID,
        PARALLEL_REQUESTS_PARAMETER_ID,
    ] {
        let Some(value) = complete
            .values
            .iter()
            .find(|value| value.parameter_id == parameter_id)
        else {
            continue;
        };
        let Some(EngineParameterValueKind::UnsignedInteger(value)) = value.value else {
            return None;
        };
        in_range &= unsigned_range_contains(unsigned_parameter_range(schema, parameter_id)?, value);
    }
    Some(in_range && context.check_launch(complete).is_ok())
}

/// Returns the largest total between `lowest`, which `accepts` holds for, and `highest` that it
/// holds for, or none when no `highest` bounds the totals and it holds up to the largest integer.
/// Engine ranges and rules accept an interval of totals, so a bisection finds its end.
fn highest_accepted(
    lowest: u64,
    highest: Option<u64>,
    accepts: impl Fn(u64) -> bool,
) -> Option<u64> {
    let end = highest.unwrap_or(u64::MAX);
    if accepts(end) {
        return highest;
    }
    let (mut accepted, mut rejected) = (lowest, end);
    while rejected - accepted > 1 {
        let middle = accepted + (rejected - accepted) / 2;
        if accepts(middle) {
            accepted = middle;
        } else {
            rejected = middle;
        }
    }
    Some(accepted)
}

/// Parameter schema of the selection's engine release.
fn engine_parameter_schema(declarations: &SizingDeclarations) -> Option<&EngineParameterSchema> {
    declarations
        .catalog
        .engine_release
        .parameter_schema
        .as_ref()
}

/// The configuration with its total context and context per request left out, so resolution
/// derives the context per request as the total context varies.
fn without_context_values(
    configuration: &LocalModelDeploymentConfiguration,
) -> LocalModelDeploymentConfiguration {
    let mut configuration = configuration.clone();
    if let Some(values) = configuration.engine_parameter_values.as_mut() {
        values.values.retain(|value| {
            value.parameter_id != TOTAL_CONTEXT_PARAMETER_ID
                && value.parameter_id != CONTEXT_PER_REQUEST_PARAMETER_ID
        });
    }
    configuration
}

/// Replaces the value of one parameter, or adds it when the values leave it out.
pub(crate) fn set_unsigned_value(values: &mut ParameterValues, parameter_id: &str, value: u64) {
    let value = ParameterValue {
        parameter_id: parameter_id.to_owned(),
        value: Some(EngineParameterValueKind::UnsignedInteger(value)),
    };
    match values
        .values
        .iter_mut()
        .find(|existing| existing.parameter_id == parameter_id)
    {
        Some(existing) => *existing = value,
        None => values.values.push(value),
    }
}

/// Whether the catalog sizes the snapshot's selection, as its resolved sizing status says.
fn snapshot_sized(snapshot: &ResolvedLocalModelDeploymentSnapshot) -> bool {
    snapshot
        .sizing
        .as_ref()
        .and_then(|sizing| sizing.status.as_ref())
        .is_some_and(|status| status.level() != SizingLevel::NotSized)
}

/// Memory minimums of the snapshot's resolved hardware support, absent when it declares none.
fn hardware_requirements(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
) -> Option<&HardwareRequirements> {
    snapshot
        .hardware_support
        .as_ref()
        .and_then(|support| support.hardware_requirements.as_ref())
}

fn estimate(resolved: &ResolvedLocalModelValues, resource: &str) -> Option<u64> {
    resolved
        .estimates
        .iter()
        .find(|estimate| estimate.resource == resource)
        .map(|estimate| estimate.value)
}

fn log_sizing_failure(
    model: &Model,
    profile: &ModelProfile,
    hardware_class_id: Option<&str>,
    error: &ModelLaunchResolutionError,
) {
    debug!(
        model_id = %model.model_id,
        profile_id = %profile.profile_id,
        hardware_class_id = hardware_class_id.unwrap_or_default(),
        error = %format!("{error:#}"),
        "profile sizing doesn't resolve"
    );
}

#[cfg(test)]
mod tests;
