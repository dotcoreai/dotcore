//! Sign-in over the management API.
//!
//! These tests check that anonymous callers can read sign-in status and that a session reports
//! its exact initial expiry and stops authenticating on sign-out. They also check that the
//! manager publishes the local credential after binding and removes it on clean shutdown.

use std::{
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use dotcore::{
    composition::{BackendOptions, BackendTestOverrides},
    testing::VirtualClock,
};
use dotcore_proto::{
    dotcore::access::v1::{
        GetSignInStatusRequest, GetSignInStatusResponse, SignInRequest, SignOutRequest,
        session_service_client::SessionServiceClient,
    },
    google::protobuf::Timestamp,
};
use tokio::sync::oneshot;
use tonic::{Code, Request, transport::Channel};

use crate::support::{
    self,
    management::{ADMINISTRATOR, ADMINISTRATOR_PASSWORD, authorized_request},
};

#[tokio::test]
async fn a_session_signs_in_and_out_and_the_local_credential_lives_with_the_backend() {
    let root = support::temporary_fast_fixture();
    let local_credential = root.join("access").join("local-credential.json");
    let (shutdown, shutdown_signal) = oneshot::channel();
    let start = Duration::new(1_800_000_000, 123_456_789);
    let clock = VirtualClock::starting_at(UNIX_EPOCH + start);
    let options = BackendOptions::test_development();
    let expected_expiry = start + options.timing.sign_in.session_idle;
    let backend = support::prepare_backend_with_overrides(
        support::configuration(&root),
        async move {
            let _ = shutdown_signal.await;
        },
        options,
        BackendTestOverrides {
            clock: Some(Arc::new(clock)),
            ..BackendTestOverrides::test()
        },
    )
    .await
    .expect("prepared backend");
    let address = backend.addresses().management.expect("management listener");
    assert!(
        local_credential.is_file(),
        "the local credential is published once the listeners bind"
    );
    let server = tokio::spawn(backend.serve());
    let channel = Channel::from_shared(format!("http://{address}"))
        .expect("management URI")
        .connect()
        .await
        .expect("management API connection");
    let mut sessions = SessionServiceClient::new(channel);

    assert_eq!(
        status(&mut sessions, None).await,
        GetSignInStatusResponse {
            signed_in: false,
            authentication_disabled: false,
        }
    );

    let wrong = sessions
        .sign_in(SignInRequest {
            username: ADMINISTRATOR.to_owned(),
            password: "not the password at all".to_owned(),
        })
        .await
        .expect_err("a wrong password is refused");
    assert_eq!(wrong.code(), Code::Unauthenticated);

    let session = sessions
        .sign_in(SignInRequest {
            username: ADMINISTRATOR.to_owned(),
            password: ADMINISTRATOR_PASSWORD.to_owned(),
        })
        .await
        .expect("sign in")
        .into_inner();
    let token = session.session_token;
    let seconds = i64::try_from(expected_expiry.as_secs()).expect("expiry seconds");
    let nanos = i32::try_from(expected_expiry.subsec_nanos()).expect("expiry nanos");
    assert_eq!(session.expires_at, Some(Timestamp { seconds, nanos }));
    assert_eq!(
        status(&mut sessions, Some(&token)).await,
        GetSignInStatusResponse {
            signed_in: true,
            authentication_disabled: false,
        }
    );

    sessions
        .sign_out(authorized_request(SignOutRequest {}, &token))
        .await
        .expect("sign out");
    assert!(!status(&mut sessions, Some(&token)).await.signed_in);
    let again = sessions
        .sign_out(authorized_request(SignOutRequest {}, &token))
        .await
        .expect_err("an ended session cannot sign out again");
    assert_eq!(again.code(), Code::Unauthenticated);

    shutdown.send(()).expect("server shutdown");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server join deadline")
        .expect("server task")
        .expect("server result");
    assert!(
        !local_credential.exists(),
        "the local credential is removed when the backend stops"
    );
}

async fn status(
    sessions: &mut SessionServiceClient<Channel>,
    token: Option<&str>,
) -> GetSignInStatusResponse {
    let request = match token {
        Some(token) => authorized_request(GetSignInStatusRequest {}, token),
        None => Request::new(GetSignInStatusRequest {}),
    };
    sessions
        .get_sign_in_status(request)
        .await
        .expect("sign-in status")
        .into_inner()
}
