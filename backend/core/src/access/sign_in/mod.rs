//! The identity and access manager's sign-in: the site's administrator, console sessions and the
//! local credential, kept in the access store in the site folder.
//!
//! It answers the decision the management API enforces: which calls need a credential, and which
//! caller a presented credential is, or none. It also serves sign-in to the console, and sets up
//! the administrator on a stopped site. Passwords and session tokens are kept only as hashes, and
//! repeated failures slow down their own source only.

mod admission;
mod coding_agent;
mod local_credential;
mod manager;
mod password;
mod service;
mod stopped_site;
mod store;
mod throttle;

pub(crate) use admission::{Admitted, ManagementAdmission, normalize_http_origin};
pub(crate) use coding_agent::CodingAgentCredentials;
pub use local_credential::LocalCredential;
pub(super) use manager::Caller;
pub(crate) use manager::{LocalCredentialFile, SignInManager};
pub use password::PasswordError;
pub(crate) use service::SessionService;
pub use stopped_site::StoppedSiteAccess;
pub use store::AccessStoreError;

#[cfg(test)]
fn write_manager_site_inputs(site_root: &std::path::Path) {
    std::fs::write(
        site_root.join(dotcore_site::SITE_FILE),
        "siteId: fixture-site\nnodes:\n- nodeId: fixture-manager\n  siteManager: {}\n",
    )
    .expect("site declaration");
    std::fs::write(
        site_root.join(dotcore_site::NODE_FILE),
        "nodeId: fixture-manager\n",
    )
    .expect("local manager binding");
}
