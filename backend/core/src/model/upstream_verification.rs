//! Controller-private upstream verification transport and deterministic health state.

use std::{
    error::Error,
    future::Future,
    pin::Pin,
    time::{Duration, SystemTime},
};

use dotcore_domain::{
    deployment::secret::SecretValue,
    real_time,
    timing::{ModelTiming, RetrySchedule},
};
use dotcore_proto::dotcore::model::v1::{
    SharedModelState, SharingSiteConnection, SharingSiteObservation,
    UpstreamModelDesiredConfiguration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    access::{ListedModelState, SharedModelListing, is_version_mismatch},
    upstream_endpoint::{TunnelReachError, UpstreamEndpoint},
};

use super::upstream_reach::UpstreamReach;

/// Longest one verification of an upstream endpoint may take.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const MAX_PROBE_BODY_BYTES: usize = 64 * 1024;

/// A controller-requested HTTP verification operation: one model discovery request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerificationRequest {
    pub(crate) url: url::Url,

    /// The `Authorization` value the request carries, if any; a credential.
    pub(crate) authorization: Option<SecretValue>,

    /// Other headers the endpoint needs, such as the share entry point version.
    pub(crate) headers: Vec<(&'static str, String)>,
}

/// The bounded HTTP evidence returned by the verification boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerificationObservation {
    pub(crate) status: u16,
    pub(crate) minimum_retry: Option<Duration>,
    pub(crate) body: Vec<u8>,
}

/// Controller-private HTTP capability that executes only verification requests.
pub(crate) trait VerificationHttp: Send + Sync {
    fn verify(
        &self,
        request: VerificationRequest,
        cancellation: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<VerificationObservation, VerificationTransportError>>
                + Send
                + '_,
        >,
    >;
}

/// Structured TLS causes relevant to safe serving eligibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum TlsFailure {
    #[error("TLS certificate identity failed")]
    CertificateIdentity,

    #[error("TLS negotiation failed")]
    Other,
}

/// Transport-level verification failures that do not expose request credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum VerificationTransportError {
    #[error("cancelled")]
    Cancelled,

    #[error("timed out")]
    Timeout,

    #[error("DNS lookup failed")]
    Dns,

    #[error("{0}")]
    Tls(TlsFailure),

    #[error("network failed")]
    Network,

    #[error("response body exceeded the verification limit")]
    BodyTooLarge,

    #[error("response was invalid")]
    InvalidResponse,
}

/// Production controller verification transport with redirects disabled.
pub(crate) struct ReqwestVerificationHttp {
    client: reqwest::Client,
}

impl ReqwestVerificationHttp {
    pub(crate) fn new() -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }
}

impl VerificationHttp for ReqwestVerificationHttp {
    fn verify(
        &self,
        request: VerificationRequest,
        cancellation: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<VerificationObservation, VerificationTransportError>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let mut outbound = self.client.get(request.url);
            if let Some(authorization) = &request.authorization {
                outbound = outbound.header("authorization", authorization.expose());
            }
            for (name, value) in request.headers {
                outbound = outbound.header(name, value);
            }
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(VerificationTransportError::Cancelled),
                result = real_time::bound(PROBE_TIMEOUT, async {
                    let response = outbound.send().await.map_err(classify_reqwest_error)?;
                    let status = response.status().as_u16();
                    let minimum_retry = minimum_retry_delay(response.headers(), real_time::wall_now());
                    let mut body = Vec::new();
                    let mut stream = response.bytes_stream();
                    use futures_util::StreamExt;
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk.map_err(classify_reqwest_error)?;
                        if body.len().saturating_add(chunk.len()) > MAX_PROBE_BODY_BYTES {
                            return Err(VerificationTransportError::BodyTooLarge);
                        }
                        body.extend_from_slice(&chunk);
                    }
                    Ok(VerificationObservation {
                        status,
                        minimum_retry,
                        body,
                    })
                }) => result.map_err(|_| VerificationTransportError::Timeout)?,
            }
        })
    }
}

/// Controller-only normalized probe outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeClassification {
    Success,
    TransientFailure,
    ImmediateWithdrawal,
}

/// Per-deployment health hysteresis independent of controller scheduling.
#[derive(Clone, Debug)]
pub(crate) struct HealthState {
    ready: bool,
    consecutive_successes: u8,
    consecutive_failures: u8,
    has_verified: bool,
}

impl HealthState {
    pub(crate) fn new() -> Self {
        Self {
            ready: false,
            consecutive_successes: 0,
            consecutive_failures: 0,
            has_verified: false,
        }
    }

