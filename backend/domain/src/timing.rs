//! Holds the timing policy of one process: how often its loops run, how long it coalesces, waits
//! between retries and treats something as still live.
//!
//! Composition hands each component its own part of one policy, so a process runs either the
//! production schedule or, in tests, the same behavior compressed into milliseconds. The policy
//! holds every behavior duration and the few real-time bounds a test needs to shorten; fixed
//! bounds on real I/O stay constants next to the code they bound.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Every behavior duration of one process, grouped by the component that waits on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timing {
    pub node_control: NodeControlTiming,
    pub watch: WatchTiming,
    pub model: ModelTiming,
    pub application: ApplicationTiming,
    pub deployment: DeploymentTiming,
    pub metrics: MetricsTiming,
    pub artifact: ArtifactTiming,
    pub native: NativeTiming,
    pub simulated: SimulatedTiming,
    pub join: JoinTiming,
    pub rescan: RescanTiming,
    pub private: PrivateTiming,
    pub terminal: TerminalTiming,
    pub scheduling: SchedulingTiming,
    pub sharing: SharingTiming,
    pub telemetry: TelemetryTiming,
    pub sign_in: SignInTiming,
    pub api_key: ApiKeyTiming,
    pub inference_entry: InferenceEntryTiming,
    pub management_entry: ManagementEntryTiming,
}

impl Timing {
    /// The schedule production backends run.
    pub const fn production() -> Self {
        Self {
            node_control: NodeControlTiming {
                heartbeat_interval: Duration::from_secs(3),
                manager_silence: Duration::from_secs(60),
                status_check_interval: Duration::from_secs(1),
                status_coalesce_window: Duration::from_secs(1),
                stream_retry: Backoff {
                    initial: Duration::from_millis(250),
                    max: Duration::from_secs(5),
                },
                node_silence: Duration::from_secs(10),
                view_republish_interval: Duration::from_secs(20),
                action_lease: Duration::from_secs(90),
                capability_max_age: Duration::from_secs(60),
                controller_status_max_age: Duration::from_secs(90),
            },
            watch: WatchTiming {
                tick_interval: Duration::from_secs(1),
                tick_read_delay: Duration::from_millis(250),
                heartbeat_interval: Duration::from_secs(15),
                watcher_silence: Duration::from_secs(45),
                watcher_reopen_delay: Duration::from_secs(1),
            },
            model: ModelTiming {
                reconcile: ReconcileSchedule {
                    pending: Backoff {
                        initial: Duration::from_millis(25),
                        max: Duration::from_millis(250),
                    },
                    settled_interval: Duration::from_secs(30),
                },
                construction_retry_interval: Duration::from_secs(5),
                download_progress_interval: Duration::from_secs(1),
                node_progress_interval: Duration::from_secs(2),
                upstream_healthy_interval: Duration::from_secs(60),
                upstream_retry: Backoff {
                    initial: Duration::from_secs(10),
                    max: Duration::from_secs(15 * 60),
                },
                friend_retry_max: Duration::from_secs(30),
                friend_refresh_timeout: Duration::from_secs(5),
                friend_refresh_cooldown: Duration::from_secs(1),
                friend_confirmation_delay: Duration::from_secs(10),
                upstream_success_max_age: Duration::from_secs(5 * 60),
                upstream_connect_wait: Duration::from_secs(30),
                engine_stop_confirmation: Duration::from_secs(60),
            },
            application: ApplicationTiming {
                reconcile: ReconcileSchedule {
                    pending: Backoff {
                        initial: Duration::from_millis(250),
                        max: Duration::from_secs(2),
                    },
                    settled_interval: Duration::from_secs(30),
                },
                startup_window: Duration::from_secs(5 * 60),
                docker_reconnect_interval: Duration::from_secs(5),
            },
            deployment: DeploymentTiming {
                crash_window: Duration::from_secs(10 * 60),
                log_removal_grace: Duration::from_secs(5),
            },
            metrics: MetricsTiming {
                store_sweep_interval: Duration::from_secs(10),
                stream_silence: Duration::from_secs(30),
                bucket_flush_delay: Duration::from_millis(500),
                stream_ack_silence: Duration::from_secs(10),
                stream_retry_interval: Duration::from_secs(1),
            },
            artifact: ArtifactTiming {
                nix_root_retry_interval: Duration::from_secs(60),
            },
            native: NativeTiming {
                port_settle_window: Duration::from_secs(1),
            },
            simulated: SimulatedTiming {
                startup_step_interval: Duration::from_millis(1_200),
                // The router then measures simulated generation as it measures an engine's.
                token_interval: Duration::from_millis(20),
                vary_durations: true,
            },
            join: JoinTiming {
                connect_timeout: Duration::from_secs(10),
                commit_timeout: Duration::from_secs(30),
                idle_timeout: Duration::from_secs(60),
                token_lifetime: Duration::from_secs(15 * 60),
                watcher_grace: Duration::from_secs(10),
                ended_retention: Duration::from_secs(60),
                start_countdown: Duration::from_secs(2),
            },
            rescan: RescanTiming {
                invitation_lifetime: Duration::from_secs(15 * 60),
                watcher_grace: Duration::from_secs(10),
                ended_retention: Duration::from_secs(60),
            },
            private: PrivateTiming {
                connect: Duration::from_secs(30),
                tls_handshake: Duration::from_secs(10),
                request: Duration::from_secs(30),
                keepalive_interval: Duration::from_secs(10),
                keepalive_timeout: Duration::from_secs(5),
                handshakes: 64,
            },
            terminal: TerminalTiming {
                cursor_query_timeout: Duration::from_secs(2),
                form_settle: Duration::from_millis(500),
                form_refresh: Duration::from_millis(50),
            },
            scheduling: SchedulingTiming {
                recheck_interval: Duration::from_secs(15),
                wait_limit: Duration::from_secs(5 * 60),
                waiting_requests_per_deployment: 16,
                waiting_requests_total: 32,
            },
            sharing: SharingTiming {
                header_deadline: Duration::from_secs(10),
                request_timeout: Duration::from_secs(10 * 60),
                retry_after: Duration::from_secs(5),
                connections: 8,
                chat_requests_total: 4,
                chat_requests_per_share: 2,
                listings_per_share: 2,
                connections_per_peer: 4,
                unknown_peer_connections: 2,
                remembered_peers_per_share: 8,
                tunnel_retry: Backoff {
                    initial: Duration::from_secs(1),
                    max: Duration::from_secs(30),
                },
                tunnel_ping_interval: Duration::from_secs(15),
                tunnel_idle: Duration::from_secs(20 * 60),
                revoked_share_grace: Duration::from_secs(3 * 60),
            },
            telemetry: TelemetryTiming {
                startup_reading_interval: Duration::from_millis(250),
                ready_reading_interval: Duration::from_secs(1),
                memory_line_interval: Duration::from_secs(60 * 60),
                record_retention: Duration::from_secs(30 * 24 * 60 * 60),
                record_prune_interval: Duration::from_secs(60 * 60),
                request_batch_interval: Duration::from_secs(60),
                sample_budget_window: Duration::from_secs(60 * 60),
            },
            sign_in: SignInTiming {
                session_idle: Duration::from_secs(7 * 24 * 60 * 60),
                session_max_age: Duration::from_secs(30 * 24 * 60 * 60),
                session_use_record_interval: Duration::from_secs(60 * 60),
                session_write_retry: Duration::from_secs(2),
                free_failures: 5,
                failure_backoff: Backoff {
                    initial: Duration::from_secs(2),
                    max: Duration::from_secs(5 * 60),
                },
                failure_memory: Duration::from_secs(60 * 60),
                password_checks: 2,
                waiting_password_checks: 8,
            },
            api_key: ApiKeyTiming {
                expiry_wall_recheck: Duration::from_secs(1),
            },
            inference_entry: InferenceEntryTiming {
                header_deadline: Duration::from_secs(10),
                unproven_connections: 64,
                serving_slots: 64,
                slot_wait: Duration::from_secs(30),
                waiting_for_slot: 64,
                busy_replies: 64,
                retry_after: Duration::from_secs(5),
            },
            management_entry: ManagementEntryTiming {
                public_calls: 16,
                public_call_deadline: Duration::from_secs(10),
                idle_connections: 256,
                connection_idle: Duration::from_secs(60),
                keepalive_interval: Duration::from_secs(20),
                keepalive_timeout: Duration::from_secs(10),
            },
        }
    }

