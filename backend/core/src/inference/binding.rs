//! Binding of engine integrations to one exact realized service.
//!
//! A binding ties an engine's readiness probe and invoker to one deployment, realization, service
//! and revision. The resolver reuses a binding for the same identity and revokes it for good when
//! the service is retired, so a revoked binding never serves again.

use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use dotcore_proto::dotcore::catalog::v1::ThinkingDeclaration;
use dotcore_proto::dotcore::engine::v1::ResolvedEngineModelState;
use dotcore_proto::dotcore::inference::v1::{ChatRequest, DecisionRequest};
use dotcore_proto::dotcore::model::v1::{ResolvedLocalModelDeploymentSnapshot, StartedContext};
use dotcore_proto::dotcore::telemetry::record::v1::startup::EngineFigures;
use tokio::sync::watch;

use super::{
    ChatResponse, DecisionResponse, EngineInvoker, EngineProbeError, EngineReadiness,
    EngineReadinessProbe, InferenceAttempt, InferenceCancellation, InferenceCancellationReason,
    InferenceError, InferenceFuture, ReportedContext, StartedContextReadError,
};

/// Exact process-local identity for one bound engine service.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct EngineBindingIdentity {
    deployment_id: String,
    realization_id: String,
    service_name: String,
    revision: u64,
}

impl EngineBindingIdentity {
    /// Builds an identity tied to one deployment, realization, named service, and revision.
    pub(crate) fn new(
        deployment_id: impl Into<String>,
        realization_id: impl Into<String>,
        service_name: impl Into<String>,
        revision: u64,
    ) -> Result<Self, EngineBindingIdentityError> {
        let deployment_id = deployment_id.into();
        let realization_id = realization_id.into();
        let service_name = service_name.into();
        if deployment_id.is_empty() {
            return Err(EngineBindingIdentityError::EmptyDeployment);
        }
        if realization_id.is_empty() {
            return Err(EngineBindingIdentityError::EmptyRealization);
        }
        if service_name.is_empty() {
            return Err(EngineBindingIdentityError::EmptyService);
        }
        if revision == 0 {
            return Err(EngineBindingIdentityError::ZeroRevision);
        }
        Ok(Self {
            deployment_id,
            realization_id,
            service_name,
            revision,
        })
    }

    pub(crate) fn deployment_id(&self) -> &str {
        &self.deployment_id
    }

    pub(crate) fn realization_id(&self) -> &str {
        &self.realization_id
    }

    pub(crate) fn service_name(&self) -> &str {
        &self.service_name
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }
}

/// Invalid engine-binding identity input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum EngineBindingIdentityError {
    #[error("engine binding requires a deployment identity")]
    EmptyDeployment,

    #[error("engine binding requires a realization identity")]
    EmptyRealization,

    #[error("engine binding requires a service name")]
    EmptyService,

    #[error("engine binding revision must be non-zero")]
    ZeroRevision,
}

/// Transport or native access resolved from one opaque runtime service reference.
pub(crate) enum EngineServiceAccess {
    Loopback { host: std::net::Ipv4Addr, port: u16 },

    Native(Arc<dyn NativeInferenceProvider>),
}

/// Input for binding an engine integration to one exact realized service.
pub(crate) struct EngineBindingRequest {
    pub identity: EngineBindingIdentity,
    pub served_model_id: String,
    pub resolved_engine_state: ResolvedEngineModelState,
    pub access: EngineServiceAccess,

    /// How the deployment's model controls thinking, when its configuration declares it.
    pub thinking: Option<ThinkingDeclaration>,
}

/// Engine-specific serving integration selected independently of runtime implementation.
pub(crate) trait EngineServingIntegration: Send + Sync {
    fn bind(&self, request: EngineBindingRequest) -> Result<EngineBinding, EngineBindingError>;
}

/// Native serving implementation registered beside a runtime realization.
pub(crate) trait NativeInferenceProvider: Send + Sync {
    fn bind(
        &self,
        identity: EngineBindingIdentity,
        served_model_id: String,
    ) -> Result<EngineBinding, EngineBindingError>;

    /// What the provider's engine reports about the context it started a deployment with; it
    /// reports nothing unless it says otherwise.
    fn started_context(
        &self,
        _snapshot: &ResolvedLocalModelDeploymentSnapshot,
    ) -> Result<ReportedContext, StartedContextReadError> {
        Ok(ReportedContext::default())
    }
}

