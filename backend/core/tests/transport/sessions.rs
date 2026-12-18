//! Sign-in over the management API: status, sign in and sign out with a session, and the local
//! credential a running site publishes.

use std::time::Duration;

use dotcore::StoppedSiteAccess;
use dotcore_domain::deployment::secret::SecretValue;
use dotcore_proto::dotcore::access::v1::{
    GetSignInStatusRequest, GetSignInStatusResponse, SignInRequest, SignOutRequest,
    session_service_client::SessionServiceClient,
};
use tokio::sync::oneshot;
use tonic::{Code, Request};

use crate::support;

const USERNAME: &str = "admin";
const PASSWORD: &str = "correct horse battery staple";

#[tokio::test]
async fn a_session_signs_in_and_out_and_the_local_credential_lives_with_the_backend() {
    let root = support::temporary_fast_fixture();
    StoppedSiteAccess::open(&root)
        .expect("stopped site access")
        .set_administrator(USERNAME, &SecretValue::new(PASSWORD))
        .expect("administrator set");
    let local_credential = root.join("access").join("local-credential.json");
    let (shutdown, shutdown_signal) = oneshot::channel();
    let backend = support::prepare_backend(support::configuration(&root), async move {
        let _ = shutdown_signal.await;
    })
    .await
    .expect("prepared backend");
    let address = backend.addresses().management.expect("management listener");
    assert!(
        local_credential.is_file(),
        "the local credential is published once the listeners bind"
    );
    let server = tokio::spawn(backend.serve());
    let mut sessions =
        SessionServiceClient::new(support::management::management_channel(address).await);

    assert_eq!(
        status(&mut sessions, None).await,
        GetSignInStatusResponse {
            signed_in: false,
            development_no_auth: false,
            administrator_missing: false,
        }
    );

    let wrong = sessions
        .sign_in(SignInRequest {
            username: USERNAME.to_owned(),
            password: "not the password at all".to_owned(),
        })
        .await
        .expect_err("a wrong password is refused");
    assert_eq!(wrong.code(), Code::Unauthenticated);

    let session = sessions
        .sign_in(SignInRequest {
            username: USERNAME.to_owned(),
            password: PASSWORD.to_owned(),
        })
        .await
        .expect("sign in")
        .into_inner();
    let token = session.session_token;
    assert!(session.expires_at.is_some(), "a session states its expiry");
    assert_eq!(
        status(&mut sessions, Some(&token)).await,
        GetSignInStatusResponse {
            signed_in: true,
            development_no_auth: false,
            administrator_missing: false,
        }
    );

    sessions
        .sign_out(authorized(SignOutRequest {}, &token))
        .await
        .expect("sign out");
    assert!(!status(&mut sessions, Some(&token)).await.signed_in);
    let again = sessions
        .sign_out(authorized(SignOutRequest {}, &token))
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
    sessions: &mut SessionServiceClient<crate::support::management::ManagementChannel>,
    token: Option<&str>,
) -> GetSignInStatusResponse {
    let request = match token {
        Some(token) => authorized(GetSignInStatusRequest {}, token),
        None => Request::new(GetSignInStatusRequest {}),
    };
    sessions
        .get_sign_in_status(request)
        .await
        .expect("sign-in status")
        .into_inner()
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
