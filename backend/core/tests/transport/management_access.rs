//! Management access over native gRPC and gRPC-Web.
//!
//! Unless the site explicitly allows anonymous access, only sign-in and its status are public,
//! even on loopback. A stream opened with a session ends with that session.

use std::{str::FromStr, sync::Arc, time::Duration};

use dotcore::composition::{
    Backend, BackendConfiguration, BackendOptions, BackendRole, BackendTestOverrides,
    ManagerPrivateListener, ServerConfiguration,
};
use dotcore_domain::{clock::ManualClock, timing::Timing};
use dotcore_proto::{
    FILE_DESCRIPTOR_SET,
    dotcore::{
        access::v1::{
            GetSignInStatusRequest, SignInRequest, SignOutRequest,
            session_service_client::SessionServiceClient,
        },
        site::v1::{
            ConsoleSettings, UpdateConsoleSettingsRequest, site_service_client::SiteServiceClient,
        },
        watch::v1::{
            KeyedResource, ResourceSubscription, WatchResourcesRequest, WatchResourcesResponse,
            keyed_resource::Payload, resource_subscription,
            resource_watch_service_client::ResourceWatchServiceClient,
            watch_resources_response::Event,
        },
    },
    google::protobuf::FieldMask,
};
use futures_util::{StreamExt as _, stream::FuturesUnordered};
use http::uri::PathAndQuery;
use prost::Message;
use prost_types::FileDescriptorSet;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    sync::oneshot,
};
use tonic::{Code, Request, transport::Channel};
use tonic_prost::ProstCodec;

use crate::support::{self, management::authorized_request};

const USERNAME: &str = support::management::ADMINISTRATOR;
const PASSWORD: &str = support::management::ADMINISTRATOR_PASSWORD;
const PUBLIC_METHODS: [&str; 2] = [
    "/dotcore.access.v1.SessionService/GetSignInStatus",
    "/dotcore.access.v1.SessionService/SignIn",
];
const API_KEY_METHODS: [&str; 3] = [
    "/dotcore.access.v1.ApiKeyService/CreateApiKey",
    "/dotcore.access.v1.ApiKeyService/ListApiKeys",
    "/dotcore.access.v1.ApiKeyService/RevokeApiKey",
];
const TOKEN_METHODS: [&str; 2] = [
    "/dotcore.site.v1.SiteService/GetHuggingFaceTokenStatus",
    "/dotcore.site.v1.SiteService/UpdateHuggingFaceToken",
];
const CONSOLE_ORIGIN: &str = "http://127.0.0.1:5173";

#[tokio::test]
async fn every_method_but_sign_in_status_and_sign_in_refuses_a_loopback_caller_without_credential()
{
    let backend = Running::start().await;
    let methods = descriptor_methods();
    assert!(
        methods.len() > 50,
        "the descriptor set lists the methods: {methods:?}"
    );
    assert!(
        PUBLIC_METHODS
            .iter()
            .all(|public| methods.contains(&public.to_string()))
    );

    assert!(
        API_KEY_METHODS
            .iter()
            .all(|method| methods.iter().any(|path| path == method)),
        "the descriptor set includes the key management API"
    );
    let mut admitted = Vec::new();
    for method in methods
        .iter()
        .map(String::as_str)
        .chain(["/no.such.Service/Method"])
    {
        let status = backend.call_without_credential(method).await;
        let refused = status.code() == Code::Unauthenticated
            && status.message() == "Sign in to manage this site";
        if !refused {
            admitted.push((method.to_owned(), status.code()));
        }
    }

    assert_eq!(
        admitted,
        [
            (PUBLIC_METHODS[0].to_owned(), Code::Ok),
            // The sign-in service itself turns down an empty username and password.
            (PUBLIC_METHODS[1].to_owned(), Code::Unauthenticated),
        ]
    );
    backend.stop().await;
}

