//! Application graph identity, reference, and cycle validation.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_domain::valid_id;
use dotcore_proto::dotcore::catalog::v1::{
    ApplicationDependencyCondition, ApplicationEndpointProtocol, ApplicationGraph,
    ApplicationSecretForm, ApplicationService, ParameterVisibility,
    application_configuration_binding, application_graph::Login, application_secret_binding,
    parameter_definition::ParameterType,
};

use super::service::validate_application_service;
use crate::OciArtifactPolicy;
use crate::parameter_groups::{enabler, validate_parameter_groups};
use crate::typed_parameters::{
    BCRYPT_MAXIMUM_SECRET_BYTES, default_value, is_secret, validate_parameter_definition,
};

pub(super) fn validate_application_graph(
    graph: &ApplicationGraph,
    oci_artifact_policy: OciArtifactPolicy,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    if graph.services.is_empty() {
        errors.push(anyhow::anyhow!(
            "application graph must contain at least one service"
        ));
    }
    let mut service_names = BTreeSet::new();
    for service in &graph.services {
        validate_service_identity(service, &mut service_names, &mut errors);
        errors.extend(validate_application_service(service, oci_artifact_policy));
    }
    let has_duplicate_services = service_names.len() != graph.services.len();
    for service in &graph.services {
        errors.extend(validate_service_references(
            service,
            &service_names,
            !has_duplicate_services,
        ));
    }
    validate_primary_endpoint(graph, has_duplicate_services, &mut errors);
    validate_parameters(graph, &mut errors);
    validate_login(graph, &mut errors);
    if !has_duplicate_services && application_dependencies_are_cyclic(graph, &service_names) {
        errors.push(anyhow::anyhow!(
            "application service dependencies must be acyclic"
        ));
    }
    errors
}

fn validate_login(graph: &ApplicationGraph, errors: &mut Vec<anyhow::Error>) {
    match &graph.login {
        Some(Login::LoginSwitchParameterId(id)) => {
            if !graph.parameters.iter().any(|parameter| {
                parameter.parameter_id == *id
                    && matches!(parameter.parameter_type, Some(ParameterType::Boolean(_)))
                    && enabler(parameter, &graph.parameter_groups).is_none()
            }) {
                errors.push(anyhow::anyhow!(
                    "application login switch {id:?} must name an unconditional boolean parameter"
                ));
            }
        }
        Some(Login::LoginAlwaysOn(_) | Login::NoLogin(_)) => {}
        None => errors.push(anyhow::anyhow!(
            "application graph must declare its login capability"
        )),
    }
}
fn validate_service_identity<'a>(
    service: &'a ApplicationService,
    service_names: &mut BTreeSet<&'a str>,
    errors: &mut Vec<anyhow::Error>,
) {
    if !valid_id(&service.service_name) {
        errors.push(anyhow::anyhow!(
            "application service name {:?} must match [a-z][a-z0-9-]{{0,62}}",
            service.service_name
        ));
    }
    if !service_names.insert(service.service_name.as_str()) {
        errors.push(anyhow::anyhow!(
            "duplicate application service name {:?}",
            service.service_name
        ));
    }
}

