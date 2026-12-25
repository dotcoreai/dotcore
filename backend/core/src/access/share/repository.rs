//! Access-manager-scoped access to model shares in the site store, with the checks a share passes
//! before it is accepted.
//!
//! Every change runs as one site transaction: a share is created only for an existing route whose
//! members all run on the site's own machines, and revoking or recording a first use changes only
//! that share. Share identities are never reused while their shares stay in the site.

use std::time::SystemTime;

use dotcore_domain::inference_route::is_valid_route_name;
use dotcore_proto::{
    dotcore::{access::v1::ModelShare, site::v1::Site},
    timestamp::timestamp_from,
};
use dotcore_site::{
    repository::{
        ModelShareSiteTransaction, ScopedSiteMutationError, SiteRepository, SiteRepositoryError,
    },
    validation::{ModelShareConflict, ModelShareConflictKind, is_valid_display_name},
};

use crate::access::token::BearerToken;

/// Model share access to the shared site store.
#[derive(Clone)]
pub(super) struct ModelShareRepository {
    site: SiteRepository,
}

impl ModelShareRepository {
    pub(super) fn new(site: SiteRepository) -> Self {
        Self { site }
    }

    /// Returns the shares the site holds now, active and revoked.
    pub(super) fn shares(&self) -> Result<Vec<ModelShare>, ModelShareError> {
        self.site
            .with_site(|site| site.model_shares.clone())
            .map_err(site_error)
    }

    /// Calls `observer` with every accepted site, synchronously with its acceptance.
    pub(super) fn observe_changes(&self, observer: impl Fn(&Site) + Send + Sync + 'static) {
        self.site
            .register_change_observer(std::sync::Arc::new(observer));
    }

    /// Accepts a new active share of route `inference_route_id` with a new identity and token. An
    /// empty `shared_name` takes the route's current name. Returns the share, its token and the
    /// site's identity, which the share string names as who it's from.
    pub(super) fn create(
        &self,
        inference_route_id: &str,
        shared_name: &str,
        shared_with: &str,
        created_at: SystemTime,
    ) -> Result<CreatedShare, ModelShareError> {
        let shared_with = shared_with.trim();
        if !is_valid_display_name(shared_with) {
            return Err(ModelShareError::InvalidSharedWith);
        }
        self.site
            .mutate_model_shares(|transaction| {
                let shared_name = shared_name_for(transaction, inference_route_id, shared_name)?;
                let model_share_id = next_share_id(transaction.shares);
                let token =
                    BearerToken::generate(&model_share_id).map_err(ModelShareError::Randomness)?;
                let share = ModelShare {
                    model_share_id,
                    inference_route_id: inference_route_id.to_owned(),
                    shared_name,
                    shared_with: shared_with.to_owned(),
                    token_sha256: token.sha256_hex(),
                    created_at: Some(timestamp_from(created_at)),
                    first_used_at: None,
                    revoked_at: None,
                    accepted_at: None,
                };
                transaction.shares.push(share.clone());
                Ok(CreatedShare {
                    share,
                    token,
                    site_id: transaction.site_id.to_owned(),
                })
            })
            .map_err(scoped_error)
    }

    /// Revokes share `model_share_id` at `revoked_at`; a revoked share stays as it was.
    pub(super) fn revoke(
        &self,
        model_share_id: &str,
        revoked_at: SystemTime,
    ) -> Result<ModelShare, ModelShareError> {
        self.site
            .mutate_model_shares(|transaction| {
                let share = share_mut(transaction, model_share_id)?;
                share
                    .revoked_at
                    .get_or_insert_with(|| timestamp_from(revoked_at));
                Ok(share.clone())
            })
            .map_err(scoped_error)
    }

    /// Records the first use of share `model_share_id` at `used_at`, unless one is recorded.
    pub(super) fn record_first_use(
        &self,
        model_share_id: &str,
        used_at: SystemTime,
    ) -> Result<(), ModelShareError> {
        self.site
            .mutate_model_shares(|transaction| {
                share_mut(transaction, model_share_id)?
                    .first_used_at
                    .get_or_insert_with(|| timestamp_from(used_at));
                Ok(())
            })
            .map_err(scoped_error)
    }

