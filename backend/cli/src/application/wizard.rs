//! Deploys one catalog application step by step on a terminal, asking what the console's app
//! deploy dialog asks, in the same order and with the same fields in each step.
//!
//! The application is picked from the catalog unless named; then each step is one form: the
//! inference route to link, the machine, the basic settings, the advanced settings and storage
//! when asked for, and the deployment name above a summary of what will be deployed. A setting
//! another one switches off is left out until it is switched on. What the operator named on the
//! command line is not asked. Values are typed here and checked by the server when the deployment
//! is created; a refusal returns to the last step with the server's reason. Secrets are typed
//! masked and never shown.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::bail;
use dotcore_catalog::{
    parameter_groups::enabled_parameters,
    typed_parameters::{canonical_text, is_secret},
};
use dotcore_proto::dotcore::{
    application::v1::ApplicationDeployment,
    catalog::v1::{
        Application, ParameterDefinition, ParameterGroup, ParameterValue, ParameterVisibility,
        StoragePlacement, parameter_definition,
    },
};
use tonic::Code;

use super::{
    payload::{AppPayload, StorageChoice, create_request, placement_word, storage_choices},
    selection::{AppTarget, Choices, Selection, chat_routes, select, takes_route},
    site::AppSite,
};
use crate::{
    deploy::{PlainValue, Setting, parameter_accepts, parameter_kind, parameter_value},
    management::{DeploymentGroup, call_failed, single_line},
    parameters::SECRET_MASK,
    terminal::{
        Footer, FormAnswer, FormField, FormPrompt, FormSession, Message, PromptError, SelectItem,
        SelectPrompt, Terminal,
    },
};

/// The answer of the advanced settings field that adds the Advanced step.
const YES: &str = "yes";

/// The answer of the advanced settings field that leaves the Advanced step out.
const NO: &str = "no";

/// The inference route choice that links none.
const NO_ROUTE: &str = "No inference route";

/// What the operator named on the command line, which the wizard takes without asking.
#[derive(Clone, Debug, Default)]
pub(super) struct WizardDefaults {
    /// Catalog application reference; picked from the catalog when absent.
    pub(super) application: Option<String>,

    /// Node reference.
    pub(super) node: Option<String>,

    /// Execution target reference on the node.
    pub(super) target: Option<String>,

    /// Name of the inference route to link.
    pub(super) route: Option<String>,

    /// Display name of the deployment.
    pub(super) name: Option<String>,

    /// Parameter and storage overrides, each answering its field.
    pub(super) settings: Vec<Setting>,
}

/// Walks the operator through the steps on `terminal` and creates the deployment they review,
/// returning it with the name it was deployed under. Cancelling at any step creates nothing.
pub(super) async fn run(
    site: &dyn AppSite,
    terminal: &mut dyn Terminal,
    defaults: WizardDefaults,
) -> anyhow::Result<ApplicationDeployment> {
    let application = match &defaults.application {
        Some(reference) => reference.clone(),
        None => choose_application(site, terminal).await?,
    };
    let selection = select(
        site,
        &Choices {
            application: &application,
            node: defaults.node.as_deref(),
            target: defaults.target.as_deref(),
            route: defaults.route.as_deref(),
        },
    )
    .await?;
    let preset = AppPayload::from_settings(&selection.application, &defaults.settings)?;
    let mut wizard = Wizard {
        site,
        terminal,
        draft: Draft::new(selection, &defaults, &preset),
        refusal: None,
    };

    // The steps shown change with the answers, so the wizard keeps its step, not its position.
    let mut step = wizard.draft.form_steps()[0];
    loop {
        let steps = wizard.draft.form_steps();
        if !steps.contains(&step) {
            step = next_step(&steps, step);
        }
        match wizard.form(step)? {
            FormAnswer::Back => match steps.iter().rev().find(|shown| **shown < step) {
                Some(previous) => step = *previous,
                None => return Err(PromptError::Cancelled.into()),
            },
            FormAnswer::Next if step == Step::Deploy => match wizard.create().await? {
                Created::Deployed(deployment) => {
                    return Ok(*deployment);
                }
                Created::Refused => {}
                Created::Reopen(reopened) => step = reopened,
            },
            FormAnswer::Next => {
                wizard.summarize(step)?;
                step = next_step(&wizard.draft.form_steps(), step);
            }
        }
    }
}