#[tokio::test]
async fn hugging_face_token_management_follows_site_policy_and_never_reveals_the_token() {
    use dotcore_proto::dotcore::site::v1::{
        GetHuggingFaceTokenStatusRequest, GetHuggingFaceTokenStatusResponse,
        UpdateHuggingFaceTokenRequest, UpdateHuggingFaceTokenResponse,
        update_hugging_face_token_request::Operation,
    };

    for protected in [true, false] {
        let root = support::temporary_fast_fixture();
        if !protected {
            support::management::opt_out_site(&root);
        }
        let backend = Running::start_at(root).await;
        let session = if protected {
            Some(backend.sign_in().await)
        } else {
            None
        };
        for method in TOKEN_METHODS {
            let error = backend.call_management(method, Some("invalid")).await;
            assert_eq!(error.code(), Code::Unauthenticated);
        }
        let private = backend
            .call_management(
                "/dotcore.site.private.v1.ModelDownloadService/LookupHuggingFaceToken",
                session.as_deref(),
            )
            .await;
        assert_eq!(private.code(), Code::Unimplemented);

        let mut client = SiteServiceClient::new(backend.channel().await);
        let status = || match &session {
            Some(token) => authorized_request(GetHuggingFaceTokenStatusRequest {}, token),
            None => Request::new(GetHuggingFaceTokenStatusRequest {}),
        };
        let update = |operation| {
            let request = UpdateHuggingFaceTokenRequest { operation };
            match &session {
                Some(token) => authorized_request(request, token),
                None => Request::new(request),
            }
        };
        assert_eq!(
            client
                .get_hugging_face_token_status(status())
                .await
                .unwrap()
                .into_inner(),
            GetHuggingFaceTokenStatusResponse::default()
        );
        for (token, prefix) in [
            ("hf_A12345678", "hf_A1"),
            ("hf_A1234567", ""),
            ("hf_A1", ""),
            ("HF_A12345678", ""),
            ("hf_A12345678-", ""),
            ("PRIVATE-next", ""),
            ("hf_z9replacement", "hf_z9"),
        ] {
            let result = client
                .update_hugging_face_token(update(Some(Operation::Set(token.into()))))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(
                result,
                UpdateHuggingFaceTokenResponse {
                    configured: true,
                    prefix: prefix.into(),
                }
            );
            assert_eq!(
                client
                    .get_hugging_face_token_status(status())
                    .await
                    .unwrap()
                    .into_inner(),
                GetHuggingFaceTokenStatusResponse {
                    configured: true,
                    prefix: prefix.into(),
                }
            );
        }
        for operation in [
            None,
            Some(Operation::Set(String::new())),
            Some(Operation::Set("   ".into())),
            Some(Operation::Set("PRIVATE-unsafe\r\n".into())),
            Some(Operation::Set("PRIVATE-unsafe\0".into())),
            Some(Operation::Set("PRIVATE-ß".into())),
            Some(Operation::Set("x".repeat(4097))),
        ] {
            let error = client
                .update_hugging_face_token(update(operation))
                .await
                .unwrap_err();
            assert_eq!(error.code(), Code::InvalidArgument);
            assert!(!format!("{error:?}").contains("PRIVATE"));
        }
        let root = backend.stop().await;
        let saved = dotcore_site::validation::decode_site(&root.join("site.yaml")).unwrap();
        assert_eq!(
            saved.hugging_face_token.as_deref(),
            Some("hf_z9replacement")
        );
        let backend = Running::start_at(root).await;
        let mut client = SiteServiceClient::new(backend.channel().await);
        let result = client
            .get_hugging_face_token_status(status())
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            result,
            GetHuggingFaceTokenStatusResponse {
                configured: true,
                prefix: "hf_z9".into(),
            }
        );
        let removed = client
            .update_hugging_face_token(update(Some(Operation::Remove(Default::default()))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(removed, UpdateHuggingFaceTokenResponse::default());
        let root = backend.stop().await;
        let backend = Running::start_at(root).await;
        let mut client = SiteServiceClient::new(backend.channel().await);
        assert_eq!(
            client
                .get_hugging_face_token_status(status())
                .await
                .unwrap()
                .into_inner(),
            GetHuggingFaceTokenStatusResponse::default()
        );
        backend.stop().await;
    }
}

#[tokio::test]
async fn protected_api_keys_are_owned_persistent_and_inference_only() {
    use dotcore_domain::clock::Clock;
    use dotcore_proto::{
        dotcore::access::v1::{
            CreateApiKeyRequest, ListApiKeysRequest, RevokeApiKeyRequest,
            api_key_service_client::ApiKeyServiceClient,
        },
        timestamp::timestamp_from,
    };

    let backend = Running::start().await;
    let mut keys = ApiKeyServiceClient::new(backend.channel().await);
    let session = backend.sign_in().await;
    let local = backend.local_credential();
    let expiry = timestamp_from(backend.clock.wall_now() + Duration::from_secs(300));

    let created = keys
        .create_api_key(authorized_request(
            CreateApiKeyRequest {
                name: "first script".to_owned(),
                expires_at: Some(expiry),
            },
            &session,
        ))
        .await
        .expect("session can create a key")
        .into_inner();
    let first = created.key.expect("first key metadata");
    let secret = created.secret;
    assert!(secret.starts_with("dotcore_"));
    assert_eq!(first.name, "first script");
    assert!(first.owner_user_id.is_some());
    assert_eq!(first.expires_at, Some(expiry));
    assert_eq!(first.last_used_at, None);

    let second = keys
        .create_api_key(authorized_request(
            CreateApiKeyRequest {
                name: "second script".to_owned(),
                expires_at: None,
            },
            &local,
        ))
        .await
        .expect("local credential can create a key")
        .into_inner()
        .key
        .expect("second key metadata");
    assert_ne!(first.api_key_id, second.api_key_id);
    assert_eq!(second.name, "second script");
    assert_eq!(first.owner_user_id, second.owner_user_id);
    assert_eq!(second.expires_at, None);

    for method in descriptor_methods()
        .iter()
        .map(String::as_str)
        .filter(|method| !PUBLIC_METHODS.contains(method))
        .chain(["/no.such.Service/Method"])
    {
        let status = backend.call_management(method, Some(&secret)).await;
        assert_eq!(status.code(), Code::Unauthenticated, "{method}");
        assert_eq!(status.message(), "Sign in to manage this site", "{method}");
    }

    let root = backend.stop().await;
    let backend = Running::start_at(root).await;
    let mut keys = ApiKeyServiceClient::new(backend.channel().await);
    let local = backend.local_credential();
    let listed = keys
        .list_api_keys(authorized_request(ListApiKeysRequest {}, &local))
        .await
        .expect("local credential can list persisted keys")
        .into_inner();
    assert_eq!(listed.keys, [first.clone(), second.clone()]);

    let request = RevokeApiKeyRequest {
        api_key_id: first.api_key_id.clone(),
    };
    let revoked = keys
        .revoke_api_key(authorized_request(request.clone(), &session))
        .await
        .expect("session can revoke a key across a restart")
        .into_inner()
        .key
        .expect("revoked key metadata");
    assert!(revoked.revoked_at.is_some());
    assert_eq!(revoked.api_key_id, first.api_key_id);
    assert_eq!(
        keys.revoke_api_key(authorized_request(request, &local))
            .await
            .expect("revocation is idempotent")
            .into_inner()
            .key,
        Some(revoked.clone())
    );
    let listed = keys
        .list_api_keys(authorized_request(ListApiKeysRequest {}, &session))
        .await
        .expect("session can list keys")
        .into_inner();
    assert_eq!(listed.keys, [revoked, second]);
    backend.stop().await;
}

#[tokio::test]
async fn an_open_site_accepts_anonymous_key_management_but_never_a_presented_api_key() {
    use dotcore::StoppedSiteAccess;
    use dotcore_domain::deployment::secret::SecretValue;
    use dotcore_proto::dotcore::access::v1::{
        CreateApiKeyRequest, ListApiKeysRequest, RevokeApiKeyRequest,
        api_key_service_client::ApiKeyServiceClient,
    };

    let root = support::temporary_fast_fixture();
    support::management::opt_out_site(&root);
    let backend = Running::start_at(root).await;
    let mut keys = ApiKeyServiceClient::new(backend.channel().await);
    let created = keys
        .create_api_key(CreateApiKeyRequest {
            name: "script on an open site".to_owned(),
            expires_at: None,
        })
        .await
        .expect("open site accepts an anonymous caller")
        .into_inner();
    let key = created.key.expect("site-owned key");
    assert_eq!(key.owner_user_id, None);
    let listed = keys
        .list_api_keys(ListApiKeysRequest {})
        .await
        .expect("anonymous list")
        .into_inner();
    assert_eq!(listed.keys, std::slice::from_ref(&key));
    for method in API_KEY_METHODS.into_iter().chain(TOKEN_METHODS) {
        assert_eq!(
            backend
                .call_management(method, Some(&created.secret))
                .await
                .code(),
            Code::Unauthenticated
        );
    }
    let root = backend.stop().await;

    StoppedSiteAccess::open(&root)
        .expect("stopped open site")
        .set_administrator(USERNAME, &SecretValue::new(PASSWORD))
        .expect("setup administrator");
    let backend = Running::start_at(root).await;
    let mut keys = ApiKeyServiceClient::new(backend.channel().await);
    let revoked = keys
        .revoke_api_key(authorized_request(
            RevokeApiKeyRequest {
                api_key_id: key.api_key_id.clone(),
            },
            &backend.sign_in().await,
        ))
        .await
        .expect("the administrator can revoke keys created before the site was protected")
        .into_inner()
        .key
        .expect("revoked key metadata");
    assert!(revoked.revoked_at.is_some());
    assert_eq!(revoked.api_key_id, key.api_key_id);
    backend.stop().await;
}

#[tokio::test]
async fn only_the_local_owner_can_issue_a_coding_agent_key_on_either_site_mode() {
    use dotcore_host_process::{boot_id, start_token};
    use dotcore_proto::dotcore::access::v1::{
        IssueCodingAgentCredentialRequest, ListApiKeysRequest,
        api_key_service_client::ApiKeyServiceClient,
        coding_agent_credential_service_client::CodingAgentCredentialServiceClient,
    };

    let method = "/dotcore.access.v1.CodingAgentCredentialService/IssueCodingAgentCredential";
    assert!(
        descriptor_methods()
            .iter()
            .any(|registered| registered == method)
    );
    let process_id = std::process::id();
    let process = IssueCodingAgentCredentialRequest {
        process_id,
        start_token: start_token(process_id)
            .expect("start token")
            .expect("process running"),
        boot_id: boot_id().expect("boot id"),
    };
    for open in [false, true] {
        let root = support::temporary_fast_fixture();
        if open {
            support::management::opt_out_site(&root);
        }
        let backend = Running::start_at(root).await;
        let channel = backend.channel().await;
        let mut issuer = CodingAgentCredentialServiceClient::new(channel.clone());
        let refused = issuer
            .issue_coding_agent_credential(process.clone())
            .await
            .expect_err("anonymous issuance is forbidden");
        assert_eq!(refused.code(), Code::Unauthenticated);
        if open {
            assert_eq!(
                backend
                    .call_without_credential(API_KEY_METHODS[1])
                    .await
                    .code(),
                Code::Ok
            );
        } else {
            let session = backend.sign_in().await;
            let refused = issuer
                .issue_coding_agent_credential(authorized_request(process.clone(), &session))
                .await
                .expect_err("a normal administrator session cannot issue agent keys");
            assert_eq!(refused.code(), Code::PermissionDenied);
        }

        let local = backend.local_credential();
        let issued = issuer
            .issue_coding_agent_credential(authorized_request(process.clone(), &local))
            .await
            .expect("local owner can issue a key")
            .into_inner();
        let next = issuer
            .issue_coding_agent_credential(authorized_request(process.clone(), &local))
            .await
            .expect("next launch has its own key")
            .into_inner();
        assert!(issued.credential.starts_with("dotcore_agent-"));
        assert_ne!(issued.credential, next.credential);
        assert_eq!(
            backend
                .call_management(API_KEY_METHODS[1], Some(&issued.credential))
                .await
                .code(),
            Code::Unauthenticated
        );
        assert!(
            ApiKeyServiceClient::new(channel)
                .list_api_keys(authorized_request(ListApiKeysRequest {}, &local))
                .await
                .expect("user key list")
                .into_inner()
                .keys
                .is_empty()
        );
        backend.stop().await;
    }
}
#[tokio::test]
async fn a_protected_site_refuses_startup_if_its_account_is_missing_or_damaged() {
    for (account, message) in [
        (None, "the protected site has no administrator"),
        (Some("{\"users\": ["), "is damaged"),
        (
            Some(
                r#"{"users":[{"user_id":"fixture","username":"admin","password_hash":"not-a-hash"}]}"#,
            ),
            "invalid administrator record",
        ),
    ] {
        let root = support::temporary_fast_fixture();
        let users = root.join("access/users.json");
        match account {
            None => std::fs::remove_file(users).expect("remove the fixture account"),
            Some(record) => std::fs::write(users, record).expect("damage the fixture account"),
        }
        let result = support::prepare_backend_with_overrides(
            support::configuration(&root),
            std::future::pending(),
            BackendOptions::test(),
            BackendTestOverrides::default(),
        )
        .await;
        let Err(error) = result else {
            panic!("a protected site started without a usable account");
        };
        let reason = dotcore_domain::diagnostic::diagnostic_chain(&error);
        assert!(reason.contains(message), "{reason}");
        assert!(!root.join("access/local-credential.json").exists());
    }
}

#[tokio::test]
async fn opting_out_survives_restart_until_local_administrator_setup_enables_protection() {
    use dotcore::StoppedSiteAccess;
    use dotcore_domain::deployment::secret::SecretValue;
    use dotcore_proto::dotcore::access::v1::GetSignInStatusResponse;

    let mut root = support::temporary_fast_fixture();
    let path = root.to_path_buf();
    support::management::opt_out_site(&root);

    const LIST_SHARES: &str = "/dotcore.access.v1.ModelShareService/ListModelShares";
    for _ in 0..2 {
        let backend = Running::start_at(root).await;
        let mut sessions = SessionServiceClient::new(backend.channel().await);
        let status = sessions
            .get_sign_in_status(GetSignInStatusRequest {})
            .await
            .expect("public status")
            .into_inner();
        assert_eq!(
            status,
            GetSignInStatusResponse {
                signed_in: false,
                authentication_disabled: true
            }
        );
        assert_eq!(
            backend.call_without_credential(LIST_SHARES).await.code(),
            Code::Ok
        );
        let refused = sessions
            .sign_in(SignInRequest::default())
            .await
            .expect_err("no sign-in on an opted-out site");
        assert_eq!(refused.code(), Code::FailedPrecondition);
        let mut shares = dotcore_proto::dotcore::access::v1::model_share_service_client::ModelShareServiceClient::new(backend.channel().await);
        let refused = shares
            .list_model_shares(authorized_request(
                dotcore_proto::dotcore::access::v1::ListModelSharesRequest::default(),
                "local.invalid",
            ))
            .await
            .expect_err("a supplied wrong credential is refused");
        assert_eq!(refused.code(), Code::Unauthenticated);
        root = backend.stop().await;
    }

    StoppedSiteAccess::open(&path)
        .expect("stopped site")
        .set_administrator(USERNAME, &SecretValue::new(PASSWORD))
        .expect("enable protection");
    for _ in 0..2 {
        let backend = Running::start_at(root).await;
        let status = SessionServiceClient::new(backend.channel().await)
            .get_sign_in_status(GetSignInStatusRequest {})
            .await
            .expect("public status")
            .into_inner();
        assert_eq!(
            status,
            GetSignInStatusResponse {
                signed_in: false,
                authentication_disabled: false
            }
        );
        assert_eq!(
            backend.call_without_credential(LIST_SHARES).await.code(),
            Code::Unauthenticated
        );
        root = backend.stop().await;
    }
}

#[tokio::test]
async fn a_browser_reads_the_refusal_over_grpc_web_and_may_send_its_credential() {
    let backend = Running::start().await;
    let http = reqwest::Client::new();
    let url = format!(
        "http://{}/dotcore.access.v1.ModelShareService/ListModelShares",
        backend.address
    );

    let preflight = http
        .request(reqwest::Method::OPTIONS, &url)
        .header("origin", CONSOLE_ORIGIN)
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "authorization,content-type,x-grpc-web",
        )
        .send()
        .await
        .expect("preflight");
    assert_eq!(preflight.status(), reqwest::StatusCode::OK);
    assert!(
        header(&preflight, "access-control-allow-headers").contains("authorization"),
        "{:?}",
        preflight.headers()
    );

    let refused = http
        .post(&url)
        .header("origin", CONSOLE_ORIGIN)
        .header("content-type", "application/grpc-web+proto")
        .header("x-grpc-web", "1")
        .body(vec![0_u8, 0, 0, 0, 0])
        .send()
        .await
        .expect("gRPC-Web call");
    assert_eq!(refused.status(), reqwest::StatusCode::OK);
    assert_eq!(header(&refused, "grpc-status"), "16");
    assert_eq!(
        header(&refused, "access-control-allow-origin"),
        CONSOLE_ORIGIN
    );
    let exposed = header(&refused, "access-control-expose-headers");
    for name in [
        "grpc-status",
        "retry-after",
        "dotcore-sign-out-persistence",
        "dotcore-hugging-face-token-persistence",
    ] {
        assert!(
            exposed
                .split(',')
                .map(str::trim)
                .any(|header| header == name),
            "the browser cannot read {name}: {exposed}",
        );
    }

    let admitted = http
        .post(&url)
        .header("origin", CONSOLE_ORIGIN)
        .header("content-type", "application/grpc-web+proto")
        .header("x-grpc-web", "1")
        .header(
            "authorization",
            format!("Bearer {}", backend.local_credential()),
        )
        .body(vec![0_u8, 0, 0, 0, 0])
        .send()
        .await
        .expect("gRPC-Web call");
    assert_eq!(admitted.status(), reqwest::StatusCode::OK);
    let body = admitted.bytes().await.expect("gRPC-Web body");
    assert!(
        String::from_utf8_lossy(&body).contains("grpc-status:0"),
        "trailers in the body: {body:?}"
    );
    backend.stop().await;
}