    /// The policy this process runs: production, unless a test build was handed another through
    /// its environment.
    ///
    /// # Panics
    ///
    /// In a test build, when the handed policy cannot be decoded.
    pub fn for_process() -> Self {
        #[cfg(feature = "test-support")]
        if let Some(encoded) = std::env::var_os(TEST_TIMING_ENVIRONMENT) {
            let encoded = encoded.to_str().expect("the test timing policy is UTF-8");
            return serde_json::from_str(encoded).expect("decode the test timing policy");
        }
        Self::production()
    }

    /// Checks the relations between durations that the components rely on, so a policy that
    /// would let a live node lapse fails at composition instead of at run time.
    pub fn check(&self) -> Result<(), TimingError> {
        let control = &self.node_control;
        let schedule = [
            control.heartbeat_interval,
            control.manager_silence,
            control.status_check_interval,
            control.status_coalesce_window,
            control.stream_retry.initial,
            control.node_silence,
            control.view_republish_interval,
            control.action_lease,
        ];
        if schedule.iter().any(Duration::is_zero)
            || control.stream_retry.max < control.stream_retry.initial
        {
            return Err(TimingError::NodeControlSchedule);
        }
        if control.heartbeat_interval * HEARTBEATS_PER_SILENCE > control.node_silence {
            return Err(TimingError::NodeSilence);
        }
        let missed_publications =
            control.view_republish_interval * MISSED_PUBLICATIONS_BEFORE_REOPEN;
        if missed_publications > control.manager_silence {
            return Err(TimingError::ManagerSilence);
        }
        if missed_publications + control.stream_retry.max >= control.action_lease {
            return Err(TimingError::ActionLease);
        }
        if self.watch.watcher_silence <= self.watch.heartbeat_interval {
            return Err(TimingError::WatcherSilence);
        }
        if self.deployment.crash_window.is_zero() {
            return Err(TimingError::CrashWindow);
        }
        let confirmation = self.model.engine_stop_confirmation;
        if confirmation.is_zero() || confirmation >= self.deployment.crash_window {
            return Err(TimingError::EngineStopConfirmation);
        }
        let rescan = &self.rescan;
        if rescan.invitation_lifetime.is_zero()
            || rescan.ended_retention.is_zero()
            || rescan.watcher_grace >= rescan.invitation_lifetime
        {
            return Err(TimingError::RescanLifetime);
        }
        let scheduling = &self.scheduling;
        if scheduling.recheck_interval.is_zero() {
            return Err(TimingError::SchedulingRecheck);
        }
        if scheduling.wait_limit.is_zero() {
            return Err(TimingError::SchedulingWaitLimit);
        }
        if scheduling.waiting_requests_per_deployment == 0
            || scheduling.waiting_requests_per_deployment > scheduling.waiting_requests_total
        {
            return Err(TimingError::SchedulingWaitingRequests);
        }
        let sharing = &self.sharing;
        if sharing.header_deadline.is_zero()
            || sharing.header_deadline >= sharing.request_timeout
            || sharing.retry_after.is_zero()
            || scheduling.wait_limit >= sharing.request_timeout
        {
            return Err(TimingError::SharingDeadlines);
        }
        let known_connections = sharing
            .connections
            .saturating_sub(sharing.unknown_peer_connections);
        if sharing.chat_requests_per_share == 0
            || sharing.chat_requests_per_share > sharing.chat_requests_total
            || sharing.listings_per_share == 0
            || sharing.connections_per_peer == 0
            || sharing.unknown_peer_connections == 0
            || sharing.remembered_peers_per_share == 0
            || sharing
                .chat_requests_total
                .saturating_add(sharing.listings_per_share)
                > known_connections
            || sharing.connections_per_peer > known_connections
        {
            return Err(TimingError::SharingLimits);
        }
        if self.model.friend_retry_max < self.model.upstream_retry.initial {
            return Err(TimingError::FriendRetry);
        }
        if self.model.friend_refresh_timeout.is_zero()
            || self.model.friend_refresh_timeout > Self::production().model.friend_refresh_timeout
            || self.model.friend_refresh_cooldown.is_zero()
            || self.model.friend_refresh_cooldown >= self.model.friend_retry_max
        {
            return Err(TimingError::FriendRefresh);
        }
        if self.model.friend_confirmation_delay.is_zero()
            || self.model.friend_confirmation_delay >= self.model.upstream_healthy_interval
        {
            return Err(TimingError::FriendConfirmation);
        }
        if sharing.tunnel_retry.initial.is_zero()
            || sharing.tunnel_retry.max < sharing.tunnel_retry.initial
            || sharing.tunnel_retry.max > self.model.friend_retry_max
            || sharing.tunnel_ping_interval.is_zero()
            || sharing.tunnel_idle <= self.model.friend_retry_max
            || sharing.tunnel_idle <= self.model.upstream_healthy_interval
        {
            return Err(TimingError::SharingTunnel);
        }
        // A ready receiving site probes within twice the healthy interval, jitter included; one
        // probe that fails on the way runs again after the first retry pause.
        if sharing.revoked_share_grace
            < self.model.upstream_healthy_interval * 2 + self.model.upstream_retry.initial
        {
            return Err(TimingError::SharingRevokedGrace);
        }

        let telemetry = &self.telemetry;
        if telemetry.startup_reading_interval.is_zero()
            || telemetry.startup_reading_interval > telemetry.ready_reading_interval
            || telemetry.ready_reading_interval > telemetry.memory_line_interval
            || telemetry.record_retention < Duration::from_secs(24 * 60 * 60)
            || telemetry.record_prune_interval.is_zero()
            || telemetry.request_batch_interval.is_zero()
            || telemetry.sample_budget_window < telemetry.request_batch_interval
        {
            return Err(TimingError::TelemetryReadings);
        }

        let sign_in = &self.sign_in;
        if sign_in.session_use_record_interval.is_zero()
            || sign_in.session_write_retry.is_zero()
            || sign_in.session_use_record_interval >= sign_in.session_idle
            || sign_in.session_idle > sign_in.session_max_age
        {
            return Err(TimingError::SignInSessions);
        }
        if sign_in.failure_backoff.initial.is_zero()
            || sign_in.failure_backoff.max < sign_in.failure_backoff.initial
            || sign_in.failure_memory < sign_in.failure_backoff.max
            || sign_in.password_checks == 0
        {
            return Err(TimingError::SignInFailures);
        }
        if self.api_key.expiry_wall_recheck.is_zero() {
            return Err(TimingError::ApiKeyWallRecheck);
        }
        if self.private.handshakes == 0 {
            return Err(TimingError::PrivateHandshakes);
        }
        let inference = &self.inference_entry;
        if inference.header_deadline.is_zero()
            || inference.slot_wait.is_zero()
            || inference.retry_after.is_zero()
            || inference.unproven_connections == 0
            || inference.waiting_for_slot == 0
            || inference.busy_replies == 0
        {
            return Err(TimingError::InferenceEntry);
        }
        if scheduling.waiting_requests_total >= inference.serving_slots {
            return Err(TimingError::InferenceServingSlots);
        }
        let management = &self.management_entry;
        if management.public_calls == 0
            || management.idle_connections == 0
            || management.public_call_deadline.is_zero()
            || management.public_call_deadline >= management.connection_idle
            || management.keepalive_interval.is_zero()
            || management.keepalive_timeout.is_zero()
        {
            return Err(TimingError::ManagementEntry);
        }
        Ok(())
    }

