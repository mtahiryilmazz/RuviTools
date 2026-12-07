use std::path::PathBuf;

use crate::backend::MediaBackend;
use crate::backend::native::NativeMediaBackend;
use crate::config::RuvicConfig;
use crate::error::RuviResult;

#[derive(Debug, Clone, Default)]
pub struct BackendOverrides {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
    pub timeout_seconds: Option<u64>,
}

impl BackendOverrides {
    pub fn has_explicit_ffmpeg(&self, config: &RuvicConfig) -> bool {
        self.ffmpeg.is_some()
            || self.ffprobe.is_some()
            || config.backend.ffmpeg_path.is_some()
            || config.backend.ffprobe_path.is_some()
            || std::env::var_os("RUVIC_FFMPEG_PATH").is_some_and(|v| !v.is_empty())
            || std::env::var_os("RUVIC_FFPROBE_PATH").is_some_and(|v| !v.is_empty())
    }
}

pub fn select_backend(
    config: &RuvicConfig,
    overrides: &BackendOverrides,
) -> RuviResult<Box<dyn MediaBackend>> {
    #[cfg(feature = "ffmpeg-backend")]
    if overrides.has_explicit_ffmpeg(config) {
        use crate::backend::ffmpeg::{FfmpegBackend, locate_ffmpeg};
        let locations = locate_ffmpeg(
            overrides.ffmpeg.as_deref(),
            overrides.ffprobe.as_deref(),
            config.backend.ffmpeg_path.as_deref(),
            config.backend.ffprobe_path.as_deref(),
        )?;
        let timeout_secs = overrides
            .timeout_seconds
            .unwrap_or(config.backend.timeout_seconds);
        return Ok(Box::new(FfmpegBackend::new(
            locations,
            std::time::Duration::from_secs(timeout_secs),
        )));
    }
    #[cfg(not(feature = "ffmpeg-backend"))]
    let _ = (config, overrides);

    Ok(Box::new(NativeMediaBackend::new()))
}
