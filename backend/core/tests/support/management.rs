//! Management API clients that call a running site as `dotc` does on the site's machine: with the
//! local credential the site publishes for the address they reach.
//!
//! Protected fixtures install an administrator before startup; without one a protected manager
//! will not start. Tests that need anonymous management explicitly disable authentication.
//! Recording a fixture lets clients find its local credential by management address.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use dotcore::{LocalCredential, StoppedSiteAccess};
use dotcore_domain::deployment::secret::SecretValue;
use tokio::sync::OnceCell;
use tonic::{
    Request, Status,
    service::{Interceptor, interceptor::InterceptedService},
    transport::{Channel, Endpoint},
};

/// The administrator every fixture site gets.
pub const ADMINISTRATOR: &str = "admin";
pub const ADMINISTRATOR_PASSWORD: &str = "correct horse battery staple";

/// A management API channel sending the local credential of the site it reaches.
pub type ManagementChannel = InterceptedService<Channel, LocalCredentialHeader>;

/// Sites whose running managers this test may call.
static SITES: Mutex<Vec<FixtureSite>> = Mutex::new(Vec::new());

#[derive(Clone)]
struct FixtureSite {
    root: PathBuf,
    inference_key: Arc<OnceCell<SecretValue>>,
}

/// Connects to the management API at `address`, sending the local credential of the site that
/// listens there with every call.
pub async fn management_channel(address: SocketAddr) -> ManagementChannel {
    let channel = Endpoint::from_shared(format!("http://{address}"))
        .expect("management URI")
        .connect()
        .await
        .expect("management API connection");
    with_local_credential(channel, address)
}

/// Sends the local credential of the site at `address` with every call on `channel`.
pub fn with_local_credential(channel: Channel, address: SocketAddr) -> ManagementChannel {
    InterceptedService::new(channel, LocalCredentialHeader { address })
}

/// Builds a management request bearing the caller's explicit credential.
pub(crate) fn authorized_request<T>(message: T, token: &str) -> Request<T> {
    let mut request = Request::new(message);
    request.metadata_mut().insert(
        "authorization",
        format!("Bearer {token}")
            .parse()
            .expect("authorization header"),
    );
    request
}

/// The local credential the running site at `address` published, if a recorded site did.
pub fn local_credential(address: SocketAddr) -> Option<String> {
    fixture_at(|credential| credential.addresses().contains(&address))
        .map(|(_, credential)| credential.credential().expose().to_owned())
}

/// Finds the key cache and management destination of the fixture's published inference listener.
pub(super) fn inference_fixture(address: SocketAddr) -> (SocketAddr, Arc<OnceCell<SecretValue>>) {
    let (site, local) =
        fixture_at(|credential| credential.inference_addresses().contains(&address))
            .unwrap_or_else(|| panic!("no fixture site published inference at {address}"));
    let manager = *local
        .addresses()
        .first()
        .expect("fixture management listener");
    (manager, site.inference_key)
}

/// The authorization header line a raw HTTP/1.1 call to the management API at `address` sends.
pub fn authorization_line(address: SocketAddr) -> String {
    let credential = local_credential(address).expect("a recorded site published its credential");
    format!("Authorization: Bearer {credential}\r\n")
}

/// Adds the local credential of the site at `address` to a raw HTTP/1.1 management `request`,
/// right after its request line.
pub fn authorized_http_request(address: SocketAddr, request: &[u8]) -> Vec<u8> {
    with_http_authorization(request, &authorization_line(address))
}

/// Inserts a complete authorization header line before the other raw HTTP/1.1 headers.
pub(super) fn with_http_authorization(request: &[u8], line: &str) -> Vec<u8> {
    let line_end = request
        .windows(2)
        .position(|window| window == b"\r\n")
        .expect("HTTP request line")
        + 2;
    let mut authorized = request[..line_end].to_vec();
    authorized.extend_from_slice(line.as_bytes());
    authorized.extend(&request[line_end..]);
    authorized
}

/// Gives the stopped site at `root` the fixture administrator and records it, so clients find its
/// local credential once it runs.
pub fn administer_site(root: &Path) {
    StoppedSiteAccess::open_for_administration(root, dotcore::composition::site_rules())
        .expect("stopped fixture site")
        .set_administrator(ADMINISTRATOR, &SecretValue::new(ADMINISTRATOR_PASSWORD))
        .expect("fixture administrator");
    record_site(root);
}

/// Replaces the fixture's default account with explicit opt-out before the site starts.
pub fn opt_out_site(root: &Path) {
    std::fs::remove_file(root.join("access/users.json")).expect("remove the fixture account");
    StoppedSiteAccess::open(root)
        .expect("stopped fixture site")
        .disable_authentication()
        .expect("opt out of authentication");
}

/// Records `root`, so clients find its local credential once it runs.
pub fn record_site(root: &Path) {
    let mut sites = SITES.lock().unwrap_or_else(|value| value.into_inner());
    if !sites.iter().any(|site| site.root == root) {
        sites.push(FixtureSite {
            root: root.to_path_buf(),
            inference_key: Arc::default(),
        });
    }
}

/// Drops a finished fixture's cached inference key and address lookup.
pub(crate) fn forget_site(root: &Path) {
    SITES
        .lock()
        .unwrap_or_else(|value| value.into_inner())
        .retain(|site| site.root != root);
}

fn fixture_at(
    matches: impl Fn(&LocalCredential) -> bool,
) -> Option<(FixtureSite, LocalCredential)> {
    let sites = SITES
        .lock()
        .unwrap_or_else(|value| value.into_inner())
        .clone();
    sites.into_iter().find_map(|site| {
        let credential = LocalCredential::read(&site.root).ok().flatten()?;
        matches(&credential).then_some((site, credential))
    })
}

/// Adds the local credential of the site it reaches to every call.
#[derive(Clone, Copy, Debug)]
pub struct LocalCredentialHeader {
    address: SocketAddr,
}

impl Interceptor for LocalCredentialHeader {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        // A call naming its own credential, such as a session, keeps it.
        if request.metadata().contains_key("authorization") {
            return Ok(request);
        }
        // Read at each call: a restarted site publishes a new credential.
        if let Some(credential) = local_credential(self.address) {
            request.metadata_mut().insert(
                "authorization",
                format!("Bearer {credential}")
                    .parse()
                    .expect("authorization header"),
            );
        }
        Ok(request)
    }
}