/// Resolves exact service identity to transport or a retained native provider.
#[derive(Clone, Default)]
pub(crate) struct EngineBindingResolver {
    bindings: Arc<RwLock<HashMap<EngineBindingIdentity, RetainedEngineBinding>>>,

    /// The last binding instance issued, shared by every identity.
    issued: Arc<AtomicU64>,
}

struct RetainedEngineBinding {
    served_model_id: String,
    binding: EngineBinding,
    revocation: watch::Sender<Option<InferenceCancellationReason>>,
}

impl EngineBindingResolver {
    pub(crate) fn issue_identity(
        deployment_id: impl Into<String>,
        realization_id: impl Into<String>,
        service_name: impl Into<String>,
        revision: u64,
    ) -> Result<EngineBindingIdentity, EngineBindingIdentityError> {
        EngineBindingIdentity::new(deployment_id, realization_id, service_name, revision)
    }

    /// Removes terminal binding state after its exact service is confirmed inactive.
    pub(crate) fn retire_inactive(&self, identity: &EngineBindingIdentity) -> bool {
        let retained = self
            .bindings
            .write()
            .unwrap_or_else(|value| value.into_inner())
            .remove(identity);
        if let Some(retained) = retained {
            retained.binding.revoke();
            true
        } else {
            false
        }
    }

    /// Removes binding state after every realization for a deployment is confirmed inactive.
    pub(crate) fn retire_inactive_deployment(&self, deployment_id: &str) -> usize {
        let identities = self
            .bindings
            .read()
            .unwrap_or_else(|value| value.into_inner())
            .keys()
            .filter(|identity| identity.deployment_id() == deployment_id)
            .cloned()
            .collect::<Vec<_>>();
        let mut retired = 0;
        for identity in identities {
            retired += usize::from(self.retire_inactive(&identity));
        }
        retired
    }

    pub(crate) fn bind(
        &self,
        integration: &dyn EngineServingIntegration,
        request: EngineBindingRequest,
    ) -> Result<EngineBinding, EngineBindingError> {
        let identity = request.identity.clone();
        let served_model_id = request.served_model_id.clone();
        if let Some(retained) = self
            .bindings
            .read()
            .unwrap_or_else(|value| value.into_inner())
            .get(&identity)
        {
            return retained_binding(retained, &served_model_id);
        }
        let binding = integration.bind(request)?;
        let (revocation, _) = watch::channel(None);
        let instance = self.issued.fetch_add(1, Ordering::Relaxed) + 1;
        let binding = EngineBinding::new(
            identity.clone(),
            Arc::new(RevocableProbe {
                inner: Arc::clone(binding.probe()),
                revocation: revocation.subscribe(),
            }),
            Arc::new(RevocableInvoker {
                inner: Arc::clone(binding.invoker()),
                revocation: revocation.subscribe(),
            }),
        )
        .with_revocation(revocation.clone())
        .with_instance(instance);
        let mut bindings = self
            .bindings
            .write()
            .unwrap_or_else(|value| value.into_inner());
        if let Some(retained) = bindings.get(&identity) {
            return retained_binding(retained, &served_model_id);
        }
        bindings.insert(
            identity,
            RetainedEngineBinding {
                served_model_id,
                binding: binding.clone(),
                revocation,
            },
        );
        Ok(binding)
    }
}

fn retained_binding(
    retained: &RetainedEngineBinding,
    served_model_id: &str,
) -> Result<EngineBinding, EngineBindingError> {
    if retained.served_model_id != served_model_id {
        return Err(EngineBindingError::Invalid(
            "retained binding model identity changed".to_owned(),
        ));
    }
    if retained.revocation.borrow().is_some() {
        return Err(EngineBindingError::Unavailable(
            "retained binding was revoked".to_owned(),
        ));
    }
    Ok(retained.binding.clone())
}

struct RevocableProbe {
    inner: Arc<dyn EngineReadinessProbe>,
    revocation: watch::Receiver<Option<InferenceCancellationReason>>,
}

