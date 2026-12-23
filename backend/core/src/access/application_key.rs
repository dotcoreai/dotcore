//! Inference access derived from live application declarations.

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use dotcore_proto::dotcore::{
    application::v1::{ApplicationDeploymentDeclaration, ApplicationDeploymentDesiredState},
    catalog::v1::application_secret_binding,
};
use dotcore_site::repository::{SiteRepository, SiteRepositoryError};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::token;

/// Verifies an application's inference key for as long as its declaration grants access.
/// The in-memory view is derived from site declarations; it writes nothing to the site.
#[derive(Clone)]
pub(crate) struct ApplicationKeyAdmission(Arc<RwLock<BTreeMap<String, LiveKey>>>);

impl ApplicationKeyAdmission {
    pub(crate) fn new(site: &SiteRepository) -> Result<Self, SiteRepositoryError> {
        let live = Arc::new(RwLock::new(BTreeMap::new()));
        let observer = Arc::downgrade(&live);
        site.register_change_observer(Arc::new(move |site| {
            if let Some(live) = observer.upgrade() {
                observe(&live, &site.application_deployments);
            }
        }));
        site.with_application_deployments(|deployments| observe(&live, deployments))?;
        Ok(Self(live))
    }

    /// Verifies a presented key without exposing its declaration or its stored secret.
    pub(crate) fn admit(&self, presented: &str) -> Option<CancellationToken> {
        let id = token::application_key_deployment_id(presented)?;
        let live = self.0.read().ok()?;
        let key = live.get(id)?;
        token::matches(presented, &key.verifier).then(|| key.ended.child_token())
    }
}

struct LiveKey {
    verifier: String,
    ended: CancellationToken,
    _cancel_on_drop: DropGuard,
}

fn observe(
    live: &RwLock<BTreeMap<String, LiveKey>>,
    deployments: &[ApplicationDeploymentDeclaration],
) {
    let Ok(mut current) = live.write() else {
        return;
    };
    let mut previous = std::mem::take(&mut *current);
    for deployment in deployments {
        let Some(secret) = inference_key(deployment) else {
            continue;
        };
        let id = &deployment.application_deployment_id;
        let credential = previous
            .remove(id)
            .filter(|key| token::matches(secret, &key.verifier))
            .unwrap_or_else(|| {
                let ended = CancellationToken::new();
                LiveKey {
                    verifier: token::sha256_hex(secret),
                    _cancel_on_drop: ended.clone().drop_guard(),
                    ended,
                }
            });
        current.insert(id.clone(), credential);
    }
    // Teardown and removal close the credential on the manager without waiting for the worker.
    drop(previous);
}

fn inference_key(deployment: &ApplicationDeploymentDeclaration) -> Option<&str> {
    if !matches!(
        deployment.desired_state(),
        ApplicationDeploymentDesiredState::Present | ApplicationDeploymentDesiredState::Paused
    ) {
        return None;
    }
    let graph = deployment.snapshot.as_ref()?.graph.as_ref()?;
    graph.services.iter().find_map(|service| {
        service.secret_bindings.iter().find_map(|binding| {
            if !matches!(
                &binding.source,
                Some(application_secret_binding::Source::InferenceApiKey(_))
            ) {
                return None;
            }
            deployment
                .secret_attachments
                .iter()
                .find(|attachment| {
                    attachment.service_name == service.service_name
                        && attachment.binding_name == binding.binding_name
                        && attachment.environment_variable == binding.environment_variable
                })
                .map(|attachment| attachment.value.as_str())
        })
    })
}