#[tokio::test]
async fn stalled_sign_ins_never_keep_a_signed_in_call_or_a_new_sign_in_out() {
    let backend = Running::start_timed(|timing| {
        timing.management_entry.public_calls = 2;
        // Only a newcomer may end a stalled sign-in here.
        timing.management_entry.public_call_deadline = Duration::from_secs(60);
        timing.management_entry.connection_idle = Duration::from_secs(120);
        timing.management_entry.idle_connections = 8;
    })
    .await;
    let token = backend.sign_in().await;
    let mut stalled = FuturesUnordered::new();
    for _ in 0..3 {
        stalled.push(read_until_closed(stall_sign_in(backend.address).await));
    }
    // Three were one too many, so the limit is full now.
    let replaced = stalled.next().await.expect("a replaced sign-in");
    assert!(replaced.contains("grpc-status: 14\r\n"), "{replaced}");

    let signed_in = backend
        .call_management(
            "/dotcore.access.v1.ModelShareService/ListModelShares",
            Some(&token),
        )
        .await;
    assert_eq!(signed_in.code(), Code::Ok, "{signed_in:?}");
    assert!(!backend.sign_in().await.is_empty());
    let replaced = stalled.next().await.expect("another replaced sign-in");
    assert!(replaced.contains("grpc-status: 14\r\n"), "{replaced}");

    // Connections that never send anything replace each other too.
    let silent = FuturesUnordered::new();
    for _ in 0..10 {
        silent.push(read_until_closed(
            tokio::net::TcpStream::connect(backend.address)
                .await
                .expect("silent connection"),
        ));
    }
    assert_eq!(silent.take(2).collect::<Vec<_>>().await, ["", ""]);
    assert!(!backend.sign_in().await.is_empty());
    backend.stop().await;
}

