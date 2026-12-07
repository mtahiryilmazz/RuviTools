// Only the passive file locator (used by `doctor`) is always built. Everything that
// spawns ffmpeg/ffprobe is opt-in via the non-default `ffmpeg-backend` feature, so
// default/release builds contain no external-process media path.
#[cfg(feature = "ffmpeg-backend")]
pub mod capability;
#[cfg(feature = "ffmpeg-backend")]
pub mod command_builder;
pub mod locator;
#[cfg(feature = "ffmpeg-backend")]
pub mod process;
#[cfg(feature = "ffmpeg-backend")]
pub mod progress_parser;

pub use locator::{FfmpegLocations, locate_ffmpeg, try_locate_ffmpeg};
#[cfg(feature = "ffmpeg-backend")]
pub use process::FfmpegBackend;