    /// The production schedule compressed for tests: the same behavior, in milliseconds where
    /// production waits seconds.
    ///
    /// Expiries stay long enough that a live node never lapses while a loaded host delays its
    /// heartbeats. Durations that tests which idle for a moment would otherwise notice keep their
    /// production values.
    #[cfg(any(test, feature = "test-support"))]
    pub const fn test() -> Self {
        let production = Self::production();
        Self {
            node_control: NodeControlTiming {
                heartbeat_interval: Duration::from_millis(200),
                manager_silence: Duration::from_secs(2),
                status_check_interval: Duration::from_millis(20),
                status_coalesce_window: Duration::from_millis(20),
                stream_retry: Backoff {
                    initial: Duration::from_millis(20),
                    max: Duration::from_millis(500),
                },
                node_silence: Duration::from_secs(2),
                view_republish_interval: Duration::from_millis(500),
                action_lease: Duration::from_secs(5),
                ..production.node_control
            },
            watch: WatchTiming {
                tick_interval: Duration::from_millis(100),
                tick_read_delay: Duration::from_millis(20),
                watcher_reopen_delay: Duration::from_millis(20),
                ..production.watch
            },
            model: ModelTiming {
                reconcile: ReconcileSchedule {
                    pending: Backoff {
                        initial: Duration::from_millis(5),
                        max: Duration::from_millis(50),
                    },
                    settled_interval: Duration::from_secs(1),
                },
                construction_retry_interval: Duration::from_millis(100),
                download_progress_interval: Duration::from_millis(50),
                node_progress_interval: Duration::from_millis(100),
                upstream_retry: Backoff {
                    initial: Duration::from_millis(200),
                    max: Duration::from_secs(2),
                },
                friend_retry_max: Duration::from_secs(1),
                friend_refresh_timeout: Duration::from_millis(500),
                friend_refresh_cooldown: Duration::from_millis(50),
                upstream_connect_wait: Duration::from_millis(500),
                // Well within the crash window, so a test confirms several stops in one window.
                engine_stop_confirmation: Duration::from_millis(500),
                ..production.model
            },
            application: ApplicationTiming {
                reconcile: ReconcileSchedule {
                    pending: Backoff {
                        initial: Duration::from_millis(10),
                        max: Duration::from_millis(100),
                    },
                    settled_interval: Duration::from_secs(1),
                },
                docker_reconnect_interval: Duration::from_millis(100),
                ..production.application
            },
            // Short enough that a test spaces crashes beyond it with one clock advance, long enough
            // that a crash loop on a loaded host still spends its budget within it.
            deployment: DeploymentTiming {
                crash_window: Duration::from_secs(5),
                log_removal_grace: Duration::from_secs(1),
            },
            metrics: production.metrics,
            artifact: ArtifactTiming {
                nix_root_retry_interval: Duration::from_millis(500),
            },
            native: NativeTiming {
                port_settle_window: Duration::from_millis(50),
            },
            simulated: SimulatedTiming {
                startup_step_interval: Duration::from_millis(10),
                // Streamed simulated answers arrive without pause.
                token_interval: Duration::ZERO,
                // Tests assert exact simulated timings.
                vary_durations: false,
            },
            // Long enough to show on a test terminal, short enough that a joined node starts
            // without delaying the test.
            join: JoinTiming {
                start_countdown: Duration::from_millis(200),
                ..production.join
            },
            // Nothing expires unless a test advances its clock past a bound.
            rescan: RescanTiming {
                invitation_lifetime: Duration::from_secs(300),
                watcher_grace: Duration::from_secs(10),
                ended_retention: Duration::from_secs(60),
            },
            // A lost private connection is noticed within moments; a loopback ping answers far
            // sooner even on a loaded host.
            private: PrivateTiming {
                tls_handshake: Duration::from_secs(1),
                keepalive_interval: Duration::from_secs(1),
                keepalive_timeout: Duration::from_secs(1),
                ..production.private
            },
            // Long enough for a test terminal that answers, short enough that one that never
            // answers costs little.
            terminal: TerminalTiming {
                cursor_query_timeout: Duration::from_millis(250),
                form_settle: Duration::from_millis(20),
                form_refresh: Duration::from_millis(5),
            },
            // A busy deployment is checked again soon after its requests end. A held request waits
            // long enough for a simulated deployment to wake on a loaded host; tests that pass the
            // wait limit advance their clock.
            scheduling: SchedulingTiming {
                recheck_interval: Duration::from_secs(1),
                wait_limit: Duration::from_secs(20),
                ..production.scheduling
            },
            // A test client sends its headers at once; one that never does is cut soon.
            // A tunnel to a relay on the test host connects or fails at once, so it retries and
            // checks its peer often.
            sharing: SharingTiming {
                header_deadline: Duration::from_millis(500),
                retry_after: Duration::from_secs(1),
                tunnel_retry: Backoff {
                    initial: Duration::from_millis(20),
                    max: Duration::from_millis(200),
                },
                tunnel_ping_interval: Duration::from_millis(200),
                ..production.sharing
            },
            telemetry: TelemetryTiming {
                startup_reading_interval: Duration::from_millis(10),
                ready_reading_interval: Duration::from_millis(40),
                memory_line_interval: Duration::from_secs(1),
                record_retention: production.telemetry.record_retention,
                record_prune_interval: Duration::from_millis(200),
                request_batch_interval: Duration::from_millis(200),
                sample_budget_window: Duration::from_secs(2),
            },
            // Tests that cross a session's lifetime or a source's pause advance a controlled
            // clock instead.
            sign_in: production.sign_in,
            api_key: production.api_key,
            // A test client sends its request at once; one that never does is cut soon.
            inference_entry: InferenceEntryTiming {
                header_deadline: Duration::from_secs(1),
                slot_wait: Duration::from_secs(1),
                retry_after: Duration::from_secs(1),
                ..production.inference_entry
            },
            // Connections stay open through a test's own pauses.
            management_entry: ManagementEntryTiming {
                public_call_deadline: Duration::from_secs(1),
                ..production.management_entry
            },
        }
    }

    /// This policy encoded for [`TEST_TIMING_ENVIRONMENT`], which [`Self::for_process`] decodes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn to_environment(&self) -> String {
        serde_json::to_string(self).expect("encode the timing policy")
    }
}

/// Environment variable through which a test hands a process it starts its timing policy.
#[cfg(any(test, feature = "test-support"))]
pub const TEST_TIMING_ENVIRONMENT: &str = "DOTCORE_TEST_TIMING";