#[tokio::test]
async fn a_stalled_or_oversized_sign_in_and_an_idle_connection_end_while_a_stream_stays_open() {
    let backend = Running::start_timed(|timing| {
        timing.management_entry.public_call_deadline = Duration::from_millis(200);
        timing.management_entry.connection_idle = Duration::from_millis(400);
        timing.watch.heartbeat_interval = Duration::from_millis(100);
    })
    .await;
    let (token, mut watch) = backend.sign_in_and_watch().await;

    let stalled = read_until_closed(stall_sign_in(backend.address).await).await;
    assert!(stalled.contains("grpc-status: 4\r\n"), "{stalled}");
    let oversized = SessionServiceClient::new(backend.channel().await)
        .sign_in(SignInRequest {
            username: USERNAME.to_owned(),
            password: "x".repeat(1024 * 1024),
        })
        .await
        .expect_err("oversized sign-in");
    assert_eq!(oversized.code(), Code::ResourceExhausted, "{oversized:?}");

    let silent = tokio::net::TcpStream::connect(backend.address)
        .await
        .expect("silent connection");
    assert_eq!(read_until_closed(silent).await, "");

    let hidden = ConsoleSettings {
        get_started_hidden: true,
    };
    SiteServiceClient::new(backend.channel().await)
        .update_console_settings(authorized_request(
            UpdateConsoleSettingsRequest {
                settings: Some(hidden),
                update_mask: Some(FieldMask {
                    paths: vec!["get_started_hidden".to_owned()],
                }),
            },
            &token,
        ))
        .await
        .expect("change settings after idle closure");
    assert_eq!(next_settings(&mut watch).await, hidden);
    backend.stop().await;
}

