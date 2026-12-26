//! A site manager serving routes over simulated local deployments that a scheduling rule can put
//! to sleep and wake, for checks of requests held while a deployment wakes.
//!
//! Each route member sits in its own fallback group, in the order given. Simulated workloads load
//! behind a readiness gate the test closes before a wake and releases when it wants the woken
//! deployment ready, and the backend runs on a manual clock the test advances past the wait
//! limit, so no check depends on timing.

use std::{sync::Arc, time::Duration};

use dotcore::{
    composition::{BackendOptions, BackendTestOverrides},
    testing::{ManualClock, SimulatedInferenceTestSupport, Timing},
};
use dotcore_domain::clock::Clock;
use dotcore_node_hardware::{MachineDescription, MachineWorkload};
use dotcore_proto::{
    dotcore::{
        inference::v1::{
            CreateRouteRequest, FallbackGroup, FallbackGroupSelection, InferenceRouteAvailability,
            ListRoutesRequest, SleepingMemberPolicy,
        },
        model::v1::{
            CreateLocalModelDeploymentRequest, CreateModelDeploymentRequest,
            ListModelDeploymentsRequest, ModelDeployment, ModelDeploymentStatus, PauseModelRequest,
            create_model_deployment_request,
        },
        scheduling::v1::{
            CreateSchedulingRuleRequest, DeleteSchedulingRuleRequest, IdleRule,
            ListSchedulingRulesRequest, SchedulingRule, SchedulingRuleMemberStatus, SwapGroupRule,
            create_scheduling_rule_request,
        },
    },
    google::protobuf,
};
use dotcore_runtime_backends::simulated::SimulatedRuntimeTestSupport;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    CONVERGENCE_DEADLINE, RunningBackend, SIZED_FIXTURE_MODEL, TemporaryFixture, configuration,
    declare_fixture_machine, exact_placement, hidden_model_exposure, instant_startup_timing,
    local_model_configuration, temporary_fast_fixture, wait_for_listed_hardware_after,
};

const MIB: u64 = 1024 * 1024;

/// Host memory each deployment of the sized fixture model takes, whatever its context.
const SWAP_MEMBER_HOST_BYTES: u64 = 256 * MIB;

/// The route a sleeping-route check usually serves.
pub const SLEEPING_ROUTE: &str = "sleeping-route";

/// A backend with ready simulated deployments, for routes that may sleep.
pub struct SleepingRoute {
    pub backend: RunningBackend,
    pub runtime: SimulatedRuntimeTestSupport,
    pub clock: ManualClock,
    pub timing: Timing,

    /// The deployments, in creation order.
    pub deployments: Vec<String>,

    /// The machine the node declares, when the route runs on one.
    machine: Option<MachineDescription>,
    _fixture: TemporaryFixture,
}

/// One answered HTTP request.
#[derive(Debug)]
pub struct HttpAnswer {
    pub status: u16,
    pub body: serde_json::Value,
}

impl SleepingRoute {
    /// Starts a backend with `count` ready deployments, on the test timing as `adjust` changes
    /// it. `stop_gate` holds stopping workloads until the test releases them.
    pub async fn start(count: usize, adjust: impl FnOnce(&mut Timing), stop_gate: bool) -> Self {
        Self::start_in(
            temporary_fast_fixture(),
            None,
            &vec![32_768; count],
            adjust,
            stop_gate,
            None,
        )
        .await
    }

    /// Starts a backend on a declared RTX 5090 machine with one ready deployment per entry of
    /// `members_mib`, each taking that many MiB of GPU memory, so a machine of about 31 GiB holds
    /// 20 GiB and 3 GiB members together but not two of 20 GiB. `inference`, when given, holds
    /// every chat request after its admission until the test releases it.
    pub async fn start_on_gpu(
        members_mib: &[u64],
        adjust: impl FnOnce(&mut Timing),
        stop_gate: bool,
        inference: Option<SimulatedInferenceTestSupport>,
    ) -> Self {
        let fixture = temporary_fast_fixture();
        let machine = declare_fixture_machine(&fixture, &["rtx-5090"]);
        super::configure_observation_interval(&fixture, 1);
        // The estimate takes one MiB of GPU memory per token of total context.
        let model = SIZED_FIXTURE_MODEL.replace(
            "equation: \"${modelBytes}\"",
            "equation: \"${total-context} * MiB\"",
        );
        assert_ne!(model, SIZED_FIXTURE_MODEL, "sized fixture model equation");
        std::fs::write(fixture.join("catalog/models/fixture-model.yaml"), model)
            .expect("sized fixture model");
        Self::start_in(
            fixture,
            Some(machine),
            members_mib,
            adjust,
            stop_gate,
            inference,
        )
        .await
    }

