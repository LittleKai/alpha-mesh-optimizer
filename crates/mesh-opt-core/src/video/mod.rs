//! Offline video analysis & compression for standalone videos and embedded `.ledstudio` media.
//!
//! Uses a clean-room FFmpeg sidecar/CLI architecture (patterns from `SamRonin/dropshrink`
//! and `nathanbabcock/ffmpeg-sidecar`, MIT) with zero network access (`connect-src 'none'`).

pub mod detect;
pub mod presets;
pub mod probe;
pub mod progress;
pub mod runner;

use crate::types::{CancelToken, OptError, ProgressEvent};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

pub use detect::{detect_ffmpeg, AmfQvbrPolarity, FfmpegStatus, HwAccelStatus, HwEncoderProfile};
pub use presets::{
    compute_scaled_dimensions, plan_target_size_video, scale_filter_no_upscale, TargetSizePlan,
    VideoCodec, VideoJobConfig, ALPHA_VIDEO_STAMP,
};
pub use probe::{
    extract_video_thumbnail_data_url, probe_video, probe_video_with_cancel, VideoMediaInfo,
};
pub use runner::{optimize_video_file_with_info, VideoOptimizationReport};

pub const VIDEO_WEB_PASS_MAX_BYTES: u64 = 25 * 1024 * 1024;
pub const VIDEO_WEB_HARD_BLOCK_BYTES: u64 = 250 * 1024 * 1024;
pub const VIDEO_WEB_MAX_WIDTH: u32 = 1920;
pub const VIDEO_WEB_MAX_HEIGHT: u32 = 1080;
pub const VIDEO_WEB_MAX_MBPS: f64 = 10.0;

pub fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4" | "mov" | "webm" | "mkv" | "m4v" | "avi" | "ogv" | "ts" | "m2ts" | "flv"
                    | "wmv"
            )
        })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoAnalysisReport {
    pub file_name: String,
    pub file_bytes: u64,
    pub info: VideoMediaInfo,
    pub avg_mbps: f64,
    pub heavy: bool,
    pub web_hard_block: bool,
    pub reasons: Vec<String>,
    pub recommended_max_height: u32,
    pub recommended_max_fps: u32,
    pub recommended_crf: u8,
    pub ffmpeg: FfmpegStatus,
    #[serde(default)]
    pub thumbnail_data_url: Option<String>,
}

pub fn analyze_video_file(
    path: &Path,
    ffmpeg_dir: Option<&str>,
    cancel: &CancelToken,
) -> Result<VideoAnalysisReport, OptError> {
    cancel.check()?;
    let file_bytes = fs::metadata(path)?.len();
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("video")
        .to_string();

    let (ffmpeg, ff_path, ffprobe_path) = runner::require_ffmpeg(ffmpeg_dir)?;
    let info = probe_video_with_cancel(&ffprobe_path, path, Some(cancel))?;
    let thumbnail_data_url =
        extract_video_thumbnail_data_url(&ff_path, path, info.duration_secs, Some(cancel));
    cancel.check()?;

    let avg_mbps = if info.duration_secs > 0.0 {
        ((file_bytes as f64 * 8.0) / 1_000_000.0) / info.duration_secs
    } else if info.bitrate_bps > 0 {
        info.bitrate_bps as f64 / 1_000_000.0
    } else {
        0.0
    };

    let mut reasons = Vec::new();
    let mut web_hard_block = false;
    let long_edge = info.width.max(info.height);
    let short_edge = info.width.min(info.height);

    if file_bytes > VIDEO_WEB_HARD_BLOCK_BYTES {
        web_hard_block = true;
        reasons.push(format!(
            "File size {:.1} MB exceeds 250 MB web import limit",
            file_bytes as f64 / 1_048_576.0
        ));
    } else if file_bytes > VIDEO_WEB_PASS_MAX_BYTES {
        reasons.push(format!(
            "File size {:.1} MB exceeds 25 MB smooth Web / auto-backup threshold",
            file_bytes as f64 / 1_048_576.0
        ));
    }

    if long_edge > 4096 || short_edge > 2160 {
        web_hard_block = true;
        reasons.push(format!(
            "Resolution {}x{} exceeds 4K web limit",
            info.width, info.height
        ));
    } else if long_edge > VIDEO_WEB_MAX_WIDTH || short_edge > VIDEO_WEB_MAX_HEIGHT {
        reasons.push(format!(
            "Resolution {}x{} exceeds 1080p WebGL2 recommendation",
            info.width, info.height
        ));
    }

    if avg_mbps > VIDEO_WEB_MAX_MBPS {
        reasons.push(format!("Bitrate {:.1} Mbps exceeds 10 Mbps", avg_mbps));
    }
    if info.fps > 31.0 && (file_bytes > VIDEO_WEB_PASS_MAX_BYTES || long_edge > VIDEO_WEB_MAX_WIDTH)
    {
        reasons.push(format!("Frame rate {:.1} fps (>30 fps)", info.fps));
    }
    if info.is_hdr_or_10bit {
        reasons.push(format!(
            "10-bit/HDR pixel format ({}) should be converted to 8-bit yuv420p for WebGL2",
            info.pix_fmt.as_deref().unwrap_or("10-bit")
        ));
    }
    if let Some(codec) = &info.video_codec {
        let lower = codec.to_ascii_lowercase();
        if !matches!(lower.as_str(), "h264" | "vp8" | "vp9") {
            reasons.push(format!(
                "Codec '{codec}' has limited browser WebGL2 compatibility (recommend H.264)"
            ));
        }
    }

    let heavy = !reasons.is_empty();
    let already_compact_720 = short_edge <= 720 && file_bytes > VIDEO_WEB_PASS_MAX_BYTES;
    let recommended_max_height = if already_compact_720 {
        if file_bytes > 60 * 1024 * 1024 {
            480
        } else {
            540
        }
    } else if file_bytes > 120 * 1024 * 1024 || info.duration_secs > 180.0 {
        720
    } else {
        1080
    };
    let recommended_max_fps = if info.fps > 31.0 { 30 } else { 0 };
    let recommended_crf = if file_bytes > 120 * 1024 * 1024 || already_compact_720 {
        28
    } else {
        24
    };

    Ok(VideoAnalysisReport {
        file_name,
        file_bytes,
        info,
        avg_mbps: (avg_mbps * 10.0).round() / 10.0,
        heavy,
        web_hard_block,
        reasons,
        recommended_max_height,
        recommended_max_fps,
        recommended_crf,
        ffmpeg,
        thumbnail_data_url,
    })
}

pub fn optimize_video_file<F>(
    in_path: &Path,
    out_path: &Path,
    cfg: &VideoJobConfig,
    cancel: &CancelToken,
    on_progress: F,
) -> Result<VideoOptimizationReport, OptError>
where
    F: FnMut(ProgressEvent),
{
    optimize_video_file_with_info(in_path, out_path, cfg, None, cancel, on_progress)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_video_path_accepts_m2ts_and_rejects_meshes() {
        assert!(is_video_path(Path::new("clip.m2ts")));
        assert!(is_video_path(Path::new("CLIP.M2TS")));
        assert!(is_video_path(Path::new("stage.mp4")));
        assert!(!is_video_path(Path::new("stage.glb")));
        assert!(!is_video_path(Path::new("project.ledstudio")));
    }
}
