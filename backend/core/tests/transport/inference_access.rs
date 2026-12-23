//! Authorization through the composed public inference listener.

use std::{net::SocketAddr, process::Stdio, time::Duration};

use dotcore::{
    composition::{BackendOptions, BackendTestOverrides},
    testing::{LocalRelay, ShareString, SimulatedInferenceTestSupport},
};
use dotcore_domain::clock::Clock;
use dotcore_proto::{
    dotcore::access::v1::{
        CreateApiKeyRequest, CreateApiKeyResponse, CreateModelShareRequest,
        IssueCodingAgentCredentialRequest, ListApiKeysRequest, RevokeApiKeyRequest, SignInRequest,
        SignOutRequest, api_key_service_client::ApiKeyServiceClient,
        coding_agent_credential_service_client::CodingAgentCredentialServiceClient,
        session_service_client::SessionServiceClient,
    },
    dotcore::application::v1::{
        CreateApplicationDeploymentRequest, PauseDeploymentRequest,
        RemoveApplicationDeploymentRequest,
    },
    dotcore::inference::v1::ListRoutesRequest,
    dotcore::site::v1::Site,
    google::protobuf::Timestamp,
    timestamp::timestamp_from,
};
use dotcore_runtime_backends::simulated::SimulatedRuntimeTestSupport;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::Command,
};
use tonic::transport::Channel;

use crate::support::{
    self, CONVERGENCE_DEADLINE, RunningBackend,
    management::{ADMINISTRATOR, ADMINISTRATOR_PASSWORD, authorized_request, local_credential},
    sleeping_route::{HttpAnswer, SLEEPING_ROUTE, SleepingRoute},
};

#[tokio::test]
async fn a_protected_listener_refuses_every_head_without_reading_the_body_or_waking_a_model() {
    let route = SleepingRoute::start(1, |_| {}, false).await;
    let deployment = route.deployment_id(0);
    route.declare_route(SLEEPING_ROUTE, &[deployment]).await;
    let _rule = route.rule(&[deployment], true).await;
    route.sleep(deployment).await;
    let paused_generation = route.lifecycle_generation(deployment);
    let address = route.backend.inference_address();
    let host = address.to_string();

    for (method, path) in [
        ("GET", "/v1/models"),
        ("POST", "/v1/chat/completions"),
        ("POST", "/v1/responses"),
        ("POST", "/v1/systemone"),
        ("POST", "/v1/unknown"),
    ] {
        // Leave the upload open. A body reader would wait for bytes that never arrive.
        let stream = send(address, method, path, &host, "", 128, b"").await;
        assert_unauthorized(SleepingRoute::answer(stream).await);
    }

    let oversized = send(
        address,
        "POST",
        "/v1/chat/completions",
        &host,
        "",
        64_000_000,
        b"",
    )
    .await;
    assert_unauthorized(SleepingRoute::answer(oversized).await);

    let body = chat(false);
    let local =
        local_credential(route.backend.management_address()).expect("local management credential");
    for token in [None, Some("not-a-site-key"), Some(local.as_str())] {
        let headers = token.map(bearer).unwrap_or_default();
        let stream = send(
            address,
            "POST",
            "/v1/chat/completions",
            &host,
            &headers,
            body.len(),
            body.as_bytes(),
        )
        .await;
        assert_unauthorized(SleepingRoute::answer(stream).await);
    }
    assert_eq!(route.lifecycle_generation(deployment), paused_generation);

    let session = sign_in(&route.backend).await;
    route.runtime.release_readiness_gate();
    let stream = send(
        address,
        "POST",
        "/v1/chat/completions",
        &host,
        &bearer(&session),
        body.len(),
        body.as_bytes(),
    )
    .await;
    let answer = SleepingRoute::answer(stream).await;
    assert_eq!(answer.status, 200, "{:?}", answer.body);
    assert_eq!(answer.body["model"], SLEEPING_ROUTE);
    assert!(route.lifecycle_generation(deployment) > paused_generation);
    route.backend.stop().await;
}

