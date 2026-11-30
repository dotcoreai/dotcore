//! Asks the server how one payload would fit its selected target, and words what fits.
//!
//! The estimate is the server's answer: memory per pool, bounds on the context values, the largest
//! value that fits for memory parameters and the values sizing derives. Every deploy path, the dry
//! run and the step-by-step prompts, reads it the same way and decides no fit itself.

use std::collections::BTreeMap;

use dotcore_proto::dotcore::model::v1::{
    EstimateLocalModelResourcesRequest, EstimateLocalModelResourcesResponse,
};

use super::{
    payload::{ModelPayload, PayloadError},
    selection::Selection,
    site::DeploySite,
};
use crate::{
    management::{DeploymentGroup, call_failed},
    terminal::FieldHint,
};

/// Has the server estimate the payload's configuration on the selected target.
pub(super) async fn estimate(
    site: &dyn DeploySite,
    selection: &Selection,
    payload: &ModelPayload,
) -> anyhow::Result<EstimateLocalModelResourcesResponse> {
    Ok(site
        .estimate(estimate_request(selection, payload)?)
        .await
        .map_err(call_failed(
            DeploymentGroup::Model,
            format!("estimate the memory of {}", selection.model.display_name),
        ))?)
}

/// The request estimating the payload's configuration on the selected target.
pub(super) fn estimate_request(
    selection: &Selection,
    payload: &ModelPayload,
) -> Result<EstimateLocalModelResourcesRequest, PayloadError> {
    Ok(EstimateLocalModelResourcesRequest {
        model_id: selection.model.model_id.clone(),
        profile_id: selection.profile.profile_id.clone(),
        configuration: Some(payload.configuration(&selection.schema())?),
        placement: Some(selection.placement.clone()),
    })
}

/// What the estimate says fits for each parameter it bounds, by parameter ID: the value it
/// suggests and the words the dry run and the guided deploy show.
pub(super) fn fit_hints(
    estimate: &EstimateLocalModelResourcesResponse,
) -> BTreeMap<&str, FieldHint> {
    let hint = |words: String, value: String| FieldHint {
        text: format!("{words}: {value}"),
        value,
    };
    estimate
        .memory_parameter_fits
        .iter()
        .map(|fit| {
            (
                fit.parameter_id.as_str(),
                hint("Largest fit".to_owned(), fit.largest_fit.to_string()),
            )
        })
        .collect()
}
