//! The management adapter through which the console and `dotc` list, create and revoke the
//! access manager's model shares.
//!
//! A refusal carries its actionable message; a failure carries a fixed one, so no internal
//! detail reaches a client.

use dotcore_proto::dotcore::access::v1::{
    CreateModelShareRequest, CreateModelShareResponse, ListModelSharesRequest,
    ListModelSharesResponse, RevokeModelShareRequest, RevokeModelShareResponse,
    model_share_service_server::{
        ModelShareService as ModelShareServiceContract, ModelShareServiceServer,
    },
};
use tonic::{Request, Response, Status};

use super::{AccessManager, repository::ModelShareError};

/// Management API adapter for model shares.
#[derive(Clone)]
pub(crate) struct ModelShareService {
    access: AccessManager,
}

impl ModelShareService {
    pub(crate) fn new(access: AccessManager) -> Self {
        Self { access }
    }

    /// Wraps the service for route assembly.
    pub(crate) fn into_server(self) -> ModelShareServiceServer<Self> {
        ModelShareServiceServer::new(self)
    }
}

#[tonic::async_trait]
impl ModelShareServiceContract for ModelShareService {
    async fn list_model_shares(
        &self,
        _request: Request<ListModelSharesRequest>,
    ) -> Result<Response<ListModelSharesResponse>, Status> {
        self.access
            .list()
            .map(|shares| Response::new(ListModelSharesResponse { shares }))
            .map_err(status)
    }

    async fn create_model_share(
        &self,
        request: Request<CreateModelShareRequest>,
    ) -> Result<Response<CreateModelShareResponse>, Status> {
        self.access
            .create(request.into_inner())
            .await
            .map(|(share, share_string)| {
                Response::new(CreateModelShareResponse {
                    share: Some(share),
                    share_string,
                })
            })
            .map_err(status)
    }

    async fn revoke_model_share(
        &self,
        request: Request<RevokeModelShareRequest>,
    ) -> Result<Response<RevokeModelShareResponse>, Status> {
        self.access
            .revoke(&request.into_inner().model_share_id)
            .map(|share| Response::new(RevokeModelShareResponse { share: Some(share) }))
            .map_err(status)
    }
}

/// Projects a model share error as a transport status: refusals carry their actionable message,
/// which names only what the caller sent; failures carry a fixed message.
fn status(error: ModelShareError) -> Status {
    match error {
        ModelShareError::NotFound(_) => Status::not_found(error.to_string()),
        ModelShareError::RouteNotFound(_)
        | ModelShareError::InvalidSharedName
        | ModelShareError::InvalidSharedWith => Status::invalid_argument(error.to_string()),
        ModelShareError::UpstreamMember { .. } => Status::failed_precondition(error.to_string()),
        ModelShareError::AddressUnavailable(_) => Status::unavailable(error.to_string()),
        ModelShareError::Persistence(_) => Status::unavailable(
            "Model share change was accepted but site persistence failed; inspect current state \
             before retrying.",
        ),
        ModelShareError::Unavailable => {
            Status::unavailable("Model share site store is unavailable")
        }
        ModelShareError::Randomness(_) => {
            Status::internal("Model share token could not be generated")
        }
        ModelShareError::Repository(_) => Status::internal("Model share site repository failed"),
    }
}
