//! WebGL2-safe FFmpeg encoding argument planner (H.264/MP4 & VP9/WebM).
//!
//! Patterns inspired by `SamRonin/dropshrink` (MIT, f750046cf703), with upstream
//! upscale bug fixed (`min(cap, iw)` / `min(cap, ih)`), LGPL `libopenh264` CPU
//! fallback added, and `alphaVideoOptimizer/1` metadata stamp enforced.

use crate::types::OptError;
use crate::video::detect::{FfmpegStatus, HwAccelStatus};
use crate::video::probe::{safe_ffmpeg_local_path, VideoMediaInfo};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const ALPHA_VIDEO_STAMP: &str = "alphaVideoOptimizer/1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    H264,
    Vp9,
}

impl VideoCodec {
    pub fn container_ext(self) -> &'static str {
        match self {
            Self::H264 => "mp4",
            Self::Vp9 => "webm",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::H264 => "video/mp4",
            Self::Vp9 => "video/webm",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoJobConfig {
    /// Maximum height in pixels for landscape (or width for portrait). 0 = keep original.
    #[serde(default = "default_max_height")]
    pub max_height: u32,
    /// Maximum frames per second. 0 = keep original.
    #[serde(default = "default_max_fps")]
    pub max_fps: u32,
    /// Constant Rate Factor (18..=38; lower = higher quality). Default 24.
    #[serde(default = "default_crf")]
    pub crf: u8,
    #[serde(default)]
    pub codec: VideoCodec,
    /// Strip audio tracks (`-an`), ideal for silent LED stage panels.
    #[serde(default)]
    pub strip_audio: bool,
    /// Target audio bitrate in kbps when audio is kept (default 128).
    #[serde(default = "default_audio_kbps")]
    pub audio_kbps: u32,
    /// Try verified hardware acceleration first before falling back to CPU.
    #[serde(default = "default_true")]
    pub hw_accel: bool,
    /// Optional explicit directory containing ffmpeg/ffprobe binaries.
    #[serde(default)]
    pub ffmpeg_dir: Option<String>,
}

fn default_max_height() -> u32 {
    1080
}
fn default_max_fps() -> u32 {
    30
}
fn default_crf() -> u8 {
    24
}
fn default_audio_kbps() -> u32 {
    128
}
fn default_true() -> bool {
    true
}

impl Default for VideoJobConfig {
    fn default() -> Self {
        Self {
            max_height: default_max_height(),
            max_fps: default_max_fps(),
            crf: default_crf(),
            codec: VideoCodec::H264,
            strip_audio: false,
            audio_kbps: default_audio_kbps(),
            hw_accel: true,
            ffmpeg_dir: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EncodePlan {
    pub args: Vec<String>,
    pub encoder_used: String,
    pub hw_encoder: Option<&'static str>,
    pub target_width: u32,
    pub target_height: u32,
}

const HW_H264_ORDER: &[&str] = &[
    "h264_nvenc",
    "h264_qsv",
    "h264_amf",
    "h264_mf",
    "h264_videotoolbox",
    "h264_vaapi",
];

pub fn pick_hw_h264_encoder(hw: &HwAccelStatus) -> Option<&'static str> {
    if !hw.available {
        return None;
    }
    HW_H264_ORDER
        .iter()
        .find(|cand| hw.encoders.iter().any(|have| have == *cand))
        .copied()
}

/// Computes the bounding box `(cap_w, cap_h)` for a given `max_height`, preserving portrait orientation.
pub fn bounding_box_for_max_height(src_w: u32, src_h: u32, max_height: u32) -> Option<(u32, u32)> {
    if max_height == 0 {
        return None;
    }
    // 16:9 standard bounding box (e.g. 1080 -> 1920x1080, 720 -> 1280x720)
    let long_edge = ((u64::from(max_height) * 16 + 4) / 9) as u32;
    let long_even = (long_edge & !1).max(2);
    let short_even = (max_height & !1).max(2);
    if src_h > src_w {
        Some((short_even, long_even))
    } else {
        Some((long_even, short_even))
    }
}

/// Predicts output even dimensions without ever upscaling smaller videos.
pub fn compute_scaled_dimensions(src_w: u32, src_h: u32, max_height: u32) -> (u32, u32) {
    let w = src_w.max(2);
    let h = src_h.max(2);
    let Some((cap_w, cap_h)) = bounding_box_for_max_height(w, h, max_height) else {
        return ((w & !1).max(2), (h & !1).max(2));
    };
    if w <= cap_w && h <= cap_h {
        return ((w & !1).max(2), (h & !1).max(2));
    }
    let scale = (cap_w as f64 / w as f64).min(cap_h as f64 / h as f64);
    let out_w = (((w as f64 * scale).floor() as u32) & !1).max(2);
    let out_h = (((h as f64 * scale).floor() as u32) & !1).max(2);
    (out_w, out_h)
}

/// Non-upscaling, aspect-preserving, even-dimension FFmpeg scale filter.
/// Fixes upstream `dropshrink` bug where `scale=w={cap}:h={cap}` upscaled smaller inputs.
pub fn scale_filter_no_upscale(cap_w: u32, cap_h: u32) -> String {
    format!(
        "scale=w='min({cap_w},iw)':h='min({cap_h},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2"
    )
}

fn openh264_target_kbps(out_w: u32, out_h: u32, crf: u8) -> u32 {
    let pixels = u64::from(out_w) * u64::from(out_h);
    let base_kbps: f64 = if pixels >= 1920 * 1080 {
        5000.0
    } else if pixels >= 1280 * 720 {
        2800.0
    } else {
        1400.0
    };
    // Adjust smoothly around crf=24
    let delta = 24.0 - f64::from(crf.clamp(18, 36));
    let factor = (2.0_f64).powf(delta / 6.0);
    (base_kbps * factor).clamp(500.0, 12_000.0).round() as u32
}

fn append_hw_h264_flags(args: &mut Vec<String>, encoder: &'static str, crf: u8, out_w: u32, out_h: u32) {
    let q = crf.clamp(18, 36);
    match encoder {
        "h264_nvenc" => args.extend([
            "-c:v".into(),
            "h264_nvenc".into(),
            "-preset".into(),
            "p5".into(),
            "-rc".into(),
            "vbr".into(),
            "-cq".into(),
            q.to_string(),
            "-b:v".into(),
            "0".into(),
            "-spatial-aq".into(),
            "1".into(),
        ]),
        "h264_qsv" => args.extend([
            "-c:v".into(),
            "h264_qsv".into(),
            "-preset".into(),
            "medium".into(),
            "-global_quality".into(),
            q.to_string(),
        ]),
        "h264_amf" => args.extend([
            "-c:v".into(),
            "h264_amf".into(),
            "-quality".into(),
            "balanced".into(),
            "-rc".into(),
            "cqp".into(),
            "-qp_i".into(),
            q.to_string(),
            "-qp_p".into(),
            q.to_string(),
        ]),
        "h264_mf" => {
            let kbps = openh264_target_kbps(out_w, out_h, q);
            args.extend([
                "-c:v".into(),
                "h264_mf".into(),
                "-rate_control".into(),
                "quality".into(),
                "-b:v".into(),
                format!("{kbps}k"),
            ]);
        }
        "h264_videotoolbox" => {
            // VideoToolbox q:v is 1..100 (higher = better quality)
            let vt_q = (100u32.saturating_sub(u32::from(q).saturating_mul(2))).clamp(35, 80);
            args.extend([
                "-c:v".into(),
                "h264_videotoolbox".into(),
                "-q:v".into(),
                vt_q.to_string(),
            ]);
        }
        "h264_vaapi" => args.extend([
            "-c:v".into(),
            "h264_vaapi".into(),
            "-qp".into(),
            q.to_string(),
        ]),
        _ => {}
    }

    if !encoder.ends_with("vaapi") {
        args.extend(["-pix_fmt".into(), "yuv420p".into()]);
    }
}

pub fn build_encode_plan(
    cfg: &VideoJobConfig,
    status: &FfmpegStatus,
    info: &VideoMediaInfo,
    input: &Path,
    output: &Path,
) -> Result<EncodePlan, OptError> {
    let crf = cfg.crf.clamp(18, 38);
    let (target_width, target_height) =
        compute_scaled_dimensions(info.width, info.height, cfg.max_height);

    let hw_encoder = if cfg.hw_accel && cfg.codec == VideoCodec::H264 {
        pick_hw_h264_encoder(&status.hw_accel)
    } else {
        None
    };

    let vaapi = hw_encoder == Some("h264_vaapi");
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-y".into(),
    ];

    if vaapi {
        args.extend(["-vaapi_device".into(), "/dev/dri/renderD128".into()]);
    }

    // Restrict FFmpeg input protocol to local files & progress pipe (offline contract).
    args.extend([
        "-protocol_whitelist".into(),
        "file,pipe".into(),
        "-i".into(),
        safe_ffmpeg_local_path(input),
        // Uppercase `V` selects primary video stream excluding attached cover-art (`attached_pic`).
        "-map".into(),
        "0:V:0".into(),
    ]);

    if !cfg.strip_audio && info.has_audio {
        args.extend(["-map".into(), "0:a:0?".into()]);
    }

    // Build video filter chain
    let mut filters = Vec::new();
    if cfg.max_fps > 0 && info.fps > (cfg.max_fps as f32 + 1.0) {
        filters.push(format!("fps={}", cfg.max_fps));
    }
    if let Some((cap_w, cap_h)) = bounding_box_for_max_height(info.width, info.height, cfg.max_height)
    {
        filters.push(scale_filter_no_upscale(cap_w, cap_h));
    } else if !info.width.is_multiple_of(2) || !info.height.is_multiple_of(2) {
        filters.push("scale=trunc(iw/2)*2:trunc(ih/2)*2".into());
    }
    if vaapi {
        filters.push("format=nv12".into());
        filters.push("hwupload=extra_hw_frames=8".into());
    }
    if !filters.is_empty() {
        args.extend(["-vf".into(), filters.join(",")]);
    }

    let encoder_used: String;
    match cfg.codec {
        VideoCodec::Vp9 => {
            if !status.has_vp9 {
                return Err(OptError::Video(
                    "Detected FFmpeg build does not support libvpx-vp9; switch codec to H.264 MP4."
                        .to_string(),
                ));
            }
            let vp9_crf = crf.clamp(22, 42);
            args.extend([
                "-c:v".into(),
                "libvpx-vp9".into(),
                "-crf".into(),
                vp9_crf.to_string(),
                "-b:v".into(),
                "0".into(),
                "-deadline".into(),
                "good".into(),
                "-cpu-used".into(),
                "4".into(),
                "-row-mt".into(),
                "1".into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ]);
            encoder_used = "libvpx-vp9".to_string();
        }
        VideoCodec::H264 => {
            if let Some(hw) = hw_encoder {
                append_hw_h264_flags(&mut args, hw, crf, target_width, target_height);
                encoder_used = hw.to_string();
            } else if status.has_x264 {
                args.extend([
                    "-c:v".into(),
                    "libx264".into(),
                    "-preset".into(),
                    "medium".into(),
                    "-crf".into(),
                    crf.to_string(),
                    "-pix_fmt".into(),
                    "yuv420p".into(),
                ]);
                encoder_used = "libx264".to_string();
            } else if status.has_openh264 {
                let kbps = openh264_target_kbps(target_width, target_height, crf);
                args.extend([
                    "-c:v".into(),
                    "libopenh264".into(),
                    "-b:v".into(),
                    format!("{kbps}k"),
                    "-maxrate".into(),
                    format!("{}k", kbps.saturating_mul(3) / 2),
                    "-bufsize".into(),
                    format!("{}k", kbps.saturating_mul(2)),
                    "-pix_fmt".into(),
                    "yuv420p".into(),
                ]);
                encoder_used = "libopenh264".to_string();
            } else {
                return Err(OptError::Video(
                    "Detected FFmpeg build has no available H.264 encoder (libx264, libopenh264, or hardware H.264).".to_string(),
                ));
            }
        }
    }

    // Reset HDR VUI tags to SDR BT.709 when converting 10-bit/HDR sources to 8-bit yuv420p
    // so re-probing does not falsely report the transcoded output as HDR.
    if info.is_hdr_or_10bit {
        args.extend([
            "-color_primaries".into(),
            "bt709".into(),
            "-color_trc".into(),
            "bt709".into(),
            "-colorspace".into(),
            "bt709".into(),
        ]);
    }

    // Audio policy
    if cfg.strip_audio || !info.has_audio {
        args.push("-an".into());
    } else {
        let kbps = cfg.audio_kbps.clamp(48, 320);
        match cfg.codec {
            VideoCodec::Vp9 => {
                if status.has_opus {
                    args.extend([
                        "-c:a".into(),
                        "libopus".into(),
                        "-b:a".into(),
                        format!("{kbps}k"),
                    ]);
                } else {
                    args.push("-an".into());
                }
            }
            VideoCodec::H264 => {
                if status.has_aac {
                    args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), format!("{kbps}k")]);
                } else {
                    args.extend(["-c:a".into(), "copy".into()]);
                }
            }
        }
    }

