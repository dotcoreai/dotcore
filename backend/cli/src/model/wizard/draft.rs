//! The deployment the guided deploy is building: the chosen profile and machine, the payload,
//! which values still follow others, and the server's latest estimate of it.
//!
//! It turns a step's parameters into form fields and the operator's typed values back into the
//! payload, checking only each value's type, as `--set` does. A value equal to its
//! starting one sets nothing, the total context follows the server's derived total until set, and
//! the route follows the name until edited. Every fit, bound and warning it shows comes from the
//! estimate, and so does the memory mode: the first estimate says it, and the fields leave out the
//! parameters that mode leaves to the engine.

use dotcore_proto::dotcore::model::v1::{
    EstimateLocalModelResourcesRequest, EstimateLocalModelResourcesResponse, LaunchRejectionReason,
    StartingTotalContextSource,
};

use super::{
    super::{
        command::{join_arguments, split_arguments},
        context::{bound_text, overcommit_warning, rejected, unused_total},
        deploy::starting_payload,
        estimate::{estimate_request, fit_hints},
        memory::engine_decided,
        payload::ModelPayload,
        release::{self, Releases},
        selection::Selection,
        view::{
            CONTEXT_PER_REQUEST, PARALLEL_REQUESTS, ParameterView, TOTAL_CONTEXT, ViewParameter,
        },
    },
    Step, WizardDefaults, profile_label, route_name,
};
use crate::{
    deploy::{PlainValue, ValueKind},
    terminal::{FieldHint, FormField},
};

/// Most estimates kept, so going back to earlier values needs no new call.
const KEPT_ESTIMATES: usize = 16;

/// The Advanced settings answer that asks the advanced steps.
const YES: &str = "yes";

/// The Advanced settings answer that skips the advanced steps.
const NO: &str = "no";

/// The deployment being built and what the server last said about it.
pub(super) struct Draft {
    pub(super) selection: Selection,
    pub(super) view: ParameterView,
    pub(super) payload: ModelPayload,

    /// Whether the total context follows the server's derived total.
    pub(super) total_follows: bool,

    /// The total the shown estimate carries while it follows, when the derived total is above
    /// the largest that fits and so capped there.
    following: Option<u64>,

    /// Whether the context per request was lowered to the set total context.
    capped: bool,

    /// Whether the name was typed rather than taken from the model.
    pub(super) name_edited: bool,

    /// Whether the route follows the name.
    pub(super) route_follows: bool,

    /// Whether the advanced steps are asked: performance and memory, then the command.
    pub(super) advanced: bool,

    /// The estimate shown, with the request it answered.
    pub(super) estimate: Option<Estimate>,

    /// The parameters the memory mode leaves to the engine, which the view leaves out, as the first
    /// estimate since the values started over says; none until it comes.
    engine_decided: Option<Vec<String>>,

    /// Recent estimates, newest last, so values seen before need no new call.
    estimates: Vec<Estimate>,
}

/// What the shown estimate still needs.
#[derive(Debug, PartialEq)]
pub(super) enum Settled {
    /// The estimate answering the values as they stand is shown.
    Shown,

    /// The server must answer this request first.
    Wanted(Box<EstimateLocalModelResourcesRequest>),
}

/// One estimate and the request it answered.
pub(super) type Estimate = (
    EstimateLocalModelResourcesRequest,
    EstimateLocalModelResourcesResponse,
);

/// What a form field sets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum FieldKey {
    /// An engine parameter, or an option parameter as `<option>.<parameter>`.
    Parameter(String),

    /// The deployment's display name.
    Name,

    /// The route created with the deployment.
    Route,

    RequireKey,

    /// Whether the advanced steps are asked.
    Advanced,

    /// Engine arguments added at the end of the launch command.
    CustomArguments,

    /// The engine release to run, among the ones the estimate offers.
    EngineRelease,
}