/// A relation between durations that a timing policy breaks.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TimingError {
    #[error(
        "every node control interval, silence and lease must be nonzero, and the longest retry \
         pause at least the first"
    )]
    NodeControlSchedule,

    #[error("a live node's heartbeats must fit several times within the node silence")]
    NodeSilence,

    #[error("a node must hear several view publications within the manager silence")]
    ManagerSilence,

    #[error(
        "a node that misses its view publications and reconnects after its longest retry pause \
         must receive a new view before its action lease expires"
    )]
    ActionLease,

    #[error("a watcher must allow more silence than the watch's heartbeat interval")]
    WatcherSilence,

    #[error("the crash window of deployments must be nonzero, or a crash loop never fails")]
    CrashWindow,

    #[error(
        "an engine's reported stop must hold for a nonzero time, shorter than the crash window, \
         before it counts as a crash"
    )]
    EngineStopConfirmation,

    #[error(
        "a rescan's invitation lifetime and ended retention must be nonzero, and a rescan \
         nobody follows must give up before its invitation expires"
    )]
    RescanLifetime,

    #[error("the model scheduler's recheck interval must be nonzero, or its decisions never rest")]
    SchedulingRecheck,

    #[error("the wait limit of requests held for a waking deployment must be nonzero")]
    SchedulingWaitLimit,

    #[error(
        "at least one request must be able to wait for a waking deployment, and no more per \
         deployment than in total"
    )]
    SchedulingWaitingRequests,

    #[error(
        "the share entry point's header deadline must be nonzero and end before its request \
         timeout, which must outlast the wait limit, and a retry pause must be nonzero"
    )]
    SharingDeadlines,

    #[error(
        "sharing limits must leave room for a share's model listings alongside all chat requests \
         and the unchecked connections from unknown sites; peer limits and per-share limits must \
         be positive and fit within their site limits"
    )]
    SharingLimits,

    #[error(
        "a tunnel's retry pauses and checks must be nonzero, its longest retry pause no longer \
         than a friend's model's, and an unused tunnel must stay open longer than the longest pause between two probes of a friend's model"
    )]
    SharingTunnel,

    #[error(
        "the longest pause before a friend's model is checked again must be at least the first retry pause"
    )]
    FriendRetry,

    #[error(
        "friend refresh needs a nonzero deadline within the request budget and a shorter cooldown than periodic backoff"
    )]
    FriendRefresh,

    #[error(
        "the pause before a returning friend's model is confirmed must be nonzero and shorter than the healthy interval"
    )]
    FriendConfirmation,

    #[error(
        "a sharing site must keep serving after its last share is revoked until every receiving \
         site's next health check, and its retry after one failed probe, has heard it"
    )]
    SharingRevokedGrace,

    #[error(
        "telemetry memory readings must be taken at a nonzero interval, no slower while an engine \
         starts than once it is ready, and at least once per memory line; record retention must \
         be at least a day and pruned at a nonzero interval; request batches need a nonzero \
         interval no longer than the sample budget window"
    )]
    TelemetryReadings,

    #[error(
        "a session's use must be recorded more often than its idle expiry, which must not outlast \
         its maximum age; the session write retry must be nonzero"
    )]
    SignInSessions,

    #[error(
        "a slowed-down source's pauses must be nonzero, its longest pause at least the first and \
         its failures remembered at least that long, and at least one password check must run"
    )]
    SignInFailures,

    #[error("the wall-clock recheck interval for inference API key expiry must be nonzero")]
    ApiKeyWallRecheck,

    #[error("the private port must let at least one handshake run")]
    PrivateHandshakes,

    #[error(
        "the inference entry point's deadlines, retry pause and limits for unproven connections, \
         waiting requests and busy replies must be nonzero"
    )]
    InferenceEntry,

    #[error(
        "fewer requests may wait for waking models than the inference entry point serves at once, \
         so ready models are still served"
    )]
    InferenceServingSlots,

    #[error(
        "the management entry point needs room for at least one sign-in and one idle connection, \
         nonzero keepalives, and a sign-in deadline that ends before a connection is idle"
    )]
    ManagementEntry,
}

/// Heartbeats a live node sends within the node silence, so missing all but one still keeps it
/// live.
const HEARTBEATS_PER_SILENCE: u32 = 3;

/// View publications a node misses before it reopens its control stream.
pub const MISSED_PUBLICATIONS_BEFORE_REOPEN: u32 = 3;

/// Timing of the control stream between the site manager and each node, on both of its ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeControlTiming {
    /// Pause after a node's last control message before it sends a heartbeat.
    pub heartbeat_interval: Duration,

    /// Manager silence after which a node reopens its control stream.
    pub manager_silence: Duration,

    /// Wall-aligned slot at which a node looks for a status change no signal announced.
    pub status_check_interval: Duration,

    /// Wall-aligned window in which a node's triggered statuses share one message.
    pub status_coalesce_window: Duration,

    /// Pauses before a node reopens a control stream that failed or ended.
    pub stream_retry: Backoff,

    /// Node silence after which the site manager treats a node incarnation as no longer live.
    pub node_silence: Duration,

    /// Pause between the site manager's publications of a node's unchanged view.
    pub view_republish_interval: Duration,

    /// Time a node's accepted view keeps permitting runtime actions after its latest
    /// publication.
    pub action_lease: Duration,

    /// Age after which a node's latest infrastructure collection counts as stale.
    pub capability_max_age: Duration,

    /// Age after which the site manager reports a node's controller status as stale.
    pub controller_status_max_age: Duration,
}

impl NodeControlTiming {
    /// Longest the site manager waits for a node whose liveness lapsed to make contact again
    /// before refusing work on it: one heartbeat, plus the longest pause before the node reopens
    /// a control stream it gave up on.
    pub fn contact_renewal_wait(&self) -> Duration {
        self.heartbeat_interval + self.stream_retry.max
    }
}

/// Timing of the management watches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchTiming {
    /// Wall-aligned slot of the watches' ticks.
    pub tick_interval: Duration,

    /// Delay after each slot starts before its tick reads, so readings of that slot arrive.
    pub tick_read_delay: Duration,

    /// Longest a watch stays silent; an idle watch then sends a heartbeat, so a vanished
    /// watcher's broken connection is noticed.
    pub heartbeat_interval: Duration,

    /// Longest a watcher hears nothing, not even a heartbeat, before it treats the manager as
    /// lost.
    pub watcher_silence: Duration,

    /// Pause before a watcher reopens a watch the manager ended as worth retrying, such as on
    /// shutdown or after the watcher fell behind.
    pub watcher_reopen_delay: Duration,
}

/// Timing of the model controller and its node-side realizers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelTiming {
    /// Pass schedule of the model observers.
    pub reconcile: ReconcileSchedule,

    /// Longest pause before a node retries a failed model realizer construction; a change of its
    /// accepted view retries sooner.
    pub construction_retry_interval: Duration,

    /// Least time between two stored download progress updates of one model preparation.
    pub download_progress_interval: Duration,

    /// Least time between two stored records of a node-hosted model that differ only in progress.
    pub node_progress_interval: Duration,

    /// Pause between two verifications of a healthy upstream endpoint, before its jitter.
    pub upstream_healthy_interval: Duration,

    /// Pauses before a failed upstream verification runs again.
    pub upstream_retry: Backoff,

    /// Longest pause before a failed verification of a friend's model runs again, so it returns
    /// soon after its sharing site recovers; other upstream endpoints keep the longer
    /// `upstream_retry` pauses.
    pub friend_retry_max: Duration,

    /// Total time for a requested friend verification, including any confirming probe.
    pub friend_refresh_timeout: Duration,

    /// Minimum time after a requested check before another request may trigger one.
    pub friend_refresh_cooldown: Duration,

    /// Pause before the confirming check of a friend's model that just succeeded again after an
    /// outage but is not ready yet, so it returns soon after its sharing site recovers instead of
    /// waiting a healthy interval.
    pub friend_confirmation_delay: Duration,

    /// Age after which an upstream endpoint's last successful verification no longer keeps it
    /// ready.
    pub upstream_success_max_age: Duration,

    /// Longest wait for the tunnel to another site to connect before adding a model it shares.
    pub upstream_connect_wait: Duration,

    /// How long an engine must keep reporting that it stopped, while its workload runs, before
    /// the node treats the stop as a crash. A shorter report, as a service can give while its
    /// engine starts, changes nothing.
    pub engine_stop_confirmation: Duration,
}