    /// Records evidence and returns whether eligibility changed.
    pub(crate) fn record(&mut self, classification: ProbeClassification) -> bool {
        let was_ready = self.ready;
        match classification {
            ProbeClassification::Success => {
                self.consecutive_successes = self.consecutive_successes.saturating_add(1);
                self.consecutive_failures = 0;
                if !self.has_verified || self.consecutive_successes >= 2 {
                    self.ready = true;
                    self.has_verified = true;
                }
            }
            ProbeClassification::TransientFailure => {
                self.consecutive_successes = 0;
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= 3 {
                    self.ready = false;
                }
            }
            ProbeClassification::ImmediateWithdrawal => {
                self.consecutive_successes = 0;
                self.consecutive_failures = 0;
                self.ready = false;
            }
        }
        was_ready != self.ready
    }

    pub(crate) fn ready(&self) -> bool {
        self.ready
    }
}

/// Injected stable per-target healthy-probe jitter source.
pub(crate) trait HealthJitter: Send + Sync {
    fn fraction(&self, deployment_id: &str) -> f64;
}

/// Stable identifier-derived jitter that spreads healthy probes without nondeterministic scheduling.
pub(crate) struct StableHealthJitter;
impl HealthJitter for StableHealthJitter {
    fn fraction(&self, deployment_id: &str) -> f64 {
        let hash = deployment_id.bytes().fold(0_u64, |value, byte| {
            value.wrapping_mul(31).wrapping_add(u64::from(byte))
        });
        (hash % 401) as f64 / 1000.0 - 0.2
    }
}

/// Controller-owned injectable health boundary dependencies.
pub(crate) struct HealthDependencies {
    pub(crate) verification_http: std::sync::Arc<dyn VerificationHttp>,

    /// Reaches each endpoint, directly or through a tunnel to another site.
    pub(crate) reach: UpstreamReach,

    pub(crate) jitter: std::sync::Arc<dyn HealthJitter>,
}

/// Time-injected per-target health scheduling and stale-readiness control.
#[derive(Clone, Debug)]
pub(crate) struct HealthSchedule {
    health: HealthState,
    timing: ModelTiming,
    friend: bool,
    retry: RetrySchedule,
    last_success_at: Option<Instant>,
    next_probe_at: Instant,
    next_refresh_at: Instant,
}

impl HealthSchedule {
    /// Starts a target's schedule at `now`, pacing its verifications by `timing`. A `friend`'s
    /// model, reached through a share, never waits longer than the friend retry limit after a
    /// failure, and confirms a recovery after a short delay instead of a healthy interval.
    pub(crate) fn new(now: Instant, timing: ModelTiming, friend: bool) -> Self {
        let mut backoff = timing.upstream_retry;
        if friend {
            backoff.max = backoff.max.min(timing.friend_retry_max);
        }
        Self {
            health: HealthState::new(),
            timing,
            friend,
            retry: RetrySchedule::new(backoff),
            last_success_at: None,
            next_probe_at: now,
            next_refresh_at: now,
        }
    }
    pub(crate) fn due(&self, now: Instant) -> bool {
        now >= self.next_probe_at
    }
    pub(crate) fn next_probe_at(&self) -> Instant {
        self.next_probe_at
    }
    pub(crate) fn ready(&self) -> bool {
        self.health.ready()
    }

    /// A requested refresh has its own cooldown, independent of scheduled retry delays.
    pub(crate) fn refresh_due(&self, now: Instant) -> bool {
        now >= self.next_refresh_at
    }

    pub(crate) fn finish_refresh(&mut self, now: Instant) {
        self.next_refresh_at = now + self.timing.friend_refresh_cooldown;
    }