impl Draft {
    /// Starts from the selection's starting values and the command line's overrides.
    pub(super) fn new(selection: Selection, defaults: &WizardDefaults) -> anyhow::Result<Self> {
        let mut draft = Self {
            view: ParameterView {
                parameters: Vec::new(),
            },
            payload: ModelPayload::default(),
            selection,
            total_follows: true,
            following: None,
            capped: false,
            name_edited: defaults.name.is_some(),
            route_follows: defaults.route.is_none(),
            advanced: false,
            estimate: None,
            engine_decided: None,
            estimates: Vec::new(),
        };
        draft.payload.name = defaults.name.clone();
        draft.payload.route = defaults.route.clone();
        draft.payload.allow_anonymous = defaults.allow_anonymous;
        draft.reset(defaults)?;
        Ok(draft)
    }

    /// Moves to the same machine and profile previewed for another engine release: the parameters
    /// and starting values become the release's, and the values it doesn't declare are dropped,
    /// their IDs returned. The estimates answered for the old release are forgotten.
    pub(super) fn change_release(&mut self, selection: Selection) -> Vec<String> {
        self.selection = selection;
        let dropped = self.payload.drop_undeclared(&self.selection.schema());
        self.estimates.clear();
        self.estimate = None;
        (self.following, self.capped) = (None, false);
        self.show_parameters(Vec::new());
        self.engine_decided = None;
        dropped
    }

    /// Starts the values over for a new selection, keeping the name and route.
    pub(super) fn select(
        &mut self,
        selection: Selection,
        defaults: &WizardDefaults,
    ) -> anyhow::Result<()> {
        self.selection = selection;
        self.estimates.clear();
        self.reset(defaults)
    }

    fn reset(&mut self, defaults: &WizardDefaults) -> anyhow::Result<()> {
        let (name, route) = (self.payload.name.take(), self.payload.route.take());
        let allow_anonymous = self.payload.allow_anonymous;
        self.payload = starting_payload(&self.selection);
        self.payload.allow_anonymous = allow_anonymous;
        self.payload.name = match name {
            Some(name) if self.name_edited => Some(name),
            _ => Some(self.selection.model.display_name.clone()),
        };
        self.payload.route = if self.route_follows {
            self.payload.name.as_deref().map(route_name)
        } else {
            route
        };
        self.payload.memory_mode = defaults.memory_mode;
        self.payload
            .engine_release
            .clone_from(&defaults.engine_release);
        self.payload.apply(&defaults.settings)?;
        self.payload.configuration(&self.selection.schema())?;

        self.show_parameters(Vec::new());
        self.engine_decided = None;
        (self.following, self.capped) = (None, false);
        self.estimate = None;
        Ok(())
    }

    /// Shows every parameter but the `engine_decided` ones, the total context following unless
    /// set.
    fn show_parameters(&mut self, engine_decided: Vec<String>) {
        self.view = ParameterView::new(
            &self.selection.model,
            &self.selection.snapshot,
            self.selection.compatibility.as_ref(),
            &engine_decided,
        );
        self.total_follows =
            self.total_can_follow() && !self.payload.parameters.contains_key(TOTAL_CONTEXT);
        self.engine_decided = Some(engine_decided);
    }

    /// The request estimating the values as they stand, without the total while it follows.
    pub(super) fn request(&self) -> anyhow::Result<EstimateLocalModelResourcesRequest> {
        Ok(estimate_request(&self.selection, &self.payload)?)
    }

    /// Shows the kept estimate answering the values as they stand, or names the request still
    /// needed. While the total follows, the values are estimated without it first; when the
    /// derived total is above the largest that fits, they are estimated again with the total at
    /// that fit, as the console caps it.
    pub(super) fn settle(&mut self) -> anyhow::Result<Settled> {
        let request = self.request()?;
        let Some((_, answer)) = self.kept(&request) else {
            return Ok(Settled::Wanted(Box::new(request)));
        };
        let capped = if self.total_follows {
            capped_total(answer)
        } else {
            None
        };
        let shown = match capped {
            Some(total) => estimate_request(&self.selection, &self.with_total(total))?,
            None => request,
        };
        match self.kept(&shown).cloned() {
            Some(estimate) => {
                self.following = capped;
                self.estimate = Some(estimate);
                Ok(Settled::Shown)
            }
            None => Ok(Settled::Wanted(Box::new(shown))),
        }
    }

