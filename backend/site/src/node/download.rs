//! Site credentials for model file transfers on a hosting node.
//!
//! The manager reads its own assignments in process. Workers ask over the private channel.
//! Both paths use the same manager-side checks, and only a successful empty read selects
//! machine defaults.

use std::time::Duration;

use dotcore_domain::{deployment::secret::SecretValue, real_time, timing::PrivateTiming};
use dotcore_proto::dotcore::site::private::v1::{
    LookupHuggingFaceTokenRequest, LookupHuggingFaceTokenResponse, NodeViewReference,
    model_download_service_client::ModelDownloadServiceClient,
    model_download_service_server::{ModelDownloadService, ModelDownloadServiceServer},
};
use tonic::{Request, Response, Status, transport::Channel};

use super::{session::NodeControlObservations, stream::ManagerNodeControlStreams};
use crate::{
    private_transport::{
        AuthenticatedRoleAuthorization, PrivateNodeRole, PrivateServiceContext, run_commit_section,
    },
    view::{desired::ManagerNodeViewPublisher, fencing::AcceptedNodeViewAuthority},
};

/// The private transport of a hosting node, independent of its installed view.
#[derive(Clone)]
pub enum ModelDownloadTransport {
    Local {
        node_id: String,
        publisher: ManagerNodeViewPublisher,
    },

    Remote(Channel),
}

impl ModelDownloadTransport {
    /// Fixes the manager node's identity when composing its in-process reads.
    pub fn local(node_id: String, streams: &ManagerNodeControlStreams) -> Self {
        Self::Local {
            node_id,
            publisher: streams.publisher(),
        }
    }

    /// Binds each future lookup to this node's latest installed view.
    pub fn bind(
        self,
        view: AcceptedNodeViewAuthority,
        observations: NodeControlObservations,
        timing: PrivateTiming,
    ) -> NodeModelDownloads {
        NodeModelDownloads {
            transport: self,
            view,
            observations,
            limit: timing.request,
        }
    }
}

/// A hosting node's live source of file-scoped Hub credentials.
#[derive(Clone)]
pub struct NodeModelDownloads {
    transport: ModelDownloadTransport,
    view: AcceptedNodeViewAuthority,
    observations: NodeControlObservations,
    limit: Duration,
}

impl NodeModelDownloads {
    /// Reads the credential for one assigned transfer, including connection and registration
    /// waits in the private request deadline.
    pub async fn token(
        &self,
        deployment_id: String,
        generation: u64,
    ) -> Result<Option<SecretValue>, Status> {
        real_time::bound(self.limit, async {
            let mut connected = self.observations.wait_for_registration().await?;
            let mut view = self
                .view
                .accepted_view_reference()
                .ok_or_else(|| Status::unavailable("no active node view"))?;
            loop {
                let result = self
                    .lookup(view.clone(), deployment_id.clone(), generation)
                    .await;
                // Only an offered but superseded reference can be retried. Never send the
                // same reference again or carry a lookup across a control stream change.
                if !matches!(&result, Err(error) if error.code() == tonic::Code::Aborted) {
                    return result;
                }
                view = tokio::select! {
                    biased;
                    _ = connected.changed() => {
                        return Err(Status::unavailable("node control stream disconnected"));
                    }
                    next = self.view.newer_view_reference(&view) => {
                        next.ok_or_else(|| Status::unavailable("node view session ended"))?
                    }
                };
            }
        })
        .await
        .map_err(|_| Status::deadline_exceeded("model download credential lookup timed out"))?
    }

    async fn lookup(
        &self,
        view: NodeViewReference,
        deployment_id: String,
        generation: u64,
    ) -> Result<Option<SecretValue>, Status> {
        match &self.transport {
            ModelDownloadTransport::Local { node_id, publisher } => {
                read_token(
                    publisher.clone(),
                    node_id.clone(),
                    view,
                    deployment_id,
                    generation,
                )
                .await
            }
            ModelDownloadTransport::Remote(channel) => {
                let token = ModelDownloadServiceClient::new(channel.clone())
                    .lookup_hugging_face_token(LookupHuggingFaceTokenRequest {
                        view: Some(view),
                        model_deployment_id: deployment_id,
                        lifecycle_generation: generation,
                    })
                    .await?
                    .into_inner()
                    .token;
                if token
                    .as_deref()
                    .is_some_and(|token| !crate::validation::valid_hugging_face_token(token))
                {
                    return Err(Status::data_loss("invalid download credentials"));
                }
                Ok(token.map(SecretValue::new))
            }
        }
    }
}

/// Manager-only receiver for workers authenticated at private ingress.
pub struct ModelDownloadReceiver {
    publisher: ManagerNodeViewPublisher,
    authorization: AuthenticatedRoleAuthorization,
}

impl ModelDownloadReceiver {
    /// Uses the publisher and process fences of the node control streams on this listener.
    pub fn server(
        streams: &ManagerNodeControlStreams,
        context: &PrivateServiceContext,
    ) -> ModelDownloadServiceServer<Self> {
        ModelDownloadServiceServer::new(Self {
            publisher: streams.publisher(),
            authorization: context.authorize_role(PrivateNodeRole::Worker),
        })
    }
}

#[tonic::async_trait]
impl ModelDownloadService for ModelDownloadReceiver {
    async fn lookup_hugging_face_token(
        &self,
        request: Request<LookupHuggingFaceTokenRequest>,
    ) -> Result<Response<LookupHuggingFaceTokenResponse>, Status> {
        let identity = self.authorization.authorize(&request)?;
        let request = request.into_inner();
        let view = request
            .view
            .filter(|view| {
                self.authorization.receiver_role() == PrivateNodeRole::Manager
                    && view.site_id == identity.site_id
            })
            .ok_or_else(|| Status::permission_denied("model download not authorized"))?;
        let token = read_token(
            self.publisher.clone(),
            identity.node_id,
            view,
            request.model_deployment_id,
            request.lifecycle_generation,
        )
        .await?;
        Ok(Response::new(LookupHuggingFaceTokenResponse {
            token: token.map(|value| value.expose().to_owned()),
        }))
    }
}

async fn read_token(
    publisher: ManagerNodeViewPublisher,
    node_id: String,
    view: NodeViewReference,
    deployment_id: String,
    generation: u64,
) -> Result<Option<SecretValue>, Status> {
    run_commit_section(move || {
        publisher.download_token(&node_id, &view, &deployment_id, generation)
    })
    .await?
}