fn validate_service_references(
    service: &ApplicationService,
    service_names: &BTreeSet<&str>,
    validate_cross_service_references: bool,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    let mut dependency_names = BTreeSet::new();
    for dependency in &service.dependencies {
        if !dependency_names.insert(dependency.service_name.as_str()) {
            errors.push(anyhow::anyhow!(
                "duplicate dependency service {:?} on service {:?}",
                dependency.service_name,
                service.service_name
            ));
        }
        if validate_cross_service_references
            && !service_names.contains(dependency.service_name.as_str())
        {
            errors.push(anyhow::anyhow!(
                "application service {:?} references missing dependency service {:?}",
                service.service_name,
                dependency.service_name
            ));
        }
        if !matches!(
            ApplicationDependencyCondition::try_from(dependency.condition),
            Ok(ApplicationDependencyCondition::Started | ApplicationDependencyCondition::Ready)
        ) {
            errors.push(anyhow::anyhow!(
                "application service {:?} dependency {:?} requires STARTED or READY",
                service.service_name,
                dependency.service_name
            ));
        }
    }
    if let Some(readiness) = service.readiness.as_ref() {
        match readiness.check.as_ref() {
            Some(
                dotcore_proto::dotcore::catalog::v1::application_service_readiness::Check::HttpGet(
                    http_get,
                ),
            ) => {
                if !service
                    .ports
                    .iter()
                    .any(|port| port.port_name == http_get.port_name)
                {
                    errors.push(anyhow::anyhow!(
                        "application service {:?} readiness references missing port {:?}",
                        service.service_name,
                        http_get.port_name
                    ));
                }
                if !http_get.path.starts_with('/') {
                    errors.push(anyhow::anyhow!(
                        "application service {:?} readiness must use an absolute HTTP path",
                        service.service_name
                    ));
                }
            }
            None => errors.push(anyhow::anyhow!(
                "application service {:?} readiness requires an HTTP check",
                service.service_name
            )),
        }
    }
    errors
}

fn validate_primary_endpoint(
    graph: &ApplicationGraph,
    has_duplicate_services: bool,
    errors: &mut Vec<anyhow::Error>,
) {
    let Some(endpoint) = graph.primary_endpoint.as_ref() else {
        errors.push(anyhow::anyhow!(
            "application graph requires exactly one primary endpoint"
        ));
        return;
    };
    if has_duplicate_services {
        return;
    }
    if ApplicationEndpointProtocol::try_from(endpoint.protocol).ok()
        != Some(ApplicationEndpointProtocol::Http)
    {
        errors.push(anyhow::anyhow!(
            "application primary endpoint must use HTTP"
        ));
    }
    if let Some(service) = graph
        .services
        .iter()
        .find(|service| service.service_name == endpoint.service_name)
    {
        if !service
            .ports
            .iter()
            .any(|port| port.port_name == endpoint.port_name)
        {
            errors.push(anyhow::anyhow!(
                "application primary endpoint references missing port {:?} on service {:?}",
                endpoint.port_name,
                endpoint.service_name
            ));
        }
    } else {
        errors.push(anyhow::anyhow!(
            "application primary endpoint references missing service {:?}",
            endpoint.service_name
        ));
    }
}