#[tokio::test]
async fn open_management_accepts_any_address_without_granting_cross_origin_reads() {
    let root = support::temporary_fast_fixture();
    support::management::opt_out_site(&root);
    let backend = Running::start_with_origins(
        root,
        [CONSOLE_ORIGIN, "http://site.test:80", "http://front.test"],
    )
    .await;
    let http = reqwest::Client::new();
    let url = format!(
        "http://{}/dotcore.access.v1.ModelShareService/ListModelShares",
        backend.address,
    );
    for (host, origin, allowed_origin) in [
        ("site.test", "http://site.test", true),
        ("front.test:80", "http://front.test:80", true),
        ("site.test:81", "http://site.test", true),
        ("site.test", "http://site.test:81", false),
        ("site.test", "http://site.test/", false),
        ("site.test", "https://site.test", false),
        ("foreign.example", CONSOLE_ORIGIN, true),
        ("foreign.example", "http://foreign.example", false),
        ("foreign.example", "null", false),
    ] {
        let preflight = http
            .request(reqwest::Method::OPTIONS, &url)
            .header("host", host)
            .header("origin", origin)
            .header("access-control-request-method", "POST")
            .header("access-control-request-headers", "content-type,x-grpc-web")
            .send()
            .await
            .expect("preflight");
        assert_eq!(preflight.status(), reqwest::StatusCode::OK);
        let expected_origin = if allowed_origin { origin } else { "" };
        assert_eq!(
            header(&preflight, "access-control-allow-origin"),
            expected_origin,
            "preflight for {host}, {origin}",
        );
        if allowed_origin {
            assert_eq!(header(&preflight, "access-control-allow-methods"), "POST");
        }

        let response = http
            .post(&url)
            .header("host", host)
            .header("origin", origin)
            .header("content-type", "application/grpc-web+proto")
            .header("x-grpc-web", "1")
            .body(vec![0_u8; 5])
            .send()
            .await
            .expect("gRPC-Web call");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            header(&response, "access-control-allow-origin"),
            expected_origin,
            "gRPC-Web response for {host}, {origin}",
        );
        let body = response.bytes().await.expect("gRPC-Web body");
        assert!(
            String::from_utf8_lossy(&body).contains("grpc-status:0"),
            "{host}, {origin}"
        );
    }
    backend.stop().await;
}