#[tokio::test]
async fn key_revocation_expiry_and_console_sign_out_end_actual_public_streams() {
    let inference = SimulatedInferenceTestSupport::blocked_after_stream_events(2);
    let route = SleepingRoute::start_on_gpu(&[1024], |_| {}, false, Some(inference)).await;
    route
        .declare_route(SLEEPING_ROUTE, &[route.deployment_id(0)])
        .await;
    let backend = &route.backend;
    let address = backend.inference_address();
    let session = sign_in(backend).await;
    let mut keys = ApiKeyServiceClient::new(channel(backend).await);
    let expires_in = Duration::from_secs(180);
    let expiring = create_key(
        &mut keys,
        &session,
        "expiring client",
        Some(timestamp_from(route.clock.wall_now() + expires_in)),
    )
    .await;
    let revoked = create_key(&mut keys, &session, "revoked client", None).await;

    let client = support::inference::http_client();
    let models = client
        .get(format!("http://{address}/v1/models"))
        .bearer_auth(&revoked.secret)
        .send()
        .await
        .expect("OpenAI discovery")
        .error_for_status()
        .expect("key admits discovery")
        .json::<serde_json::Value>()
        .await
        .expect("model list");
    assert_eq!(models["data"][0]["id"], SLEEPING_ROUTE);

    let revocable_stream = start_stream(address, &revoked.secret).await;
    let expiring_stream = start_stream(address, &expiring.secret).await;
    let console_stream = start_stream(address, &session).await;
    keys.revoke_api_key(authorized_request(
        RevokeApiKeyRequest {
            api_key_id: revoked.key.expect("created metadata").api_key_id,
        },
        &session,
    ))
    .await
    .expect("revoke key");
    assert_stream_ends(revocable_stream).await;
    assert_unauthorized(models_at(address, &address.to_string(), &bearer(&revoked.secret)).await);

    route.clock.advance(expires_in);
    assert_stream_ends(expiring_stream).await;
    assert_unauthorized(models_at(address, &address.to_string(), &bearer(&expiring.secret)).await);
    assert_eq!(
        models_at(address, &address.to_string(), &bearer(&session))
            .await
            .status,
        200
    );

    SessionServiceClient::new(channel(backend).await)
        .sign_out(authorized_request(SignOutRequest {}, &session))
        .await
        .expect("sign out");
    assert_stream_ends(console_stream).await;
    assert_unauthorized(models_at(address, &address.to_string(), &bearer(&session)).await);
    route.backend.stop().await;
}

#[tokio::test]
async fn an_open_listener_requires_its_own_addresses_and_rejects_invalid_supplied_credentials() {
    let root = support::temporary_fast_fixture();
    support::management::opt_out_site(&root);
    let backend = RunningBackend::start(support::configuration(&root)).await;
    let address = backend.inference_address();
    let host = address.to_string();
    assert_eq!(
        models_at(address, &host, "").await.body,
        serde_json::json!({"object": "list", "data": []})
    );
    assert_eq!(
        models_at(
            address,
            "127.0.0.1:5173",
            "Origin: http://127.0.0.1:5173\r\n"
        )
        .await
        .status,
        200
    );
    for headers in [
        "Origin: null\r\n",
        "Origin: http://foreign.test\r\n",
        "Origin: http://127.0.0.1:5174\r\n",
        "Host: foreign.test\r\n",
    ] {
        assert_eq!(models_at(address, &host, headers).await.status, 403);
    }
    assert_eq!(models_at(address, "foreign.test", "").await.status, 403);
    for headers in [
        "Authorization: Bearer synthetic\r\n",
        "Authorization: Basic synthetic\r\n",
        "Authorization: \r\n",
    ] {
        assert_unauthorized(models_at(address, &host, headers).await);
    }
    backend.stop().await;
}

#[tokio::test]
async fn a_local_agent_key_admits_inference_and_ends_its_stream_when_the_launch_exits() {
    let inference = SimulatedInferenceTestSupport::blocked_after_stream_events(2);
    let route = SleepingRoute::start_on_gpu(&[1024], |_| {}, false, Some(inference)).await;
    route
        .declare_route(SLEEPING_ROUTE, &[route.deployment_id(0)])
        .await;
    let backend = &route.backend;
    let mut process = Command::new("/bin/sh")
        .args(["-c", "read stop"])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("synthetic agent process");
    let pid = process.id().expect("agent process ID");
    let mut credential = CodingAgentCredentialServiceClient::new(channel(backend).await);
    let local =
        local_credential(backend.management_address()).expect("local management credential");
    let key = credential
        .issue_coding_agent_credential(authorized_request(
            IssueCodingAgentCredentialRequest {
                process_id: pid,
                start_token: dotcore_host_process::start_token(pid)
                    .expect("process identity")
                    .expect("live process"),
                boot_id: dotcore_host_process::boot_id().expect("boot identity"),
            },
            &local,
        ))
        .await
        .expect("issue an agent key")
        .into_inner()
        .credential;
    let address = backend.inference_address();
    let host = address.to_string();
    assert_eq!(models_at(address, &host, &bearer(&key)).await.status, 200);
    let refused = ApiKeyServiceClient::new(channel(backend).await)
        .list_api_keys(authorized_request(ListApiKeysRequest {}, &key))
        .await
        .expect_err("agent key cannot manage user keys");
    assert_eq!(refused.code(), tonic::Code::Unauthenticated);
    let stream = start_stream(address, &key).await;

    process
        .stdin
        .take()
        .expect("agent stdin")
        .write_all(b"exit\n")
        .await
        .expect("end synthetic agent");
    assert!(
        tokio::time::timeout(CONVERGENCE_DEADLINE, process.wait())
            .await
            .expect("agent exit deadline")
            .expect("agent exit status")
            .success()
    );
    assert_stream_ends(stream).await;
    assert_unauthorized(models_at(address, &host, &bearer(&key)).await);
    route.backend.stop().await;
}

