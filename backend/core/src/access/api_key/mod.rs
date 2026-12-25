//! Named user credentials that grant inference access only.
//!
//! Management callers can create, list and revoke their keys. Only creation returns the
//! credential itself. The site retains the metadata and a verifier separately from model shares.

use dotcore_proto::dotcore::access::v1::ApiKey;

mod admission;
mod manager;
mod repository;
mod service;

pub(crate) use admission::UserApiKeyAdmission;
pub(crate) use service::ApiKeyService;

/// A management caller's key ownership. The administrator can also manage keys made before
/// anyone had a user identity on a site that explicitly opted out of authentication.
#[derive(Debug)]
struct OwnerScope {
    user_id: Option<String>,
    manages_site_keys: bool,
}

impl OwnerScope {
    fn new(caller_user_id: Option<&str>, administrator_id: Option<&str>) -> Self {
        let user_id = caller_user_id.or(administrator_id);
        Self {
            user_id: user_id.map(str::to_owned),
            manages_site_keys: user_id == administrator_id,
        }
    }

    fn owns(&self, key: &ApiKey) -> bool {
        match &key.owner_user_id {
            Some(user_id) => self.user_id.as_ref() == Some(user_id),
            None => self.manages_site_keys,
        }
    }

    fn into_user_id(self) -> Option<String> {
        self.user_id
    }
}
