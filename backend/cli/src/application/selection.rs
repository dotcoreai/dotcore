//! What one application deployment runs and where: the catalog application, the target it is
//! placed on, and the inference route it links, resolved from the operator's references.
//!
//! The site manager says which targets can take the application now and which is best; the
//! selection names them and narrows them to the node or target the operator named, and links a
//! route only when one is named. Routes are named by their name, and only routes serving chat can
//! be linked.

use anyhow::bail;
use dotcore_catalog::typed_parameters::default_value;
use dotcore_proto::dotcore::{
    application::v1::GetApplicationDeploymentDefaultsResponse,
    catalog::v1::{
        Application, InferenceRequestKind, ParameterDefinition, application_deployment_input,
        parameter_value::Value,
    },
    deployment::v1::ExactPlacement,
    inference::v1::InferenceRouteView,
    site::v1::ExecutionTargetWorkloadKind,
};

use super::site::AppSite;
use crate::{
    management::{DeploymentGroup, NodeNames, call_failed},
    reference::{Referable, ReferenceKind, resolve},
};

/// The operator's references, each left to the site's default when absent.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Choices<'a> {
    /// Catalog application reference.
    pub(super) application: &'a str,

    /// Node reference.
    pub(super) node: Option<&'a str>,

    /// Execution target reference on the node.
    pub(super) target: Option<&'a str>,

    /// Name of the inference route to link.
    pub(super) route: Option<&'a str>,
}

/// One application resolved on the site, with the target and route it deploys with.
#[derive(Clone, Debug)]
pub(super) struct Selection {
    /// The catalog application.
    pub(super) application: Application,

    /// Defaults and warnings resolved by the apps controller for this deployment.
    pub(super) defaults: GetApplicationDeploymentDefaultsResponse,

    /// The target the deployment is placed on.
    pub(super) target: AppTarget,

    /// Every target that can take the application now, the site's best first.
    pub(super) targets: Vec<AppTarget>,

    /// The site's other application targets, which can't take the application now.
    pub(super) unavailable: Vec<AppTarget>,

    /// The route the deployment links, when one is named.
    pub(super) route: Option<LinkedRoute>,

    /// Every route the application can link: the routes serving chat, when it takes one.
    pub(super) routes: Vec<LinkedRoute>,
}

impl Selection {
    /// The effective default, using the site's app-login default over the catalog value.
    pub(super) fn parameter_default(&self, definition: &ParameterDefinition) -> Option<Value> {
        self.defaults
            .login_default
            .as_ref()
            .filter(|login| login.parameter_id == definition.parameter_id)
            .and_then(|login| login.value.clone())
            .or_else(|| default_value(definition))
    }
}
/// One target that can take an application now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct AppTarget {
    /// Where the target is.
    pub(super) placement: ExactPlacement,

    /// The node's name, or its ID when unnamed.
    pub(super) node_name: String,

    /// The target's name, or its ID when unnamed.
    pub(super) target_name: String,

    /// The GPU devices configured on the target.
    pub(super) devices: Vec<String>,
}

/// One inference route an application can link, with the generation a link is checked against.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct LinkedRoute {
    /// Route ID the create request carries.
    pub(super) route_id: String,

    /// The name callers use, and operators name it by.
    pub(super) name: String,

    /// Generation the link expects; a route changed since fails the create.
    pub(super) generation: u64,

    /// Whether the route is enabled.
    pub(super) enabled: bool,

    /// Whether a member serves the route now.
    pub(super) available: bool,
}

/// Resolves the choices on the site: the application, the targets that can take it, and the
/// route to link.
pub(super) async fn select(site: &dyn AppSite, choices: &Choices<'_>) -> anyhow::Result<Selection> {
    let applications = site.list_applications().await.map_err(call_failed(
        DeploymentGroup::Application,
        "read the application catalog",
    ))?;
    let application = resolve(
        ReferenceKind::CatalogApplication,
        choices.application,
        &applications,
    )?
    .clone();

    let options = site
        .application_targets(application.application_id.clone())
        .await
        .map_err(call_failed(
            DeploymentGroup::Application,
            format!("read where {} can run", application.display_name),
        ))?;
    let configured = site.configured_targets().await.map_err(call_failed(
        DeploymentGroup::Application,
        "read the site's machines",
    ))?;
    let nodes = NodeNames::from_targets(&configured);
    let app_target = |placement: ExactPlacement| AppTarget {
        node_name: nodes.display(&placement.site_node_id).to_owned(),
        target_name: nodes
            .target_display(&placement.site_node_id, &placement.execution_target_id)
            .to_owned(),
        devices: configured
            .iter()
            .find(|target| {
                target.site_node_id == placement.site_node_id
                    && target.execution_target_id == placement.execution_target_id
            })
            .map(|target| target.accelerator_device_ids.clone())
            .unwrap_or_default(),
        placement,
    };
    let targets: Vec<AppTarget> = options
        .into_iter()
        .filter_map(|option| option.target)
        .map(app_target)
        .collect();
    let unavailable: Vec<AppTarget> = configured
        .iter()
        .filter(|target| target.workload_kind() == ExecutionTargetWorkloadKind::Application)
        .map(|target| ExactPlacement {
            site_node_id: target.site_node_id.clone(),
            execution_target_id: target.execution_target_id.clone(),
        })
        .filter(|placement| !targets.iter().any(|target| target.placement == *placement))
        .map(app_target)
        .collect();
    if targets.is_empty() {
        bail!(
            "no machine can take {} right now{}; see `dotc node list`",
            application.display_name,
            unavailable_suffix(&unavailable)
        );
    }
    let target = narrow(&targets, choices.node, choices.target).map_err(|error| {
        let named = choices.target.or(choices.node).unwrap_or_default();
        match resolve(ReferenceKind::ExecutionTarget, named, &unavailable) {
            Ok(target) => anyhow::anyhow!(
                "{} · {} can't take {} right now",
                target.node_name,
                target.target_name,
                application.display_name
            ),
            Err(_) => error,
        }
    })?;

    let routes = if takes_route(&application) || choices.route.is_some() {
        chat_routes(site.list_routes().await.map_err(call_failed(
            DeploymentGroup::Application,
            "read the inference routes",
        ))?)
    } else {
        Vec::new()
    };
    let route = choices
        .route
        .map(|reference| resolve(ReferenceKind::Route, reference, &routes).cloned())
        .transpose()?;

    let defaults = site
        .deployment_defaults(application.application_id.clone())
        .await
        .map_err(call_failed(
            DeploymentGroup::Application,
            "read application deployment defaults",
        ))?;

    Ok(Selection {
        application,
        defaults,
        target,
        targets,
        unavailable,
        route,
        routes,
    })
}