impl EngineReadinessProbe for RevocableProbe {
    fn probe<'a>(
        &'a self,
        cancellation: InferenceCancellation,
    ) -> InferenceFuture<'a, Result<EngineReadiness, EngineProbeError>> {
        if self.revocation.borrow().is_some() {
            return Box::pin(std::future::ready(Err(EngineProbeError::Transient)));
        }
        self.inner
            .probe(cancellation.with_binding_revocation(self.revocation.clone()))
    }
}

struct RevocableInvoker {
    inner: Arc<dyn EngineInvoker>,
    revocation: watch::Receiver<Option<InferenceCancellationReason>>,
}

impl EngineInvoker for RevocableInvoker {
    fn invoke<'a>(
        &'a self,
        request: ChatRequest,
        cancellation: InferenceCancellation,
    ) -> InferenceFuture<'a, InferenceAttempt<ChatResponse>> {
        if self.revocation.borrow().is_some() {
            return Box::pin(std::future::ready(Err(InferenceError::Cancelled(
                InferenceCancellationReason::RouteRevoked,
            ))));
        }
        self.inner.invoke(
            request,
            cancellation.with_binding_revocation(self.revocation.clone()),
        )
    }

    fn invoke_decision<'a>(
        &'a self,
        request: DecisionRequest,
        cancellation: InferenceCancellation,
    ) -> InferenceFuture<'a, InferenceAttempt<DecisionResponse>> {
        if self.revocation.borrow().is_some() {
            return Box::pin(std::future::ready(Err(InferenceError::Cancelled(
                InferenceCancellationReason::RouteRevoked,
            ))));
        }
        self.inner.invoke_decision(
            request,
            cancellation.with_binding_revocation(self.revocation.clone()),
        )
    }
}

/// Failure to bind one realized service to its selected engine integration.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EngineBindingError {
    #[error("engine service binding is unavailable: {0}")]
    Unavailable(String),

    #[error("engine service binding is invalid: {0}")]
    Invalid(String),
}

/// Process-local engine capabilities tied to one exact runtime realization.
#[derive(Clone)]
pub(crate) struct EngineBinding {
    identity: EngineBindingIdentity,
    probe: Arc<dyn EngineReadinessProbe>,
    invoker: Arc<dyn EngineInvoker>,
    revocation: Option<watch::Sender<Option<InferenceCancellationReason>>>,

    /// Which binding of its identity this is: the resolver numbers each binding it issues anew,
    /// so one issued after the identity's previous binding retired, as when its engine restarts
    /// in place, is told apart from it. Zero for a binding no resolver issued.
    instance: u64,

    /// The context the engine started with and the figures about itself it gave with it, read
    /// once for the realization and shared by every clone of the binding.
    started: Arc<OnceLock<(Option<StartedContext>, Option<EngineFigures>)>>,
}

impl EngineBinding {
    pub(crate) fn new(
        identity: EngineBindingIdentity,
        probe: Arc<dyn EngineReadinessProbe>,
        invoker: Arc<dyn EngineInvoker>,
    ) -> Self {
        Self {
            identity,
            probe,
            invoker,
            revocation: None,
            instance: 0,
            started: Arc::default(),
        }
    }

    fn with_instance(mut self, instance: u64) -> Self {
        self.instance = instance;
        self
    }

    /// This binding numbered as the resolver's `instance`th, for tests that stand in for a
    /// resolver issuing it.
    #[cfg(test)]
    pub(crate) fn issued_for_test(self, instance: u64) -> Self {
        self.with_instance(instance)
    }

    fn with_revocation(
        mut self,
        revocation: watch::Sender<Option<InferenceCancellationReason>>,
    ) -> Self {
        self.revocation = Some(revocation);
        self
    }

    pub(crate) fn revoke(&self) -> bool {
        self.revocation.as_ref().is_some_and(|revocation| {
            revocation.send_if_modified(|reason| {
                if reason.is_some() {
                    return false;
                }
                *reason = Some(InferenceCancellationReason::RouteRevoked);
                true
            })
        })
    }

    pub(crate) fn identity(&self) -> &EngineBindingIdentity {
        &self.identity
    }

    /// Which binding of its identity this is; see the field.
    pub(crate) fn instance(&self) -> u64 {
        self.instance
    }

    pub(crate) fn probe(&self) -> &Arc<dyn EngineReadinessProbe> {
        &self.probe
    }

    pub(crate) fn invoker(&self) -> &Arc<dyn EngineInvoker> {
        &self.invoker
    }