/// The first shown step after `step`; Deploy always comes last.
fn next_step(steps: &[Step], step: Step) -> Step {
    steps
        .iter()
        .copied()
        .find(|shown| *shown > step)
        .unwrap_or(Step::Deploy)
}

// The console's twin is `APPLICATION_DEPLOY_STEPS` in
// `frontend/src/features/applications/deploy/application-deploy-dialog.tsx`; `backend/AGENTS.md`
// ("CLI code") keeps the two aligned. Deliberate terminal differences, which are not drift:
// - The application is picked from a list first when not named; the console opens the dialog
//   from a catalog application.
// - Advanced settings is the last field of the last basic step shown, not a checkbox on every
//   step; with no basic step to show, Settings holds only that field.
// - The machine question is skipped with one machine, even with advanced settings on.
// - Machines that can take the application, and the default, come from the server, whose order
//   can differ from the console's default; the machine shows no detail box.
// - Groups show as a heading above their first field.
// - Secrets are typed masked and shown masked in the summary.
// - A refused deployment returns to Deploy with the server's reason; a machine or route gone
//   since it was chosen returns to its step.
// - After Deploy, the wizard waits for the deployment to run or fail, as `deploy --wait` does,
//   showing its start steps; the console dialog closes after create and its inspector shows the
//   step bar.
/// One step of the wizard, in the console's order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Step {
    Route,
    Machine,
    Settings,
    Advanced,
    Deploy,
}

impl Step {
    fn title(self) -> &'static str {
        match self {
            Self::Route => "Inference route",
            Self::Machine => "Machine",
            Self::Settings => "Settings",
            Self::Advanced => "Advanced",
            Self::Deploy => "Deploy",
        }
    }
}

/// How a deploy attempt ended.
enum Created {
    /// The manager accepted the deployment.
    Deployed(Box<ApplicationDeployment>),

    /// The manager refused it; the reason shows at Deploy.
    Refused,

    /// A choice went stale since it was made; the step asking it opens again with the reason.
    Reopen(Step),
}

/// The wizard once the application is chosen.
struct Wizard<'a> {
    site: &'a dyn AppSite,
    terminal: &'a mut dyn Terminal,
    draft: Draft,

    /// Why the manager refused the last deployment, shown at Deploy until it is deployed.
    refusal: Option<String>,
}

