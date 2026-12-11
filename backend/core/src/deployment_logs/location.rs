//! Where the manager reads one deployment's logs: the node hosting it and the sources a request
//! selects among the ones the deployment may have.
//!
//! Each owner finds its own deployment, its hosting node and its known sources; the selection of
//! requested sources and the request sent to the hosting node are the same for every owner kind.
//! A request naming an unknown source fails before any node is contacted.

use dotcore_proto::dotcore::deployment::private::v1::DeploymentOwnerKind;
use dotcore_runtime::{RuntimeLogSource, RuntimeLogSourceHistory, RuntimeLogSourceSelection};

use super::{NodeDeploymentLogs, NodeLogRequest, NodeLogSelection};
use crate::management_logs::{
    DeploymentLogError, DeploymentLogFollowQuery, DeploymentLogReadQuery, DeploymentLogStreams,
};

/// The hosting node one owner's deployment logs are read from, with the selected sources.
pub(crate) struct LogLocation {
    logs: NodeDeploymentLogs,
    owner_kind: DeploymentOwnerKind,
    node_id: String,
    selection: LogSelection,
}

impl LogLocation {
    pub(crate) fn new(
        logs: NodeDeploymentLogs,
        owner_kind: DeploymentOwnerKind,
        node_id: String,
        selection: LogSelection,
    ) -> Self {
        Self {
            logs,
            owner_kind,
            node_id,
            selection,
        }
    }

    /// Reads one bounded history per selected source from the hosting node.
    pub(crate) async fn read(
        &self,
        deployment_id: &str,
        query: &DeploymentLogReadQuery,
    ) -> Result<Vec<RuntimeLogSourceHistory>, DeploymentLogError> {
        self.logs.read(self.request(deployment_id), query).await
    }

    /// Follows the selected sources on the hosting node until the query's cancellation fires.
    pub(crate) async fn follow(
        &self,
        deployment_id: &str,
        query: &DeploymentLogFollowQuery,
    ) -> Result<DeploymentLogStreams, DeploymentLogError> {
        self.logs.follow(self.request(deployment_id), query).await
    }

    fn request<'a>(&'a self, deployment_id: &'a str) -> NodeLogRequest<'a> {
        NodeLogRequest {
            node_id: &self.node_id,
            owner_kind: self.owner_kind,
            deployment_id,
            selection: self.selection.node_selection(),
        }
    }
}

/// The sources one log request selects among those a deployment may have.
pub(crate) struct LogSelection {
    /// Every source the deployment may have.
    known: Vec<RuntimeLogSource>,

    /// The requested sources, or the owner's defaults when the request names none.
    sources: Vec<RuntimeLogSource>,

    /// Whether the request names no source, so the node answers with every source it holds.
    all: bool,
}

impl LogSelection {
    /// Selects the `requested` sources among `known`; a request naming none selects every
    /// source the node holds, with `defaults` standing for them when the node cannot answer.
    pub(crate) fn new(
        known: Vec<RuntimeLogSource>,
        defaults: Vec<RuntimeLogSource>,
        requested: &[String],
    ) -> Result<Self, DeploymentLogError> {
        let all = requested.is_empty();
        let sources = if all {
            defaults
        } else {
            select_sources(&known, requested)?.sources().to_vec()
        };
        Ok(Self {
            known,
            sources,
            all,
        })
    }

    fn node_selection(&self) -> NodeLogSelection<'_> {
        if self.all {
            NodeLogSelection::All {
                known: &self.known,
                defaults: &self.sources,
            }
        } else {
            NodeLogSelection::Named(&self.sources)
        }
    }
}

/// Selects the `requested` sources among `declared`, in request order, or all of them when the
/// request names none. An unknown name is an invalid source.
pub(crate) fn select_sources(
    declared: &[RuntimeLogSource],
    requested: &[String],
) -> Result<RuntimeLogSourceSelection, DeploymentLogError> {
    let selected = if requested.is_empty() {
        declared.to_vec()
    } else {
        requested
            .iter()
            .map(|name| {
                declared
                    .iter()
                    .find(|source| source.name == *name)
                    .cloned()
                    .ok_or(DeploymentLogError::InvalidSource)
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    RuntimeLogSourceSelection::new(selected).map_err(DeploymentLogError::configuration)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_naming_no_source_selects_every_source_with_the_defaults_standing_for_them() {
        let selection =
            LogSelection::new(sources(&["prepare", "web"]), sources(&["web"]), &[]).expect("all");

        let NodeLogSelection::All { known, defaults } = selection.node_selection() else {
            panic!("a request naming no source selects every source");
        };
        assert_eq!(names(known), ["prepare", "web"]);
        assert_eq!(names(defaults), ["web"]);
    }

    #[test]
    fn a_request_naming_sources_selects_exactly_those_in_request_order() {
        let selection = LogSelection::new(
            sources(&["prepare", "web", "worker"]),
            sources(&["web"]),
            &["worker".to_owned(), "prepare".to_owned()],
        )
        .expect("named");

        let NodeLogSelection::Named(named) = selection.node_selection() else {
            panic!("a request naming sources selects exactly those");
        };
        assert_eq!(names(named), ["worker", "prepare"]);
    }

    #[test]
    fn an_unknown_source_is_invalid() {
        let selection = LogSelection::new(sources(&["web"]), sources(&["web"]), &["node".into()]);
        let direct = select_sources(&sources(&["web"]), &["web".into(), "node".into()]);

        assert!(matches!(selection, Err(DeploymentLogError::InvalidSource)));
        assert!(matches!(direct, Err(DeploymentLogError::InvalidSource)));
    }

    #[test]
    fn selecting_no_source_selects_every_declared_one() {
        let selection = select_sources(&sources(&["prepare", "web"]), &[]).expect("selection");

        assert_eq!(names(selection.sources()), ["prepare", "web"]);
    }

    fn sources(names: &[&str]) -> Vec<RuntimeLogSource> {
        names
            .iter()
            .map(|name| RuntimeLogSource {
                name: (*name).to_owned(),
                label: name.to_uppercase(),
            })
            .collect()
    }

    fn names(sources: &[RuntimeLogSource]) -> Vec<&str> {
        sources.iter().map(|source| source.name.as_str()).collect()
    }
}