    /// Lowers the context per request to the set total context when the shown estimate says it
    /// is above it, and tells whether it did.
    pub(super) fn cap_per_request(&mut self) -> bool {
        let Some((_, estimate)) = &self.estimate else {
            return false;
        };
        let limit = estimate
            .hardware_class_estimates
            .iter()
            .filter_map(|entry| entry.launch_rejection.as_ref())
            .find(|rejection| {
                rejection.parameter_id == CONTEXT_PER_REQUEST
                    && rejection.reason() == LaunchRejectionReason::AboveTotalContext
            })
            .map(|rejection| rejection.limit);
        // Capping only to a new value keeps a rejection that stands from capping it again.
        let current = self.payload.parameters.get(CONTEXT_PER_REQUEST);
        match limit {
            Some(limit) if !self.total_follows && current != Some(&PlainValue::Number(limit)) => {
                self.payload
                    .parameters
                    .insert(CONTEXT_PER_REQUEST.to_owned(), PlainValue::Number(limit));
                self.capped = true;
                true
            }
            _ => false,
        }
    }

    /// The payload to deploy: the values set, with a following total capped as estimated.
    pub(super) fn launch_payload(&self) -> ModelPayload {
        let mut payload = match self.following {
            Some(total) if self.total_follows => self.with_total(total),
            _ => self.payload.clone(),
        };
        // Naming the release the server picks anyway is no override.
        let picked = self
            .estimate
            .as_ref()
            .and_then(|(_, estimate)| release::picked(estimate));
        if payload.engine_release.as_deref() == picked {
            payload.engine_release = None;
        }
        payload
    }

    /// A kept estimate answering `request`, if any.
    fn kept(&self, request: &EstimateLocalModelResourcesRequest) -> Option<&Estimate> {
        self.estimates
            .iter()
            .rev()
            .find(|(kept, _)| kept == request)
    }

    /// Keeps an estimate, so the values it answers need no new call. The first one since the
    /// values started over says the memory mode, as the dry run reads it, and so which parameters
    /// the fields leave to the engine.
    pub(super) fn keep(&mut self, estimate: Estimate) {
        if self.engine_decided.is_none() {
            self.show_parameters(
                engine_decided(&estimate.1, self.payload.memory_mode.as_ref()).to_vec(),
            );
        }
        self.estimates.retain(|(kept, _)| *kept != estimate.0);
        self.estimates.push(estimate);
        if self.estimates.len() > KEPT_ESTIMATES {
            self.estimates.remove(0);
        }
    }

    /// The fields a step asks, in order, each with what it sets. What the command line answered
    /// is not asked.
    pub(super) fn fields(
        &self,
        step: Step,
        defaults: &WizardDefaults,
    ) -> (Vec<FieldKey>, Vec<FormField>) {
        let keys = match step {
            Step::Capabilities => self.capability_keys(defaults),
            Step::Context => {
                let mut keys = self.context_keys(defaults);
                keys.push(FieldKey::Advanced);
                if defaults.engine_release.is_none() && self.releases().is_some() {
                    keys.push(FieldKey::EngineRelease);
                }
                keys
            }
            Step::Performance => self.performance_keys(defaults),
            Step::Command => vec![FieldKey::CustomArguments],
            Step::Review => {
                let mut keys = Vec::new();
                if defaults.name.is_none() {
                    keys.push(FieldKey::Name);
                }
                if defaults.route.is_none() {
                    keys.push(FieldKey::Route);
                }
                if defaults.protected_site && !defaults.allow_anonymous {
                    keys.push(FieldKey::RequireKey);
                }
                keys
            }
            Step::ModelAndMachine => Vec::new(),
        };
        let mut fields = keys.iter().map(|key| self.field(key)).collect::<Vec<_>>();
        self.describe(&keys, &mut fields);
        (keys, fields)
    }