    /// The context the engine started with: none until it is read, then what the read found,
    /// which is none when the engine reported nothing.
    pub(crate) fn started_context(&self) -> Option<Option<StartedContext>> {
        self.started.get().map(|(context, _)| *context)
    }

    /// The figures about itself the engine gave with its started context; none until it is read,
    /// or when the engine gave none.
    pub(crate) fn engine_figures(&self) -> Option<EngineFigures> {
        self.started.get().and_then(|(_, figures)| *figures)
    }

    /// Keeps the context the engine started with and the figures it gave with it; the first read
    /// of a realization stays.
    pub(crate) fn record_started_context(
        &self,
        context: Option<StartedContext>,
        engine_figures: Option<EngineFigures>,
    ) {
        let _ = self.started.set((context, engine_figures));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use dotcore_proto::dotcore::inference::v1::{
        ChatCompletionResult, ChatRequest, DecisionResult,
    };

    use super::*;
    use crate::inference::{ChatResponse, inference_cancellation};

    struct ReadyProbe;

    impl EngineReadinessProbe for ReadyProbe {
        fn probe<'a>(
            &'a self,
            _: InferenceCancellation,
        ) -> InferenceFuture<'a, Result<EngineReadiness, EngineProbeError>> {
            Box::pin(std::future::ready(Ok(EngineReadiness::Ready {
                served_model_id: "model-a".to_owned(),
            })))
        }
    }

    struct CompleteInvoker;

    impl EngineInvoker for CompleteInvoker {
        fn invoke<'a>(
            &'a self,
            request: ChatRequest,
            _: InferenceCancellation,
        ) -> InferenceFuture<'a, InferenceAttempt<ChatResponse>> {
            Box::pin(std::future::ready(Ok(ChatResponse::Complete(
                ChatCompletionResult {
                    completion_id: format!("completion-{}", request.model_id),
                    ..Default::default()
                },
            ))))
        }

        fn invoke_decision<'a>(
            &'a self,
            _: DecisionRequest,
            _: InferenceCancellation,
        ) -> InferenceFuture<'a, InferenceAttempt<DecisionResponse>> {
            Box::pin(std::future::ready(Ok(DecisionResponse::Complete(
                DecisionResult::default(),
            ))))
        }
    }

    struct TestNativeProvider;

    impl NativeInferenceProvider for TestNativeProvider {
        fn bind(
            &self,
            identity: EngineBindingIdentity,
            _: String,
        ) -> Result<EngineBinding, EngineBindingError> {
            Ok(test_binding(identity))
        }
    }

    struct AlphaIntegration;

    impl EngineServingIntegration for AlphaIntegration {
        fn bind(&self, request: EngineBindingRequest) -> Result<EngineBinding, EngineBindingError> {
            bind_test_access(request)
        }
    }

    struct BetaIntegration;

    impl EngineServingIntegration for BetaIntegration {
        fn bind(&self, request: EngineBindingRequest) -> Result<EngineBinding, EngineBindingError> {
            bind_test_access(request)
        }
    }

    struct RecordingIntegration {
        ports: Arc<Mutex<Vec<u16>>>,
    }

    impl EngineServingIntegration for RecordingIntegration {
        fn bind(&self, request: EngineBindingRequest) -> Result<EngineBinding, EngineBindingError> {
            let EngineServiceAccess::Loopback { host, port } = request.access else {
                return Err(EngineBindingError::Invalid(
                    "recording integration requires loopback access".to_owned(),
                ));
            };
            assert_eq!(host, std::net::Ipv4Addr::LOCALHOST);
            self.ports.lock().expect("recorded ports").push(port);
            Ok(test_binding(request.identity))
        }
    }

    fn bind_test_access(
        request: EngineBindingRequest,
    ) -> Result<EngineBinding, EngineBindingError> {
        match request.access {
            EngineServiceAccess::Loopback { host, port } => {
                assert_eq!(host, std::net::Ipv4Addr::LOCALHOST);
                assert_ne!(port, 0);
                Ok(test_binding(request.identity))
            }
            EngineServiceAccess::Native(provider) => {
                provider.bind(request.identity, request.served_model_id)
            }
        }
    }

    fn test_binding(identity: EngineBindingIdentity) -> EngineBinding {
        EngineBinding::new(identity, Arc::new(ReadyProbe), Arc::new(CompleteInvoker))
    }

    #[test]
    fn two_engine_integrations_bind_one_realization_without_runtime_branching() {
        let alpha = AlphaIntegration
            .bind(EngineBindingRequest {
                identity: EngineBindingIdentity::new("deployment-a", "realization-a", "alpha", 1)
                    .expect("alpha identity"),
                served_model_id: "model-a".to_owned(),
                resolved_engine_state: ResolvedEngineModelState::default(),
                access: EngineServiceAccess::Loopback {
                    host: std::net::Ipv4Addr::LOCALHOST,
                    port: 8080,
                },
                thinking: None,
            })
            .expect("alpha binding");
        let beta = BetaIntegration
            .bind(EngineBindingRequest {
                identity: EngineBindingIdentity::new("deployment-a", "realization-a", "beta", 1)
                    .expect("beta identity"),
                served_model_id: "model-a".to_owned(),
                resolved_engine_state: ResolvedEngineModelState::default(),
                access: EngineServiceAccess::Native(Arc::new(TestNativeProvider)),
                thinking: None,
            })
            .expect("beta binding");

        assert_eq!(alpha.identity().realization_id(), "realization-a");
        assert_eq!(beta.identity().realization_id(), "realization-a");
        assert_eq!(alpha.identity().service_name(), "alpha");
        assert_eq!(beta.identity().service_name(), "beta");
    }

    #[test]
    fn one_engine_integration_binds_transport_and_native_access() {
        let bind = |access| {
            AlphaIntegration
                .bind(EngineBindingRequest {
                    identity: EngineBindingIdentity::new(
                        "deployment-a",
                        "realization-a",
                        "inference",
                        1,
                    )
                    .expect("binding identity"),
                    served_model_id: "model-a".to_owned(),
                    resolved_engine_state: ResolvedEngineModelState::default(),
                    access,
                    thinking: None,
                })
                .expect("engine binding")
        };

        let transport = bind(EngineServiceAccess::Loopback {
            host: std::net::Ipv4Addr::LOCALHOST,
            port: 8080,
        });
        let native = bind(EngineServiceAccess::Native(Arc::new(TestNativeProvider)));

        assert_eq!(transport.identity(), native.identity());
    }

    #[tokio::test]
    async fn binding_keeps_identity_probe_and_invoker_separate() {
        let identity = EngineBindingIdentity::new("deployment-a", "realization-a", "inference", 7)
            .expect("valid binding identity");
        let binding = EngineBinding::new(
            identity.clone(),
            Arc::new(ReadyProbe),
            Arc::new(CompleteInvoker),
        );
        let (_cancellation_signal, cancellation) = inference_cancellation();

        assert_eq!(binding.identity(), &identity);
        assert_eq!(
            binding
                .probe()
                .probe(cancellation.clone())
                .await
                .expect("probe succeeds"),
            EngineReadiness::Ready {
                served_model_id: "model-a".to_owned(),
            }
        );
        let Ok(ChatResponse::Complete(result)) = binding
            .invoker()
            .invoke(
                ChatRequest {
                    model_id: "model-a".to_owned(),
                    ..Default::default()
                },
                cancellation,
            )
            .await
        else {
            panic!("fake invoker must return one complete response")
        };
        assert_eq!(result.completion_id, "completion-model-a");
    }

    #[tokio::test]
    async fn resolver_reuses_then_terminally_revokes_one_exact_binding() {
        let resolver = EngineBindingResolver::default();
        let identity = EngineBindingIdentity::new("deployment-a", "realization-a", "inference", 1)
            .expect("binding identity");
        let bind = || {
            resolver.bind(
                &AlphaIntegration,
                EngineBindingRequest {
                    identity: identity.clone(),
                    served_model_id: "model-a".to_owned(),
                    resolved_engine_state: ResolvedEngineModelState::default(),
                    access: EngineServiceAccess::Native(Arc::new(TestNativeProvider)),
                    thinking: None,
                },
            )
        };
        let first = bind().expect("first binding");
        let second = bind().expect("reused binding");

        assert_eq!(first.identity(), second.identity());
        assert_eq!((first.instance(), second.instance()), (1, 1));
        assert!(first.revoke());
        assert!(!first.revoke());
        assert!(matches!(bind(), Err(EngineBindingError::Unavailable(_))));
        let (_, cancellation) = inference_cancellation();
        assert!(matches!(
            first
                .invoker()
                .invoke(ChatRequest::default(), cancellation.clone())
                .await,
            Err(InferenceError::Cancelled(
                InferenceCancellationReason::RouteRevoked
            ))
        ));
        assert!(matches!(
            first
                .invoker()
                .invoke_decision(DecisionRequest::default(), cancellation)
                .await,
            Err(InferenceError::Cancelled(
                InferenceCancellationReason::RouteRevoked
            ))
        ));
        assert!(resolver.retire_inactive(&identity));
    }

    #[tokio::test]
    async fn inactive_retirement_rebinds_same_identity_to_changed_endpoint() {
        let resolver = EngineBindingResolver::default();
        let identity = EngineBindingIdentity::new("deployment-a", "realization-a", "inference", 1)
            .expect("binding identity");
        let ports = Arc::new(Mutex::new(Vec::new()));
        let integration = RecordingIntegration {
            ports: ports.clone(),
        };
        let bind = |port| {
            resolver.bind(
                &integration,
                EngineBindingRequest {
                    identity: identity.clone(),
                    served_model_id: "model-a".to_owned(),
                    resolved_engine_state: ResolvedEngineModelState::default(),
                    access: EngineServiceAccess::Loopback {
                        host: std::net::Ipv4Addr::LOCALHOST,
                        port,
                    },
                    thinking: None,
                },
            )
        };

        let previous = bind(8080).expect("initial endpoint binding");
        assert_eq!(resolver.retire_inactive_deployment("deployment-a"), 1);
        let resumed = bind(9090).expect("resumed endpoint binding");
        assert_eq!(resolver.retire_inactive_deployment("deployment-a"), 1);
        let restarted = bind(9090).expect("binding after an in-place restart");

        // Each binding issued anew for the same identity is another instance.
        assert_eq!(
            (
                previous.instance(),
                resumed.instance(),
                restarted.instance()
            ),
            (1, 2, 3)
        );
        assert_eq!(restarted.identity(), resumed.identity());

        assert_eq!(*ports.lock().expect("recorded ports"), [8080, 9090, 9090]);
        assert!(
            !previous.revoke(),
            "inactive binding must already be revoked"
        );
        let (_, cancellation) = inference_cancellation();
        assert!(matches!(
            restarted
                .invoker()
                .invoke(ChatRequest::default(), cancellation)
                .await,
            Ok(ChatResponse::Complete(_))
        ));
    }

    #[test]
    fn deployment_retirement_removes_only_bindings_confirmed_inactive() {
        let resolver = EngineBindingResolver::default();
        for (deployment, realization) in [
            ("deployment-a", "realization-1"),
            ("deployment-a", "realization-2"),
            ("deployment-b", "realization-1"),
        ] {
            let identity = EngineBindingIdentity::new(deployment, realization, "inference", 1)
                .expect("binding identity");
            resolver
                .bind(
                    &AlphaIntegration,
                    EngineBindingRequest {
                        identity,
                        served_model_id: "model-a".to_owned(),
                        resolved_engine_state: ResolvedEngineModelState::default(),
                        access: EngineServiceAccess::Native(Arc::new(TestNativeProvider)),
                        thinking: None,
                    },
                )
                .expect("binding");
        }

        assert_eq!(resolver.retire_inactive_deployment("deployment-a"), 2);
        assert_eq!(resolver.retire_inactive_deployment("deployment-a"), 0);
        assert_eq!(resolver.retire_inactive_deployment("deployment-b"), 1);
    }

    #[test]
    fn binding_identity_rejects_empty_parts_and_zero_revision() {
        assert_eq!(
            EngineBindingIdentity::new("", "realization", "inference", 1),
            Err(EngineBindingIdentityError::EmptyDeployment)
        );
        assert_eq!(
            EngineBindingIdentity::new("deployment", "", "inference", 1),
            Err(EngineBindingIdentityError::EmptyRealization)
        );
        assert_eq!(
            EngineBindingIdentity::new("deployment", "realization", "", 1),
            Err(EngineBindingIdentityError::EmptyService)
        );
        assert_eq!(
            EngineBindingIdentity::new("deployment", "realization", "inference", 0),
            Err(EngineBindingIdentityError::ZeroRevision)
        );
    }
}