    async fn start_in(
        fixture: TemporaryFixture,
        machine: Option<MachineDescription>,
        total_contexts: &[u64],
        adjust: impl FnOnce(&mut Timing),
        stop_gate: bool,
        inference: Option<SimulatedInferenceTestSupport>,
    ) -> Self {
        let mut runtime = SimulatedRuntimeTestSupport::with_stop_failures(0)
            .with_lifecycle_delays(Duration::ZERO, Duration::ZERO)
            .with_model_transition_gates();
        if stop_gate {
            runtime = runtime.with_stop_gate();
        }
        runtime.release_preparation_gate();
        runtime.release_readiness_gate();
        let clock = ManualClock::new();
        let mut timing = instant_startup_timing();
        adjust(&mut timing);
        let backend = RunningBackend::start_with_overrides(
            configuration(&fixture),
            BackendOptions {
                timing,
                ..BackendOptions::test_development()
            },
            BackendTestOverrides {
                simulated_runtime: Some(runtime.clone()),
                simulated_inference: inference,
                clock: Some(Arc::new(clock.clone())),
                ..BackendTestOverrides::test()
            },
        )
        .await;
        let mut deployments = Vec::new();
        for total_context in total_contexts {
            let deployment = backend
                .model_client()
                .create_model_deployment(CreateModelDeploymentRequest {
                    source: Some(create_model_deployment_request::Source::Local(
                        CreateLocalModelDeploymentRequest {
                            model_id: "fixture-model".to_owned(),
                            profile_id: "fixture-profile".to_owned(),
                            placement: Some(exact_placement("fixture-node", "fixture-target")),
                            configuration: Some(local_model_configuration(
                                "fixture-artifact",
                                *total_context,
                            )),
                        },
                    )),
                    exposure: Some(hidden_model_exposure()),
                    model_deployment_name: None,
                })
                .await
                .expect("create deployment")
                .into_inner()
                .deployment
                .expect("created deployment");
            deployments.push(deployment.model_deployment_id);
        }
        let route = Self {
            backend,
            runtime,
            clock,
            timing,
            deployments,
            machine,
            _fixture: fixture,
        };
        for deployment_id in &route.deployments {
            route
                .until_status(deployment_id, ModelDeploymentStatus::Ready)
                .await;
        }
        route
    }

    /// Creates route `name` with one fallback group per deployment of `members`, in order, and
    /// waits until it answers.
    pub async fn route(&self, name: &str, members: &[&str]) {
        self.declare_route(name, members).await;
        self.until_answered(&chat(name)).await;
    }

    /// Creates route `name` like [`Self::route`], except that a request its ready later member
    /// could serve waits for a sleeping earlier member to wake.
    pub async fn waiting_route(&self, name: &str, members: &[&str]) {
        self.create_route(name, members, SleepingMemberPolicy::WaitForWake)
            .await;
        self.until_answered(&chat(name)).await;
    }

    /// Creates route `name` like [`Self::route`] and waits until it is listed available, without
    /// sending it a request.
    pub async fn declare_route(&self, name: &str, members: &[&str]) {
        self.create_route(name, members, SleepingMemberPolicy::Unspecified)
            .await;
    }

    /// The deployment created `index`th.
    pub fn deployment_id(&self, index: usize) -> &str {
        &self.deployments[index]
    }

    /// Creates an idle rule over `deployment_ids` that wakes them on request when `wakes`, and
    /// returns it; a rule that doesn't wake pauses after an idle time the test never reaches.
    pub async fn rule(&self, deployment_ids: &[&str], wakes: bool) -> SchedulingRule {
        let pause_after_idle = (!wakes).then_some(Duration::from_secs(24 * 60 * 60));
        self.idle_rule(deployment_ids, pause_after_idle, wakes)
            .await
    }

    /// Creates an idle rule over `deployment_ids` that pauses them after `pause_after_idle`, when
    /// given, and wakes them on request when `wakes`, and returns it.
    pub async fn idle_rule(
        &self,
        deployment_ids: &[&str],
        pause_after_idle: Option<Duration>,
        wakes: bool,
    ) -> SchedulingRule {
        self.backend
            .scheduling_rule_client()
            .create_scheduling_rule(CreateSchedulingRuleRequest {
                display_name: "Sleeping route".to_owned(),
                model_deployment_ids: deployment_ids.iter().map(|id| (*id).to_owned()).collect(),
                kind: Some(create_scheduling_rule_request::Kind::Idle(IdleRule {
                    pause_after_idle: pause_after_idle.map(|idle| protobuf::Duration {
                        seconds: i64::try_from(idle.as_secs()).expect("idle seconds"),
                        nanos: 0,
                    }),
                    wake_on_request: wakes,
                })),
            })
            .await
            .expect("create scheduling rule")
            .into_inner()
            .rule
            .and_then(|view| view.rule)
            .expect("created scheduling rule")
    }

