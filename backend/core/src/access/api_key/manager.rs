//! The access manager's operations on user API keys.
//!
//! It uses the site's clock to create and revoke keys and runs storage work off the request
//! executor. It decides which records each admitted management caller may see or change.

use std::sync::Arc;

use dotcore_domain::{clock::Clock, deployment::secret::SecretValue};
use dotcore_proto::{dotcore::access::v1::ApiKey, google::protobuf::Timestamp};
use dotcore_site::repository::SiteRepository;
use tokio::sync::Semaphore;
use tracing::info;

use super::{
    OwnerScope,
    repository::{ApiKeyError, ApiKeyRepository},
};

/// User API key operations sharing one site store.
#[derive(Clone)]
pub(super) struct ApiKeyManager {
    repository: ApiKeyRepository,
    storage_slot: Arc<Semaphore>,
    custody: Option<Arc<dyn Send + Sync>>,
}

impl ApiKeyManager {
    pub(super) fn new(
        site: SiteRepository,
        clock: Arc<dyn Clock>,
        custody: Option<Arc<dyn Send + Sync>>,
    ) -> Self {
        Self {
            repository: ApiKeyRepository::new(site, clock),
            storage_slot: Arc::new(Semaphore::new(1)),
            custody,
        }
    }

    pub(super) async fn list(&self, owner: OwnerScope) -> Result<Vec<ApiKey>, ApiKeyError> {
        self.run(move |repository| repository.list(&owner)).await
    }

    pub(super) async fn create(
        &self,
        owner: OwnerScope,
        name: String,
        expires_at: Option<Timestamp>,
    ) -> Result<(ApiKey, SecretValue), ApiKeyError> {
        let (key, secret) = self
            .run(move |repository| repository.create(owner, &name, expires_at))
            .await?;
        info!(
            event_kind = "api_key_created",
            api_key_id = key.api_key_id,
            "API key created"
        );
        Ok((key, secret))
    }

    pub(super) async fn revoke(
        &self,
        owner: OwnerScope,
        api_key_id: String,
    ) -> Result<ApiKey, ApiKeyError> {
        let (key, changed) = self
            .run(move |repository| repository.revoke(&owner, &api_key_id))
            .await?;
        if changed {
            info!(
                event_kind = "api_key_revoked",
                api_key_id = key.api_key_id,
                "API key revoked"
            );
        }
        Ok(key)
    }

    async fn run<T: Send + 'static>(
        &self,
        action: impl FnOnce(ApiKeyRepository) -> Result<T, ApiKeyError> + Send + 'static,
    ) -> Result<T, ApiKeyError> {
        let slot = Arc::clone(&self.storage_slot)
            .acquire_owned()
            .await
            .expect("the API key store never closes its semaphore");
        let repository = self.repository.clone();
        // Cancelling the request cannot stop a blocking write that has already started.
        let custody = self.custody.clone();
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let _custody = custody;
            action(repository)
        })
        .await
        .map_err(ApiKeyError::Task)?
    }
}
