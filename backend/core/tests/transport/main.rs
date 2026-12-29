//! Transport integration suites: the development gRPC-Web server, the private inter-node transport, OpenAI compatibility, route management, sign-in and who may call the management API.
//!
//! Each suite is one module of this test binary, so the suites share one build and link of the
//! common fixtures in `support`.

#[path = "../support/mod.rs"]
mod support;

mod inference_access;
mod management_access;
mod openai_compatibility;
mod private_transport;
mod route_management;
mod server;
mod sessions;
