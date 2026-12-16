//! The identity and access manager's model shares: a site's revocable grants letting another
//! Dotcore site call one of its inference routes.
//!
//! It owns the shares, stored through the site store, and answers the one decision the share
//! entry point enforces: which route a presented share token allows, if any. It also encodes the
//! share string a receiving site adds a friend's model from, and the protocol both sites speak at
//! the share entry point. The route manager never sees shares, and the router only the one route
//! a share allows.

mod address;
mod manager;
mod protocol;
mod repository;
mod service;
mod share_string;
mod token;

#[cfg(test)]
pub(crate) use address::FixedShareAddress;
pub(crate) use address::{AddressFuture, ShareAddressSource};
pub(crate) use manager::{AccessManager, ShareGrant, TunnelPeer};
pub(crate) use protocol::{
    ListedModelState, SHARE_INTENT_ADD, SHARE_INTENT_HEADER, SHARE_VERSION, SHARE_VERSION_HEADER,
    SharedModelEntry, SharedModelFacts, SharedModelListing, VERSION_MISMATCH_CODE,
    is_version_mismatch,
};
pub(crate) use service::ModelShareService;
pub use share_string::ShareString;