    /// Records that share `model_share_id` was added at `accepted_at`, unless that is recorded.
    pub(super) fn record_acceptance(
        &self,
        model_share_id: &str,
        accepted_at: SystemTime,
    ) -> Result<(), ModelShareError> {
        self.site
            .mutate_model_shares(|transaction| {
                share_mut(transaction, model_share_id)?
                    .accepted_at
                    .get_or_insert_with(|| timestamp_from(accepted_at));
                Ok(())
            })
            .map_err(scoped_error)
    }
}

/// A share just accepted, with the token only its creation ever sees.
pub(super) struct CreatedShare {
    pub(super) share: ModelShare,
    pub(super) token: BearerToken,

    /// The sharing site's identity.
    pub(super) site_id: String,
}

/// Why a model share change or read was refused or failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ModelShareError {
    #[error("model share {0:?} was not found")]
    NotFound(String),

    #[error("inference route {0:?} does not exist; share an existing route")]
    RouteNotFound(String),

    #[error(
        "inference route {inference_route_id:?} has upstream model deployment \
         {model_deployment_id:?}; only routes whose models all run on this site's machines can \
         be shared"
    )]
    UpstreamMember {
        inference_route_id: String,
        model_deployment_id: String,
    },

    #[error("the shared name must match [a-z][a-z0-9.-]{{0,62}}")]
    InvalidSharedName,

    #[error("who the share is for must be 1 to 128 characters with no control characters")]
    InvalidSharedWith,

    #[error("this site can't share models yet: its tailcat address is unavailable")]
    AddressUnavailable(#[source] anyhow::Error),

    #[error("could not draw a share token from the system random source")]
    Randomness(#[source] getrandom::Error),

    #[error("model share change was accepted but writing the site failed")]
    Persistence(#[source] SiteRepositoryError),

    #[error("the site store is unavailable")]
    Unavailable,

    #[error("the site repository failed")]
    Repository(#[source] SiteRepositoryError),
}

/// The shared name a new share of `inference_route_id` gets, after checking the route can be
/// shared.
fn shared_name_for(
    transaction: &ModelShareSiteTransaction<'_>,
    inference_route_id: &str,
    requested: &str,
) -> Result<String, ModelShareError> {
    let route = transaction
        .routes
        .iter()
        .find(|route| route.inference_route_id == inference_route_id)
        .ok_or_else(|| ModelShareError::RouteNotFound(inference_route_id.to_owned()))?;

    let shared_name = if requested.is_empty() {
        route.name.clone()
    } else {
        requested.to_owned()
    };
    if !is_valid_route_name(&shared_name) {
        return Err(ModelShareError::InvalidSharedName);
    }
    Ok(shared_name)
}

/// The identity after every `share-<n>` the site holds.
fn next_share_id(shares: &[ModelShare]) -> String {
    let next = shares
        .iter()
        .filter_map(|share| share_sequence(&share.model_share_id))
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    format!("share-{next}")
}

/// The number in a `share-<n>` identity, so `share-10` sorts after `share-9`.
pub(super) fn share_sequence(model_share_id: &str) -> Option<u64> {
    model_share_id.strip_prefix("share-")?.parse().ok()
}

fn share_mut<'a>(
    transaction: &'a mut ModelShareSiteTransaction<'_>,
    model_share_id: &str,
) -> Result<&'a mut ModelShare, ModelShareError> {
    transaction
        .shares
        .iter_mut()
        .find(|share| share.model_share_id == model_share_id)
        .ok_or_else(|| ModelShareError::NotFound(model_share_id.to_owned()))
}

fn scoped_error(error: ScopedSiteMutationError<ModelShareError>) -> ModelShareError {
    match error {
        ScopedSiteMutationError::Owner(error) => error,
        ScopedSiteMutationError::Repository(error) => site_error(error),
    }
}

fn site_error(error: SiteRepositoryError) -> ModelShareError {
    match error {
        SiteRepositoryError::Storage(error) => {
            ModelShareError::Persistence(SiteRepositoryError::Storage(error))
        }
        SiteRepositoryError::Unavailable => ModelShareError::Unavailable,
        SiteRepositoryError::ModelShareConflict(ModelShareConflict {
            inference_route_id,
            kind: ModelShareConflictKind::UpstreamMember(model_deployment_id),
            ..
        }) => ModelShareError::UpstreamMember {
            inference_route_id,
            model_deployment_id,
        },
        error => ModelShareError::Repository(error),
    }
}