    /// Applies an extra probe without spending a scheduled retry. Once confirmed, health goes
    /// back to its healthy pace. A first success alone does not push the scheduled retry out,
    /// though a friend's model brings it in to its confirmation delay, as after a scheduled one.
    pub(crate) fn record_early(
        &mut self,
        now: Instant,
        classification: ProbeClassification,
        jitter_fraction: f64,
    ) {
        self.health.record(classification);
        if classification == ProbeClassification::Success {
            self.last_success_at = Some(now);
            if self.health.ready() {
                self.retry.reset();
                self.next_probe_at =
                    now + healthy_delay(self.timing.upstream_healthy_interval, jitter_fraction);
            } else if self.friend {
                self.next_probe_at = self
                    .next_probe_at
                    .min(now + self.timing.friend_confirmation_delay);
            }
        }
    }
    /// Applies one result at monotonic time `now` and returns eligibility change.
    pub(crate) fn record(
        &mut self,
        now: Instant,
        classification: ProbeClassification,
        minimum_retry: Option<Duration>,
        jitter_fraction: f64,
    ) -> bool {
        let changed = self.health.record(classification);
        match classification {
            ProbeClassification::Success => {
                self.last_success_at = Some(now);
                self.retry.reset();
                self.next_probe_at = now
                    + if self.friend && !self.health.ready() {
                        self.timing.friend_confirmation_delay
                    } else {
                        healthy_delay(self.timing.upstream_healthy_interval, jitter_fraction)
                    };
            }
            ProbeClassification::TransientFailure | ProbeClassification::ImmediateWithdrawal => {
                self.next_probe_at = now + self.retry.next(minimum_retry)
            }
        }
        changed
    }
    /// Applies at monotonic time `now` one failure that lasts until something changes at the
    /// endpoint, such as a version mismatch: it withdraws the target and probes again at the
    /// healthy pace rather than backing off.
    pub(crate) fn record_lasting_failure(&mut self, now: Instant, jitter_fraction: f64) {
        self.health.record(ProbeClassification::ImmediateWithdrawal);
        self.next_probe_at =
            now + healthy_delay(self.timing.upstream_healthy_interval, jitter_fraction);
    }
    /// Withdraws an otherwise eligible target once no successful evidence remains fresh.
    pub(crate) fn withdraw_if_stale(&mut self, now: Instant) -> bool {
        let stale = self.last_success_at.is_some_and(|success| {
            now.saturating_duration_since(success) >= self.timing.upstream_success_max_age
        });
        if stale && self.health.ready {
            self.health.ready = false;
            true
        } else {
            false
        }
    }
}

/// Pause after a successful verification: the healthy `interval`, spread by the deployment's
/// `jitter_fraction`.
fn healthy_delay(interval: Duration, jitter_fraction: f64) -> Duration {
    interval.mul_f64((1.0 + jitter_fraction).clamp(0.8, 1.2))
}

/// What verifying one upstream deployment asks of its endpoint: model discovery with its
/// credential, and for a friend's model, its sharing site's listing of the shared model.
pub(crate) struct VerificationTarget {
    endpoint: UpstreamEndpoint,
    authorization: Option<SecretValue>,
    model_id: String,
}

impl VerificationTarget {
    /// The verification target of an upstream `deployment`.
    pub(crate) fn of_deployment(
        deployment: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    ) -> Result<Self, &'static str> {
        use dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source;
        let snapshot = deployment
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.source.as_ref());
        let Some(Source::Upstream(_)) = snapshot else {
            return Err("deployment is not upstream");
        };
        let desired = deployment
            .upstream_desired_configuration
            .as_ref()
            .ok_or("upstream deployment has no desired configuration")?;
        Self::of_configuration(desired)
    }

    /// The verification target of an upstream `configuration`.
    pub(crate) fn of_configuration(
        configuration: &UpstreamModelDesiredConfiguration,
    ) -> Result<Self, &'static str> {
        let endpoint = configuration
            .endpoint
            .as_ref()
            .ok_or("upstream deployment has no endpoint configuration")?;
        let endpoint = UpstreamEndpoint::from_configuration(endpoint)
            .map_err(|_| "upstream verification endpoint is invalid")?;
        let authorization = (!configuration.api_key.is_empty())
            .then(|| SecretValue::new(format!("Bearer {}", configuration.api_key)));
        Ok(Self {
            endpoint,
            authorization,
            model_id: configuration.upstream_model_id.clone(),
        })
    }

    /// The endpoint the transport reaches.
    pub(crate) fn endpoint(&self) -> &UpstreamEndpoint {
        &self.endpoint
    }

    /// The model discovery request to the endpoint, reached at `base`.
    pub(crate) fn request(&self, base: &url::Url) -> Result<VerificationRequest, &'static str> {
        let mut url = base.clone();
        url.path_segments_mut()
            .map_err(|_| "upstream verification URL cannot accept a model path")?
            .pop_if_empty()
            .push("models");
        Ok(VerificationRequest {
            url,
            authorization: self.authorization.clone(),
            headers: self.endpoint.request_headers(),
        })
    }

    /// Classifies one verification's `result`. For a friend's model it also says what the
    /// sharing site showed: why it can't be used, or the shared model's state and facts.
    pub(crate) fn classify(
        &self,
        result: Result<VerificationObservation, VerificationTransportError>,
    ) -> (ProbeClassification, Option<SharingSiteObservation>) {
        if !self.endpoint.is_share() {
            return (classify_observation(result), None);
        }
        if let Ok(observation) = &result
            && (200..300).contains(&observation.status)
        {
            return match shared_model_listing(&observation.body, &self.model_id) {
                Some(observation) => (ProbeClassification::Success, Some(observation)),
                None => (
                    ProbeClassification::ImmediateWithdrawal,
                    Some(sharing_site(SharingSiteConnection::Failed)),
                ),
            };
        }
        let (classification, connection) = match &result {
            Ok(observation) if observation.status == 401 => (
                ProbeClassification::ImmediateWithdrawal,
                SharingSiteConnection::Revoked,
            ),
            Ok(observation)
                if observation.status == 400 && is_version_mismatch(&observation.body) =>
            {
                (
                    ProbeClassification::ImmediateWithdrawal,
                    SharingSiteConnection::VersionMismatch,
                )
            }
            // A sharing site at its request limits is busy, not broken; its Retry-After paces the
            // next probe.
            Ok(observation) if matches!(observation.status, 429 | 503) => (
                ProbeClassification::TransientFailure,
                SharingSiteConnection::Offline,
            ),
            Ok(_) => (
                ProbeClassification::ImmediateWithdrawal,
                SharingSiteConnection::Failed,
            ),
            // A tunnel that can't carry a request yet, or a sharing site turning connections
            // away, closes the connection without an answer.
            Err(VerificationTransportError::InvalidResponse) => (
                ProbeClassification::TransientFailure,
                SharingSiteConnection::Offline,
            ),
            Err(VerificationTransportError::BodyTooLarge | VerificationTransportError::Tls(_)) => (
                ProbeClassification::ImmediateWithdrawal,
                SharingSiteConnection::Failed,
            ),
            Err(_) => (
                ProbeClassification::TransientFailure,
                SharingSiteConnection::Offline,
            ),
        };
        (classification, Some(sharing_site(connection)))
    }
}

