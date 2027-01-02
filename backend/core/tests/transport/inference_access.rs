//! Authorization through the composed public inference listener.

use std::{net::SocketAddr, process::Stdio, time::Duration};

use dotcore::{
    composition::{BackendOptions, BackendTestOverrides},
    testing::{LocalRelay, ShareString, SimulatedInferenceTestSupport},
};
use dotcore_domain::{clock::Clock, timing::Timing};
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

const ANONYMOUS_HEADERS: [&str; 4] = [
    "",
    "Authorization: \r\n",
    "Authorization: Bearer \r\n",
    "Authorization: Bearer placeholder\r\n",
];

#[tokio::test]
async fn anonymous_access_is_scoped_to_the_open_route_not_its_deployment() {
    use dotcore_proto::dotcore::inference::v1::{
        CreateRouteRequest, FallbackGroup, FallbackGroupSelection,
    };
    let route = SleepingRoute::start(1, |_| {}, false).await;
    let deployment = route.deployment_id(0);
    route.declare_route(SLEEPING_ROUTE, &[deployment]).await;
    route
        .backend
        .route_client()
        .create_route(CreateRouteRequest {
            name: "public".into(),
            enabled: true,
            allow_anonymous: true,
            fallback_groups: vec![FallbackGroup {
                selection: FallbackGroupSelection::Single as i32,
                model_deployment_ids: vec![deployment.to_owned()],
            }],
            ..Default::default()
        })
        .await
        .unwrap();
    let _rule = route.rule(&[deployment], true).await;
    route.sleep(deployment).await;
    let generation = route.lifecycle_generation(deployment);
    let address = route.backend.inference_address();
    let host = address.to_string();
    let models =
        SleepingRoute::answer(send(address, "GET", "/v1/models", &host, "", 0, b"").await).await;
    assert_eq!(models.status, 200);
    assert_eq!(models.body["data"].as_array().unwrap().len(), 1);
    assert_eq!(models.body["data"][0]["id"], "public");
    assert_eq!(
        models_at(address, "lab.test:8080", "Origin: http://foreign.test\r\n")
            .await
            .body,
        models.body
    );
    let session = sign_in(&route.backend).await;
    let authenticated = models_at(address, &host, &bearer(&session)).await;
    assert_eq!(authenticated.body["data"].as_array().unwrap().len(), 2);
    let unknown = chat_on("missing", false);
    assert_unauthorized(
        SleepingRoute::answer(
            send(
                address,
                "POST",
                "/v1/chat/completions",
                &host,
                "",
                unknown.len(),
                unknown.as_bytes(),
            )
            .await,
        )
        .await,
    );
    let path = "/v1/chat/completions";
    let body = chat(false);
    for headers in ANONYMOUS_HEADERS {
        assert_eq!(models_at(address, &host, headers).await.body, models.body);
        let stream = send(
            address,
            "POST",
            path,
            &host,
            headers,
            body.len(),
            body.as_bytes(),
        )
        .await;
        assert_unauthorized(SleepingRoute::answer(stream).await);
    }
    let body = body.replace(SLEEPING_ROUTE, "public");
    for (endpoint, payload) in [
        (
            "/v1/responses",
            serde_json::json!({"model": SLEEPING_ROUTE, "input": "hello", "store": false}),
        ),
        (
            "/v1/systemone",
            serde_json::json!({
                "model": SLEEPING_ROUTE,
                "state": {"ticket": "Refund"},
                "questions": {"urgent": {"type": "noul", "instructions": "Is it urgent?"}}
            }),
        ),
    ] {
        let bytes = payload.to_string();
        let stream = send(
            address,
            "POST",
            endpoint,
            &host,
            "",
            bytes.len(),
            bytes.as_bytes(),
        )
        .await;
        assert_unauthorized(SleepingRoute::answer(stream).await);
    }
    assert_eq!(route.lifecycle_generation(deployment), generation);
    route.runtime.release_readiness_gate();
    for headers in ANONYMOUS_HEADERS {
        let stream = send(
            address,
            "POST",
            path,
            &host,
            headers,
            body.len(),
            body.as_bytes(),
        )
        .await;
        let response = SleepingRoute::answer(stream).await;
        assert_eq!(response.status, 200, "{:?}", response.body);
        assert_eq!(response.body["model"], "public");
    }
    route.backend.stop().await;
}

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
async fn reopening_does_not_restore_anonymous_streams_or_interrupt_authenticated_ones() {
    use dotcore_proto::dotcore::inference::v1::ReplaceRouteRequest;

    let inference = SimulatedInferenceTestSupport::blocked_after_stream_events(2);
    let route = SleepingRoute::start_on_gpu(
        &[1024],
        |timing| {
            crowd(timing);
            timing.inference_entry.header_deadline = CONVERGENCE_DEADLINE * 2;
            timing.inference_entry.waiting_for_slot = 1;
            timing.inference_entry.slot_wait = CONVERGENCE_DEADLINE * 2;
        },
        false,
        Some(inference.clone()),
    )
    .await;
    route
        .declare_route(SLEEPING_ROUTE, &[route.deployment_id(0)])
        .await;
    let mut routes = route.backend.route_client();
    let current = routes
        .list_routes(ListRoutesRequest {})
        .await
        .unwrap()
        .into_inner()
        .routes
        .remove(0)
        .route
        .unwrap();
    let change = |expected_generation, allow_anonymous| ReplaceRouteRequest {
        inference_route_id: current.inference_route_id.clone(),
        expected_generation,
        name: current.name.clone(),
        enabled: true,
        fallback_groups: current.fallback_groups.clone(),
        allow_anonymous,
        ..Default::default()
    };
    routes.replace_route(change(1, true)).await.unwrap();
    let address = route.backend.inference_address();
    let session = sign_in(&route.backend).await;
    // Stall the only anonymous body slot. Both authenticated slots must remain usable.
    let host = address.to_string();
    let upload = || {
        send(
            address,
            "POST",
            "/v1/chat/completions",
            &host,
            "",
            128,
            b"{",
        )
    };
    let (mut a, mut b, mut c) = tokio::join!(upload(), upload(), upload());
    let busy = tokio::time::timeout(CONVERGENCE_DEADLINE, async {
        tokio::select! {
            result = a.readable() => { result.unwrap(); &mut a }
            result = b.readable() => { result.unwrap(); &mut b }
            result = c.readable() => { result.unwrap(); &mut c }
        }
    })
    .await
    .expect("one upload exceeds the waiting bound");
    let mut status = [0; 12];
    tokio::time::timeout(CONVERGENCE_DEADLINE, busy.read_exact(&mut status))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&status, b"HTTP/1.1 503");
    let first = start_stream(address, &session).await;
    let second = start_stream(address, &session).await;
    drop((first, second, a, b, c));
    let anonymous = stream_with_headers(address, "", SLEEPING_ROUTE).await;
    let authenticated = start_stream(address, &session).await;
    routes.replace_route(change(2, false)).await.unwrap();
    routes.replace_route(change(3, true)).await.unwrap();
    assert_stream_ends(anonymous).await;
    inference.release_blocked_inference();
    let answer = raw_answer(authenticated.into_inner()).await;
    assert!(answer.ends_with("data: [DONE]\n\n"), "{answer}");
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
async fn an_open_listener_accepts_anonymous_clients_but_rejects_malformed_authorization() {
    let route = SleepingRoute::start_open().await;
    route.route(SLEEPING_ROUTE, &[route.deployment_id(0)]).await;
    let address = route.backend.inference_address();
    let host = address.to_string();
    let body = chat(false);
    let models = models_at(address, &host, "").await;
    assert_eq!(models.status, 200);
    assert_eq!(models.body["data"][0]["id"], SLEEPING_ROUTE);
    for headers in ANONYMOUS_HEADERS {
        assert_eq!(models_at(address, &host, headers).await.body, models.body);
        let stream = send(
            address,
            "POST",
            "/v1/chat/completions",
            &host,
            headers,
            body.len(),
            body.as_bytes(),
        )
        .await;
        let response = SleepingRoute::answer(stream).await;
        assert_eq!(response.status, 200, "{:?}", response.body);
        assert_eq!(response.body["model"], SLEEPING_ROUTE);
    }
    for headers in ["", "Origin: null\r\n", "Origin: http://foreign.test\r\n"] {
        assert_eq!(
            models_at(address, "lab.test:8080", headers).await.body,
            models.body
        );
    }
    for headers in [
        "Authorization: Bearer one,two\r\n",
        "Authorization: Basic synthetic\r\n",
        "Authorization: \r\nAuthorization: Bearer \r\n",
    ] {
        assert_unauthorized(models_at(address, &host, headers).await);
    }
    route.backend.stop().await;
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
async fn administrator_recovery_retires_only_user_keys_across_restart() {
    let root = support::temporary_fast_fixture();
    support::management::opt_out_site(&root);
    let configuration = support::configuration(&root);
    let backend = RunningBackend::start(configuration.clone()).await;
    let mut keys = ApiKeyServiceClient::new(channel(&backend).await);
    let open_key = keys
        .create_api_key(CreateApiKeyRequest {
            name: "site script".to_owned(),
            expires_at: None,
        })
        .await
        .expect("site key")
        .into_inner();
    let site_key = open_key.key.expect("site key metadata");
    assert_eq!(site_key.owner_user_id, None);
    backend.stop().await;

    support::management::administer_site(&root);
    let backend = RunningBackend::start(configuration.clone()).await;
    let session = sign_in(&backend).await;
    let mut keys = ApiKeyServiceClient::new(channel(&backend).await);
    let owned = create_key(&mut keys, &session, "user script", None).await;
    let user_key = owned.key.expect("user key metadata");
    assert!(user_key.owner_user_id.is_some());
    backend.stop().await;

    // A password reset preserves the owner's key but closes the old session.
    support::management::administer_site(&root);
    let backend = RunningBackend::start(configuration.clone()).await;
    let address = backend.inference_address();
    let host = address.to_string();
    assert_unauthorized(models_at(address, &host, &bearer(&session)).await);
    assert_eq!(
        models_at(address, &host, &bearer(&owned.secret))
            .await
            .status,
        200
    );
    let session = sign_in(&backend).await;
    let mut keys = ApiKeyServiceClient::new(channel(&backend).await);
    let listed = keys
        .list_api_keys(authorized_request(ListApiKeysRequest {}, &session))
        .await
        .expect("same owner")
        .into_inner();
    assert_eq!(listed.keys.len(), 2);
    assert_eq!(listed.keys[1].api_key_id, user_key.api_key_id);
    assert_eq!(listed.keys[1].owner_user_id, user_key.owner_user_id);
    backend.stop().await;

    std::fs::remove_file(root.join("access/users.json")).expect("missing account");
    support::management::administer_site(&root);
    let backend = RunningBackend::start(configuration).await;
    let address = backend.inference_address();
    let host = address.to_string();
    assert_unauthorized(models_at(address, &host, &bearer(&owned.secret)).await);
    assert_unauthorized(models_at(address, &host, &bearer(&session)).await);
    assert_unauthorized(models_at(address, &host, "").await);
    let session = sign_in(&backend).await;
    let mut keys = ApiKeyServiceClient::new(channel(&backend).await);
    let listed = keys
        .list_api_keys(authorized_request(ListApiKeysRequest {}, &session))
        .await
        .expect("new owner")
        .into_inner();
    assert_eq!(listed.keys, [site_key]);
    assert_eq!(
        models_at(address, &host, &bearer(&open_key.secret))
            .await
            .status,
        200
    );
    backend.stop().await;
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
    let (site, private) = dotcore::testing::read_site_pair(&root.join("site.yaml"));
    assert!(
        site.application_deployments
            .iter()
            .any(|app| app.application_deployment_id == app_id)
    );
    let key = dotcore_domain::deployment::secret::SecretValue::new(
        private
            .applications
            .into_iter()
            .find(|record| record.deployment_id == app_id)
            .expect("persisted app")
            .attachments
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

    let session = sign_in(&backend).await;
    let mut keys = ApiKeyServiceClient::new(channel(&backend).await);
    let owned = create_key(&mut keys, &session, "before repair", None).await;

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

    std::fs::write(root.join("access/users.json"), b"{").expect("damaged account");
    support::management::administer_site(&root);
    let backend = RunningBackend::start_with_simulated_test_supports(
        configuration,
        SimulatedRuntimeTestSupport::with_stop_failures(0),
        SimulatedInferenceTestSupport::blocked_after_stream_events(2),
    )
    .await;
    serve_fixture_model(&backend).await;
    let address = backend.inference_address();
    assert_unauthorized(models_at(address, &address.to_string(), &bearer(&owned.secret)).await);
    assert_unauthorized(models_at(address, &address.to_string(), &bearer(&session)).await);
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

#[tokio::test]
async fn stalled_clients_past_every_limit_never_keep_a_valid_key_out() {
    let route = SleepingRoute::start_on_gpu(
        &[1024],
        |timing| {
            // Only the limits may close a stalled client here.
            timing.inference_entry.header_deadline = CONVERGENCE_DEADLINE * 2;
            timing.inference_entry.unproven_connections = 4;
            crowd(timing);
        },
        false,
        None,
    )
    .await;
    route
        .declare_route(SLEEPING_ROUTE, &[route.deployment_id(0)])
        .await;
    let address = route.backend.inference_address();
    let session = sign_in(&route.backend).await;

    let mut stalled = Vec::new();
    for _ in 0..8 {
        stalled.push(stall(address).await);
    }
    let body = chat(false);
    let answer = SleepingRoute::answer(
        send(
            address,
            "POST",
            "/v1/chat/completions",
            &address.to_string(),
            &bearer(&session),
            body.len(),
            body.as_bytes(),
        )
        .await,
    )
    .await;

    assert_eq!(answer.status, 200, "{:?}", answer.body);
    // The valid request replaced a stalled client too, so three are left.
    for replaced in stalled.drain(..5) {
        assert_closed_unanswered(replaced).await;
    }
    for open in &stalled {
        SleepingRoute::assert_unanswered(open);
    }
    route.backend.stop().await;
}

#[tokio::test]
async fn a_request_waits_for_a_busy_serving_slot_through_a_flood_and_is_served_or_told_to_retry() {
    let inference = SimulatedInferenceTestSupport::blocked_after_stream_events(2);
    let route = SleepingRoute::start_on_gpu(
        &[1024],
        |timing| {
            timing.inference_entry.header_deadline = CONVERGENCE_DEADLINE * 2;
            timing.inference_entry.unproven_connections = 4;
            timing.inference_entry.waiting_for_slot = 1;
            timing.inference_entry.slot_wait = CONVERGENCE_DEADLINE * 2;
            crowd(timing);
        },
        false,
        Some(inference),
    )
    .await;
    route
        .declare_route(SLEEPING_ROUTE, &[route.deployment_id(0)])
        .await;
    let address = route.backend.inference_address();
    let host = address.to_string();
    let session = sign_in(&route.backend).await;
    let busy = [
        start_stream(address, &session).await,
        start_stream(address, &session).await,
    ];
    let mut stalled = Vec::new();
    for _ in 0..8 {
        stalled.push(stall(address).await);
    }

    // Only one of two requests fits among the waiting ones, and the other hears so at once.
    let headers = bearer(&session);
    let first = send(address, "GET", "/v1/models", &host, &headers, 0, b"").await;
    let second = send(address, "GET", "/v1/models", &host, &headers, 0, b"").await;
    let mut first = tokio::spawn(raw_answer(first));
    let mut second = tokio::spawn(raw_answer(second));
    let (refused, waiting) = tokio::select! {
        refused = &mut first => (refused, second),
        refused = &mut second => (refused, first),
    };
    let refused = refused.expect("refused request");
    assert!(refused.starts_with("HTTP/1.1 503 "), "{refused}");
    assert!(refused.contains("\r\nretry-after: 1\r\n"), "{refused}");
    assert!(refused.contains("\"code\":\"server_busy\""), "{refused}");
    assert!(!waiting.is_finished());

    drop(busy);
    let served = waiting.await.expect("waiting request");
    assert!(served.starts_with("HTTP/1.1 200 "), "{served}");
    assert!(served.contains(SLEEPING_ROUTE), "{served}");
    route.backend.stop().await;
}

#[tokio::test]
async fn a_held_request_and_an_open_stream_outlive_the_header_deadline() {
    let inference = SimulatedInferenceTestSupport::blocked_after_stream_events(2);
    let route = SleepingRoute::start_on_gpu(
        &[1024, 1024],
        |timing| timing.inference_entry.header_deadline = Duration::from_millis(200),
        false,
        Some(inference.clone()),
    )
    .await;
    let [ready, asleep] = [0, 1].map(|index| route.deployment_id(index).to_owned());
    route.declare_route("ready-route", &[&ready]).await;
    route.declare_route(SLEEPING_ROUTE, &[&asleep]).await;
    let _rule = route.rule(&[&asleep], true).await;
    route.sleep(&asleep).await;
    let address = route.backend.inference_address();
    let session = sign_in(&route.backend).await;

    let stream = start_stream_on(address, &session, "ready-route").await;
    let body = chat(true);
    let held = send(
        address,
        "POST",
        "/v1/chat/completions",
        &address.to_string(),
        &bearer(&session),
        body.len(),
        body.as_bytes(),
    )
    .await;
    // A client that stalls after both is cut at the deadline, so both have passed it.
    let cut = raw_answer(stall(address).await).await;
    assert!(cut.starts_with("HTTP/1.1 504 "), "{cut}");
    SleepingRoute::assert_unanswered(&held);

    route.runtime.release_readiness_gate();
    inference.release_blocked_inference();
    for answer in [
        raw_answer(stream.into_inner()).await,
        raw_answer(held).await,
    ] {
        assert!(answer.ends_with("data: [DONE]\n\n"), "{answer}");
    }
    route.backend.stop().await;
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

/// Leaves the listener two serving slots, few enough for a test to fill.
fn crowd(timing: &mut Timing) {
    timing.inference_entry.serving_slots = 2;
    timing.scheduling.waiting_requests_total = 1;
    timing.scheduling.waiting_requests_per_deployment = 1;
}

/// Opens a connection that never finishes its request headers.
async fn stall(address: SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect(address)
        .await
        .expect("inference connection");
    stream
        .write_all(b"POST /v1/chat/completions HTTP/1.1\r\n")
        .await
        .expect("unfinished request head");
    stream
}

async fn assert_closed_unanswered(mut stream: TcpStream) {
    let mut byte = [0_u8; 1];
    let read = tokio::time::timeout(CONVERGENCE_DEADLINE, stream.read(&mut byte))
        .await
        .expect("the stalled client is closed");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
}

async fn raw_answer(mut stream: TcpStream) -> String {
    let mut answer = String::new();
    tokio::time::timeout(CONVERGENCE_DEADLINE, stream.read_to_string(&mut answer))
        .await
        .expect("answer deadline")
        .expect("answer");
    answer
}

async fn start_stream(address: SocketAddr, key: &str) -> BufReader<TcpStream> {
    start_stream_on(address, key, SLEEPING_ROUTE).await
}

async fn start_stream_on(address: SocketAddr, key: &str, route: &str) -> BufReader<TcpStream> {
    stream_with_headers(address, &bearer(key), route).await
}

async fn stream_with_headers(
    address: SocketAddr,
    headers: &str,
    route: &str,
) -> BufReader<TcpStream> {
    let body = chat_on(route, true);
    let mut request = BufReader::new(
        send(
            address,
            "POST",
            "/v1/chat/completions",
            &address.to_string(),
            headers,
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
    stream.write_all(format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\n{headers}\r\n").as_bytes()).await.expect("request head");
    stream.write_all(body).await.expect("request body");
    stream
}

fn bearer(key: &str) -> String {
    format!("Authorization: Bearer {key}\r\n")
}

fn chat(stream: bool) -> String {
    chat_on(SLEEPING_ROUTE, stream)
}

fn chat_on(route: &str, stream: bool) -> String {
    serde_json::json!({"model": route, "messages": [{"role": "user", "content": "Hello"}], "stream": stream}).to_string()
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