impl Wizard<'_> {
    /// Shows one step as a form until the operator finishes it or goes back, keeping what they
    /// typed either way.
    fn form(&mut self, step: Step) -> anyhow::Result<FormAnswer> {
        let steps = self.draft.form_steps();
        let (keys, fields) = self.draft.fields(step);
        let mut prompt = FormPrompt {
            title: step.title().to_owned(),
            current: steps.iter().position(|shown| *shown == step).unwrap_or(0),
            steps: steps.iter().map(|step| step.title().to_owned()).collect(),
            fields,
            notes: self.notes(step),
            action: (step == Step::Deploy).then(|| "Deploy".to_owned()),
            can_go_back: true,
        };
        let mut session = DraftSession {
            draft: &self.draft,
            keys: &keys,
        };
        session.edited(&mut prompt.fields);
        let answer = self.terminal.form(&mut prompt, &mut session)?;
        self.draft.take(&keys, &prompt.fields);
        Ok(answer)
    }

    /// Checks that the chosen machine and route still stand, then creates the deployment, or
    /// keeps why the manager refused it.
    async fn create(&mut self) -> anyhow::Result<Created> {
        let name = self.draft.name();
        let failed = |action: &str| call_failed(DeploymentGroup::Application, action.to_owned());

        let offered = self
            .site
            .application_targets(self.draft.selection.application.application_id.clone())
            .await
            .map_err(failed("check the machine before deploying"))?;
        let target = self.draft.target().clone();
        if !offered
            .iter()
            .any(|option| option.target.as_ref() == Some(&target.placement))
        {
            self.draft.machines.retain(|machine| {
                offered
                    .iter()
                    .any(|option| option.target.as_ref() == Some(&machine.placement))
            });
            if self.draft.machines.is_empty() || self.draft.machine_named {
                bail!(
                    "{} can no longer take {name}; see `dotc node list`",
                    machine_label(&target)
                );
            }
            self.draft.machine = 0;
            self.draft.machine_error = Some(format!(
                "{} can no longer take this deployment. Choose another machine.",
                machine_label(&target)
            ));
            return Ok(Created::Reopen(Step::Machine));
        }

        if let Some(linked) = self.draft.route {
            let routes = self
                .site
                .list_routes()
                .await
                .map_err(failed("check the inference route before deploying"))?;
            let current = &self.draft.selection.routes[linked];
            match routes
                .iter()
                .filter_map(|view| view.route.as_ref())
                .find(|route| route.inference_route_id == current.route_id)
            {
                Some(route) => self.draft.selection.routes[linked].generation = route.generation,
                None if self.draft.route_named => {
                    bail!("the inference route {} no longer exists", current.name)
                }
                None => {
                    self.draft.route_error = Some(format!(
                        "The inference route {} no longer exists. Select another route or no \
                         route.",
                        current.name
                    ));
                    self.draft.route = None;
                    self.draft.selection.routes = chat_routes(routes);
                    return Ok(Created::Reopen(Step::Route));
                }
            }
        }

        let mut selection = self.draft.selection.clone();
        selection.target = target;
        selection.route = self
            .draft
            .route
            .map(|index| self.draft.selection.routes[index].clone());
        match self
            .site
            .create(create_request(&selection, &self.draft.payload()?))
            .await
        {
            Ok(deployment) => {
                self.summarize(Step::Deploy)?;
                Ok(Created::Deployed(Box::new(deployment)))
            }
            Err(status)
                if matches!(
                    status.code(),
                    Code::InvalidArgument
                        | Code::FailedPrecondition
                        | Code::Aborted
                        | Code::AlreadyExists
                ) =>
            {
                self.refusal = Some(format!(
                    "The manager refused the deployment: {}",
                    status.message()
                ));
                Ok(Created::Refused)
            }
            Err(status) => Err(failed(&format!("deploy {name}"))(status).into()),
        }
    }

    /// The lines under a step's fields: why a machine or route picked before can no longer be
    /// used, and at Deploy what will be deployed and a refusal.
    fn notes(&self, step: Step) -> Vec<Message> {
        match step {
            Step::Machine => {
                let mut notes: Vec<Message> = self
                    .draft
                    .selection
                    .unavailable
                    .iter()
                    .map(|target| {
                        Message::Hint(format!(
                            "{} can't take this application right now.",
                            machine_label(target)
                        ))
                    })
                    .collect();
                notes.extend(self.draft.machine_error.clone().map(Message::Error));
                return notes;
            }
            Step::Route => {
                // The console warns on a disabled or unserved route without blocking the link.
                let mut notes: Vec<Message> = self
                    .draft
                    .selection
                    .routes
                    .iter()
                    .filter_map(|route| {
                        if !route.enabled {
                            Some(format!(
                                "{} is disabled: the application deploys with the link, but its \
                                 inference requests fail until the route is enabled.",
                                route.name
                            ))
                        } else if !route.available {
                            Some(format!(
                                "No model serves {} right now: the application deploys with the \
                                 link, but its inference requests fail until a route member is \
                                 ready.",
                                route.name
                            ))
                        } else {
                            None
                        }
                    })
                    .map(Message::Warning)
                    .collect();
                notes.extend(self.draft.route_error.clone().map(Message::Error));
                return notes;
            }
            Step::Deploy => {}
            Step::Settings | Step::Advanced => return Vec::new(),
        }
        let mut notes = vec![Message::KeyValues(self.draft.review_facts())];
        notes.extend(
            self.draft
                .selection
                .defaults
                .warning
                .clone()
                .map(Message::Warning),
        );
        notes.extend(self.refusal.clone().map(Message::Error));
        notes
    }

    /// Shows a finished step as one line.
    fn summarize(&mut self, step: Step) -> Result<(), PromptError> {
        let summary = self.draft.summary(step);
        self.terminal
            .prompt_context(&Message::Success(format!("{}: {summary}", step.title())))
    }
}

/// What one field of a form sets.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Key {
    Route,
    Machine,
    Parameter(String),
    Storage(String),
    Advanced,
    Name,
}

/// The deployment as the operator builds it: every choice and value as typed so far, kept across
/// steps and when going back.
struct Draft {
    selection: Selection,

    /// The machines the operator can pick from.
    machines: Vec<AppTarget>,

    /// The picked machine, an index into `machines`.
    machine: usize,

    /// Whether the machine was named on the command line.
    machine_named: bool,