#[tokio::test]
async fn the_app_key_is_admitted_after_restart_and_ends_at_removal_but_not_pause() {
    let root = support::temporary_fast_fixture();
    let configuration = support::configuration(&root);
    let backend = RunningBackend::start(configuration.clone()).await;
    let mut apps = backend.application_client();
    let app = apps
        .create_application_deployment(CreateApplicationDeploymentRequest {
            application_id: "open-webui".to_owned(),
            placement: Some(support::exact_placement(
                "fixture-node",
                "fixture-application-target",
            )),
            ..Default::default()
        })
        .await
        .expect("declare a simulated app")
        .into_inner()
        .deployment
        .expect("created app");
    let app_id = app.application_deployment_id;
    let site: Site = dotcore_proto::yaml::from_file(&root.join("site.yaml"))
        .expect("synthetic site declarations");
    let key = dotcore_domain::deployment::secret::SecretValue::new(
        site.application_deployments
            .into_iter()
            .find(|record| record.application_deployment_id == app_id)
            .expect("persisted app")
            .secret_attachments
            .into_iter()
            .find(|attachment| attachment.environment_variable == "OPENAI_API_KEY")
            .expect("app inference secret")
            .value,
    );
    let headers = bearer(key.expose());
    let address = backend.inference_address();
    assert_eq!(
        models_at(address, &address.to_string(), &headers)
            .await
            .status,
        200
    );
    let refused = ApiKeyServiceClient::new(channel(&backend).await)
        .list_api_keys(authorized_request(ListApiKeysRequest {}, key.expose()))
        .await
        .expect_err("app key cannot manage user keys");
    assert_eq!(refused.code(), tonic::Code::Unauthenticated);

    apps.pause_deployment(PauseDeploymentRequest {
        application_deployment_id: app_id.clone(),
    })
    .await
    .expect("pause app");
    assert_eq!(
        models_at(address, &address.to_string(), &headers)
            .await
            .status,
        200
    );
    backend.stop().await;

    let backend = RunningBackend::start_with_simulated_test_supports(
        configuration,
        SimulatedRuntimeTestSupport::with_stop_failures(0),
        SimulatedInferenceTestSupport::blocked_after_stream_events(2),
    )
    .await;
    serve_fixture_model(&backend).await;
    let address = backend.inference_address();
    let stream = start_stream(address, key.expose()).await;
    backend
        .application_client()
        .remove_application_deployment(RemoveApplicationDeploymentRequest {
            application_deployment_id: app_id,
        })
        .await
        .expect("accept app removal");
    assert_stream_ends(stream).await;
    assert_unauthorized(models_at(address, &address.to_string(), &headers).await);
    backend.stop().await;
}

#[tokio::test]
async fn public_inference_and_the_model_share_listener_admit_only_their_own_keys() {
    let relay = LocalRelay::start().await;
    let root = support::temporary_fast_fixture();
    let backend = RunningBackend::start_with_overrides(
        support::configuration(&root),
        BackendOptions::test(),
        BackendTestOverrides {
            relays: Some(relay.relays()),
            simulated_runtime: Some(SimulatedRuntimeTestSupport::with_stop_failures(0)),
            ..BackendTestOverrides::test()
        },
    )
    .await;
    serve_fixture_model(&backend).await;
    let route = backend
        .route_client()
        .list_routes(ListRoutesRequest {})
        .await
        .expect("list routes")
        .into_inner()
        .routes
        .into_iter()
        .filter_map(|view| view.route)
        .find(|route| route.name == SLEEPING_ROUTE)
        .expect("model's auto-created route");
    let created = backend
        .share_client()
        .create_model_share(CreateModelShareRequest {
            inference_route_id: route.inference_route_id,
            shared_name: "shared-fixture-model".to_owned(),
            shared_with: "friend".to_owned(),
        })
        .await
        .expect("share hosted model")
        .into_inner();
    let share = ShareString::parse(&created.share_string).expect("share string");
    let address = backend.inference_address();
    let host = address.to_string();
    let user = support::inference::client(address).await;
    assert_unauthorized(models_at(address, &host, &bearer(share.token.expose())).await);
    assert_eq!(
        models_at(address, &host, &bearer(user.key())).await.status,
        200
    );

    for (token, status, expected) in [
        (user.key(), "HTTP/1.1 401 ", "invalid_share_token"),
        (
            share.token.expose(),
            "HTTP/1.1 200 ",
            "shared-fixture-model",
        ),
    ] {
        let request = format!(
            "GET /v1/models HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\ndotcore-share-version: 1\r\nConnection: close\r\n\r\n"
        );
        let bytes = relay
            .request(share.address.expose(), 80, request.as_bytes())
            .await
            .expect("share listener accepts tunnel connection");
        let response = std::str::from_utf8(&bytes).expect("share response text");
        assert!(
            response.starts_with(status) && response.contains(expected),
            "{response}"
        );
    }
    backend.stop().await;
}