/// Timing of the application controller and its node-side realizers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplicationTiming {
    /// Pass schedule of the application observers.
    pub reconcile: ReconcileSchedule,

    /// How long an application deployment may boot before it no longer counts as starting.
    pub startup_window: Duration,

    /// How long a Docker application target waits after a failed daemon connection before a
    /// call connects again; calls within that window report the last failure.
    pub docker_reconnect_interval: Duration,
}

/// Timing shared by the model and application controllers for the deployments they realize.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentTiming {
    /// Span within which the crashes of a deployment that was ready count against its crash
    /// budget; crashes further apart restart it without end.
    pub crash_window: Duration,

    /// Time for open log sources to deliver their last lines after a deployment is removed.
    pub log_removal_grace: Duration,
}

/// Timing of the metric store and the metric streams from nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricsTiming {
    /// How often the metric store trims expired history and records its own health, and the
    /// recent request history ends the rows whose last update never arrived.
    pub store_sweep_interval: Duration,

    /// Silence after which the site manager ends a node's metric bucket stream.
    pub stream_silence: Duration,

    /// Delay past a metric bucket's end before a node sends it, so samples still on their way
    /// land in it.
    pub bucket_flush_delay: Duration,

    /// Silence on a node's sent and unacknowledged metric buckets after which the node reopens
    /// its stream.
    pub stream_ack_silence: Duration,

    /// Pause before a node reopens a metric bucket stream that failed or ended.
    pub stream_retry_interval: Duration,
}

/// Timing of the artifact manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactTiming {
    /// Pause before a failed pass over a node's Nix roots runs again, when no pin change triggers
    /// one sooner.
    pub nix_root_retry_interval: Duration,
}

/// Timing of the native runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeTiming {
    /// How long a native create watches a new workload for an early exit caused by a taken port;
    /// engines bind their service ports early in startup, so a later exit is an ordinary stop.
    pub port_settle_window: Duration,
}

/// Timing of simulated workloads and simulated inference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimulatedTiming {
    /// Time between two steps of a simulated model's representative startup.
    pub startup_step_interval: Duration,

    /// Pause between two streamed text tokens of a simulated model, its generation speed.
    pub token_interval: Duration,

    /// Whether each simulated startup step and lifecycle transition takes a random share of its
    /// base duration, so a development site never repeats one timing and timing-dependent
    /// behavior shows up.
    pub vary_durations: bool,
}

/// Bounds and lifetimes of joining a node to a site.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinTiming {
    /// Bound on reaching the manager to join and completing the TLS handshake, and on the
    /// manager's dial-back to the joining node across all of its addresses.
    pub connect_timeout: Duration,

    /// Bound on a join's commit round trip; past it the outcome is unknown.
    pub commit_timeout: Duration,

    /// Longest time a joining machine's connection stays open without a join request in
    /// progress: from its handshake to its first one, and between them, including between an
    /// offer and its commit. Other traffic on the connection doesn't count.
    pub idle_timeout: Duration,

    /// How long a started join and its token stay valid without a committed node.
    pub token_lifetime: Duration,

    /// How long a join stays open with nobody following it, so an operator who left doesn't
    /// keep it open until it expires.
    pub watcher_grace: Duration,

    /// How long an ended join stays readable, so a follower that reconnects still sees how it
    /// ended.
    pub ended_retention: Duration,

    /// How long a joined node waits on its terminal before starting, so the operator can start
    /// it right away or skip the start.
    pub start_countdown: Duration,
}

/// Bounds and lifetimes of re-scanning one declared node's targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RescanTiming {
    /// How long a started rescan stays open: the invitation waits for the node's proposal, and a
    /// proposal waits for the operator's decision, within this one lifetime.
    pub invitation_lifetime: Duration,

    /// How long a rescan stays open with nobody following it, so an operator who left doesn't
    /// keep it open until it expires.
    pub watcher_grace: Duration,

    /// How long an ended rescan stays readable, so a follower that reconnects still sees how it
    /// ended.
    pub ended_retention: Duration,
}

/// Real-time bounds for private connections between the site manager and its workers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivateTiming {
    /// Time a worker may take to establish a TCP connection to its manager.
    pub connect: Duration,

    /// Time a manager may take to complete TLS after accepting the connection.
    pub tls_handshake: Duration,

    /// Deadline for a worker request that does not wait for operator input.
    pub request: Duration,

    /// Pause between keepalive pings on a private connection.
    pub keepalive_interval: Duration,

    /// Time a keepalive ping may go unanswered before the connection counts as lost.
    pub keepalive_timeout: Duration,

    /// Most TLS handshakes in progress at once; a further one ends another.
    pub handshakes: usize,
}

/// Real-time bounds of the command line's terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalTiming {
    /// Time a terminal may take to answer a cursor-position query before it counts as one that
    /// never answers.
    pub cursor_query_timeout: Duration,

    /// Pause in typing after which a form tells its caller about the edit, so a value is not
    /// estimated at every key press.
    pub form_settle: Duration,

    /// How often an open form looks for its caller's answers while they are on their way.
    pub form_refresh: Duration,
}

/// Timing of the model scheduler's decisions, and the bounds on requests held while a sleeping
/// deployment wakes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulingTiming {
    /// Longest the scheduler waits between two decisions when no idle time ends sooner and
    /// nothing changes. It bounds how late a deployment pauses once its last request in flight
    /// ends, how soon a refused or failed pause is tried again, and how soon a deployment that
    /// fails while waking ends its wake.
    pub recheck_interval: Duration,

    /// Longest a request is held for a sleeping deployment to wake before it is answered as not
    /// ready.
    pub wait_limit: Duration,

    /// Most requests held at once for the same waking deployment; more are answered as not ready
    /// at once.
    pub waiting_requests_per_deployment: usize,

    /// Most requests held at once for all waking deployments, so held requests never take every
    /// serving slot of the inference entry point.
    pub waiting_requests_total: usize,
}

/// Deadlines and limits of the share entry point, which serves model shares to other sites.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharingTiming {
    /// Longest a connection may take to send its request headers before it is cut.
    pub header_deadline: Duration,

    /// Longest reading a request's body, with any hold while a sleeping model wakes, may take; and
    /// again generating its answer from admission on.
    pub request_timeout: Duration,

    /// Pause a request refused over a limit is told to wait before it tries again, rounded up to
    /// whole seconds.
    pub retry_after: Duration,

    /// Most connections served at once over every share; well below the requests that may wait
    /// for one waking deployment, so shared requests never take all of their places.
    pub connections: usize,

    /// Most chat requests served at once across all shares, leaving room to accept discovery.
    pub chat_requests_total: usize,

    /// Most chat requests one share serves at once.
    pub chat_requests_per_share: usize,

    /// Most model listings one share serves at once, apart from its chat requests so a busy share
    /// still answers the receiving site's health check.
    pub listings_per_share: usize,

    /// Most connections one known site holds at once before its share check, so a single site
    /// never takes every place of the share entry point. A site is known once it has presented the
    /// token of an active share; checked requests count against their share's limits instead.
    pub connections_per_peer: usize,

    /// Most connections all sites not yet known hold at once before their share check. Tunnel keys
    /// cost nothing to make, so unknown ones share this one small pool and never take a known
    /// site's places.
    pub unknown_peer_connections: usize,

    /// Most recently checked peers remembered per active share for unchecked connection limits.
    pub remembered_peers_per_share: usize,

    /// Pauses between attempts to start this site's tunnel, or to connect to another site's,
    /// while the network or that site can't be reached.
    pub tunnel_retry: Backoff,

    /// How often a tunnel to another site checks that the site answers; each check also registers
    /// the tunnel again with a site that restarted.
    pub tunnel_ping_interval: Duration,

    /// Longest a tunnel to another site stays open while nothing reaches through it.
    pub tunnel_idle: Duration,

    /// How long this site's tunnel keeps serving after its last active share is revoked, so each
    /// receiving site's next health check hears the revocation instead of finding the site
    /// offline.
    pub revoked_share_grace: Duration,
}