    /// Creates a swap group over `deployment_ids`, and returns it.
    pub async fn swap_group(&self, deployment_ids: &[&str]) -> SchedulingRule {
        self.backend
            .scheduling_rule_client()
            .create_scheduling_rule(CreateSchedulingRuleRequest {
                display_name: "Swap group".to_owned(),
                model_deployment_ids: deployment_ids.iter().map(|id| (*id).to_owned()).collect(),
                kind: Some(create_scheduling_rule_request::Kind::SwapGroup(
                    SwapGroupRule {},
                )),
            })
            .await
            .expect("create swap group")
            .into_inner()
            .rule
            .and_then(|view| view.rule)
            .expect("created swap group")
    }

    /// Waits until the node reports exactly the memory of the deployments of `running_mib` on
    /// the declared machine, each holding that many MiB of GPU memory and its host memory.
    pub async fn until_memory_held(&self, running_mib: &[u64]) {
        let machine = self.machine.as_ref().expect("a declared machine");
        let gpu = machine.gpu_ids().next().expect("a GPU").to_owned();
        let workloads: Vec<_> = running_mib
            .iter()
            .map(|mib| MachineWorkload {
                gpu_bytes: [(gpu.clone(), mib * MIB)].into(),
                host_bytes: SWAP_MEMBER_HOST_BYTES,
            })
            .collect();
        let expected = machine
            .render(&workloads, std::time::UNIX_EPOCH)
            .expect("declared machine snapshot");
        // Equal-sized members leave identical totals. A pre-swap sample cannot prove the swap.
        wait_for_listed_hardware_after(
            self.backend.management_address(),
            "fixture-node",
            expected,
            Some(self.clock.wall_now()),
        )
        .await;
    }

    /// Deletes `rule` at the generation it was read.
    pub async fn delete_rule(&self, rule: &SchedulingRule) {
        self.backend
            .scheduling_rule_client()
            .delete_scheduling_rule(DeleteSchedulingRuleRequest {
                scheduling_rule_id: rule.scheduling_rule_id.clone(),
                expected_generation: rule.generation,
            })
            .await
            .expect("delete scheduling rule");
    }

    /// Pauses `deployment_id` by hand and closes the readiness gate, so its next load waits for
    /// the test. Returns once the pause was accepted, while the workload may still stop.
    pub async fn pause(&self, deployment_id: &str) {
        self.runtime.close_readiness_gate();
        self.backend
            .model_client()
            .pause_model(PauseModelRequest {
                model_deployment_id: deployment_id.to_owned(),
            })
            .await
            .expect("pause deployment");
    }

    /// Pauses `deployment_id` by hand and waits until it is paused.
    pub async fn sleep(&self, deployment_id: &str) {
        self.pause(deployment_id).await;
        self.until_status(deployment_id, ModelDeploymentStatus::Paused)
            .await;
    }

    /// Opens an inference connection and sends `body` as a chat request without reading the
    /// answer.
    pub async fn send(&self, body: &[u8]) -> tokio::net::TcpStream {
        let mut stream = tokio::net::TcpStream::connect(self.backend.inference_address())
            .await
            .expect("inference connection");
        let head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(head.as_bytes())
            .await
            .expect("request head");
        stream.write_all(body).await.expect("request body");
        stream
    }