    /// Takes the fields' values into the payload, marking each value whose type is wrong, and
    /// returns whether every value was taken.
    pub(super) fn take(&mut self, keys: &[FieldKey], fields: &mut [FormField]) -> bool {
        let mut taken = true;
        for (key, field) in keys.iter().zip(fields.iter_mut()) {
            field.error = None;
            match key {
                FieldKey::Name => {
                    self.name_edited = !field.value.is_empty();
                    self.payload.name = Some(field.effective().to_owned());
                }
                FieldKey::Route => {
                    self.route_follows = field.value.is_empty();
                    self.payload.route = Some(field.effective().to_owned());
                }
                FieldKey::Advanced => self.advanced = field.value == YES,
                FieldKey::RequireKey => self.payload.allow_anonymous = field.value == NO,
                FieldKey::EngineRelease => {
                    let picked = self.releases().map(|releases| releases.picked);
                    self.payload.engine_release = Some(field.value.clone())
                        .filter(|release| self.advanced && Some(release.as_str()) != picked);
                }
                FieldKey::CustomArguments => {
                    self.payload.custom_arguments = split_arguments(&field.value);
                }
                FieldKey::Parameter(key) => {
                    let Some(parameter) = self.parameter(key).cloned() else {
                        continue;
                    };
                    match answer(&parameter, field.value.trim()) {
                        Ok(value) => {
                            if key == TOTAL_CONTEXT {
                                self.total_follows = value.is_none() && self.total_can_follow();
                            }
                            if key == CONTEXT_PER_REQUEST
                                && value.as_ref()
                                    != self.payload.parameters.get(CONTEXT_PER_REQUEST)
                            {
                                self.capped = false;
                            }
                            self.record(&parameter, value);
                        }
                        Err(error) => {
                            field.error = Some(error);
                            taken = false;
                        }
                    }
                }
            }
        }
        if self.route_follows {
            self.payload.route = self.payload.name.as_deref().map(route_name);
        }
        taken
    }

    /// Updates what the fields show besides their typed values: the values they take while
    /// empty, what they accept and the server's hints.
    pub(super) fn describe(&self, keys: &[FieldKey], fields: &mut [FormField]) {
        // The route follows the name as typed, before it is taken into the payload.
        let name = keys
            .iter()
            .position(|key| *key == FieldKey::Name)
            .map_or_else(
                || self.payload.name.clone().unwrap_or_default(),
                |index| match fields[index].value.as_str() {
                    "" => self.selection.model.display_name.clone(),
                    typed => typed.to_owned(),
                },
            );
        for (key, field) in keys.iter().zip(fields.iter_mut()) {
            match key {
                FieldKey::Name => {
                    field.placeholder = Some(self.selection.model.display_name.clone());
                }
                FieldKey::Route => {
                    field.placeholder = Some(route_name(&name));
                    field.accepts = if field.value.is_empty() {
                        "follows the name".to_owned()
                    } else {
                        String::new()
                    };
                }
                FieldKey::RequireKey | FieldKey::Advanced | FieldKey::CustomArguments => {}
                FieldKey::EngineRelease => {
                    field.hidden = !self.advanced;
                    field.accepts = self
                        .releases()
                        .and_then(|releases| {
                            releases
                                .choice(&field.value)
                                .map(|choice| releases.describe(choice))
                        })
                        .unwrap_or_default();
                }
                FieldKey::Parameter(key) => {
                    let Some(parameter) = self.parameter(key) else {
                        continue;
                    };
                    field.hint = self.hint(key);
                    let estimate = self.estimate.as_ref().map(|(_, estimate)| estimate);
                    let accepts = estimate
                        .and_then(|estimate| bound_text(estimate, key))
                        .unwrap_or_else(|| parameter.accepts.clone());
                    field.accepts = if key == TOTAL_CONTEXT {
                        self.total_accepts(accepts)
                    } else if key == CONTEXT_PER_REQUEST {
                        self.per_request_accepts(field, accepts)
                    } else {
                        accepts
                    };
                    if key == TOTAL_CONTEXT && self.total_can_follow() {
                        field.placeholder = self.following_total();
                    }
                    // A value of the wrong type, else a launch's rejection, shows on its field,
                    // so finishing the step stops there.
                    field.error = answer(parameter, field.value.trim()).err().or_else(|| {
                        estimate
                            .and_then(rejected)
                            .filter(|rejected| rejected.parameter_id == *key)
                            .map(|rejected| rejected.text)
                    });
                }
            }
        }
    }