    // Container faststart + ALPHA Video Optimizer cross-repo metadata stamp
    args.extend([
        "-metadata".into(),
        format!("comment={ALPHA_VIDEO_STAMP}"),
    ]);
    if cfg.codec == VideoCodec::H264 {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }

    args.extend([
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-f".into(),
        cfg.codec.container_ext().into(),
        "-protocol_whitelist".into(),
        "file,pipe".into(),
        safe_ffmpeg_local_path(output),
    ]);

    Ok(EncodePlan {
        args,
        encoder_used,
        hw_encoder,
        target_width,
        target_height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_status(has_x264: bool, has_openh264: bool, has_vp9: bool) -> FfmpegStatus {
        FfmpegStatus {
            ffmpeg_path: Some("ffmpeg".into()),
            ffprobe_path: Some("ffprobe".into()),
            version: Some("7.1".into()),
            source: "system".into(),
            has_x264,
            has_openh264,
            has_vp9,
            has_aac: true,
            has_opus: true,
            hw_accel: HwAccelStatus::default(),
        }
    }

    #[test]
    fn bug_no_upscale_720p_to_1080p() {
        let (w, h) = compute_scaled_dimensions(1280, 720, 1080);
        assert_eq!((w, h), (1280, 720));
        let filter = scale_filter_no_upscale(1920, 1080);
        assert!(filter.contains("min(1920,iw)"));
        assert!(filter.contains("min(1080,ih)"));
        assert!(filter.contains("force_divisible_by=2"));
    }

    #[test]
    fn downscales_4k_landscape_and_portrait_to_even_1080p() {
        assert_eq!(compute_scaled_dimensions(3840, 2160, 1080), (1920, 1080));
        assert_eq!(compute_scaled_dimensions(2160, 3840, 1080), (1080, 1920));
        assert_eq!(compute_scaled_dimensions(3840, 2160, 720), (1280, 720));
    }

    #[test]
    fn h264_plan_includes_faststart_yuv420p_and_alpha_stamp() {
        let cfg = VideoJobConfig::default();
        let status = mock_status(true, false, true);
        let info = VideoMediaInfo {
            width: 3840,
            height: 2160,
            duration_secs: 20.0,
            fps: 60.0,
            has_audio: true,
            ..Default::default()
        };
        let plan = build_encode_plan(&cfg, &status, &info, Path::new("in.mp4"), Path::new("out.mp4"))
            .expect("plan ok");
        assert_eq!(plan.encoder_used, "libx264");
        assert_eq!((plan.target_width, plan.target_height), (1920, 1080));
        assert!(plan.args.iter().any(|a| a == "+faststart"));
        assert!(plan.args.iter().any(|a| a == "yuv420p"));
        assert!(plan.args.iter().any(|a| a == "comment=alphaVideoOptimizer/1"));
        assert!(plan.args.iter().any(|a| a.contains("fps=30")));
        assert!(plan.args.iter().any(|a| a == "0:V:0"));
        assert!(plan.args.iter().any(|a| a == "file,pipe"));
    }

    #[test]
    fn lgpl_fallback_uses_libopenh264_when_x264_absent() {
        let cfg = VideoJobConfig {
            strip_audio: true,
            ..Default::default()
        };
        let status = mock_status(false, true, true);
        let info = VideoMediaInfo {
            width: 1920,
            height: 1080,
            duration_secs: 10.0,
            fps: 30.0,
            has_audio: true,
            ..Default::default()
        };
        let plan = build_encode_plan(&cfg, &status, &info, Path::new("in.mov"), Path::new("out.mp4"))
            .expect("plan ok");
        assert_eq!(plan.encoder_used, "libopenh264");
        assert!(plan.args.iter().any(|a| a == "-an"));
        assert!(plan.args.iter().any(|a| a == "comment=alphaVideoOptimizer/1"));
    }

    #[test]
    fn escapes_output_path_restricts_output_protocol_and_tags_hdr_as_bt709() {
        let cfg = VideoJobConfig::default();
        let status = mock_status(true, false, true);
        let info = VideoMediaInfo {
            width: 1920,
            height: 1080,
            duration_secs: 5.0,
            fps: 30.0,
            is_hdr_or_10bit: true,
            ..Default::default()
        };
        let plan = build_encode_plan(
            &cfg,
            &status,
            &info,
            Path::new("-in.mp4"),
            Path::new("-renders/out.mp4"),
        )
        .expect("plan ok");
        assert_eq!(plan.args.last().map(String::as_str), Some("./-renders/out.mp4"));
        assert!(plan.args.windows(2).any(|w| w == ["-f", "mp4"]));
        assert!(plan.args.windows(2).any(|w| w == ["-color_trc", "bt709"]));
        assert!(plan.args.windows(2).any(|w| w == ["-color_primaries", "bt709"]));
        assert!(plan.args.windows(2).any(|w| w == ["-colorspace", "bt709"]));
        let wl_count = plan.args.iter().filter(|a| a.as_str() == "-protocol_whitelist").count();
        assert_eq!(wl_count, 2, "must apply protocol_whitelist to both input and output");

        let url_plan = build_encode_plan(
            &cfg,
            &status,
            &info,
            Path::new("in.mp4"),
            Path::new("http://127.0.0.1:9/x/out.mp4"),
        )
        .expect("plan ok");
        assert_eq!(
            url_plan.args.last().map(String::as_str),
            Some("./http://127.0.0.1:9/x/out.mp4")
        );
    }
}
