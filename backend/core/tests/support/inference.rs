//! Authenticated clients for a fixture site's direct inference listener.
//!
//! The site's management API issues a key on the first request. The fixture holds the key in
//! memory across listener restarts and uses it only at the site's published direct address.

use std::{io, net::SocketAddr, time::Duration};

use dotcore_domain::deployment::secret::SecretValue;
use dotcore_proto::dotcore::access::v1::{
    CreateApiKeyRequest, api_key_service_client::ApiKeyServiceClient,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
};

use super::management;

/// A client carrying the key for one fixture site's verified direct inference listener.
pub(crate) struct InferenceClient {
    address: SocketAddr,
    key: SecretValue,
}

impl InferenceClient {
    /// Builds a request to the fixed fixture listener, with proxies and redirects disabled.
    pub(crate) fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        assert!(
            path.starts_with('/'),
            "fixture inference path must start with '/'"
        );
        http_client()
            .request(method, format!("http://{}{path}", self.address))
            .bearer_auth(self.key())
    }

    /// Sends a complete HTTP request to this listener without waiting for its response.
    pub(crate) async fn send(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> io::Result<TcpStream> {
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.address,
            body.len()
        );
        self.send_raw(head.as_bytes(), body).await
    }

    /// Sends a raw request head and body to this listener. Tests can use custom headers or stop
    /// short of sending a body to exercise the wire protocol.
    pub(crate) async fn send_raw(&self, head: &[u8], body: &[u8]) -> io::Result<TcpStream> {
        let mut stream = TcpStream::connect(self.address).await?;
        let line = format!("Authorization: Bearer {}\r\n", self.key());
        stream
            .write_all(&management::with_http_authorization(head, &line))
            .await?;
        stream.write_all(body).await?;
        Ok(stream)
    }

    /// Sends a request and reads its entire raw response within the caller's deadline.
    pub(crate) async fn exchange(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        deadline: Duration,
    ) -> io::Result<Vec<u8>> {
        dotcore_domain::real_time::bound(deadline, async {
            let mut stream = self.send(method, path, body).await?;
            let mut response = Vec::new();
            stream.read_to_end(&mut response).await?;
            Ok(response)
        })
        .await?
    }
    /// Returns the key for configuring a client already pinned to the fixture listener.
    pub(crate) fn key(&self) -> &str {
        self.key.expose()
    }
}

/// Looks up a running fixture by its verified direct inference address and creates its key once.
pub(crate) async fn client(address: SocketAddr) -> InferenceClient {
    let (manager, key) = management::inference_fixture(address);
    let key = key
        .get_or_init(|| async {
            let created = ApiKeyServiceClient::new(management::management_channel(manager).await)
                .create_api_key(CreateApiKeyRequest {
                    name: "integration fixture".to_owned(),
                    expires_at: None,
                })
                .await
                .expect("management creates the fixture inference key")
                .into_inner();
            SecretValue::new(created.secret)
        })
        .await
        .clone();
    InferenceClient { address, key }
}

/// Returns an HTTP client that sends credentials only to the requested listener.
pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("fixture HTTP client")
}