/// What a friend's model's sharing site shows when the transport can't reach it; never ends
/// readiness at once, since a tunnel reconnects.
pub(crate) fn unreachable_sharing_site(error: TunnelReachError) -> SharingSiteObservation {
    sharing_site(match error {
        TunnelReachError::Connecting => SharingSiteConnection::Connecting,
        TunnelReachError::Offline => SharingSiteConnection::Offline,
        TunnelReachError::InvalidAddress => SharingSiteConnection::Failed,
    })
}

/// What a friend's model shows while its sharing site can't serve it: why, in the operator's
/// words. None when the sharing site serves the model or hasn't answered yet.
pub(crate) fn sharing_site_message(observation: &SharingSiteObservation) -> Option<&'static str> {
    match observation.connection() {
        SharingSiteConnection::Connecting => Some("Connecting to the sharing site"),
        SharingSiteConnection::Offline => Some("The sharing site is offline or busy"),
        SharingSiteConnection::Revoked => Some("The share was revoked"),
        SharingSiteConnection::VersionMismatch => {
            Some("The sharing site runs a Dotcore version this site can't share with")
        }
        SharingSiteConnection::Failed => Some("The sharing site answered with an error"),
        SharingSiteConnection::Connected
            if observation.shared_model_state() == SharedModelState::Unavailable =>
        {
            Some("The model is unavailable on the sharing site")
        }
        SharingSiteConnection::Connected | SharingSiteConnection::Unspecified => None,
    }
}

/// Classifies one verification result of a generic upstream endpoint.
pub(crate) fn classify_observation(
    result: Result<VerificationObservation, VerificationTransportError>,
) -> ProbeClassification {
    match result {
        Ok(observation) if (200..300).contains(&observation.status) => ProbeClassification::Success,
        Ok(_) => ProbeClassification::ImmediateWithdrawal,
        Err(
            VerificationTransportError::BodyTooLarge
            | VerificationTransportError::InvalidResponse
            | VerificationTransportError::Tls(_),
        ) => ProbeClassification::ImmediateWithdrawal,
        Err(_) => ProbeClassification::TransientFailure,
    }
}

fn sharing_site(connection: SharingSiteConnection) -> SharingSiteObservation {
    SharingSiteObservation {
        connection: connection as i32,
        ..Default::default()
    }
}

/// The shared model `shared_name` as a sharing site's model listing shows it, or none when the
/// listing doesn't parse or doesn't list it.
fn shared_model_listing(body: &[u8], shared_name: &str) -> Option<SharingSiteObservation> {
    let model = SharedModelListing::decode(body)?.into_model(shared_name)?;
    let state = match model.dotcore.state {
        ListedModelState::Ready => SharedModelState::Ready,
        ListedModelState::Sleeping => SharedModelState::Sleeping,
        ListedModelState::Starting => SharedModelState::Starting,
        ListedModelState::Unavailable => SharedModelState::Unavailable,
        ListedModelState::Unknown => SharedModelState::Unspecified,
    };
    Some(SharingSiteObservation {
        connection: SharingSiteConnection::Connected as i32,
        shared_model_state: state as i32,
        context_per_request: model.context_length,
        image_input: model.dotcore.image_input,
    })
}

