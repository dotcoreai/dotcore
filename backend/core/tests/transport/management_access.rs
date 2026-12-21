//! Who may call the management API: every method needs a credential except reading the sign-in
//! status and signing in, whatever the caller's address, over native gRPC and gRPC-Web alike, and
//! a stream ends with the session that opened it.

use std::{str::FromStr, sync::Arc, time::Duration};

use dotcore::composition::{BackendOptions, BackendTestOverrides};
use dotcore_domain::clock::ManualClock;
use dotcore_proto::{
    FILE_DESCRIPTOR_SET,
    dotcore::{
        access::v1::{
            GetSignInStatusRequest, SignInRequest, SignOutRequest,
            session_service_client::SessionServiceClient,
        },
        watch::v1::{
            ResourceSubscription, WatchResourcesRequest, WatchResourcesResponse,
            resource_subscription, resource_watch_service_client::ResourceWatchServiceClient,
        },
    },
};
use http::uri::PathAndQuery;
use prost::Message;
use prost_types::FileDescriptorSet;
use tokio::sync::oneshot;
use tonic::{Code, Request, transport::Channel};
use tonic_prost::ProstCodec;

use crate::support;

const USERNAME: &str = support::management::ADMINISTRATOR;
const PASSWORD: &str = support::management::ADMINISTRATOR_PASSWORD;
const PUBLIC_METHODS: [&str; 2] = [
    "/dotcore.access.v1.SessionService/GetSignInStatus",
    "/dotcore.access.v1.SessionService/SignIn",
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
            .list_model_shares(authorized(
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
    assert!(header(&refused, "access-control-expose-headers").contains("grpc-status"));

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
async fn opting_out_keeps_host_and_origin_checks_on_browser_management_requests() {
    let root = support::temporary_fast_fixture();
    support::management::opt_out_site(&root);
    let backend = Running::start_at(root).await;
    let http = reqwest::Client::new();
    let url = format!(
        "http://{}/dotcore.access.v1.ModelShareService/ListModelShares",
        backend.address,
    );
    for (host, origin, accepted) in [
        ("127.0.0.1:5173", CONSOLE_ORIGIN, true),
        ("foreign.example", CONSOLE_ORIGIN, false),
        ("127.0.0.1:5173", "http://foreign.example", false),
        ("127.0.0.1:5173", "null", false),
    ] {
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
        if accepted {
            let body = response.bytes().await.expect("gRPC-Web body");
            assert!(String::from_utf8_lossy(&body).contains("grpc-status:0"));
        } else {
            assert_eq!(header(&response, "grpc-status"), "7", "{host}, {origin}");
        }
    }
    backend.stop().await;
}

#[tokio::test]
async fn an_open_resource_watch_ends_when_its_session_signs_out() {
    let backend = Running::start().await;
    let (token, watch) = backend.sign_in_and_watch().await;
    let mut sessions = SessionServiceClient::new(backend.channel().await);

    sessions
        .sign_out(authorized(SignOutRequest {}, &token))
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
        let site_root = root.to_path_buf();
        let (shutdown, signal) = oneshot::channel();
        let clock = ManualClock::new();
        let backend = support::prepare_backend_with_overrides(
            support::configuration(&site_root),
            async move {
                let _ = signal.await;
            },
            BackendOptions::test(),
            BackendTestOverrides {
                clock: Some(Arc::new(clock.clone())),
                ..BackendTestOverrides::default()
            },
        )
        .await
        .expect("prepared backend");
        let address = backend.addresses().management.expect("management listener");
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

    async fn sign_in_and_watch(&self) -> (String, tonic::Streaming<WatchResourcesResponse>) {
        let channel = self.channel().await;
        let token = SessionServiceClient::new(channel.clone())
            .sign_in(SignInRequest {
                username: USERNAME.to_owned(),
                password: PASSWORD.to_owned(),
            })
            .await
            .expect("sign in")
            .into_inner()
            .session_token;
        let mut watch = ResourceWatchServiceClient::new(channel)
            .watch_resources(authorized(
                WatchResourcesRequest {
                    subscriptions: vec![ResourceSubscription {
                        key: "machines".to_owned(),
                        kind: Some(resource_subscription::Kind::Machines(Default::default())),
                    }],
                },
                &token,
            ))
            .await
            .expect("watch opened")
            .into_inner();
        tokio::time::timeout(Duration::from_secs(10), watch.message())
            .await
            .expect("first event deadline")
            .expect("first event")
            .expect("watch open");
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
        let mut grpc = tonic::client::Grpc::new(self.channel().await);
        grpc.ready().await.expect("management ready");
        let path = PathAndQuery::from_str(method).expect("method path");
        match grpc
            .unary(Request::new(()), path, ProstCodec::<(), ()>::default())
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

fn authorized<T>(message: T, token: &str) -> Request<T> {
    let mut request = Request::new(message);
    request.metadata_mut().insert(
        "authorization",
        format!("Bearer {token}")
            .parse()
            .expect("authorization header"),
    );
    request
}