    /// Reads the whole answer of a request sent with [`Self::send`].
    pub async fn answer(mut stream: tokio::net::TcpStream) -> HttpAnswer {
        let mut bytes = Vec::new();
        tokio::time::timeout(CONVERGENCE_DEADLINE, stream.read_to_end(&mut bytes))
            .await
            .expect("inference answer deadline")
            .expect("inference answer");
        let text = String::from_utf8(bytes).expect("UTF-8 answer");
        let (head, body) = text.split_once("\r\n\r\n").expect("HTTP answer");
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|status| status.parse().ok())
            .expect("HTTP status");
        HttpAnswer {
            status,
            body: serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
        }
    }

    /// The model names `/v1/models` lists now.
    pub async fn models(&self) -> Vec<String> {
        let mut stream = tokio::net::TcpStream::connect(self.backend.inference_address())
            .await
            .expect("inference connection");
        stream
            .write_all(b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("model list request");
        let answer = Self::answer(stream).await;
        assert_eq!(answer.status, 200, "{:?}", answer.body);
        answer.body["data"]
            .as_array()
            .expect("listed models")
            .iter()
            .map(|model| model["id"].as_str().expect("model name").to_owned())
            .collect()
    }

    /// Sends `body` and reads its answer.
    pub async fn request(&self, body: &[u8]) -> HttpAnswer {
        Self::answer(self.send(body).await).await
    }

    /// Asserts that no byte of an answer arrived on `stream` yet.
    pub fn assert_unanswered(stream: &tokio::net::TcpStream) {
        let mut byte = [0_u8; 1];
        match stream.try_read(&mut byte) {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("held request was answered: {other:?}"),
        }
    }

    /// The deployment `deployment_id` as the model service lists it.
    pub async fn deployment(&self, deployment_id: &str) -> ModelDeployment {
        self.backend
            .model_client()
            .list_model_deployments(ListModelDeploymentsRequest {})
            .await
            .expect("list deployments")
            .into_inner()
            .deployments
            .into_iter()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
            .expect("listed deployment")
    }

    /// The lifecycle generation of `deployment_id` in the site declaration; each pause and
    /// resume raises it by one.
    pub fn lifecycle_generation(&self, deployment_id: &str) -> u64 {
        let site: dotcore_proto::dotcore::site::v1::Site =
            dotcore_proto::yaml::from_file(&self._fixture.join("site.yaml")).expect("site");
        site.model_deployments
            .iter()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
            .expect("declared deployment")
            .lifecycle_generation
    }

    /// Waits until `deployment_id` reports `status`.
    pub async fn until_status(&self, deployment_id: &str, status: ModelDeploymentStatus) {
        let mut last = None;
        let reached = tokio::time::timeout(CONVERGENCE_DEADLINE, async {
            loop {
                let deployment = self.deployment(deployment_id).await;
                let current = deployment.state.as_ref().map(|state| state.status);
                if current == Some(status as i32) {
                    return;
                }
                last = Some(deployment);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            reached.is_ok(),
            "{deployment_id} never reached {status:?}; last: {last:?}"
        );
    }

    /// Waits until the scheduler's status of rule member `deployment_id` satisfies `expected`.
    pub async fn until_member(
        &self,
        deployment_id: &str,
        expected: impl Fn(&SchedulingRuleMemberStatus) -> bool,
    ) -> SchedulingRuleMemberStatus {
        let mut last = None;
        let reached = tokio::time::timeout(CONVERGENCE_DEADLINE, async {
            loop {
                let member = self
                    .backend
                    .scheduling_rule_client()
                    .list_scheduling_rules(ListSchedulingRulesRequest {})
                    .await
                    .expect("list scheduling rules")
                    .into_inner()
                    .rules
                    .into_iter()
                    .flat_map(|rule| rule.members)
                    .find(|member| member.model_deployment_id == deployment_id)
                    .expect("rule member");
                if expected(&member) {
                    return member.clone();
                }
                last = Some(member);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        reached.unwrap_or_else(|_| panic!("member status not reached; last: {last:?}"))
    }

    /// Waits until the availability of route `name`, as the route service lists it, satisfies
    /// `expected`, and returns it.
    pub async fn until_route_availability(
        &self,
        name: &str,
        expected: impl Fn(&InferenceRouteAvailability) -> bool,
    ) -> InferenceRouteAvailability {
        let mut last = None;
        let reached = tokio::time::timeout(CONVERGENCE_DEADLINE, async {
            loop {
                let availability = self
                    .backend
                    .route_client()
                    .list_routes(ListRoutesRequest {})
                    .await
                    .expect("list routes")
                    .into_inner()
                    .routes
                    .into_iter()
                    .find(|view| view.route.as_ref().is_some_and(|route| route.name == name))
                    .and_then(|view| view.availability)
                    .expect("route availability");
                if expected(&availability) {
                    return availability;
                }
                last = Some(availability);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        reached.unwrap_or_else(|_| panic!("route availability not reached; last: {last:?}"))
    }

    /// Waits until the chat request `body` is answered.
    async fn until_answered(&self, body: &[u8]) {
        let mut last = None;
        let reached = tokio::time::timeout(CONVERGENCE_DEADLINE, async {
            loop {
                let answer = self.request(body).await;
                if answer.status == 200 {
                    return;
                }
                last = Some(answer);
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        assert!(reached.is_ok(), "route never answered; last: {last:?}");
    }

    /// Creates route `name` with one fallback group per deployment of `members`, in order, and
    /// `policy` for its sleeping members, and waits until it is listed available.
    async fn create_route(&self, name: &str, members: &[&str], policy: SleepingMemberPolicy) {
        self.backend
            .route_client()
            .create_route(CreateRouteRequest {
                name: name.to_owned(),
                enabled: true,
                fallback_groups: members
                    .iter()
                    .map(|deployment_id| FallbackGroup {
                        selection: FallbackGroupSelection::Single as i32,
                        model_deployment_ids: vec![(*deployment_id).to_owned()],
                    })
                    .collect(),
                sleeping_member_policy: policy as i32,
            })
            .await
            .expect("create route");
        self.until_route_availability(name, |availability| availability.available)
            .await;
    }
}

/// A chat request to route `name`.
pub fn chat(name: &str) -> Vec<u8> {
    format!(r#"{{"model":"{name}","messages":[{{"role":"user","content":"hello"}}]}}"#).into_bytes()
}
