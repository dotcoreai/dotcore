//! Inference access derived from live application credentials.
//!
//! Each request checks its deployment's private key and lifecycle under the site guard.
//! Ordinary declaration changes cancel outstanding access as soon as teardown begins.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use dotcore_proto::dotcore::application::v1::ApplicationDeploymentDesiredState;
use dotcore_site::repository::{SiteRepository, SiteRepositoryError};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::token;

#[derive(Clone)]
pub(crate) struct ApplicationKeyAdmission {
    site: SiteRepository,
    active: Arc<Mutex<BTreeMap<String, (CancellationToken, DropGuard)>>>,
}

impl ApplicationKeyAdmission {
    pub(crate) fn new(site: &SiteRepository) -> Result<Self, SiteRepositoryError> {
        let admission = Self {
            site: site.clone(),
            active: Default::default(),
        };
        let observer = Arc::downgrade(&admission.active);
        site.register_change_observer(Arc::new(move |site| {
            if let Some(active) = observer.upgrade() {
                active
                    .lock()
                    .expect("application admission")
                    .retain(|id, _| {
                        site.application_deployments.iter().any(|d| {
                            &d.application_deployment_id == id
                                && matches!(
                                    d.desired_state(),
                                    ApplicationDeploymentDesiredState::Present
                                        | ApplicationDeploymentDesiredState::Paused
                                )
                        })
                    });
            }
        }));
        Ok(admission)
    }

    pub(crate) fn admit(&self, presented: &str) -> Option<CancellationToken> {
        let id = token::application_key_deployment_id(presented)?;
        self.site
            .with_application_key(id, |secret| {
                if !token::matches(presented, &token::sha256_hex(secret)) {
                    return None;
                }
                let mut active = self.active.lock().ok()?;
                let (token, _) = active.entry(id.to_owned()).or_insert_with(|| {
                    let token = CancellationToken::new();
                    (token.clone(), token.drop_guard())
                });
                Some(token.child_token())
            })
            .ok()??
    }
}
