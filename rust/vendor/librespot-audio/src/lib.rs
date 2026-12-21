#[macro_use]
extern crate log;

mod decrypt;
mod fetch;

mod range_set;

pub use decrypt::AudioDecrypt;
pub use fetch::{AudioFetchParams, AudioFile, AudioFileError, StreamLoaderController};
// FASTIFY PATCH: export Range so StreamLoaderController::fetch/range_available are usable
// (warm the byte ranges a trimmed start seeks to, check download completion).
pub use range_set::Range;
