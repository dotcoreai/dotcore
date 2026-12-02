//! Lists the catalog applications the running site can deploy, with what each uses.
//!
//! An application may link an inference route and keep persistent storage; the list says so, as
//! the console's catalog does. Which machine can take an application, and its parameters, are
//! answered when deploying it. Asked for YAML, it prints the catalog applications as returned.

use clap::Args;
use dotcore_proto::dotcore::catalog::v1::Application;
use serde::Serialize;

use super::{selection::takes_route, site::AppSite};
use crate::{
    management::{DeploymentGroup, ManagerArgs, call_failed, single_line},
    output::{OutputFormat, present, write_yaml},
    reference::{ReferenceKind, resolve},
    terminal::Message,
};

/// Arguments for listing the deployable catalog applications.
#[derive(Debug, Args)]
pub struct ApplicationCatalogArgs {
    /// Catalog application to show alone: its ID, name, or a unique part of either.
    #[arg(value_name = "APP")]
    application: Option<String>,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Lists the catalog applications, as YAML when asked, else as a table, or one application's
/// facts when one is named.
pub(crate) async fn application_catalog(
    arguments: ApplicationCatalogArgs,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let applications = catalog(&manager, arguments.application.as_deref()).await?;

    if format == OutputFormat::Yaml {
        return write_yaml(&CatalogDocument {
            applications: &applications,
        });
    }
    if applications.is_empty() {
        return present(&[Message::Info("No catalog applications".to_owned())]);
    }
    if arguments.application.is_some() {
        return present(&facts(&applications[0]));
    }
    present(&[table(&applications)])
}

/// The catalog applications, narrowed to the one `reference` names when given.
async fn catalog(site: &dyn AppSite, reference: Option<&str>) -> anyhow::Result<Vec<Application>> {
    let applications = site.list_applications().await.map_err(call_failed(
        DeploymentGroup::Application,
        "read the application catalog",
    ))?;
    match reference {
        Some(reference) => Ok(vec![
            resolve(ReferenceKind::CatalogApplication, reference, &applications)?.clone(),
        ]),
        None => Ok(applications),
    }
}

/// The YAML document of the catalog: the applications as returned.
#[derive(Serialize)]
struct CatalogDocument<'a> {
    applications: &'a [Application],
}

/// One row per application: its name, ID, version and what it uses.
fn table(applications: &[Application]) -> Message {
    Message::Table {
        header: ["APPLICATION", "ID", "VERSION", "USES"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        rows: applications
            .iter()
            .map(|application| {
                vec![
                    single_line(&application.display_name),
                    single_line(&application.application_id),
                    single_line(&application.version),
                    uses(application),
                ]
            })
            .collect(),
    }
}

/// One application's facts: its description, ID, version, services and what it uses.
fn facts(application: &Application) -> Vec<Message> {
    let services = application
        .graph
        .iter()
        .flat_map(|graph| &graph.services)
        .map(|service| service.service_name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let mut messages = vec![Message::Heading(single_line(&application.display_name))];
    if !application.description.is_empty() {
        messages.push(Message::Info(single_line(&application.description)));
    }
    messages.push(Message::KeyValues(vec![
        ("id".to_owned(), single_line(&application.application_id)),
        ("version".to_owned(), single_line(&application.version)),
        ("services".to_owned(), single_line(&services)),
        ("uses".to_owned(), uses(application)),
    ]));
    messages
}

/// What the application uses beyond its own services, in the console's words, or `-`.
fn uses(application: &Application) -> String {
    let persistent = application
        .graph
        .iter()
        .flat_map(|graph| &graph.services)
        .any(|service| !service.storage_bindings.is_empty());
    let uses = [
        (takes_route(application), "inference route"),
        (persistent, "persistent storage"),
    ]
    .into_iter()
    .filter_map(|(used, word)| used.then_some(word))
    .collect::<Vec<_>>();
    if uses.is_empty() {
        "-".to_owned()
    } else {
        uses.join(", ")
    }
}
