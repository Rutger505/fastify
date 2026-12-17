//! Playback behaviour shared by the Android app and fastui (Linux TUI): one place for how the
//! queue, autoplay, "recently played" and the Spotify Connect receiver behave.
//!
//! - [`rules`]: stateless decisions over any play order. Android's timeline lives in ExoPlayer
//!   (gapless playback and the media session need it there), so it asks these and applies the answer.
//! - [`queue`]: the complete queue model, for clients that own their queue (fastui). Built on the
//!   same rules.
//! - [`history`]: recently played tracks/contexts and shuffle per context, as JSON files.
//! - [`receiver`]: Connect request loop, replies, and when to publish/activate/deactivate.

pub mod history;
pub mod model;
pub mod queue;
pub mod receiver;
pub mod rules;
pub mod store;