    /// What context per request accepts: its bound, and whether it was lowered to the total
    /// context. A lowered value shows its new value.
    fn per_request_accepts(&self, field: &mut FormField, bound: String) -> String {
        if !self.capped {
            return bound;
        }
        if let Some(value) = self.payload.parameters.get(CONTEXT_PER_REQUEST) {
            field.value = plain_text(value);
        }
        format!("lowered to the total context · {bound}")
    }

    /// What total context accepts: its bound, and whether it follows, is overcommitted or is
    /// more than the engine can use.
    fn total_accepts(&self, bound: String) -> String {
        let estimate = self.estimate.as_ref().map(|(_, estimate)| estimate);
        let mut words = Vec::new();
        if self.total_follows {
            words.push("follows the other two".to_owned());
        }
        if estimate
            .is_some_and(|value| value.overcommit.is_some() && overcommit_warning(value).is_some())
        {
            words.push("overcommitted".to_owned());
        }
        let total = self
            .payload
            .parameters
            .get(TOTAL_CONTEXT)
            .and_then(|value| plain_text(value).parse().ok());
        words.extend(estimate.and_then(|estimate| unused_total(estimate, total)));
        words.push(bound);
        if !self.total_follows && self.total_can_follow() {
            words.push("empty follows".to_owned());
        }
        words.join(" · ")
    }

    /// Whether the total context can follow the others: unless the sizing scenario chose it, a
    /// starting total capped at the largest fit follows too, capped again by each estimate.
    fn total_can_follow(&self) -> bool {
        let scenario_total = self.selection.compatibility.as_ref().is_some_and(|entry| {
            entry.starting_total_context_source() == StartingTotalContextSource::ScenarioTotal
        });
        self.parameter(TOTAL_CONTEXT).is_some() && !scenario_total
    }

    /// The payload with the total context set to `total`.
    fn with_total(&self, total: u64) -> ModelPayload {
        let mut payload = self.payload.clone();
        payload
            .parameters
            .insert(TOTAL_CONTEXT.to_owned(), PlainValue::Number(total));
        payload
    }

    /// One step's answers on one line, for its summary.
    pub(super) fn summary(&self, step: Step) -> String {
        match step {
            Step::ModelAndMachine => format!(
                "{} · {} on {} {}",
                self.selection.model.display_name,
                profile_label(&self.selection.profile),
                self.selection.node_name,
                self.selection.target_name
            ),
            Step::Capabilities => self
                .capabilities()
                .map(|parameter| format!("{} {}", parameter.name, self.shown(parameter)))
                .collect::<Vec<_>>()
                .join(" · "),
            Step::Context => self.context_summary(),
            Step::Performance => {
                let changed = self
                    .performance()
                    .filter(|parameter| self.set_value(&parameter.key).is_some())
                    .map(|parameter| format!("{} {}", parameter.name, self.shown(parameter)))
                    .collect::<Vec<_>>();
                if changed.is_empty() {
                    "starting values".to_owned()
                } else {
                    changed.join(" · ")
                }
            }
            Step::Command => match self.payload.custom_arguments.as_slice() {
                [] => "no custom arguments".to_owned(),
                tokens => format!("custom arguments {}", join_arguments(tokens)),
            },
            Step::Review => format!(
                "{} · route {}",
                self.payload.name.clone().unwrap_or_default(),
                self.payload.route.clone().unwrap_or_default()
            ),
        }
    }

    /// The review's facts: the machine, the profile, its weights when the catalog names them, the
    /// context, the capabilities and every other changed parameter.
    pub(super) fn review_facts(&self) -> Vec<(String, String)> {
        let mut facts = vec![
            (
                "Machine".to_owned(),
                format!(
                    "{} {}",
                    self.selection.node_name, self.selection.target_name
                ),
            ),
            (
                "Profile".to_owned(),
                profile_label(&self.selection.profile).to_owned(),
            ),
        ];
        if let Some(weights) = self
            .selection
            .snapshot
            .model_artifact
            .as_ref()
            .map(|artifact| artifact.weight_quantization.clone())
            .filter(|weights| !weights.is_empty())
        {
            facts.push(("Weights".to_owned(), weights));
        }
        facts.push(("Context".to_owned(), self.context_summary()));
        if let Some(release) = self.launch_payload().engine_release {
            facts.push(("Engine release".to_owned(), release));
        }
        let changed = self.view.parameters.iter().filter(|parameter| {
            !parameter.option
                && !is_context(&parameter.key)
                && self.payload.parameters.contains_key(&parameter.key)
        });
        let advanced_options = self.view.parameters.iter().filter(|parameter| {
            parameter.option && parameter.advanced && self.set_value(&parameter.key).is_some()
        });
        for parameter in self.capabilities().chain(changed).chain(advanced_options) {
            facts.push((parameter.name.clone(), self.shown(parameter)));
        }
        if !self.payload.custom_arguments.is_empty() {
            facts.push((
                "Custom arguments".to_owned(),
                join_arguments(&self.payload.custom_arguments),
            ));
        }
        facts
    }

