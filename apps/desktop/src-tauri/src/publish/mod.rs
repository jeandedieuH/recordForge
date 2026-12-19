//! External publishing destinations. Distinct from `storage` - these are
//! one-shot publishes of finished exports, not storage profiles.
//!
//! `youtube` is the YouTube Data API uploader, `loopback` the shared OAuth
//! callback server.

pub mod loopback;
pub mod youtube;
