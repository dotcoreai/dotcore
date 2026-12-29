//! The secret parameter values an application deployment retains.

use dotcore_catalog::typed_parameters::{canonical_value_text, is_secret};
use dotcore_proto::dotcore::application::v1::ResolvedApplicationDeploymentSnapshot;

/// The ID and nonempty value of each secret parameter the snapshot retains, in graph declaration
/// order.
pub(super) fn secret_parameters(
    snapshot: &ResolvedApplicationDeploymentSnapshot,
) -> impl Iterator<Item = (&str, String)> {
    snapshot
        .graph
        .iter()
        .flat_map(|graph| &graph.parameters)
        .filter(|definition| is_secret(definition))
        .filter_map(|definition| {
            let parameter_id = definition.parameter_id.as_str();
            canonical_value_text(&snapshot.parameter_values, parameter_id)
                .filter(|value| !value.is_empty())
                .map(|value| (parameter_id, value))
        })
}