    /// Whether the Performance & memory step has a field to ask.
    pub(super) fn asks_performance(&self, defaults: &WizardDefaults) -> bool {
        !self.performance_keys(defaults).is_empty()
    }

    /// Returns the advanced values typed in the wizard to their starting ones, as leaving the
    /// advanced steps does; the command line's values stay.
    pub(super) fn clear_advanced(&mut self, defaults: &WizardDefaults) {
        let typed = self
            .performance()
            .filter(|parameter| !preanswered(defaults, parameter))
            .cloned()
            .collect::<Vec<_>>();
        for parameter in typed {
            self.record(&parameter, None);
        }
        self.payload.custom_arguments.clear();
        self.payload
            .engine_release
            .clone_from(&defaults.engine_release);
    }

    /// Whether the Capabilities step has a basic option to ask.
    pub(super) fn asks_capabilities(&self, defaults: &WizardDefaults) -> bool {
        !self.capability_keys(defaults).is_empty()
    }

    /// The total context, parallel requests and context per request on one line.
    fn context_summary(&self) -> String {
        let value = |key: &str| {
            self.parameter(key).and_then(|parameter| {
                if key == TOTAL_CONTEXT && self.total_follows {
                    self.following_total()
                } else {
                    Some(self.shown(parameter))
                }
            })
        };
        [
            (TOTAL_CONTEXT, "total"),
            (PARALLEL_REQUESTS, "parallel"),
            (CONTEXT_PER_REQUEST, "per request"),
        ]
        .into_iter()
        .filter_map(|(key, words)| {
            value(key)
                .filter(|value| !value.is_empty())
                .map(|value| format!("{value} {words}"))
        })
        .collect::<Vec<_>>()
        .join(" · ")
    }

    /// A parameter's field as it opens: the value set so far, else empty with the starting value
    /// in its place.
    fn field(&self, key: &FieldKey) -> FormField {
        match key {
            FieldKey::Name => FormField {
                label: "Deployment name".to_owned(),
                value: if self.name_edited {
                    self.payload.name.clone().unwrap_or_default()
                } else {
                    String::new()
                },
                summary: "The name the console and dotc list the deployment by.".to_owned(),
                ..FormField::default()
            },
            FieldKey::Route => FormField {
                label: "Route name".to_owned(),
                value: if self.route_follows {
                    String::new()
                } else {
                    self.payload.route.clone().unwrap_or_default()
                },
                summary: "The model name callers use.".to_owned(),
                ..FormField::default()
            },
            FieldKey::RequireKey => FormField {
                label: "Require API key".to_owned(),
                value: if self.payload.allow_anonymous {
                    NO
                } else {
                    YES
                }
                .to_owned(),
                summary:
                    "Without a key, anyone who can reach this site can use and wake the model."
                        .to_owned(),
                choices: vec![YES.to_owned(), NO.to_owned()],
                ..FormField::default()
            },
            FieldKey::Advanced => FormField {
                label: "Advanced settings".to_owned(),
                value: if self.advanced { YES } else { NO }.to_owned(),
                summary: "Adds the performance and memory settings and the launch command."
                    .to_owned(),
                choices: vec![NO.to_owned(), YES.to_owned()],
                ..FormField::default()
            },
            FieldKey::EngineRelease => {
                let releases = self.releases();
                FormField {
                    label: "Engine release".to_owned(),
                    value: self
                        .payload
                        .engine_release
                        .clone()
                        .or_else(|| releases.as_ref().map(|releases| releases.picked.to_owned()))
                        .unwrap_or_default(),
                    summary: "The engine release to run; it starts on the one Dotcore picks."
                        .to_owned(),
                    choices: releases
                        .iter()
                        .flat_map(|releases| releases.choices)
                        .map(|choice| choice.engine_release_id.clone())
                        .collect(),
                    hidden: !self.advanced,
                    ..FormField::default()
                }
            }
            FieldKey::CustomArguments => FormField {
                label: "Custom arguments".to_owned(),
                value: join_arguments(&self.payload.custom_arguments),
                summary: "Arguments added at the end of the launch command, as a command line."
                    .to_owned(),
                ..FormField::default()
            },
            FieldKey::Parameter(key) => {
                let Some(parameter) = self.parameter(key) else {
                    return FormField::default();
                };
                let set = if key == TOTAL_CONTEXT && self.total_follows {
                    None
                } else {
                    self.set_value(key)
                };
                FormField {
                    label: parameter.name.clone(),
                    value: set.map(plain_text).unwrap_or_default(),
                    placeholder: if parameter.secret {
                        Some("generated".to_owned())
                    } else {
                        parameter.starting.clone()
                    },
                    accepts: parameter.accepts.clone(),
                    summary: parameter.summary.clone(),
                    choices: if parameter.kind == ValueKind::Boolean {
                        vec!["true".to_owned(), "false".to_owned()]
                    } else {
                        parameter.choices.clone()
                    },
                    secret: parameter.secret,
                    ..FormField::default()
                }
            }
        }
    }