fn minimum_retry_delay(headers: &reqwest::header::HeaderMap, now: SystemTime) -> Option<Duration> {
    let retry_after = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_retry_after(value, now));
    let provider_reset = headers
        .get("x-ratelimit-reset")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_provider_reset(value, now));
    let request_reset = headers
        .get("x-ratelimit-reset-requests")
        .and_then(|value| value.to_str().ok())
        .and_then(parse_duration_reset);
    [retry_after, provider_reset, request_reset]
        .into_iter()
        .flatten()
        .max()
}

fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    value
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
        .or_else(|| {
            httpdate::parse_http_date(value.trim())
                .ok()
                .map(|at| at.duration_since(now).unwrap_or_default())
        })
        .or_else(|| parse_duration_reset(value.trim()))
}

fn parse_provider_reset(value: &str, now: SystemTime) -> Option<Duration> {
    value
        .trim()
        .parse::<u64>()
        .ok()
        .and_then(|seconds| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
        .and_then(|reset_at| reset_at.duration_since(now).ok())
        .or_else(|| {
            httpdate::parse_http_date(value.trim())
                .ok()
                .map(|at| at.duration_since(now).unwrap_or_default())
        })
}

fn parse_duration_reset(value: &str) -> Option<Duration> {
    let mut remaining = value.trim();
    let mut duration = Duration::ZERO;
    while !remaining.is_empty() {
        let digits = remaining.chars().take_while(char::is_ascii_digit).count();
        let (number, suffix) = remaining.split_at(digits);
        let amount = number.parse::<u64>().ok()?;
        let unit = suffix.chars().next()?;
        duration = duration.checked_add(match unit {
            'h' => Duration::from_secs(amount.saturating_mul(60 * 60)),
            'm' => Duration::from_secs(amount.saturating_mul(60)),
            's' => Duration::from_secs(amount),
            _ => return None,
        })?;
        remaining = &suffix[unit.len_utf8()..];
    }
    Some(duration)
}

fn classify_reqwest_error(error: reqwest::Error) -> VerificationTransportError {
    if error.is_timeout() {
        return VerificationTransportError::Timeout;
    }
    if error.is_builder() {
        return VerificationTransportError::InvalidResponse;
    }

    let mut source = error.source();
    let mut tls_failure = None;
    let mut dns_failure = false;
    while let Some(cause) = source {
        if let Some(rustls::Error::InvalidCertificate(certificate)) =
            cause.downcast_ref::<rustls::Error>()
        {
            tls_failure = Some(match certificate {
                rustls::CertificateError::NotValidForName
                | rustls::CertificateError::NotValidForNameContext { .. } => {
                    TlsFailure::CertificateIdentity
                }
                _ => TlsFailure::Other,
            });
            break;
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>()
            && io.kind() == std::io::ErrorKind::NotFound
        {
            dns_failure = true;
            break;
        }
        source = cause.source();
    }

    if let Some(failure) = tls_failure {
        VerificationTransportError::Tls(failure)
    } else if dns_failure {
        VerificationTransportError::Dns
    } else if error.is_connect() {
        VerificationTransportError::Network
    } else {
        VerificationTransportError::InvalidResponse
    }
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct ScriptedVerificationHttp {
    observations: std::sync::Arc<
        std::sync::Mutex<
            std::collections::VecDeque<Result<VerificationObservation, VerificationTransportError>>,
        >,
    >,
    requests: std::sync::Arc<std::sync::Mutex<Vec<VerificationRequest>>>,
}
#[cfg(test)]
impl ScriptedVerificationHttp {
    pub(crate) fn new(
        observations: impl IntoIterator<
            Item = Result<VerificationObservation, VerificationTransportError>,
        >,
    ) -> Self {
        Self {
            observations: std::sync::Arc::new(std::sync::Mutex::new(
                observations.into_iter().collect(),
            )),
            requests: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }
    pub(crate) fn requests(&self) -> Vec<VerificationRequest> {
        self.requests
            .lock()
            .expect("scripted verification requests")
            .clone()
    }
}
#[cfg(test)]
impl VerificationHttp for ScriptedVerificationHttp {
    fn verify(
        &self,
        request: VerificationRequest,
        cancellation: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<VerificationObservation, VerificationTransportError>>
                + Send
                + '_,
        >,
    > {
        self.requests
            .lock()
            .expect("scripted verification requests")
            .push(request);
        let observation = self
            .observations
            .lock()
            .expect("scripted verification observations")
            .pop_front()
            .unwrap_or(Err(VerificationTransportError::Network));
        Box::pin(async move {
            if cancellation.is_cancelled() {
                Err(VerificationTransportError::Cancelled)
            } else {
                observation
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, SystemTime},
    };

    use dotcore_domain::timing::Timing;
    use futures_util::FutureExt;

    use super::*;
    #[tokio::test(start_paused = true)]
    async fn probe_timeout_covers_a_stalled_response_body() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("listener address");
        let body_stalled = Arc::new(tokio::sync::Notify::new());
        let stalled = Arc::new(AtomicBool::new(false));
        let server_stalled = body_stalled.clone();
        let server_stalled_flag = stalled.clone();
        let response_started = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("probe connection");
            let mut request = [0];
            stream
                .read_exact(&mut request)
                .await
                .expect("probe request");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nx")
                .await
                .expect("partial probe response");
            server_stalled_flag.store(true, Ordering::Release);
            server_stalled.notify_one();
            std::future::pending::<()>().await;
        });
        let http = ReqwestVerificationHttp::new().expect("verification client");
        let probe = tokio::spawn(async move {
            http.verify(
                VerificationRequest {
                    url: format!("http://{address}").parse().expect("probe URL"),
                    authorization: Some(SecretValue::new("Bearer test")),
                    headers: Vec::new(),
                },
                CancellationToken::new(),
            )
            .await
        });

        for _ in 0..1_024 {
            if stalled.load(Ordering::Acquire) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            stalled.load(Ordering::Acquire),
            "probe request must reach the fixture within a bounded number of scheduler turns"
        );
        assert!(
            body_stalled.notified().now_or_never().is_some(),
            "fixture must notify after stalling the response body"
        );
        tokio::time::advance(PROBE_TIMEOUT).await;
        assert!(matches!(
            probe.await.expect("probe task").expect_err("probe timeout"),
            VerificationTransportError::Timeout
        ));
        response_started.abort();
    }

    #[test]
    fn transport_variants_preserve_exact_display_shapes() {
        let failures = [
            (VerificationTransportError::Cancelled, "cancelled"),
            (VerificationTransportError::Timeout, "timed out"),
            (VerificationTransportError::Dns, "DNS lookup failed"),
            (
                VerificationTransportError::Tls(TlsFailure::CertificateIdentity),
                "TLS certificate identity failed",
            ),
            (
                VerificationTransportError::Tls(TlsFailure::Other),
                "TLS negotiation failed",
            ),
            (VerificationTransportError::Network, "network failed"),
            (
                VerificationTransportError::BodyTooLarge,
                "response body exceeded the verification limit",
            ),
            (
                VerificationTransportError::InvalidResponse,
                "response was invalid",
            ),
        ];

        for (failure, display) in failures {
            assert_eq!(failure.to_string(), display);
            assert!(failure.source().is_none());
        }
    }

    #[tokio::test]
    async fn network_failure_retains_the_reqwest_source_after_classification() {
        let reserved = dotcore_domain::test_support::ports::reserve_port();
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], reserved.port()));
        let error = reqwest::Client::new()
            .get(format!("http://{address}"))
            .send()
            .await
            .expect_err("closed listener must reject connection");

        let failure = classify_reqwest_error(error);

        assert!(matches!(failure, VerificationTransportError::Network));
        assert_eq!(failure.to_string(), "network failed");
        assert!(failure.source().is_none());
    }

    #[test]
    fn retry_schedule_obeys_exponential_cap_and_provider_minimum() {
        let mut retry = RetrySchedule::new(Timing::production().model.upstream_retry);
        assert_eq!(retry.next(None), Duration::from_secs(10));
        assert_eq!(retry.next(None), Duration::from_secs(20));
        assert_eq!(
            retry.next(Some(Duration::from_secs(90))),
            Duration::from_secs(90)
        );
    }
    #[test]
    fn a_friends_model_retries_within_its_cap_while_a_provider_keeps_backing_off() {
        let timing = Timing::production().model;
        let start = Instant::now();
        let mut friend = HealthSchedule::new(start, timing, true);
        let mut provider = HealthSchedule::new(start, timing, false);
        let mut now = start;
        let mut friend_delays = Vec::new();
        let mut provider_delays = Vec::new();

        for _ in 0..12 {
            friend.record(now, ProbeClassification::TransientFailure, None, 0.0);
            friend_delays.push(friend.next_probe_at() - now);
            provider.record(now, ProbeClassification::TransientFailure, None, 0.0);
            provider_delays.push(provider.next_probe_at() - now);
            now = friend.next_probe_at();
        }

        let secs = |delays: &[Duration]| delays.iter().map(Duration::as_secs).collect::<Vec<_>>();
        assert_eq!(
            secs(&friend_delays),
            [10, 20, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30]
        );
        assert_eq!(
            secs(&provider_delays),
            [10, 20, 40, 80, 160, 320, 640, 900, 900, 900, 900, 900]
        );
    }
    #[test]
    fn a_friends_model_recovers_without_a_request_within_a_minute() {
        let mut now = Instant::now();
        let timing = Timing::production().model;
        let mut friend = HealthSchedule::new(now, timing, true);
        friend.record(now, ProbeClassification::Success, None, 0.2);
        assert!(friend.ready());

        // Fails until the retry pause stops growing.
        let mut longest_retry = Duration::ZERO;
        loop {
            now = friend.next_probe_at();
            friend.record(now, ProbeClassification::TransientFailure, None, 0.2);
            let retry = friend.next_probe_at() - now;
            if retry == longest_retry {
                break;
            }
            longest_retry = retry;
        }
        assert!(!friend.ready());

        now = friend.next_probe_at();
        friend.record(now, ProbeClassification::Success, None, 0.2);
        assert!(!friend.ready());
        assert_eq!(
            friend.next_probe_at(),
            now + timing.friend_confirmation_delay
        );

        now = friend.next_probe_at();
        friend.record(now, ProbeClassification::Success, None, 0.2);
        assert!(friend.ready());
        assert_eq!(
            friend.next_probe_at(),
            now + healthy_delay(timing.upstream_healthy_interval, 0.2)
        );

        // The sharing site can return just as a check starts to time out, and the confirming
        // check can take as long to answer.
        let worst_recovery = longest_retry + timing.friend_confirmation_delay + PROBE_TIMEOUT * 2;
        assert!(
            worst_recovery <= Duration::from_secs(60),
            "recovery can take {worst_recovery:?}"
        );
    }

    #[test]
    fn a_requested_success_brings_a_friends_confirming_check_in_to_its_delay() {
        let timing = Timing::production().model;
        let mut now = Instant::now();
        let mut friend = HealthSchedule::new(now, timing, true);
        friend.record(now, ProbeClassification::Success, None, 0.2);

        // Fails until the retry pause reaches the friend cap, beyond the confirmation delay.
        for _ in 0..10 {
            now = friend.next_probe_at();
            friend.record(now, ProbeClassification::TransientFailure, None, 0.2);
        }
        assert_eq!(friend.next_probe_at() - now, timing.friend_retry_max);
        assert!(!friend.ready());

        let requested_at = now + Duration::from_secs(1);
        friend.record_early(requested_at, ProbeClassification::Success, 0.2);
        assert!(!friend.ready());
        assert_eq!(
            friend.next_probe_at(),
            requested_at + timing.friend_confirmation_delay
        );
    }

    #[test]
    fn another_upstream_model_confirms_a_recovery_after_a_healthy_interval() {
        let timing = Timing::production().model;
        let mut now = Instant::now();
        let mut schedule = HealthSchedule::new(now, timing, false);
        schedule.record(now, ProbeClassification::Success, None, 0.2);
        assert!(schedule.ready());

        // Withdrawn after three failures.
        for _ in 0..3 {
            now = schedule.next_probe_at();
            schedule.record(now, ProbeClassification::TransientFailure, None, 0.2);
        }
        assert!(!schedule.ready());

        now = schedule.next_probe_at();
        schedule.record(now, ProbeClassification::Success, None, 0.2);
        assert!(!schedule.ready());
        assert_eq!(
            schedule.next_probe_at(),
            now + healthy_delay(timing.upstream_healthy_interval, 0.2)
        );
        assert_eq!(schedule.next_probe_at() - now, Duration::from_secs(72));
    }

    #[test]
    fn retry_after_accepts_delta_http_date_and_provider_reset_guidance() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        assert_eq!(parse_retry_after("10", now), Some(Duration::from_secs(10)));
        assert_eq!(
            parse_retry_after("Thu, 01 Jan 1970 00:17:00 GMT", now),
            Some(Duration::from_secs(20))
        );
        assert_eq!(
            parse_duration_reset("2m30s"),
            Some(Duration::from_secs(150))
        );
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "10".parse().expect("header"));
        headers.insert("x-ratelimit-reset", "1020".parse().expect("header"));
        headers.insert("x-ratelimit-reset-requests", "30s".parse().expect("header"));
        assert_eq!(
            minimum_retry_delay(&headers, now),
            Some(Duration::from_secs(30))
        );
    }
    #[test]
    fn health_schedule_uses_exact_injected_retry_deadline() {
        let start = Instant::now();
        let mut schedule = HealthSchedule::new(start, Timing::production().model, false);
        schedule.record(start, ProbeClassification::TransientFailure, None, 0.0);
        assert_eq!(schedule.next_probe_at(), start + Duration::from_secs(10));
        assert!(!schedule.due(start + Duration::from_secs(9)));
        assert!(schedule.due(start + Duration::from_secs(10)));
    }
    #[test]
    fn scripted_port_records_requests_for_controller_tests() {
        let port = ScriptedVerificationHttp::new([]);
        assert_eq!(port.requests(), Vec::<VerificationRequest>::new());
    }

    #[test]
    fn a_share_answer_says_why_the_sharing_site_cant_serve_the_model() {
        let configuration = UpstreamModelDesiredConfiguration {
            upstream_model_id: "gemma".to_owned(),
            api_key: "share-token".to_owned(),
            endpoint: Some(
                dotcore_proto::dotcore::model::v1::OpenAiCompatibleEndpointConfiguration {
                    tailcat_address: "address".to_owned(),
                    ..Default::default()
                },
            ),
            ..Default::default()
        };
        let target = VerificationTarget::of_configuration(&configuration).expect("share target");
        let answer = |status: u16, body: &str| {
            target.classify(Ok(VerificationObservation {
                status,
                minimum_retry: None,
                body: body.as_bytes().to_vec(),
            }))
        };
        let site = |connection: SharingSiteConnection| {
            Some(SharingSiteObservation {
                connection: connection as i32,
                ..Default::default()
            })
        };

        assert_eq!(
            answer(
                200,
                r#"{"data":[{"id":"other"},{"id":"gemma","dotcore":{"state":"starting"}}]}"#
            ),
            (
                ProbeClassification::Success,
                Some(SharingSiteObservation {
                    connection: SharingSiteConnection::Connected as i32,
                    shared_model_state: SharedModelState::Starting as i32,
                    context_per_request: None,
                    image_input: false,
                })
            )
        );
        assert_eq!(
            answer(200, r#"{"data":[{"id":"other"}]}"#),
            (
                ProbeClassification::ImmediateWithdrawal,
                site(SharingSiteConnection::Failed)
            )
        );
        assert_eq!(
            answer(401, r#"{"error":{"code":"invalid_share_token"}}"#),
            (
                ProbeClassification::ImmediateWithdrawal,
                site(SharingSiteConnection::Revoked)
            )
        );
        assert_eq!(
            answer(400, r#"{"error":{"code":"share_version_mismatch"}}"#),
            (
                ProbeClassification::ImmediateWithdrawal,
                site(SharingSiteConnection::VersionMismatch)
            )
        );
        assert_eq!(
            target.classify(Err(VerificationTransportError::Network)),
            (
                ProbeClassification::TransientFailure,
                site(SharingSiteConnection::Offline)
            )
        );
        let busy = (
            ProbeClassification::TransientFailure,
            site(SharingSiteConnection::Offline),
        );
        assert_eq!(answer(429, ""), busy);
        assert_eq!(answer(503, ""), busy);
        assert_eq!(
            target.classify(Err(VerificationTransportError::InvalidResponse)),
            busy
        );
        assert_eq!(
            answer(500, ""),
            (
                ProbeClassification::ImmediateWithdrawal,
                site(SharingSiteConnection::Failed)
            )
        );
        // A plain base URL keeps treating these as failures that end readiness.
        let plain = VerificationTarget::of_configuration(&UpstreamModelDesiredConfiguration {
            endpoint: Some(
                dotcore_proto::dotcore::model::v1::OpenAiCompatibleEndpointConfiguration {
                    base_url: "https://upstream.test/v1".to_owned(),
                    ..Default::default()
                },
            ),
            ..Default::default()
        })
        .expect("plain target");
        for result in [
            Ok(VerificationObservation {
                status: 429,
                minimum_retry: None,
                body: Vec::new(),
            }),
            Err(VerificationTransportError::InvalidResponse),
        ] {
            assert_eq!(
                plain.classify(result),
                (ProbeClassification::ImmediateWithdrawal, None)
            );
        }
        assert_eq!(
            unreachable_sharing_site(TunnelReachError::Connecting),
            SharingSiteObservation {
                connection: SharingSiteConnection::Connecting as i32,
                ..Default::default()
            }
        );
    }

    #[test]
    fn certificate_identity_failure_withdraws_immediately() {
        assert_eq!(
            classify_observation(Err(VerificationTransportError::Tls(
                TlsFailure::CertificateIdentity
            ))),
            ProbeClassification::ImmediateWithdrawal
        );
    }
}
