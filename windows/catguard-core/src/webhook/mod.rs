//! Bidirectional HMAC-SHA256 webhooks, as specified in `docs/WEBHOOKS.md`.

pub mod auth;
pub mod dispatcher;
pub mod http;
pub mod messages;
pub mod secret_box;
pub mod server;
pub mod target;