/// Whether the application passes a linked route's name to its configuration, so a deployment
/// may link one.
pub(super) fn takes_route(application: &Application) -> bool {
    application
        .graph
        .iter()
        .flat_map(|graph| &graph.services)
        .flat_map(|service| &service.configuration_bindings)
        .filter_map(|binding| binding.input.as_ref()?.kind.as_ref())
        .any(|kind| matches!(kind, application_deployment_input::Kind::InferenceRoute(_)))
}

/// The routes serving chat, the only ones an application can link, as the manager lists them.
pub(super) fn chat_routes(views: Vec<InferenceRouteView>) -> Vec<LinkedRoute> {
    views
        .into_iter()
        .filter(|view| {
            view.request_kinds
                .contains(&(InferenceRequestKind::Chat as i32))
        })
        .filter_map(|view| {
            let route = view.route?;
            Some(LinkedRoute {
                route_id: route.inference_route_id,
                name: route.name,
                generation: route.generation,
                enabled: route.enabled,
                available: view
                    .availability
                    .is_some_and(|availability| availability.available),
            })
        })
        .collect()
}

/// The other application targets, for an error saying none can take the application.
fn unavailable_suffix(unavailable: &[AppTarget]) -> String {
    if unavailable.is_empty() {
        return String::new();
    }
    let names = unavailable
        .iter()
        .map(|target| format!("{} · {}", target.node_name, target.target_name))
        .collect::<Vec<_>>();
    format!(" (unavailable: {})", names.join(", "))
}

/// The target the references name, else the site's best: the first target of the named node, or
/// the named target.
fn narrow(
    targets: &[AppTarget],
    node: Option<&str>,
    target: Option<&str>,
) -> anyhow::Result<AppTarget> {
    let mut candidates = targets.to_vec();
    if let Some(reference) = node {
        let mut nodes: Vec<Node> = Vec::new();
        for target in &candidates {
            if !nodes
                .iter()
                .any(|node| node.id == target.placement.site_node_id)
            {
                nodes.push(Node {
                    id: target.placement.site_node_id.clone(),
                    name: target.node_name.clone(),
                });
            }
        }
        let node = resolve(ReferenceKind::Node, reference, &nodes)?.id.clone();
        candidates.retain(|target| target.placement.site_node_id == node);
    }
    if let Some(reference) = target {
        let chosen = resolve(ReferenceKind::ExecutionTarget, reference, &candidates)?.clone();
        return Ok(chosen);
    }
    Ok(candidates.swap_remove(0))
}

/// A node as the operator names it.
struct Node {
    id: String,
    name: String,
}

impl Referable for Node {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl Referable for AppTarget {
    fn id(&self) -> &str {
        &self.placement.execution_target_id
    }

    fn name(&self) -> &str {
        &self.target_name
    }
}

impl Referable for LinkedRoute {
    // Routes are named by their name alone; the route ID only travels in the create request.
    fn id(&self) -> &str {
        &self.name
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl Referable for Application {
    fn id(&self) -> &str {
        &self.application_id
    }

    fn name(&self) -> &str {
        &self.display_name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_site_best_target_is_the_default_and_references_narrow_it() {
        let targets = [
            target("gpu2", "GPU 2", "gpu2-apps"),
            target("gpu1", "GPU 1", "gpu1-apps"),
            target("gpu1", "GPU 1", "gpu1-docker"),
        ];
        let chosen = |node: Option<&str>, target: Option<&str>| {
            narrow(&targets, node, target)
                .map(|target| target.placement.execution_target_id)
                .map_err(|error| error.to_string())
        };

        assert_eq!(chosen(None, None), Ok("gpu2-apps".to_owned()));
        assert_eq!(chosen(Some("gpu1"), None), Ok("gpu1-apps".to_owned()));
        assert_eq!(
            chosen(Some("gpu1"), Some("docker")),
            Ok("gpu1-docker".to_owned())
        );
        assert_eq!(
            chosen(Some("gpu3"), None),
            Err("no node matches \"gpu3\"; known nodes: gpu2 (GPU 2), gpu1 (GPU 1)".to_owned())
        );
    }

    fn target(node: &str, node_name: &str, id: &str) -> AppTarget {
        AppTarget {
            placement: ExactPlacement {
                site_node_id: node.to_owned(),
                execution_target_id: id.to_owned(),
            },
            node_name: node_name.to_owned(),
            target_name: id.to_owned(),
            devices: Vec::new(),
        }
    }
}