    fn record(&mut self, parameter: &ViewParameter, value: Option<PlainValue>) {
        match parameter.key.split_once('.').filter(|_| parameter.option) {
            Some((option, name)) => {
                let values = self.payload.options.entry(option.to_owned()).or_default();
                match value {
                    Some(value) => values.insert(name.to_owned(), value),
                    None => values.remove(name),
                };
                if values.is_empty() {
                    self.payload.options.remove(option);
                }
            }
            None => {
                match value {
                    Some(value) => self.payload.parameters.insert(parameter.key.clone(), value),
                    None => self.payload.parameters.remove(&parameter.key),
                };
            }
        }
    }

    /// A parameter's value as the operator reads it: the value set, else the starting one. A
    /// secret only says whether it was set.
    fn shown(&self, parameter: &ViewParameter) -> String {
        let set = self.set_value(&parameter.key);
        if parameter.secret {
            return if set.is_some() { "set" } else { "generated" }.to_owned();
        }
        set.map(plain_text)
            .or_else(|| parameter.starting.clone())
            .unwrap_or_default()
    }

    /// The value the payload sets for a parameter key, if any.
    fn set_value(&self, key: &str) -> Option<&PlainValue> {
        match key.split_once('.') {
            Some((option, name))
                if self
                    .parameter(key)
                    .is_some_and(|parameter| parameter.option) =>
            {
                self.payload
                    .options
                    .get(option)
                    .and_then(|values| values.get(name))
            }
            _ => self.payload.parameters.get(key),
        }
    }

    /// The total context while it follows, or once cleared: the capped total the shown estimate
    /// carries, else the server's derived total capped at the largest fit, else the starting value.
    fn following_total(&self) -> Option<String> {
        self.following
            .or_else(|| {
                let (_, estimate) = self.estimate.as_ref()?;
                capped_total(estimate).or(estimate.derived_total_context_tokens)
            })
            .map(|total| total.to_string())
            .or_else(|| {
                self.parameter(TOTAL_CONTEXT)
                    .and_then(|parameter| parameter.starting.clone())
            })
    }

    /// What the latest estimate says fits a parameter.
    fn hint(&self, key: &str) -> Option<FieldHint> {
        let (_, estimate) = self.estimate.as_ref()?;
        fit_hints(estimate).remove(key)
    }

    fn capabilities(&self) -> impl Iterator<Item = &ViewParameter> {
        self.view
            .parameters
            .iter()
            .filter(|parameter| parameter.option && !parameter.advanced)
    }

