//! OneBot v11 WebSocket channel adapter implementing `silian-channel-api`.

pub mod codec;
pub mod config;
pub mod server;
pub mod social_feed;
pub mod ws;

pub use config::{OneBotConfig, ServeConfig, ValidatedOneBotConfig};
pub use server::{OneBotChannel, ServerHandle, serve, start};
pub use social_feed::{SOCIAL_FEED_API_URL_ENV, SOCIAL_FEED_TOKEN_ENV, SocialFeedClient};