#[tokio::test]
async fn an_open_resource_watch_ends_when_its_session_signs_out() {
    let backend = Running::start().await;
    let (token, watch) = backend.sign_in_and_watch().await;
    let mut sessions = SessionServiceClient::new(backend.channel().await);

    sessions
        .sign_out(authorized_request(SignOutRequest {}, &token))
        .await
        .expect("sign out succeeds even though it ends its own session");

    assert_watch_ended(watch).await;
    backend.stop().await;
}

#[tokio::test]
async fn an_open_resource_watch_ends_at_idle_expiry_without_another_request() {
    let backend = Running::start().await;
    let (_, watch) = backend.sign_in_and_watch().await;

    backend
        .clock
        .advance(BackendOptions::test().timing.sign_in.session_idle);

    assert_watch_ended(watch).await;
    backend.stop().await;
}

/// A running manager on loopback.
struct Running {
    root: support::TemporaryFixture,
    site_root: std::path::PathBuf,
    address: std::net::SocketAddr,
    clock: ManualClock,
    shutdown: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<(), dotcore::composition::CompositionError>>,
}

impl Running {
    async fn start() -> Self {
        Self::start_at(support::temporary_fast_fixture()).await
    }

    async fn start_at(root: support::TemporaryFixture) -> Self {
        Self::start_with_origins(root, [CONSOLE_ORIGIN]).await
    }

