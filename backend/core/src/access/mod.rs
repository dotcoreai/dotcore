//! The identity and access manager: who may manage the site, and which route a friend's site may
//! call.
//!
//! Sign-in keeps the site's administrator, console sessions and the local credential in the
//! access store, and decides who a management call comes from. Model shares are a site's
//! revocable grants letting another Dotcore site call one of its inference routes, kept in the
//! site store. The access manager also issues a user's inference-only API keys and retains only
//! their hashes, separately from shares.

mod api_key;
mod application_key;
mod share;
mod sign_in;
mod token;

pub(crate) use token::{application_key_deployment_id, generate_application_key};

pub(crate) use api_key::{ApiKeyService, UserApiKeyAdmission};
pub(crate) use application_key::ApplicationKeyAdmission;

#[cfg(test)]
pub(crate) use share::FixedShareAddress;
pub use share::ShareString;
pub(crate) use share::{
    AddressFuture, ListedModelState, ModelShareService, SHARE_INTENT_ADD, SHARE_INTENT_HEADER,
    SHARE_VERSION, SHARE_VERSION_HEADER, ShareAddressSource, ShareGrant, ShareManager,
    SharedModelEntry, SharedModelFacts, SharedModelListing, TunnelPeer, VERSION_MISMATCH_CODE,
    is_version_mismatch,
};
pub use sign_in::{AccessStoreError, LocalCredential, PasswordError, StoppedSiteAccess};
pub(crate) use sign_in::{
    Admitted, CodingAgentCredentials, LocalCredentialFile, ManagementAdmission, SessionService,
    SignInManager, normalize_http_origin,
};