/// Timing of the telemetry records the hosting node writes for its engine starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryTiming {
    /// Interval between memory readings of an engine from its start until it is ready, short
    /// enough to catch the brief peaks engines reach while they load and profile.
    pub startup_reading_interval: Duration,

    /// Interval between memory readings of an engine once it is ready.
    pub ready_reading_interval: Duration,

    /// Stretch of time one memory line covers, counted from the moment the engine became ready.
    pub memory_line_interval: Duration,

    /// How long a node keeps its record day files, counted back from the end of each file's day.
    pub record_retention: Duration,

    /// Interval between passes that remove record day files over the retention limits.
    pub record_prune_interval: Duration,

    /// Stretch of requests one request batch covers before the router writes it.
    pub request_batch_interval: Duration,

    /// Stretch of time over which a deployment's request samples count against its sample budget.
    pub sample_budget_window: Duration,
}

/// Lifetimes of console sessions, and how repeated failed sign-ins slow down their source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInTiming {
    /// How long a session lasts without being used.
    pub session_idle: Duration,

    /// How long a session lasts at most after its sign-in, however often it is used.
    pub session_max_age: Duration,

    /// How often a session in use has its last use written to the access store, so an idle
    /// session survives a restart within this much of its idle expiry.
    pub session_use_record_interval: Duration,

    /// Time between attempts to save session changes when the access store cannot be written.
    pub session_write_retry: Duration,

    /// Failed sign-ins one source address may make before it is slowed down.
    pub free_failures: u32,

    /// Pauses a slowed-down source must wait after each further failure before it may try again.
    pub failure_backoff: Backoff,

    /// How long a source's failures are remembered after its last one.
    pub failure_memory: Duration,

    /// Most password checks that run at once; each holds the slow hash's memory.
    pub password_checks: usize,

    /// Most sign-ins that wait for a password check at once; more are refused as busy.
    pub waiting_password_checks: usize,
}

/// Expiry timing for user inference keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyTiming {
    /// Longest interval between wall-clock checks while an expiring key is in use.
    pub expiry_wall_recheck: Duration,
}

/// Real-time deadlines and limits of the inference entry point, before and after a request is
/// admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceEntryTiming {
    /// Longest a connection may take to send its request headers before it is cut.
    pub header_deadline: Duration,

    /// Most connections open at once whose request is not admitted yet; a further one replaces
    /// the oldest.
    pub unproven_connections: usize,

    /// Most admitted requests served at once; engines queue their own requests.
    pub serving_slots: usize,

    /// Longest an admitted request waits for a serving slot before it is told to retry.
    pub slot_wait: Duration,

    /// Most admitted requests waiting for a serving slot at once.
    pub waiting_for_slot: usize,

    /// Most busy replies in flight, including cleanup. Further overflow connections close.
    pub busy_replies: usize,

    /// Pause a request that got no serving slot is told to wait before it tries again, rounded up
    /// to whole seconds.
    pub retry_after: Duration,
}

/// Real-time deadlines and limits of the management entry point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagementEntryTiming {
    /// Most calls that need no credential whose message is still arriving; a further one replaces
    /// the oldest.
    pub public_calls: usize,

    /// Longest a call that needs no credential may take to send its message.
    pub public_call_deadline: Duration,

    /// Most connections open at once with no admitted call in progress; a further one replaces
    /// the one idle longest. Far above what clients need, it only protects file descriptors.
    pub idle_connections: usize,

    /// Longest a connection stays open after its last request with no admitted call in progress.
    /// It outlasts the time the ingress keeps an unused connection, so the ingress never reuses
    /// one closing here.
    pub connection_idle: Duration,

    /// Pause between keepalive pings on an HTTP/2 connection.
    pub keepalive_interval: Duration,

    /// Time a keepalive ping may go unanswered before the connection counts as lost.
    pub keepalive_timeout: Duration,
}

/// Pauses before an attempt runs again while it fails or leaves work pending: the first pause,
/// doubling after each such attempt up to the longest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
}

/// Deterministic retry delays over a [`Backoff`]: each call to `next` returns the current delay and
/// doubles it up to the longest. Jitter is applied by the caller.
#[derive(Clone, Copy, Debug)]
pub struct RetrySchedule {
    backoff: Backoff,
    delay: Duration,
}

impl RetrySchedule {
    pub fn new(backoff: Backoff) -> Self {
        Self {
            backoff,
            delay: backoff.initial,
        }
    }

    /// The delay before the next attempt, at least `minimum` when given.
    pub fn next(&mut self, minimum: Option<Duration>) -> Duration {
        let delay = self.delay.max(minimum.unwrap_or_default());
        self.delay = self.delay.saturating_mul(2).min(self.backoff.max);
        delay
    }

    /// Starts over from the first delay.
    pub fn reset(&mut self) {
        self.delay = self.backoff.initial;
    }
}

/// When an observer runs its next reconciliation pass: soon and backing off while work is
/// pending, at a fixed cadence once everything is settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileSchedule {
    /// Delays while work is pending.
    pub pending: Backoff,

    /// Delay once every deployment is settled, which also bounds how long missed drift waits.
    pub settled_interval: Duration,
}

/// Outcome of one reconciliation pass, which picks the delay before the next one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconcileOutcome {
    Pending,

    Settled,
}

/// One observer's position in its [`ReconcileSchedule`].
#[derive(Debug)]
pub struct ReconcileCadence {
    schedule: ReconcileSchedule,
    pending_delay: Duration,
}

impl ReconcileCadence {
    /// Starts at the schedule's first pending delay.
    pub fn new(schedule: ReconcileSchedule) -> Self {
        Self {
            schedule,
            pending_delay: schedule.pending.initial,
        }
    }

    /// Returns the delay after a pass that ended in `outcome`.
    pub fn next_delay(&mut self, outcome: ReconcileOutcome) -> Duration {
        match outcome {
            ReconcileOutcome::Pending => {
                let delay = self.pending_delay;
                self.pending_delay = self
                    .pending_delay
                    .saturating_mul(2)
                    .min(self.schedule.pending.max);
                delay
            }
            ReconcileOutcome::Settled => {
                self.reset();
                self.schedule.settled_interval
            }
        }
    }

