//! The management API for inference-only API keys.
//!
//! The service uses the caller admitted by management, not an owner named in the request. It
//! exposes the secret on creation only and leaves internal storage errors out of responses.

use std::sync::Arc;

use dotcore_domain::clock::Clock;
use dotcore_proto::dotcore::access::v1::{
    CreateApiKeyRequest, CreateApiKeyResponse, ListApiKeysRequest, ListApiKeysResponse,
    RevokeApiKeyRequest, RevokeApiKeyResponse,
    api_key_service_server::{ApiKeyService as ApiKeyServiceContract, ApiKeyServiceServer},
};
use dotcore_site::repository::SiteRepository;
use tonic::{Request, Response, Status};
use tracing::warn;

use super::{OwnerScope, manager::ApiKeyManager, repository::ApiKeyError};
use crate::access::{SignInManager, sign_in::Caller};

/// Management API adapter for user API keys.
#[derive(Clone)]
pub(crate) struct ApiKeyService {
    keys: ApiKeyManager,
    sign_in: SignInManager,
}

impl ApiKeyService {
    pub(crate) fn new(
        site: SiteRepository,
        clock: Arc<dyn Clock>,
        sign_in: SignInManager,
        custody: Option<Arc<dyn Send + Sync>>,
    ) -> Self {
        Self {
            keys: ApiKeyManager::new(site, clock, custody),
            sign_in,
        }
    }

    /// Wraps the service for route assembly.
    pub(crate) fn into_server(self) -> ApiKeyServiceServer<Self> {
        ApiKeyServiceServer::new(self)
    }

    fn owner<T>(&self, request: &Request<T>) -> Result<OwnerScope, Status> {
        let caller = request
            .extensions()
            .get::<Caller>()
            .ok_or_else(|| Status::unauthenticated("Sign in to manage API keys"))?;
        Ok(OwnerScope::new(
            caller.user_id(),
            self.sign_in.administrator_id(),
        ))
    }
}

#[tonic::async_trait]
impl ApiKeyServiceContract for ApiKeyService {
    async fn create_api_key(
        &self,
        request: Request<CreateApiKeyRequest>,
    ) -> Result<Response<CreateApiKeyResponse>, Status> {
        let owner = self.owner(&request)?;
        let CreateApiKeyRequest { name, expires_at } = request.into_inner();
        let (key, secret) = self
            .keys
            .create(owner, name, expires_at)
            .await
            .map_err(status)?;
        Ok(Response::new(CreateApiKeyResponse {
            key: Some(key),
            secret: secret.expose().to_owned(),
        }))
    }

    async fn list_api_keys(
        &self,
        request: Request<ListApiKeysRequest>,
    ) -> Result<Response<ListApiKeysResponse>, Status> {
        let keys = self
            .keys
            .list(self.owner(&request)?)
            .await
            .map_err(status)?;
        Ok(Response::new(ListApiKeysResponse { keys }))
    }

    async fn revoke_api_key(
        &self,
        request: Request<RevokeApiKeyRequest>,
    ) -> Result<Response<RevokeApiKeyResponse>, Status> {
        let owner = self.owner(&request)?;
        let key = self
            .keys
            .revoke(owner, request.into_inner().api_key_id)
            .await
            .map_err(status)?;
        Ok(Response::new(RevokeApiKeyResponse { key: Some(key) }))
    }
}

fn status(error: ApiKeyError) -> Status {
    match error {
        ApiKeyError::NotFound => Status::not_found(error.to_string()),
        ApiKeyError::InvalidName | ApiKeyError::InvalidExpiry => {
            Status::invalid_argument(error.to_string())
        }
        ApiKeyError::DuplicateName => Status::already_exists(error.to_string()),
        ApiKeyError::Persistence(_) => Status::unavailable(
            "API key change was accepted but site persistence failed; inspect current state before retrying",
        ),
        ApiKeyError::Randomness(_) | ApiKeyError::Repository(_) | ApiKeyError::Task(_) => {
            warn!(event_kind = "api_key_operation_failed", %error, "API key operation failed");
            Status::internal("The API key operation failed")
        }
    }
}