/// Checks parameter definitions, each shown as basic or advanced and, except a secret, with a
/// default, their groups and conditions, and that bindings and parameters reference each other
/// exactly: every parameter source names a declared parameter, secrets only through secret bindings
/// and other parameters only through configuration bindings. Every parameter supplies at least
/// one binding.
fn validate_parameters(graph: &ApplicationGraph, errors: &mut Vec<anyhow::Error>) {
    let mut parameter_ids = BTreeSet::new();
    for definition in &graph.parameters {
        let id = &definition.parameter_id;
        if !parameter_ids.insert(id.as_str()) {
            errors.push(anyhow::anyhow!("duplicate application parameter {id:?}"));
        }
        let definition_errors = validate_parameter_definition(definition);
        let valid_definition = definition_errors.is_empty();
        errors.extend(definition_errors);
        if let Some(ParameterType::UnsignedInteger(schema)) = &definition.parameter_type
            && schema.memory_pool.is_some()
        {
            errors.push(anyhow::anyhow!(
                "application parameter {id:?} must not declare a memory pool"
            ));
        }
        if valid_definition && !is_secret(definition) && default_value(definition).is_none() {
            errors.push(anyhow::anyhow!(
                "application parameter {id:?} requires a default"
            ));
        }
        // A value the operator never sees belongs in the graph as a literal.
        if definition.visibility() == ParameterVisibility::Hidden {
            errors.push(anyhow::anyhow!(
                "application parameter {id:?} must be basic or advanced, not hidden"
            ));
        }
    }
    errors.extend(validate_parameter_groups(
        "application",
        &graph.parameters,
        &graph.parameter_groups,
    ));

    let parameter_kinds = graph
        .parameters
        .iter()
        .map(|definition| {
            let kind = match definition.parameter_type {
                Some(ParameterType::Secret(schema)) => ParameterKind::Secret {
                    maximum_length: schema.maximum_length,
                },
                _ => ParameterKind::Other,
            };
            (definition.parameter_id.as_str(), kind)
        })
        .collect::<BTreeMap<_, _>>();
    let mut referenced_ids = BTreeSet::new();
    for service in &graph.services {
        let service_name = &service.service_name;
        for binding in &service.configuration_bindings {
            let binding_name = &binding.binding_name;
            let Some(application_configuration_binding::Source::ParameterId(id)) =
                binding.source.as_ref()
            else {
                continue;
            };
            referenced_ids.insert(id.as_str());
            match parameter_kinds.get(id.as_str()) {
                None => errors.push(anyhow::anyhow!(
                    "application configuration binding {binding_name:?} on service {service_name:?} references missing parameter {id:?}"
                )),
                Some(ParameterKind::Secret { .. }) => errors.push(anyhow::anyhow!(
                    "application configuration binding {binding_name:?} on service {service_name:?} references secret parameter {id:?}; secrets use secret bindings"
                )),
                Some(ParameterKind::Other) => {}
            }
        }
        for binding in &service.secret_bindings {
            let binding_name = &binding.binding_name;
            let Some(application_secret_binding::Source::ParameterId(id)) = &binding.source else {
                continue;
            };
            let id = id.as_str();
            referenced_ids.insert(id);
            match parameter_kinds.get(id) {
                None => errors.push(anyhow::anyhow!(
                    "application secret binding {binding_name:?} on service {service_name:?} references missing parameter {id:?}"
                )),
                // A bcrypt hash covers only a value's first bytes, so a longer one must be refused.
                Some(ParameterKind::Secret { maximum_length })
                    if binding.form() == ApplicationSecretForm::Bcrypt
                        && maximum_length
                            .is_none_or(|maximum| maximum > BCRYPT_MAXIMUM_SECRET_BYTES) =>
                {
                    errors.push(anyhow::anyhow!(
                        "application secret binding {binding_name:?} on service {service_name:?} hashes parameter {id:?} with bcrypt, so it must declare a maximum length of at most {BCRYPT_MAXIMUM_SECRET_BYTES} bytes"
                    ));
                }
                Some(ParameterKind::Secret { .. }) => {}
                Some(ParameterKind::Other) => errors.push(anyhow::anyhow!(
                    "application secret binding {binding_name:?} on service {service_name:?} references parameter {id:?}, which is not a secret"
                )),
            }
        }
    }
    for id in parameter_ids.difference(&referenced_ids) {
        errors.push(anyhow::anyhow!(
            "application parameter {id:?} is not used by any binding"
        ));
    }
}

/// The kind of a graph parameter that decides which bindings may reference it.
#[derive(Clone, Copy)]
enum ParameterKind {
    Secret { maximum_length: Option<u32> },
    Other,
}

fn application_dependencies_are_cyclic(
    graph: &ApplicationGraph,
    service_names: &BTreeSet<&str>,
) -> bool {
    let dependency_graph = graph
        .services
        .iter()
        .map(|service| {
            (
                service.service_name.as_str(),
                service
                    .dependencies
                    .iter()
                    .map(|dependency| dependency.service_name.as_str())
                    .filter(|dependency| service_names.contains(dependency))
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut visiting = BTreeSet::new();
    let mut visited = BTreeSet::new();
    dependency_graph
        .keys()
        .any(|service| dependency_cycle(service, &dependency_graph, &mut visiting, &mut visited))
}

fn dependency_cycle<'a>(
    service: &'a str,
    dependencies: &BTreeMap<&'a str, Vec<&'a str>>,
    visiting: &mut BTreeSet<&'a str>,
    visited: &mut BTreeSet<&'a str>,
) -> bool {
    if visited.contains(service) {
        return false;
    }
    if !visiting.insert(service) {
        return true;
    }
    let cyclic = dependencies
        .get(service)
        .is_some_and(|service_dependencies| {
            service_dependencies
                .iter()
                .any(|dependency| dependency_cycle(dependency, dependencies, visiting, visited))
        });
    visiting.remove(service);
    visited.insert(service);
    cyclic
}