    /// The basic options, in catalog order.
    fn capability_keys(&self, defaults: &WizardDefaults) -> Vec<FieldKey> {
        self.capabilities()
            .filter(|parameter| !preanswered(defaults, parameter))
            .map(|parameter| FieldKey::Parameter(parameter.key.clone()))
            .collect()
    }

    /// Total context, parallel requests and context per request, as the console asks them, then
    /// the other basic engine parameters in schema order.
    fn context_keys(&self, defaults: &WizardDefaults) -> Vec<FieldKey> {
        let context = [TOTAL_CONTEXT, PARALLEL_REQUESTS, CONTEXT_PER_REQUEST]
            .into_iter()
            .filter_map(|key| self.parameter(key));
        let others = self.view.parameters.iter().filter(|parameter| {
            !parameter.option && !parameter.advanced && !is_context(&parameter.key)
        });
        context
            .chain(others)
            .filter(|parameter| !preanswered(defaults, parameter))
            .map(|parameter| FieldKey::Parameter(parameter.key.clone()))
            .collect()
    }

    /// The advanced engine parameters in schema order, then the advanced options, as the
    /// console's Performance & memory step asks them.
    fn performance(&self) -> impl Iterator<Item = &ViewParameter> {
        let engine = self.view.parameters.iter().filter(|parameter| {
            !parameter.option && parameter.advanced && !is_context(&parameter.key)
        });
        let options = self
            .view
            .parameters
            .iter()
            .filter(|parameter| parameter.option && parameter.advanced);
        engine.chain(options)
    }

    fn performance_keys(&self, defaults: &WizardDefaults) -> Vec<FieldKey> {
        self.performance()
            .filter(|parameter| !preanswered(defaults, parameter))
            .map(|parameter| FieldKey::Parameter(parameter.key.clone()))
            .collect()
    }

    /// The releases the shown estimate offers, when there is more than one.
    fn releases(&self) -> Option<Releases<'_>> {
        self.estimate
            .as_ref()
            .and_then(|(_, estimate)| Releases::of(estimate))
    }

    fn parameter(&self, key: &str) -> Option<&ViewParameter> {
        self.view
            .parameters
            .iter()
            .find(|parameter| parameter.key == key)
    }
}

/// The total a following total is capped at: the total context bound, such as the largest that
/// fits, when the derived total is above it.
fn capped_total(estimate: &EstimateLocalModelResourcesResponse) -> Option<u64> {
    match (
        estimate.derived_total_context_tokens,
        estimate.total_context_bound.as_ref(),
    ) {
        (Some(derived), Some(bound)) if derived > bound.tokens => Some(bound.tokens),
        _ => None,
    }
}

/// A value as the operator reads it.
pub(super) fn plain_text(value: &PlainValue) -> String {
    match value {
        PlainValue::Boolean(value) => value.to_string(),
        PlainValue::Number(value) => value.to_string(),
        PlainValue::Text(text) => text.clone(),
    }
}

/// The value a typed answer sets: none for an empty answer or the starting value, else the
/// value checked against the parameter's type, or why it does not fit that type.
fn answer(parameter: &ViewParameter, typed: &str) -> Result<Option<PlainValue>, String> {
    if typed.is_empty() {
        return Ok(None);
    }
    let value = PlainValue::Text(typed.to_owned())
        .typed(parameter.kind)
        .map(PlainValue::from)
        .map_err(|error| format!("{} {error}", parameter.name))?;
    // A total context that follows keeps a typed value even when it equals the starting one.
    if parameter.key != TOTAL_CONTEXT && Some(plain_text(&value)) == parameter.starting {
        return Ok(None);
    }
    Ok(Some(value))
}

/// Whether an override on the command line answers the parameter.
fn preanswered(defaults: &WizardDefaults, parameter: &ViewParameter) -> bool {
    defaults.settings.iter().any(|setting| {
        setting
            .key
            .strip_prefix("option.")
            .filter(|_| parameter.option)
            .unwrap_or(&setting.key)
            == parameter.key
    })
}

/// The parameters of the context fields the Context step asks first.
fn is_context(key: &str) -> bool {
    [PARALLEL_REQUESTS, CONTEXT_PER_REQUEST, TOTAL_CONTEXT].contains(&key)
}
