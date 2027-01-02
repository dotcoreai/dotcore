//! Application parameter visibility at the deployment boundary.
//!
//! The retained graph identifies enabled secret parameters without consulting the catalog.
//! Management projections list those identities, not their values.

use dotcore_catalog::typed_parameters::is_secret;
use dotcore_proto::dotcore::application::v1::ResolvedApplicationDeploymentSnapshot;

pub(super) fn secret_parameters(snapshot: &ResolvedApplicationDeploymentSnapshot) -> Vec<String> {
    let Some(graph) = &snapshot.graph else {
        return Vec::new();
    };
    let Some(enabled) = super::binding::enabled_parameters(graph, &snapshot.parameter_values)
    else {
        return Vec::new();
    };
    graph
        .parameters
        .iter()
        .filter(|d| is_secret(d) && enabled.contains(d.parameter_id.as_str()))
        .map(|d| d.parameter_id.clone())
        .collect()
}