    /// Starts on the test timing as `adjust` changes it.
    async fn start_timed(adjust: impl FnOnce(&mut Timing)) -> Self {
        let mut options = BackendOptions::test();
        adjust(&mut options.timing);
        Self::start_with(support::temporary_fast_fixture(), [CONSOLE_ORIGIN], options).await
    }

    async fn start_with_origins(
        root: support::TemporaryFixture,
        origins: impl IntoIterator<Item = &'static str>,
    ) -> Self {
        Self::start_with(root, origins, BackendOptions::test()).await
    }

    async fn start_with(
        root: support::TemporaryFixture,
        origins: impl IntoIterator<Item = &'static str>,
        options: BackendOptions,
    ) -> Self {
        let site_root = root.to_path_buf();
        let site_paths = support::configuration(&site_root);
        support::wait_for_site_store_release(&site_paths).await;
        let (shutdown, signal) = oneshot::channel();
        let clock = ManualClock::new();
        let backend = Backend::prepare_with_overrides(
            BackendConfiguration {
                site_paths,
                telemetry_directory: None,
                dotcore_sources: Default::default(),
                role: BackendRole::Manager(ServerConfiguration {
                    management_bind_address: "127.0.0.1:0".parse().expect("management address"),
                    inference_bind_address: "127.0.0.1:0".parse().expect("inference address"),
                    private_listener: ManagerPrivateListener::SiteDefault { port: 0 },
                    allowed_origins: origins
                        .into_iter()
                        .map(|origin| origin.parse().expect("console origin"))
                        .collect(),
                }),
            },
            async move {
                let _ = signal.await;
            },
            options,
            BackendTestOverrides {
                clock: Some(Arc::new(clock.clone())),
                ..BackendTestOverrides::default()
            },
        )
        .await
        .expect("prepared backend");
        let address = backend.addresses().management.expect("management listener");
        let local = dotcore::LocalCredential::read(&site_root)
            .expect("read local credential")
            .expect("published local credential");
        assert_eq!(
            local.inference_addresses(),
            &[backend.addresses().inference.expect("direct listener")]
        );
        let server = tokio::spawn(backend.serve());
        Self {
            root,
            site_root,
            address,
            clock,
            shutdown,
            server,
        }
    }

    async fn channel(&self) -> Channel {
        Channel::from_shared(format!("http://{}", self.address))
            .expect("management URI")
            .connect()
            .await
            .expect("management connection")
    }