    /// Why the machine picked before can no longer be used, shown on its step until it is
    /// answered again.
    machine_error: Option<String>,

    /// The linked route, an index into the selection's routes.
    route: Option<usize>,

    /// Whether the route was named on the command line.
    route_named: bool,

    /// Why the route linked before can no longer be used, shown on its step until it is answered
    /// again.
    route_error: Option<String>,

    /// Each parameter's value as typed, starting at its default; empty for a secret left to be
    /// generated.
    values: BTreeMap<String, String>,

    /// Each storage choice's placement word, starting at its first placement.
    storage: BTreeMap<String, String>,

    /// The parameters and storage choices named on the command line, which are not asked.
    preset: BTreeSet<String>,

    /// Whether the Advanced step is asked.
    advanced: bool,

    /// The deployment name as typed; empty takes the application's name.
    name: String,

    /// Whether the name was named on the command line.
    name_named: bool,
}

impl Draft {
    /// The draft of an untouched deployment of the selection, with what the command line named.
    fn new(selection: Selection, defaults: &WizardDefaults, preset: &AppPayload) -> Self {
        // A named target fixes the machine; a named node narrows the choice to its targets.
        let machines: Vec<AppTarget> = if defaults.target.is_some() {
            vec![selection.target.clone()]
        } else if defaults.node.is_some() {
            selection
                .targets
                .iter()
                .filter(|target| {
                    target.placement.site_node_id == selection.target.placement.site_node_id
                })
                .cloned()
                .collect()
        } else {
            selection.targets.clone()
        };
        let machine_named =
            defaults.target.is_some() || (defaults.node.is_some() && machines.len() == 1);
        let route = selection.route.as_ref().and_then(|linked| {
            selection
                .routes
                .iter()
                .position(|route| route.route_id == linked.route_id)
        });
        let mut values: BTreeMap<String, String> = definitions(&selection.application)
            .iter()
            .map(|definition| {
                (
                    definition.parameter_id.clone(),
                    selection
                        .parameter_default(definition)
                        .map(|value| canonical_text(&value))
                        .unwrap_or_default(),
                )
            })
            .collect();
        let mut keys = BTreeSet::new();
        for value in &preset.parameters {
            if let Some(set) = &value.value {
                values.insert(value.parameter_id.clone(), canonical_text(set));
                keys.insert(value.parameter_id.clone());
            }
        }
        let mut storage: BTreeMap<String, String> = storage_choices(&selection.application)
            .iter()
            .map(|choice| {
                (
                    choice.key(),
                    choice
                        .binding
                        .placements()
                        .next()
                        .map(placement_word)
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect();
        for choice in &preset.storage {
            let key = format!("{}.{}", choice.service_name, choice.binding_name);
            storage.insert(key.clone(), placement_word(choice.placement()).to_owned());
            keys.insert(storage_key(&key));
        }
        Self {
            machine: 0,
            machine_named,
            machine_error: None,
            route,
            route_named: defaults.route.is_some(),
            route_error: None,
            values,
            storage,
            preset: keys,
            advanced: false,
            name: defaults.name.clone().unwrap_or_default(),
            name_named: defaults.name.is_some(),
            machines,
            selection,
        }
    }

    /// The steps asked as forms, in order, each only with a field to ask: Settings also holds
    /// the advanced settings question when no basic step comes before it, and Advanced is asked
    /// only when asked for.
    fn form_steps(&self) -> Vec<Step> {
        let mut steps: Vec<Step> = [Step::Route, Step::Machine, Step::Settings]
            .into_iter()
            .filter(|step| self.shows(*step))
            .collect();
        if steps.is_empty() && self.offers_advanced() {
            steps.push(Step::Settings);
        }
        if self.advanced && self.offers_advanced() {
            steps.push(Step::Advanced);
        }
        steps.push(Step::Deploy);
        steps
    }

    /// A step's fields and what each sets: its own fields, with the advanced settings question
    /// ending the last basic step.
    fn fields(&self, step: Step) -> (Vec<Key>, Vec<FormField>) {
        let mut keys = self.own_fields(step);
        let last_basic = self
            .form_steps()
            .into_iter()
            .rfind(|shown| *shown < Step::Advanced);
        if self.offers_advanced() && last_basic == Some(step) {
            keys.push(Key::Advanced);
        }
        let fields = keys.iter().map(|key| self.field(key)).collect();
        (keys, fields)
    }

    /// What a step asks on its own, leaving out what the command line named.
    fn own_fields(&self, step: Step) -> Vec<Key> {
        match step {
            Step::Route => {
                if takes_route(&self.selection.application) && !self.route_named {
                    vec![Key::Route]
                } else {
                    Vec::new()
                }
            }
            Step::Machine => {
                // A machine gone since it was picked keeps the step shown with the reason.
                if (self.machines.len() > 1 || self.machine_error.is_some()) && !self.machine_named
                {
                    vec![Key::Machine]
                } else {
                    Vec::new()
                }
            }
            Step::Settings => self.parameter_keys(false),
            Step::Advanced => {
                let mut keys = self.parameter_keys(true);
                keys.extend(
                    storage_choices(&self.selection.application)
                        .iter()
                        .map(StorageChoice::key)
                        .filter(|key| !self.preset.contains(&storage_key(key)))
                        .map(Key::Storage),
                );
                keys
            }
            Step::Deploy => {
                if self.name_named {
                    Vec::new()
                } else {
                    vec![Key::Name]
                }
            }
        }
    }

    /// The basic or advanced parameters not named on the command line, in declaration order.
    fn parameter_keys(&self, advanced: bool) -> Vec<Key> {
        definitions(&self.selection.application)
            .iter()
            .filter(|definition| {
                (definition.visibility() == ParameterVisibility::Advanced) == advanced
                    && !self.preset.contains(&definition.parameter_id)
            })
            .map(|definition| Key::Parameter(definition.parameter_id.clone()))
            .collect()
    }

    /// Whether the Advanced step would ask anything.
    fn offers_advanced(&self) -> bool {
        self.shows(Step::Advanced)
    }

    /// Whether a step has a field to show: one that isn't a parameter switched off.
    fn shows(&self, step: Step) -> bool {
        let enabled = self.enabled(None);
        self.own_fields(step)
            .iter()
            .any(|key| !matches!(key, Key::Parameter(id) if !enabled.contains(id)))
    }

    /// The form field of one key, holding the draft's value.
    fn field(&self, key: &Key) -> FormField {
        match key {
            Key::Route => FormField {
                label: "Inference route".to_owned(),
                value: self.route.map_or_else(
                    || NO_ROUTE.to_owned(),
                    |index| self.selection.routes[index].name.clone(),
                ),
                summary: "Optional. A linked route passes its current name to the application."
                    .to_owned(),
                choices: std::iter::once(NO_ROUTE.to_owned())
                    .chain(self.selection.routes.iter().map(|route| route.name.clone()))
                    .collect(),
                ..FormField::default()
            },
            Key::Machine => FormField {
                label: "Machine".to_owned(),
                value: machine_label(self.target()),
                choices: self.machines.iter().map(machine_label).collect(),
                ..FormField::default()
            },
            Key::Parameter(id) => {
                let definition = self.definition(id);
                FormField {
                    label: label(definition),
                    value: self.values.get(id).cloned().unwrap_or_default(),
                    placeholder: is_secret(definition).then(|| "generated".to_owned()),
                    accepts: match &definition.parameter_type {
                        Some(
                            parameter_definition::ParameterType::Boolean(_)
                            | parameter_definition::ParameterType::StringEnum(_),
                        ) => String::new(),
                        _ => parameter_accepts(definition),
                    },
                    summary: definition.summary.clone(),
                    choices: match &definition.parameter_type {
                        Some(parameter_definition::ParameterType::Boolean(_)) => {
                            vec!["true".to_owned(), "false".to_owned()]
                        }
                        Some(parameter_definition::ParameterType::StringEnum(schema)) => {
                            schema.values.clone()
                        }
                        _ => Vec::new(),
                    },
                    secret: is_secret(definition),
                    ..FormField::default()
                }
            }
            Key::Storage(key) => {
                let choice = self.storage_choice(key);
                FormField {
                    label: if choice.binding.display_name.is_empty() {
                        choice.binding.binding_name.clone()
                    } else {
                        choice.binding.display_name.clone()
                    },
                    value: placement_label(&self.storage[key]).to_owned(),
                    summary: choice.binding.description.clone(),
                    choices: choice
                        .binding
                        .placements()
                        .map(|placement| placement_label(placement_word(placement)).to_owned())
                        .collect(),
                    ..FormField::default()
                }
            }
            Key::Advanced => FormField {
                label: "Advanced settings".to_owned(),
                value: if self.advanced { YES } else { NO }.to_owned(),
                summary: "Adds the advanced settings and storage choices.".to_owned(),
                choices: vec![NO.to_owned(), YES.to_owned()],
                ..FormField::default()
            },
            Key::Name => FormField {
                label: "Deployment name".to_owned(),
                value: self.name.clone(),
                placeholder: Some(self.selection.application.display_name.clone()),
                ..FormField::default()
            },
        }
    }

    /// The name of the group a parameter belongs to, when it has one with a name.
    fn group_name(&self, definition: &ParameterDefinition) -> Option<String> {
        let group_id = definition.group_id.as_deref()?;
        groups(&self.selection.application)
            .iter()
            .find(|group| group.group_id == group_id)
            .map(|group| group.display_name.clone())
            .filter(|name| !name.is_empty())
    }

    /// Takes the fields' values into the draft.
    fn take(&mut self, keys: &[Key], fields: &[FormField]) {
        for (key, field) in keys.iter().zip(fields) {
            match key {
                Key::Route => {
                    self.route = self
                        .selection
                        .routes
                        .iter()
                        .position(|route| route.name == field.value);
                    self.route_error = None;
                }
                Key::Machine => {
                    if let Some(index) = self
                        .machines
                        .iter()
                        .position(|machine| machine_label(machine) == field.value)
                    {
                        self.machine = index;
                    }
                    self.machine_error = None;
                }
                Key::Parameter(id) => {
                    self.values.insert(id.clone(), field.value.clone());
                }
                Key::Storage(key) => {
                    let word = placement_word_of(&field.value).to_owned();
                    self.storage.insert(key.clone(), word);
                }
                Key::Advanced => self.advanced = field.value == YES,
                Key::Name => self.name = field.value.trim().to_owned(),
            }
        }
    }

    /// The picked machine.
    fn target(&self) -> &AppTarget {
        &self.machines[self.machine.min(self.machines.len() - 1)]
    }

    /// The name the deployment is created under.
    fn name(&self) -> String {
        if self.name.is_empty() {
            self.selection.application.display_name.clone()
        } else {
            self.name.clone()
        }
    }

    /// The payload the deployment is created from: like the console, only the parameters
    /// switched on whose value differs from their default, secrets only when typed, storage
    /// placements other than the first, and nothing advanced unless the Advanced step is asked
    /// or the command line named it.
    fn payload(&self) -> anyhow::Result<AppPayload> {
        let definitions = definitions(&self.selection.application);
        let enabled = self.enabled(None);
        let mut payload = AppPayload {
            name: Some(self.name()),
            ..AppPayload::default()
        };
        for definition in definitions {
            let id = &definition.parameter_id;
            let advanced = definition.visibility() == ParameterVisibility::Advanced;
            if !enabled.contains(id.as_str())
                || (advanced && !self.advanced && !self.preset.contains(id))
            {
                continue;
            }
            let text = self.values.get(id).map(String::as_str).unwrap_or_default();
            let default = self
                .selection
                .parameter_default(definition)
                .map(|value| canonical_text(&value));
            if text.is_empty() || Some(text) == default.as_deref() {
                continue;
            }
            payload.set_parameter(parameter_value(
                definitions,
                id,
                &PlainValue::Text(text.to_owned()),
            )?);
        }
        for choice in storage_choices(&self.selection.application) {
            let key = choice.key();
            if !self.advanced && !self.preset.contains(&storage_key(&key)) {
                continue;
            }
            let first = choice.binding.placements().next();
            let picked = choice
                .binding
                .placements()
                .find(|placement| placement_word(*placement) == self.storage[&key]);
            if let Some(placement) = picked.filter(|picked| Some(*picked) != first) {
                payload.set_storage(
                    dotcore_proto::dotcore::application::v1::ApplicationStorageChoice {
                        service_name: choice.service.to_owned(),
                        binding_name: choice.binding.binding_name.clone(),
                        placement: placement as i32,
                    },
                );
            }
        }
        Ok(payload)
    }

    /// The parameters switched on by the draft's values, overlaid with `fields` of a form being
    /// edited. Without a value for a switch, every parameter counts as on.
    fn enabled(&self, editing: Option<(&[Key], &[FormField])>) -> BTreeSet<String> {
        let definitions = definitions(&self.selection.application);
        let mut texts = self.values.clone();
        let mut advanced = self.advanced;
        if let Some((keys, fields)) = editing {
            for (key, field) in keys.iter().zip(fields) {
                match key {
                    Key::Parameter(id) => {
                        texts.insert(id.clone(), field.value.clone());
                    }
                    Key::Advanced => advanced = field.value == YES,
                    _ => {}
                }
            }
        }
        // Without the Advanced step, advanced values the command line didn't name take their
        // defaults, as they are sent, so a switch among them decides with the value sent.
        if !advanced {
            for definition in definitions {
                if definition.visibility() == ParameterVisibility::Advanced
                    && !self.preset.contains(&definition.parameter_id)
                {
                    texts.insert(
                        definition.parameter_id.clone(),
                        self.selection
                            .parameter_default(definition)
                            .map(|value| canonical_text(&value))
                            .unwrap_or_default(),
                    );
                }
            }
        }
        let values: Vec<ParameterValue> = definitions
            .iter()
            .filter_map(|definition| {
                let text = texts.get(&definition.parameter_id)?;
                parameter_value(
                    definitions,
                    &definition.parameter_id,
                    &PlainValue::Text(text.clone()),
                )
                .ok()
            })
            .collect();
        match enabled_parameters(definitions, groups(&self.selection.application), &values) {
            Some(enabled) => enabled.into_iter().map(str::to_owned).collect(),
            None => definitions
                .iter()
                .map(|definition| definition.parameter_id.clone())
                .collect(),
        }
    }

    /// The facts Deploy shows, as the console's summary: the route, the machine and its GPU
    /// devices, then each value and storage placement the deployment changes.
    fn review_facts(&self) -> Vec<(String, String)> {
        let mut facts = Vec::new();
        if takes_route(&self.selection.application) {
            facts.push((
                "Inference route".to_owned(),
                self.route.map_or_else(
                    || "None".to_owned(),
                    |index| single_line(&self.selection.routes[index].name),
                ),
            ));
        }
        let target = self.target();
        facts.push(("Machine".to_owned(), single_line(&machine_label(target))));
        facts.push((
            "GPU devices".to_owned(),
            if target.devices.is_empty() {
                "none".to_owned()
            } else {
                single_line(&target.devices.join(", "))
            },
        ));
        if let Ok(payload) = self.payload() {
            facts.extend(self.changes(&payload));
        }
        facts
    }

    /// Each value and storage placement the payload changes, labeled as its field.
    fn changes(&self, payload: &AppPayload) -> Vec<(String, String)> {
        let mut changes: Vec<(String, String)> = payload
            .parameters
            .iter()
            .map(|value| {
                let definition = self.definition(&value.parameter_id);
                let shown = match &value.value {
                    _ if is_secret(definition) => SECRET_MASK.to_owned(),
                    Some(dotcore_proto::dotcore::catalog::v1::parameter_value::Value::Boolean(
                        on,
                    )) => if *on { "Enabled" } else { "Disabled" }.to_owned(),
                    Some(value) => single_line(&canonical_text(value)),
                    None => String::new(),
                };
                (single_line(&label(definition)), shown)
            })
            .collect();
        changes.extend(payload.storage.iter().map(|choice| {
            let key = format!("{}.{}", choice.service_name, choice.binding_name);
            (
                single_line(&self.field(&Key::Storage(key)).label),
                placement_label(placement_word(choice.placement())).to_owned(),
            )
        }));
        changes
    }

    /// One step's summary line.
    fn summary(&self, step: Step) -> String {
        match step {
            Step::Route => self.route.map_or_else(
                || "none".to_owned(),
                |index| single_line(&self.selection.routes[index].name),
            ),
            Step::Machine => single_line(&machine_label(self.target())),
            Step::Settings | Step::Advanced => {
                let advanced = step == Step::Advanced;
                let changes = self
                    .payload()
                    .map(|payload| {
                        let shown = AppPayload {
                            parameters: payload
                                .parameters
                                .into_iter()
                                .filter(|value| {
                                    (self.definition(&value.parameter_id).visibility()
                                        == ParameterVisibility::Advanced)
                                        == advanced
                                })
                                .collect(),
                            storage: if advanced {
                                payload.storage
                            } else {
                                Vec::new()
                            },
                            name: None,
                        };
                        self.changes(&shown)
                    })
                    .unwrap_or_default();
                if changes.is_empty() {
                    "defaults".to_owned()
                } else {
                    changes
                        .into_iter()
                        .map(|(label, value)| format!("{label} {value}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            }
            Step::Deploy => single_line(&self.name()),
        }
    }

    fn definition(&self, id: &str) -> &ParameterDefinition {
        definitions(&self.selection.application)
            .iter()
            .find(|definition| definition.parameter_id == id)
            .expect("the draft's parameters are the application's")
    }

    fn storage_choice(&self, key: &str) -> StorageChoice<'_> {
        storage_choices(&self.selection.application)
            .into_iter()
            .find(|choice| choice.key() == key)
            .expect("the draft's storage choices are the application's")
    }
}

/// The open form's side of the draft: it checks each typed value against its parameter's type
/// and shows only the parameters switched on.
struct DraftSession<'a> {
    draft: &'a Draft,
    keys: &'a [Key],
}

impl FormSession for DraftSession<'_> {
    fn edited(&mut self, fields: &mut [FormField]) {
        let enabled = self.draft.enabled(Some((self.keys, fields)));
        let mut headed = BTreeSet::new();
        for (key, field) in self.keys.iter().zip(fields.iter_mut()) {
            let Key::Parameter(id) = key else {
                continue;
            };
            let definition = self.draft.definition(id);
            field.hidden = !enabled.contains(id);
            // A group's name heads the first of its fields the form shows.
            let group = definition.group_id.clone();
            field.heading = None;
            if !field.hidden
                && let Some(group) = group
                && headed.insert(group)
            {
                field.heading = self.draft.group_name(definition);
            }
            field.error = (!field.value.is_empty() && field.choices.is_empty())
                .then(|| {
                    PlainValue::Text(field.value.clone())
                        .typed(parameter_kind(definition))
                        .err()
                        .map(|expected| format!("{} {expected}", label(definition)))
                })
                .flatten();
        }
    }

    fn refresh(&mut self, _fields: &mut [FormField], _wait: bool) -> bool {
        false
    }

    fn pending(&self) -> bool {
        false
    }

    fn footer(&self) -> Option<Footer> {
        None
    }
}

/// The catalog application the operator picks, by ID: the only one, or one of the list.
async fn choose_application(
    site: &dyn AppSite,
    terminal: &mut dyn Terminal,
) -> anyhow::Result<String> {
    let applications = site.list_applications().await.map_err(call_failed(
        DeploymentGroup::Application,
        "read the application catalog",
    ))?;
    match applications.as_slice() {
        [] => bail!("the site's catalog has no application to deploy"),
        [application] => Ok(application.application_id.clone()),
        applications => {
            let items = applications.iter().map(|application: &Application| {
                SelectItem::new(application.display_name.clone())
                    .with_description(application.application_id.clone())
            });
            let index = terminal.select(&SelectPrompt::new("Application", items))?;
            Ok(applications[index].application_id.clone())
        }
    }
}

/// A machine as the operator picks it: its node and target.
fn machine_label(target: &AppTarget) -> String {
    format!("{} · {}", target.node_name, target.target_name)
}

/// A parameter's label: its display name, else its ID.
fn label(definition: &ParameterDefinition) -> String {
    if definition.display_name.is_empty() {
        definition.parameter_id.clone()
    } else {
        definition.display_name.clone()
    }
}

/// The console's words for a storage placement.
fn placement_label(word: &str) -> &str {
    if word == placement_word(StoragePlacement::Application) {
        "Shared by the app"
    } else if word == placement_word(StoragePlacement::Deployment) {
        "This deployment"
    } else {
        word
    }
}

/// The placement word of a storage choice label.
fn placement_word_of(label: &str) -> &str {
    match label {
        "Shared by the app" => placement_word(StoragePlacement::Application),
        "This deployment" => placement_word(StoragePlacement::Deployment),
        word => word,
    }
}

/// How the preset keys name a storage choice, apart from parameter IDs.
fn storage_key(key: &str) -> String {
    format!("{}{key}", super::payload::STORAGE_PREFIX)
}

fn definitions(application: &Application) -> &[ParameterDefinition] {
    application
        .graph
        .as_ref()
        .map(|graph| graph.parameters.as_slice())
        .unwrap_or_default()
}

fn groups(application: &Application) -> &[ParameterGroup] {
    application
        .graph
        .as_ref()
        .map(|graph| graph.parameter_groups.as_slice())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