    /// Starts the pending back-off over, as after a change wakes the observer.
    pub fn reset(&mut self) {
        self.pending_delay = self.schedule.pending.initial;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::Value;

    use super::*;

    #[test]
    fn production_model_passes_back_off_to_the_maximum_and_a_settled_pass_starts_over() {
        let mut cadence = ReconcileCadence::new(Timing::production().model.reconcile);

        let pending: Vec<_> = (0..6)
            .map(|_| cadence.next_delay(ReconcileOutcome::Pending))
            .collect();
        assert_eq!(
            pending,
            [25, 50, 100, 200, 250, 250].map(Duration::from_millis)
        );

        assert_eq!(
            cadence.next_delay(ReconcileOutcome::Settled),
            Duration::from_secs(30)
        );
        assert_eq!(
            cadence.next_delay(ReconcileOutcome::Pending),
            Duration::from_millis(25)
        );
    }

    #[test]
    fn production_application_passes_back_off_to_the_maximum_and_a_reset_starts_over() {
        let mut cadence = ReconcileCadence::new(Timing::production().application.reconcile);

        let pending: Vec<_> = (0..5)
            .map(|_| cadence.next_delay(ReconcileOutcome::Pending))
            .collect();
        assert_eq!(
            pending,
            [250, 500, 1_000, 2_000, 2_000].map(Duration::from_millis)
        );
        assert_eq!(
            cadence.next_delay(ReconcileOutcome::Settled),
            Duration::from_secs(30)
        );

        cadence.next_delay(ReconcileOutcome::Pending);
        cadence.reset();

        assert_eq!(
            cadence.next_delay(ReconcileOutcome::Pending),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn production_wall_aligned_slots_are_whole_seconds() {
        let production = Timing::production();
        let slots = [
            production.node_control.status_check_interval,
            production.node_control.status_coalesce_window,
            production.watch.tick_interval,
        ];

        for slot in slots {
            assert_eq!(slot.subsec_nanos(), 0, "{slot:?}");
            assert_ne!(slot.as_secs(), 0, "{slot:?}");
        }
    }

    #[test]
    fn production_and_test_policies_keep_every_relation() {
        assert_eq!(Timing::production().check(), Ok(()));
        assert_eq!(Timing::test().check(), Ok(()));
    }

    #[test]
    fn friend_refresh_requires_a_bounded_wait_and_an_independent_cooldown() {
        let mut timing = Timing::test();
        timing.model.friend_refresh_timeout = Duration::ZERO;
        assert_eq!(timing.check(), Err(TimingError::FriendRefresh));

        let mut timing = Timing::test();
        timing.model.friend_refresh_timeout = Timing::production().model.friend_refresh_timeout * 2;
        assert_eq!(timing.check(), Err(TimingError::FriendRefresh));

        let mut timing = Timing::test();
        timing.model.friend_refresh_cooldown = timing.model.friend_retry_max;
        assert_eq!(timing.check(), Err(TimingError::FriendRefresh));
    }

    #[test]
    fn friend_confirmation_requires_a_nonzero_delay_shorter_than_the_healthy_interval() {
        let mut timing = Timing::test();
        timing.model.friend_confirmation_delay = Duration::ZERO;
        assert_eq!(timing.check(), Err(TimingError::FriendConfirmation));

        let mut timing = Timing::test();
        timing.model.friend_confirmation_delay = timing.model.upstream_healthy_interval;
        assert_eq!(timing.check(), Err(TimingError::FriendConfirmation));
    }

    #[test]
    fn a_zero_status_slot_or_a_retry_maximum_below_its_first_pause_is_rejected() {
        let mut zero_slot = Timing::test();
        zero_slot.node_control.status_check_interval = Duration::ZERO;
        let mut inverted_retry = Timing::test();
        inverted_retry.node_control.stream_retry.max = Duration::ZERO;

        assert_eq!(zero_slot.check(), Err(TimingError::NodeControlSchedule));
        assert_eq!(
            inverted_retry.check(),
            Err(TimingError::NodeControlSchedule)
        );
    }

    #[test]
    fn a_heartbeat_that_fills_the_node_silence_is_rejected() {
        let mut timing = Timing::test();
        timing.node_control.heartbeat_interval = timing.node_control.node_silence;

        assert_eq!(timing.check(), Err(TimingError::NodeSilence));
    }

    #[test]
    fn a_republish_interval_that_outlasts_the_manager_silence_is_rejected() {
        let mut timing = Timing::test();
        timing.node_control.view_republish_interval = timing.node_control.manager_silence;

        assert_eq!(timing.check(), Err(TimingError::ManagerSilence));
    }

    #[test]
    fn a_reconnect_that_outlasts_the_action_lease_is_rejected() {
        let mut timing = Timing::test();
        timing.node_control.stream_retry.max = timing.node_control.action_lease;

        assert_eq!(timing.check(), Err(TimingError::ActionLease));
    }

    #[test]
    fn a_watcher_silence_within_the_heartbeat_interval_is_rejected() {
        let mut timing = Timing::test();
        timing.watch.watcher_silence = timing.watch.heartbeat_interval;

        assert_eq!(timing.check(), Err(TimingError::WatcherSilence));
    }

    #[test]
    fn a_zero_crash_window_is_rejected() {
        let mut timing = Timing::test();
        timing.deployment.crash_window = Duration::ZERO;

        assert_eq!(timing.check(), Err(TimingError::CrashWindow));
    }

    #[test]
    fn an_engine_stop_confirmation_that_is_zero_or_fills_the_crash_window_is_rejected() {
        let mut zero = Timing::test();
        zero.model.engine_stop_confirmation = Duration::ZERO;
        let mut window = Timing::test();
        window.model.engine_stop_confirmation = window.deployment.crash_window;
        let mut within = Timing::test();
        within.model.engine_stop_confirmation =
            within.deployment.crash_window - Duration::from_millis(1);

        assert_eq!(zero.check(), Err(TimingError::EngineStopConfirmation));
        assert_eq!(window.check(), Err(TimingError::EngineStopConfirmation));
        assert_eq!(within.check(), Ok(()));
    }

    #[test]
    fn a_zero_recheck_interval_or_wait_limit_is_rejected() {
        let mut recheck = Timing::test();
        recheck.scheduling.recheck_interval = Duration::ZERO;
        let mut wait_limit = Timing::test();
        wait_limit.scheduling.wait_limit = Duration::ZERO;

        assert_eq!(recheck.check(), Err(TimingError::SchedulingRecheck));
        assert_eq!(wait_limit.check(), Err(TimingError::SchedulingWaitLimit));
    }

    #[test]
    fn waiting_requests_need_room_and_no_more_per_deployment_than_in_total() {
        let mut none = Timing::test();
        none.scheduling.waiting_requests_per_deployment = 0;
        let mut beyond_total = Timing::test();
        beyond_total.scheduling.waiting_requests_per_deployment =
            beyond_total.scheduling.waiting_requests_total + 1;

        assert_eq!(none.check(), Err(TimingError::SchedulingWaitingRequests));
        assert_eq!(
            beyond_total.check(),
            Err(TimingError::SchedulingWaitingRequests)
        );
    }

    #[test]
    fn share_entry_point_deadlines_and_limits_keep_their_relations() {
        let checked = |change: fn(&mut Timing)| {
            let mut timing = Timing::test();
            change(&mut timing);
            timing.check()
        };
        let deadlines = Err(TimingError::SharingDeadlines);
        let limits = Err(TimingError::SharingLimits);

        assert_eq!(
            checked(|timing| timing.sharing.header_deadline = Duration::ZERO),
            deadlines
        );
        assert_eq!(
            checked(|timing| timing.sharing.header_deadline = timing.sharing.request_timeout),
            deadlines
        );
        assert_eq!(
            checked(|timing| timing.sharing.request_timeout = timing.scheduling.wait_limit),
            deadlines
        );
        assert_eq!(
            checked(|timing| timing.sharing.retry_after = Duration::ZERO),
            deadlines
        );
        assert_eq!(
            checked(|timing| timing.sharing.chat_requests_per_share = 0),
            limits
        );
        assert_eq!(
            checked(|timing| timing.sharing.listings_per_share = 0),
            limits
        );
        assert_eq!(
            checked(|timing| timing.sharing.chat_requests_total = 1),
            limits
        );
        assert_eq!(
            checked(|timing| timing.sharing.chat_requests_total = 5),
            limits
        );
        assert_eq!(
            checked(|timing| timing.sharing.remembered_peers_per_share = 0),
            limits
        );
        assert_eq!(checked(|timing| timing.sharing.connections = 3), limits);
        assert_eq!(
            checked(|timing| timing.sharing.connections_per_peer = 0),
            limits
        );
        assert_eq!(
            checked(|timing| timing.sharing.connections_per_peer = 7),
            limits
        );
        assert_eq!(
            checked(|timing| timing.sharing.unknown_peer_connections = 0),
            limits
        );
        assert_eq!(
            checked(|timing| timing.sharing.unknown_peer_connections = 5),
            limits
        );

        let tunnel = Err(TimingError::SharingTunnel);
        assert_eq!(
            checked(|timing| timing.sharing.tunnel_retry.initial = Duration::ZERO),
            tunnel
        );
        assert_eq!(
            checked(|timing| timing.sharing.tunnel_retry.max = Duration::from_millis(1)),
            tunnel
        );
        assert_eq!(
            checked(|timing| {
                timing.sharing.tunnel_retry.max = timing.model.friend_retry_max * 2
            }),
            tunnel
        );
        assert_eq!(
            checked(|timing| timing.sharing.tunnel_ping_interval = Duration::ZERO),
            tunnel
        );
        assert_eq!(
            checked(|timing| timing.sharing.tunnel_idle = timing.model.friend_retry_max),
            tunnel
        );
        assert_eq!(
            checked(|timing| timing.sharing.tunnel_idle = timing.model.upstream_healthy_interval),
            tunnel
        );
        assert_eq!(
            checked(|timing| {
                timing.sharing.revoked_share_grace = timing.model.upstream_healthy_interval * 2
            }),
            Err(TimingError::SharingRevokedGrace)
        );
        assert_eq!(
            checked(
                |timing| timing.model.friend_retry_max = timing.model.upstream_retry.initial / 2
            ),
            Err(TimingError::FriendRetry)
        );

        let sessions = Err(TimingError::SignInSessions);
        assert_eq!(
            checked(|timing| timing.sign_in.session_write_retry = Duration::ZERO),
            sessions
        );
        assert_eq!(
            checked(|timing| timing.sign_in.session_use_record_interval = Duration::ZERO),
            sessions
        );
        assert_eq!(
            checked(|timing| {
                timing.sign_in.session_use_record_interval = timing.sign_in.session_idle
            }),
            sessions
        );
        assert_eq!(
            checked(|timing| timing.sign_in.session_idle = timing.sign_in.session_max_age * 2),
            sessions
        );
        let failures = Err(TimingError::SignInFailures);
        assert_eq!(
            checked(|timing| timing.sign_in.failure_backoff.initial = Duration::ZERO),
            failures
        );
        assert_eq!(
            checked(|timing| timing.sign_in.failure_backoff.max = Duration::from_millis(1)),
            failures
        );
        assert_eq!(
            checked(|timing| timing.sign_in.failure_memory = Duration::from_secs(1)),
            failures
        );
        assert_eq!(
            checked(|timing| timing.sign_in.password_checks = 0),
            failures
        );
        assert_eq!(
            checked(|timing| timing.api_key.expiry_wall_recheck = Duration::ZERO),
            Err(TimingError::ApiKeyWallRecheck)
        );
        assert_eq!(Timing::production().check(), Ok(()));

        let production = Timing::production();
        assert!(
            production.sharing.connections * 2
                <= production.scheduling.waiting_requests_per_deployment,
            "shared requests leave most places to wait for a waking deployment to others"
        );
    }

    #[test]
    fn telemetry_readings_need_an_interval_no_slower_while_starting_than_once_ready_nor_than_a_line()
     {
        let mut zero = Timing::test();
        zero.telemetry.startup_reading_interval = Duration::ZERO;
        let mut slower_start = Timing::test();
        slower_start.telemetry.startup_reading_interval =
            slower_start.telemetry.ready_reading_interval + Duration::from_millis(1);
        let mut longer_than_a_line = Timing::test();
        longer_than_a_line.telemetry.ready_reading_interval =
            longer_than_a_line.telemetry.memory_line_interval + Duration::from_millis(1);

        let mut short_retention = Timing::test();
        short_retention.telemetry.record_retention = Duration::from_secs(60 * 60);
        let mut no_pruning = Timing::test();
        no_pruning.telemetry.record_prune_interval = Duration::ZERO;
        let mut no_batches = Timing::test();
        no_batches.telemetry.request_batch_interval = Duration::ZERO;
        let mut batch_beyond_budget = Timing::test();
        batch_beyond_budget.telemetry.request_batch_interval =
            batch_beyond_budget.telemetry.sample_budget_window + Duration::from_millis(1);

        assert_eq!(short_retention.check(), Err(TimingError::TelemetryReadings));
        assert_eq!(no_pruning.check(), Err(TimingError::TelemetryReadings));
        assert_eq!(no_batches.check(), Err(TimingError::TelemetryReadings));
        assert_eq!(
            batch_beyond_budget.check(),
            Err(TimingError::TelemetryReadings)
        );
        assert_eq!(zero.check(), Err(TimingError::TelemetryReadings));
        assert_eq!(slower_start.check(), Err(TimingError::TelemetryReadings));
        assert_eq!(
            longer_than_a_line.check(),
            Err(TimingError::TelemetryReadings)
        );
    }

    #[test]
    fn entry_points_keep_room_for_valid_callers() {
        let checked = |change: fn(&mut Timing)| {
            let mut timing = Timing::test();
            change(&mut timing);
            timing.check()
        };

        assert_eq!(
            checked(|timing| timing.private.handshakes = 0),
            Err(TimingError::PrivateHandshakes)
        );
        assert_eq!(
            checked(|timing| timing.inference_entry.unproven_connections = 0),
            Err(TimingError::InferenceEntry)
        );
        assert_eq!(
            checked(|timing| timing.inference_entry.busy_replies = 0),
            Err(TimingError::InferenceEntry)
        );
        assert_eq!(
            checked(|timing| {
                timing.inference_entry.serving_slots = timing.scheduling.waiting_requests_total
            }),
            Err(TimingError::InferenceServingSlots)
        );
        assert_eq!(
            checked(|timing| timing.management_entry.public_calls = 0),
            Err(TimingError::ManagementEntry)
        );
        assert_eq!(
            checked(|timing| {
                timing.management_entry.connection_idle =
                    timing.management_entry.public_call_deadline
            }),
            Err(TimingError::ManagementEntry)
        );
    }

    #[test]
    fn the_test_policy_never_waits_longer_than_production() {
        let mut test = Vec::new();
        let mut production = Vec::new();
        durations(
            &serde_json::to_value(Timing::test()).expect("encode"),
            "",
            &mut test,
        );
        durations(
            &serde_json::to_value(Timing::production()).expect("encode"),
            "",
            &mut production,
        );

        assert_eq!(test.len(), production.len());
        for ((path, test), (_, production)) in test.into_iter().zip(production) {
            assert!(test <= production, "{path}: {test:?} > {production:?}");
        }
    }

    #[test]
    fn an_encoded_policy_decodes_to_the_same_policy() {
        let encoded = Timing::test().to_environment();

        assert_eq!(
            serde_json::from_str::<Timing>(&encoded).expect("decode"),
            Timing::test()
        );
    }

    /// Collects every duration of an encoded policy with its field path, in field order.
    fn durations(value: &Value, path: &str, found: &mut Vec<(String, Duration)>) {
        let Value::Object(fields) = value else {
            return;
        };
        if let (Some(secs), Some(nanos)) = (fields.get("secs"), fields.get("nanos")) {
            let secs = secs.as_u64().expect("whole seconds");
            let nanos = u32::try_from(nanos.as_u64().expect("nanoseconds")).expect("nanoseconds");
            found.push((path.to_owned(), Duration::new(secs, nanos)));
            return;
        }
        for (name, field) in fields {
            durations(field, &format!("{path}.{name}"), found);
        }
    }
}
