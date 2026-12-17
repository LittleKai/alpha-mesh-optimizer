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
    /// Optional target output file size in MiB (e.g. `Some(24.0)` for <25 MB web limit).
    /// When set on a video with known duration, computes an ABR+VBV bitrate budget and
    /// automatically caps resolution/audio so the output stays near or below this budget.
    #[serde(default)]
    pub target_size_mb: Option<f64>,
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
            target_size_mb: None,
            hw_accel: true,
            ffmpeg_dir: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetSizePlan {
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub max_height: u32,
    pub max_fps: u32,
}

/// Computes a conservative ABR+VBV bitrate, audio cap, and resolution cap for a target file size (MiB).
pub fn plan_target_size_video(
    target_mb: f64,
    info: &VideoMediaInfo,
    strip_audio: bool,
    requested_audio_kbps: u32,
    user_max_height: u32,
    user_max_fps: u32,
) -> Option<TargetSizePlan> {
    if !target_mb.is_finite() || target_mb < 1.0 || info.duration_secs <= 0.0 {
        return None;
    }
    let clamped_mb = target_mb.clamp(1.0, 2000.0);
    // Reserve ~8% headroom for MP4/WebM container overhead and VBR peak variance.
    let total_kbps = ((clamped_mb * 1_048_576.0 * 8.0) / info.duration_secs / 1000.0) * 0.92;

    let audio_kbps = if strip_audio || !info.has_audio {
        0
    } else {
        let base = if total_kbps < 420.0 {
            64
        } else if total_kbps < 1100.0 {
            96
        } else {
            requested_audio_kbps.clamp(48, 128)
        };
        let src_audio = (info.audio_bitrate_bps / 1000) as u32;
        if src_audio > 0 {
            base.min(src_audio).max(48)
        } else {
            base
        }
    };

    let mut video_kbps = (total_kbps - f64::from(audio_kbps))
        .clamp(120.0, 12_000.0)
        .round() as u32;

    // Never bloat a short or already-compact clip whose source bitrate is already below target budget.
    let src_video_bps = if info.video_bitrate_bps > 0 {
        info.video_bitrate_bps
    } else if info.bitrate_bps > 0 {
        let est_audio = if info.has_audio {
            info.audio_bitrate_bps.max(96_000)
        } else {
            0
        };
        info.bitrate_bps.saturating_sub(est_audio)
    } else {
        0
    };
    if src_video_bps > 0 {
        let src_video_kbps = (src_video_bps as f64 / 1000.0).max(120.0);
        if f64::from(video_kbps) >= src_video_kbps * 0.95 {
            // Source already fits inside target_mb budget -> fall back to normal CRF mode.
            return None;
        }
        video_kbps = video_kbps.min((src_video_kbps * 0.92).round() as u32).max(120);
    }

    let auto_height = if video_kbps < 340 {
        360
    } else if video_kbps < 650 {
        480
    } else if video_kbps < 1050 {
        540
    } else if video_kbps < 2200 {
        720
    } else {
        1080
    };
    let max_height = if user_max_height > 0 {
        user_max_height.min(auto_height)
    } else {
        auto_height
    };

    let auto_fps = if video_kbps < 380 && info.fps > 24.5 {
        24
    } else if info.fps > 31.0 {
        30
    } else {
        0
    };
    let max_fps = match (user_max_fps, auto_fps) {
        (0, a) => a,
        (u, 0) => u,
        (u, a) => u.min(a),
    };

    Some(TargetSizePlan {
        video_kbps,
        audio_kbps,
        max_height,
        max_fps,
    })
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
    // 16:9 standard bounding box (e.g. 1080 -> 1920x1080, 720 -> 1280x720, 480 -> 854x480)
    let long_edge = (u64::from(max_height) * 16).div_ceil(9) as u32;
    let long_even = ((long_edge + 1) & !1).max(2);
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

fn openh264_target_kbps(
    out_w: u32,
    out_h: u32,
    crf: u8,
    info: &VideoMediaInfo,
    max_fps: u32,
) -> u32 {
    let pixels = u64::from(out_w) * u64::from(out_h);
    let base_kbps: f64 = if pixels >= 1920 * 1080 {
        4500.0
    } else if pixels >= 1280 * 720 {
        2400.0
    } else if pixels >= 960 * 540 {
        1500.0
    } else if pixels >= 854 * 480 {
        1100.0
    } else {
        700.0
    };

    // Scale for effective frame rate (e.g. 12 fps slideshows/animations need far fewer bits).
    let eff_fps = if info.fps > 0.0 {
        let f = f64::from(info.fps);
        if max_fps > 0 && f > f64::from(max_fps) {
            f64::from(max_fps)
        } else {
            f
        }
    } else {
        30.0
    };
    let fps_factor = (eff_fps / 30.0).powf(0.65).clamp(0.45, 1.5);

    // Adjust smoothly around crf=24
    let clamped_crf = crf.clamp(18, 38);
    let delta = 24.0 - f64::from(clamped_crf);
    let crf_factor = (2.0_f64).powf(delta / 6.0);
    let mut target_kbps = base_kbps * fps_factor * crf_factor;

    // Never inflate an already-compressed low-bitrate source above its scaled bitrate budget.
    let src_video_bps = if info.video_bitrate_bps > 0 {
        info.video_bitrate_bps
    } else if info.bitrate_bps > 0 {
        let est_audio = if info.has_audio {
            info.audio_bitrate_bps.max(96_000)
        } else {
            0
        };
        info.bitrate_bps.saturating_sub(est_audio)
    } else {
        0
    };
    if src_video_bps > 0 && info.width > 0 && info.height > 0 {
        let src_pixels = (u64::from(info.width) * u64::from(info.height)).max(1) as f64;
        let px_ratio = (pixels as f64 / src_pixels).clamp(0.12, 1.0);
        let crf_cap_mult = if clamped_crf >= 30 {
            0.72
        } else if clamped_crf >= 26 {
            0.85
        } else if clamped_crf >= 23 {
            0.95
        } else {
            1.05
        };
        let cap_kbps = (src_video_bps as f64 / 1000.0) * px_ratio.powf(0.75) * crf_cap_mult;
        target_kbps = target_kbps.min(cap_kbps);
    }

    target_kbps.clamp(180.0, 12_000.0).round() as u32
}

fn append_hw_h264_flags(
    args: &mut Vec<String>,
    encoder: &'static str,
    crf: u8,
    target_kbps: Option<u32>,
) {
    let q = crf.clamp(18, 38);
    if let Some(kbps) = target_kbps {
        let max_kbps = (kbps.saturating_mul(135) / 100).max(kbps + 60);
        let buf_kbps = kbps.saturating_mul(2);
        match encoder {
            "h264_nvenc" => args.extend([
                "-c:v".into(),
                "h264_nvenc".into(),
                "-preset".into(),
                "p5".into(),
                "-rc".into(),
                "vbr".into(),
                "-b:v".into(),
                format!("{kbps}k"),
                "-maxrate".into(),
                format!("{max_kbps}k"),
                "-bufsize".into(),
                format!("{buf_kbps}k"),
            ]),
            "h264_qsv" => args.extend([
                "-c:v".into(),
                "h264_qsv".into(),
                "-preset".into(),
                "medium".into(),
                "-b:v".into(),
                format!("{kbps}k"),
                "-maxrate".into(),
                format!("{max_kbps}k"),
                "-bufsize".into(),
                format!("{buf_kbps}k"),
            ]),
            "h264_amf" => args.extend([
                "-c:v".into(),
                "h264_amf".into(),
                "-quality".into(),
                "balanced".into(),
                "-rc".into(),
                "vbr_peak".into(),
                "-b:v".into(),
                format!("{kbps}k"),
                "-maxrate".into(),
                format!("{max_kbps}k"),
                "-bufsize".into(),
                format!("{buf_kbps}k"),
            ]),
            "h264_mf" => args.extend([
                "-c:v".into(),
                "h264_mf".into(),
                "-hw_encoding".into(),
                "1".into(),
                "-rate_control".into(),
                "pc_vbr".into(),
                "-b:v".into(),
                format!("{kbps}k"),
                "-maxrate".into(),
                format!("{max_kbps}k"),
            ]),
            "h264_videotoolbox" => args.extend([
                "-c:v".into(),
                "h264_videotoolbox".into(),
                "-b:v".into(),
                format!("{kbps}k"),
                "-maxrate".into(),
                format!("{max_kbps}k"),
            ]),
            "h264_vaapi" => args.extend([
                "-c:v".into(),
                "h264_vaapi".into(),
                "-b:v".into(),
                format!("{kbps}k"),
                "-maxrate".into(),
                format!("{max_kbps}k"),
            ]),
            _ => {}
        }
        if !encoder.ends_with("vaapi") {
            args.extend(["-pix_fmt".into(), "yuv420p".into()]);
        }
        return;
    }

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
            // Media Foundation quality mode uses `-quality` (0..100, higher = better) and ignores `-b:v`.
            // Enforce `-hw_encoding 1` so runtime never silently falls back to software Constrained Baseline.
            let mf_q = (100u32.saturating_sub((u32::from(q).saturating_sub(14)).saturating_mul(3)))
                .clamp(25, 92);
            args.extend([
                "-c:v".into(),
                "h264_mf".into(),
                "-hw_encoding".into(),
                "1".into(),
                "-rate_control".into(),
                "quality".into(),
                "-quality".into(),
                mf_q.to_string(),
            ]);
        }
        "h264_videotoolbox" => {
            // VideoToolbox q:v is 1..100 (higher = better quality)
            let vt_q = (100u32.saturating_sub(u32::from(q).saturating_mul(2))).clamp(24, 80);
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
    let target_plan = cfg.target_size_mb.and_then(|mb| {
        plan_target_size_video(
            mb,
            info,
            cfg.strip_audio,
            cfg.audio_kbps,
            cfg.max_height,
            cfg.max_fps,
        )
    });
    let effective_max_height = target_plan.map_or(cfg.max_height, |p| p.max_height);
    let effective_max_fps = target_plan.map_or(cfg.max_fps, |p| p.max_fps);
    let target_video_kbps = target_plan.map(|p| p.video_kbps);

    let (target_width, target_height) =
        compute_scaled_dimensions(info.width, info.height, effective_max_height);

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
    if effective_max_fps > 0 && info.fps > (effective_max_fps as f32 + 1.0) {
        filters.push(format!("fps={effective_max_fps}"));
    }
    if let Some((cap_w, cap_h)) =
        bounding_box_for_max_height(info.width, info.height, effective_max_height)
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
            args.extend(["-c:v".into(), "libvpx-vp9".into()]);
            if let Some(kbps) = target_video_kbps {
                let max_kbps = (kbps.saturating_mul(135) / 100).max(kbps + 60);
                args.extend([
                    "-b:v".into(),
                    format!("{kbps}k"),
                    "-maxrate".into(),
                    format!("{max_kbps}k"),
                    "-bufsize".into(),
                    format!("{}k", kbps.saturating_mul(2)),
                ]);
            } else {
                args.extend(["-crf".into(), vp9_crf.to_string(), "-b:v".into(), "0".into()]);
            }
            args.extend([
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
                append_hw_h264_flags(&mut args, hw, crf, target_video_kbps);
                encoder_used = hw.to_string();
            } else if status.has_x264 {
                args.extend([
                    "-c:v".into(),
                    "libx264".into(),
                    "-preset".into(),
                    "medium".into(),
                ]);
                if let Some(kbps) = target_video_kbps {
                    let max_kbps = (kbps.saturating_mul(135) / 100).max(kbps + 60);
                    args.extend([
                        "-b:v".into(),
                        format!("{kbps}k"),
                        "-maxrate".into(),
                        format!("{max_kbps}k"),
                        "-bufsize".into(),
                        format!("{}k", kbps.saturating_mul(2)),
                    ]);
                } else {
                    args.extend(["-crf".into(), crf.to_string()]);
                }
                args.extend(["-pix_fmt".into(), "yuv420p".into()]);
                encoder_used = "libx264".to_string();
            } else if status.has_openh264 {
                let kbps = target_video_kbps.unwrap_or_else(|| {
                    openh264_target_kbps(
                        target_width,
                        target_height,
                        crf,
                        info,
                        effective_max_fps,
                    )
                });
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

    // Audio policy: never inflate compact AAC audio bitrate above source.
    if cfg.strip_audio || !info.has_audio {
        args.push("-an".into());
    } else {
        let kbps = target_plan
            .map(|p| p.audio_kbps)
            .filter(|&a| a > 0)
            .unwrap_or(cfg.audio_kbps)
            .clamp(48, 320);
        let src_audio_kbps = (info.audio_bitrate_bps / 1000) as u32;
        let target_audio_kbps = if src_audio_kbps > 0 {
            kbps.min(src_audio_kbps).max(48)
        } else {
            kbps
        };
        match cfg.codec {
            VideoCodec::Vp9 => {
                if status.has_opus {
                    args.extend([
                        "-c:a".into(),
                        "libopus".into(),
                        "-b:a".into(),
                        format!("{target_audio_kbps}k"),
                    ]);
                } else {
                    args.push("-an".into());
                }
            }
            VideoCodec::H264 => {
                let src_is_aac = info
                    .audio_codec
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case("aac"));
                let can_copy_aac = src_is_aac && src_audio_kbps > 0 && src_audio_kbps <= kbps;
                if can_copy_aac || !status.has_aac {
                    args.extend(["-c:a".into(), "copy".into()]);
                } else {
                    args.extend([
                        "-c:a".into(),
                        "aac".into(),
                        "-b:a".into(),
                        format!("{target_audio_kbps}k"),
                    ]);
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

    #[test]
    fn downscales_to_540p_480p_and_360p_without_upscaling() {
        assert_eq!(bounding_box_for_max_height(1280, 720, 480), Some((854, 480)));
        assert_eq!(compute_scaled_dimensions(1280, 720, 540), (960, 540));
        assert_eq!(compute_scaled_dimensions(1280, 720, 480), (852, 480));
        assert_eq!(compute_scaled_dimensions(1280, 720, 360), (640, 360));
        assert_eq!(compute_scaled_dimensions(640, 360, 480), (640, 360));
    }

    #[test]
    fn bug_8_h264_mf_enforces_hw_encoding_and_quality_flag() {
        let mut status = mock_status(true, true, true);
        status.hw_accel = HwAccelStatus {
            available: true,
            encoders: vec!["h264_mf".into()],
            vendor: Some("windows_mf".into()),
        };
        let cfg = VideoJobConfig {
            crf: 28,
            ..Default::default()
        };
        let info = VideoMediaInfo {
            width: 1280,
            height: 720,
            duration_secs: 60.0,
            fps: 30.0,
            ..Default::default()
        };
        let plan = build_encode_plan(&cfg, &status, &info, Path::new("in.mp4"), Path::new("out.mp4"))
            .expect("plan ok");
        assert_eq!(plan.encoder_used, "h264_mf");
        assert!(plan.args.windows(2).any(|w| w == ["-hw_encoding", "1"]));
        assert!(plan.args.windows(2).any(|w| w == ["-rate_control", "quality"]));
        assert!(plan.args.iter().any(|a| a == "-quality"));
        assert!(!plan.args.iter().any(|a| a == "-b:v"));
    }

    #[test]
    fn bug_8_openh264_respects_source_bitrate_fps_and_low_resolutions() {
        let status = mock_status(false, true, true);
        let info = VideoMediaInfo {
            width: 1280,
            height: 720,
            duration_secs: 903.0,
            fps: 12.0,
            bitrate_bps: 820_273,
            video_bitrate_bps: 720_845,
            has_audio: true,
            audio_codec: Some("aac".into()),
            audio_bitrate_bps: 96_163,
            ..Default::default()
        };

        // 720p CRF 28 on a 721 kbps 12fps source must stay below source video bitrate.
        let cfg_720 = VideoJobConfig {
            max_height: 720,
            crf: 28,
            hw_accel: false,
            ..Default::default()
        };
        let plan_720 =
            build_encode_plan(&cfg_720, &status, &info, Path::new("in.mp4"), Path::new("out.mp4"))
                .expect("plan 720 ok");
        assert_eq!(plan_720.encoder_used, "libopenh264");
        let bv_720 = plan_720
            .args
            .windows(2)
            .find(|w| w[0] == "-b:v")
            .and_then(|w| w[1].strip_suffix('k'))
            .and_then(|s| s.parse::<u32>().ok())
            .expect("-b:v present");
        assert!(
            bv_720 < 720,
            "openh264 target {bv_720}k must not inflate a 721 kbps 12fps 720p source"
        );

        // 480p CRF 28 must allocate even fewer bits than 720p CRF 28.
        let cfg_480 = VideoJobConfig {
            max_height: 480,
            crf: 28,
            hw_accel: false,
            ..Default::default()
        };
        let plan_480 =
            build_encode_plan(&cfg_480, &status, &info, Path::new("in.mp4"), Path::new("out.mp4"))
                .expect("plan 480 ok");
        let bv_480 = plan_480
            .args
            .windows(2)
            .find(|w| w[0] == "-b:v")
            .and_then(|w| w[1].strip_suffix('k'))
            .and_then(|s| s.parse::<u32>().ok())
            .expect("-b:v present");
        assert!(bv_480 < bv_720 && bv_480 <= 450, "480p bitrate {bv_480}k should shrink substantially");
    }

    #[test]
    fn bug_8_audio_never_upscales_compact_aac_bitrate() {
        let status = mock_status(true, false, true);
        let info = VideoMediaInfo {
            width: 1280,
            height: 720,
            duration_secs: 903.0,
            fps: 12.0,
            has_audio: true,
            audio_codec: Some("aac".into()),
            audio_bitrate_bps: 96_163,
            ..Default::default()
        };
        let cfg = VideoJobConfig {
            audio_kbps: 128,
            hw_accel: false,
            ..Default::default()
        };
        let plan = build_encode_plan(&cfg, &status, &info, Path::new("in.mp4"), Path::new("out.mp4"))
            .expect("plan ok");
        assert!(
            plan.args.windows(2).any(|w| w == ["-c:a", "copy"]),
            "96 kbps AAC source must be stream-copied instead of re-encoded up to 128k"
        );

        // Non-AAC 96 kbps audio re-encoded to AAC must stay capped at <= 96k, not inflated to 128k.
        let mp3_info = VideoMediaInfo {
            audio_codec: Some("mp3".into()),
            ..info
        };
        let mp3_plan =
            build_encode_plan(&cfg, &status, &mp3_info, Path::new("in.mp4"), Path::new("out.mp4"))
                .expect("mp3 plan ok");
        assert!(mp3_plan.args.windows(2).any(|w| w == ["-b:a", "96k"]));
    }

    #[test]
    fn target_size_mb_computes_bitrate_and_downscales_long_video_for_web() {
        let status = mock_status(true, false, true);
        let info = VideoMediaInfo {
            width: 1280,
            height: 720,
            duration_secs: 900.0, // 15 min clip -> 24 MB target needs ~140-200 kbps video
            fps: 12.0,
            has_audio: true,
            audio_codec: Some("aac".into()),
            audio_bitrate_bps: 96_000,
            ..Default::default()
        };
        let cfg = VideoJobConfig {
            max_height: 1080,
            target_size_mb: Some(24.0),
            hw_accel: false,
            ..Default::default()
        };
        let plan = build_encode_plan(&cfg, &status, &info, Path::new("in.mp4"), Path::new("out.mp4"))
            .expect("target size plan ok");
        assert_eq!(plan.encoder_used, "libx264");
        assert_eq!((plan.target_width, plan.target_height), (640, 360));
        assert!(plan.args.windows(2).any(|w| w[0] == "-b:v" && w[1].ends_with('k')));
        assert!(plan.args.windows(2).any(|w| w[0] == "-maxrate"));
        assert!(plan.args.windows(2).any(|w| w == ["-b:a", "64k"]));
    }

    #[test]
    fn target_size_mb_falls_back_to_crf_when_short_clip_already_fits_budget() {
        let status = mock_status(true, false, true);
        let info = VideoMediaInfo {
            width: 1280,
            height: 720,
            duration_secs: 10.0, // 10s @ 2.4 Mbps (~3 MB) already far under 24 MB target
            fps: 30.0,
            bitrate_bps: 2_500_000,
            video_bitrate_bps: 2_400_000,
            has_audio: true,
            audio_codec: Some("aac".into()),
            audio_bitrate_bps: 96_000,
            ..Default::default()
        };
        let cfg = VideoJobConfig {
            max_height: 1080,
            crf: 28,
            target_size_mb: Some(24.0),
            hw_accel: false,
            ..Default::default()
        };
        assert!(plan_target_size_video(24.0, &info, false, 128, 1080, 30).is_none());
        let plan = build_encode_plan(&cfg, &status, &info, Path::new("in.mp4"), Path::new("out.mp4"))
            .expect("fallback plan ok");
        assert!(
            plan.args.windows(2).any(|w| w == ["-crf", "28"]),
            "short clip already under 24 MB must fall back to CRF instead of inflating to 12 Mbps"
        );
        assert!(!plan.args.iter().any(|a| a == "-b:v"));
    }
}
