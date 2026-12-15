//! The identity and access manager's model shares: a site's revocable grants letting another
//! Dotcore site call one of its inference routes.
//!
//! It owns the shares, stored through the site store, and answers the one decision the share
//! entry point enforces: which route a presented share token allows, if any. It also encodes the
//! share string a receiving site adds a friend's model from. The route manager and the router
//! never see shares.

mod address;
mod manager;
mod repository;
mod service;
mod share_string;
mod token;

pub(crate) use address::NoShareAddress;
pub(crate) use manager::AccessManager;
pub(crate) use service::ModelShareService;
pub use share_string::ShareString;