    async fn sign_in(&self) -> String {
        SessionServiceClient::new(self.channel().await)
            .sign_in(SignInRequest {
                username: USERNAME.to_owned(),
                password: PASSWORD.to_owned(),
            })
            .await
            .expect("sign in")
            .into_inner()
            .session_token
    }

    async fn sign_in_and_watch(&self) -> (String, tonic::Streaming<WatchResourcesResponse>) {
        let token = self.sign_in().await;
        let mut watch = ResourceWatchServiceClient::new(self.channel().await)
            .watch_resources(authorized_request(
                WatchResourcesRequest {
                    subscriptions: vec![ResourceSubscription {
                        key: "console".to_owned(),
                        kind: Some(resource_subscription::Kind::ConsoleSettings(
                            Default::default(),
                        )),
                    }],
                },
                &token,
            ))
            .await
            .expect("watch opened")
            .into_inner();
        assert_eq!(next_settings(&mut watch).await, ConsoleSettings::default());
        (token, watch)
    }

    fn local_credential(&self) -> String {
        dotcore::LocalCredential::read(&self.site_root)
            .expect("readable local credential")
            .expect("published local credential")
            .credential()
            .expose()
            .to_owned()
    }

    /// Calls `method` with an empty message and no credential, and returns its status.
    async fn call_without_credential(&self, method: &str) -> tonic::Status {
        self.call_management(method, None).await
    }

    async fn call_management(&self, method: &str, credential: Option<&str>) -> tonic::Status {
        let mut grpc = tonic::client::Grpc::new(self.channel().await);
        grpc.ready().await.expect("management ready");
        let path = PathAndQuery::from_str(method).expect("method path");
        let request =
            credential.map_or_else(|| Request::new(()), |token| authorized_request((), token));
        match grpc
            .unary(request, path, ProstCodec::<(), ()>::default())
            .await
        {
            Ok(_) => tonic::Status::ok(""),
            Err(status) => status,
        }
    }

    async fn stop(self) -> support::TemporaryFixture {
        self.shutdown.send(()).expect("server shutdown");
        tokio::time::timeout(Duration::from_secs(10), self.server)
            .await
            .expect("server join deadline")
            .expect("server task")
            .expect("server result");
        self.root
    }
}

/// Opens a gRPC-Web sign-in that never sends the message it declares.
async fn stall_sign_in(address: std::net::SocketAddr) -> tokio::net::TcpStream {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("management connection");
    let head = format!(
        "POST {} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/grpc-web+proto\r\nContent-Length: 64\r\n\r\n",
        PUBLIC_METHODS[1]
    );
    stream
        .write_all(head.as_bytes())
        .await
        .expect("sign-in headers");
    stream
}

async fn read_until_closed(mut stream: tokio::net::TcpStream) -> String {
    let mut received = String::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        stream.read_to_string(&mut received),
    )
    .await
    .expect("the connection is closed")
    .expect("a clean close");
    received
}

async fn next_settings(watch: &mut tonic::Streaming<WatchResourcesResponse>) -> ConsoleSettings {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = watch
                .message()
                .await
                .expect("watch event")
                .expect("open watch");
            if let Some(Event::Resource(KeyedResource {
                payload: Some(Payload::ConsoleSettings(settings)),
                ..
            })) = response.event
            {
                return settings.settings.expect("console settings");
            }
        }
    })
    .await
    .expect("settings update deadline")
}

async fn assert_watch_ended(mut watch: tonic::Streaming<WatchResourcesResponse>) {
    let status = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match watch.message().await {
                Ok(Some(_)) => continue,
                Ok(None) => panic!("the watch ended without a status"),
                Err(status) => break status,
            }
        }
    })
    .await
    .expect("the watch ends with its session");
    assert_eq!(status.code(), Code::Unauthenticated);
    assert_eq!(status.message(), "The session ended; sign in again");
}

/// Every method of every service in the contracts, as a gRPC path.
fn descriptor_methods() -> Vec<String> {
    let descriptors = FileDescriptorSet::decode(FILE_DESCRIPTOR_SET).expect("descriptor set");
    let mut methods: Vec<String> = descriptors
        .file
        .iter()
        .flat_map(|file| {
            file.service.iter().flat_map(move |service| {
                service.method.iter().map(move |method| {
                    format!("/{}.{}/{}", file.package(), service.name(), method.name())
                })
            })
        })
        .collect();
    methods.sort();
    methods
}

fn header<'a>(response: &'a reqwest::Response, name: &str) -> &'a str {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}