async fn serve_fixture_model(backend: &RunningBackend) {
    let deployment = support::place_model(
        backend.management_address(),
        "fixture-node",
        "fixture-target",
        SLEEPING_ROUTE,
    )
    .await;
    support::wait_for_ready(backend.management_address(), &deployment).await;
    support::wait_for_served_models(
        backend.inference_address(),
        &serde_json::json!({
            "object": "list",
            "data": [{
                "id": SLEEPING_ROUTE,
                "object": "model",
                "created": 0,
                "owned_by": "dotcore",
                "context_length": 32768
            }]
        }),
    )
    .await;
}

async fn start_stream(address: SocketAddr, key: &str) -> BufReader<TcpStream> {
    let body = chat(true);
    let mut request = BufReader::new(
        send(
            address,
            "POST",
            "/v1/chat/completions",
            &address.to_string(),
            &bearer(key),
            body.len(),
            body.as_bytes(),
        )
        .await,
    );
    let first = tokio::time::timeout(CONVERGENCE_DEADLINE, async {
        let mut response = String::new();
        loop {
            assert_ne!(
                request
                    .read_line(&mut response)
                    .await
                    .expect("stream bytes"),
                0,
                "ended before streaming"
            );
            if response
                .split_once("\r\n\r\n")
                .is_some_and(|(_, body)| body.contains("\n\n"))
            {
                return response;
            }
        }
    })
    .await
    .expect("first SSE frame deadline");
    assert!(first.starts_with("HTTP/1.1 200 OK\r\n"), "{first}");
    assert!(first.contains("data: {"), "{first}");
    request
}

async fn assert_stream_ends(mut stream: BufReader<TcpStream>) {
    let mut tail = String::new();
    tokio::time::timeout(CONVERGENCE_DEADLINE, stream.read_to_string(&mut tail))
        .await
        .expect("the credential ends its stream before the request timeout")
        .expect("close the stream cleanly");
    assert!(
        !tail.contains("[DONE]") && !tail.contains("HTTP/1.1"),
        "{tail}"
    );
}

async fn models_at(address: SocketAddr, host: &str, headers: &str) -> HttpAnswer {
    SleepingRoute::answer(send(address, "GET", "/v1/models", host, headers, 0, b"").await).await
}

async fn send(
    address: SocketAddr,
    method: &str,
    path: &str,
    host: &str,
    headers: &str,
    length: usize,
    body: &[u8],
) -> TcpStream {
    let mut stream = TcpStream::connect(address)
        .await
        .expect("inference connection");
    stream.write_all(format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nContent-Length: {length}\r\n{headers}\r\n").as_bytes()).await.expect("request head");
    stream.write_all(body).await.expect("request body");
    stream
}

fn bearer(key: &str) -> String {
    format!("Authorization: Bearer {key}\r\n")
}

fn chat(stream: bool) -> String {
    serde_json::json!({"model": SLEEPING_ROUTE, "messages": [{"role": "user", "content": "Hello"}], "stream": stream}).to_string()
}

fn assert_unauthorized(answer: HttpAnswer) {
    assert_eq!(answer.status, 401, "{:?}", answer.body);
    assert_eq!(answer.body["error"]["type"], "authentication_error");
    assert_eq!(answer.body["error"]["code"], "invalid_api_key");
}

async fn sign_in(backend: &RunningBackend) -> String {
    SessionServiceClient::new(channel(backend).await)
        .sign_in(SignInRequest {
            username: ADMINISTRATOR.to_owned(),
            password: ADMINISTRATOR_PASSWORD.to_owned(),
        })
        .await
        .expect("fixture session")
        .into_inner()
        .session_token
}

async fn channel(backend: &RunningBackend) -> Channel {
    Channel::from_shared(format!("http://{}", backend.management_address()))
        .expect("management endpoint")
        .connect()
        .await
        .expect("management connection")
}

async fn create_key(
    keys: &mut ApiKeyServiceClient<Channel>,
    session: &str,
    name: &str,
    expires_at: Option<Timestamp>,
) -> CreateApiKeyResponse {
    keys.create_api_key(authorized_request(
        CreateApiKeyRequest {
            name: name.to_owned(),
            expires_at,
        },
        session,
    ))
    .await
    .expect("create user API key")
    .into_inner()
}
