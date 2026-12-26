//! WebGL2-safe FFmpeg encoding argument planner (H.264/MP4 & VP9/WebM).
//!
//! Patterns inspired by `SamRonin/dropshrink` (MIT, f750046cf703), with upstream
//! upscale bug fixed (`min(cap, iw)` / `min(cap, ih)`), LGPL `libopenh264` CPU
//! fallback added, and `alphaVideoOptimizer/1` metadata stamp enforced.

use crate::types::OptError;
use crate::video::detect::{AmfQvbrPolarity, FfmpegStatus, HwAccelStatus, HwEncoderProfile};
use crate::video::probe::{safe_ffmpeg_local_path, VideoMediaInfo};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const ALPHA_VIDEO_STAMP: &str = "alphaVideoOptimizer/1";
/// Below this source video bitrate (1.5 Mbps), CPU `libx264` outperforms HW CRF/QVBR
/// by 30–60% on size/quality; paired with a pixel-rate cap to avoid stalling 4K60 clips.
pub const LOW_BITRATE_CPU_ROUTE_MAX_BPS: u64 = 1_500_000;
pub const LOW_BITRATE_CPU_ROUTE_MAX_PIXEL_RATE: u64 = 1920 * 1080 * 30;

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSizePlan {
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub feasibility_warning: Option<String>,
}

/// Computes a conservative ABR+VBV bitrate, audio cap (<= 18% budget), and resolution cap for a target file size (MiB).
pub fn plan_target_size_video(
    target_mb: f64,
    info: &VideoMediaInfo,
    strip_audio: bool,
    requested_audio_kbps: u32,
    user_max_height: u32,
    user_max_fps: u32,
) -> Option<TargetSizePlan> {
    plan_target_size_video_detailed(
        target_mb,
        info,
        0,
        strip_audio,
        requested_audio_kbps,
        user_max_height,
        user_max_fps,
        false,
        1.0,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_target_size_video_detailed(
    target_mb: f64,
    info: &VideoMediaInfo,
    file_bytes: u64,
    strip_audio: bool,
    requested_audio_kbps: u32,
    user_max_height: u32,
    user_max_fps: u32,
    use_two_pass: bool,
    bitrate_scale: f64,
) -> Option<TargetSizePlan> {
    if !target_mb.is_finite() || target_mb < 1.0 || info.duration_secs <= 0.0 {
        return None;
    }
    let clamped_mb = target_mb.clamp(1.0, 2000.0);
    // Reserve mux overhead headroom: 3% for deterministic 2-pass, 8% for 1-pass ABR.
    let margin = if use_two_pass { 0.97 } else { 0.92 };
    let scale = bitrate_scale.clamp(0.50, 1.0);
    let total_kbps = ((clamped_mb * 1_048_576.0 * 8.0) / info.duration_secs / 1000.0) * margin * scale;

    // Clamp audio strictly <= 18% of total bitrate budget so long/tight target-MB jobs never overshoot.
    let audio_kbps = if strip_audio || !info.has_audio {
        0
    } else {
        let budget_cap = (total_kbps * 0.18).floor() as u32;
        let tier_cap = if total_kbps < 420.0 {
            64
        } else if total_kbps < 1100.0 {
            96
        } else {
            requested_audio_kbps.clamp(32, 128)
        };
        let base = tier_cap.min(budget_cap.max(32)).clamp(32, 128);
        let src_audio = (info.audio_bitrate_bps / 1000) as u32;
        if src_audio > 0 {
            base.min(src_audio).max(32)
        } else {
            base
        }
    };

    let raw_video_kbps = total_kbps - f64::from(audio_kbps);
    let feasibility_warning = if raw_video_kbps < 80.0 {
        Some(format!(
            "Target {:.1} MB over {:.0}s leaves only {:.0} kbps for video (clamped to 64 kbps floor); output may slightly exceed target or lose clarity.",
            clamped_mb,
            info.duration_secs,
            raw_video_kbps.max(0.0)
        ))
    } else {
        None
    };

    let mut video_kbps = raw_video_kbps.clamp(64.0, 12_000.0).round() as u32;

    // Never bloat a short or already-compact clip whose source bitrate is already below target budget.
    let src_video_bps = info.effective_video_bitrate_bps(file_bytes);
    if src_video_bps > 0 {
        let src_video_kbps = (src_video_bps as f64 / 1000.0).max(64.0);
        if f64::from(video_kbps) >= src_video_kbps * 0.95 {
            // Source already fits inside target_mb budget -> fall back to CRF or stream-copy remux.
            return None;
        }
        video_kbps = video_kbps
            .min((src_video_kbps * 0.92).round() as u32)
            .max(64);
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
        feasibility_warning,
    })
}

#[derive(Debug, Clone)]
pub struct EncodePlan {
    pub args: Vec<String>,
    /// Optional Pass-1 FFmpeg arguments for deterministic 2-pass (`libx264` / `libvpx-vp9`).
    pub pass1_args: Option<Vec<String>>,
    /// Base `-passlogfile` prefix when `pass1_args` is populated.
    pub passlog_prefix: Option<PathBuf>,
    pub encoder_used: String,
    pub hw_encoder: Option<&'static str>,
    pub is_stream_copy: bool,
    pub target_width: u32,
    pub target_height: u32,
    pub target_video_kbps: Option<u32>,
    pub notes: Vec<String>,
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

pub fn effective_fps(info: &VideoMediaInfo, max_fps: u32) -> f64 {
    if info.fps > 0.0 && info.fps.is_finite() {
        let f = f64::from(info.fps);
        if max_fps > 0 && f > f64::from(max_fps) {
            f64::from(max_fps)
        } else {
            f
        }
    } else if max_fps > 0 {
        f64::from(max_fps)
    } else {
        30.0
    }
}

/// 2-second keyframe interval clamped to `12..=120` frames for smooth WebGL2 seeking
/// without VideoToolbox's 12-frame bloat or libx264's 250-frame (20.8s @ 12fps) lag.
pub fn compute_gop_size(eff_fps: f64) -> u32 {
    ((eff_fps * 2.0).round() as u32).clamp(12, 120)
}

/// Maps x264-style CRF (`18..=38`, lower = higher quality) to AMD AMF `-qvbr_quality_level`
/// using the host-verified driver polarity. Returns `None` if polarity is ambiguous/unknown.
pub fn map_amf_qvbr_level(crf: u8, polarity: AmfQvbrPolarity) -> Option<u32> {
    let q = u32::from(crf.clamp(18, 38));
    match polarity {
        AmfQvbrPolarity::HigherIsLarger => Some(51u32.saturating_sub(q).clamp(13, 33)),
        AmfQvbrPolarity::LowerIsLarger => Some(q),
        AmfQvbrPolarity::Unknown => None,
    }
}

/// Computes a conservative source-derived VBV bitrate ceiling (kbps) in CRF mode so
/// already-compressed sources cannot inflate silently during re-encoding.
pub fn compute_source_vbv_cap_kbps(
    info: &VideoMediaInfo,
    file_bytes: u64,
    out_w: u32,
    out_h: u32,
    eff_fps: f64,
    crf: u8,
) -> Option<u32> {
    let src_video_bps = info.effective_video_bitrate_bps(file_bytes);
    if src_video_bps == 0 || info.width == 0 || info.height == 0 {
        return None;
    }
    let out_px = (u64::from(out_w) * u64::from(out_h)).max(1) as f64;
    let src_px = (u64::from(info.width) * u64::from(info.height)).max(1) as f64;
    let px_ratio = (out_px / src_px).clamp(0.12, 1.0);
    let src_fps = if info.fps > 0.0 && info.fps.is_finite() {
        f64::from(info.fps)
    } else {
        eff_fps.max(1.0)
    };
    let fps_ratio = (eff_fps / src_fps).clamp(0.25, 1.0);
    let clamped_crf = crf.clamp(18, 38);
    let crf_mult = if clamped_crf >= 32 {
        0.68
    } else if clamped_crf >= 28 {
        0.80
    } else if clamped_crf >= 24 {
        0.94
    } else {
        1.12
    };
    let cap = (src_video_bps as f64 / 1000.0) * px_ratio.powf(0.75) * fps_ratio.powf(0.5) * crf_mult;
    Some(cap.clamp(180.0, 25_000.0).round() as u32)
}

/// Returns `true` when an already-compact H.264 stream should route to CPU `libx264`
/// instead of HW CRF/QVBR, while guarding against stalling 4K60 screen recordings on CPU.
pub fn should_auto_route_low_bitrate_to_x264(
    cfg: &VideoJobConfig,
    status: &FfmpegStatus,
    info: &VideoMediaInfo,
    file_bytes: u64,
    out_w: u32,
    out_h: u32,
    eff_fps: f64,
) -> bool {
    if cfg.codec != VideoCodec::H264 || cfg.target_size_mb.is_some() || !status.has_x264 {
        return false;
    }
    let src_video_bps = info.effective_video_bitrate_bps(file_bytes);
    if src_video_bps == 0 || src_video_bps >= LOW_BITRATE_CPU_ROUTE_MAX_BPS {
        return false;
    }
    let pixel_rate =
        u64::from(out_w).saturating_mul(u64::from(out_h)).saturating_mul(eff_fps.round().max(1.0) as u64);
    pixel_rate <= LOW_BITRATE_CPU_ROUTE_MAX_PIXEL_RATE
}

/// Strict WebGL2-safe zero-reencode stream-copy remux gate (P3).
/// Requires MP4/MOV/M4V H.264 8-bit `yuv420p`, progressive, unrotated, fitting target height/fps/MB budget,
/// and compatible AAC (or stripped/absent) audio.
pub fn can_stream_copy_remux(
    cfg: &VideoJobConfig,
    info: &VideoMediaInfo,
    file_bytes: u64,
    target_width: u32,
    target_height: u32,
) -> bool {
    if cfg.codec != VideoCodec::H264 || file_bytes == 0 {
        return false;
    }
    let Some(target_mb) = cfg.target_size_mb else {
        // Only bypass re-encode when an explicit MB target is already met; CRF mode reflects user intent to shrink.
        return false;
    };
    if !target_mb.is_finite() || (file_bytes as f64) > target_mb.clamp(1.0, 2000.0) * 1_048_576.0 {
        return false;
    }
    let container_ok = info.container_format.as_deref().is_some_and(|fmt| {
        fmt.split(',')
            .any(|tok| matches!(tok.trim().to_ascii_lowercase().as_str(), "mp4" | "mov" | "m4v"))
    });
    let is_h264 = info
        .video_codec
        .as_deref()
        .is_some_and(|c| c.eq_ignore_ascii_case("h264"));
    let is_yuv420p = info
        .pix_fmt
        .as_deref()
        .is_some_and(|p| p.eq_ignore_ascii_case("yuv420p"));
    let fits_res = target_width == info.width && target_height == info.height;
    let fits_fps = cfg.max_fps == 0
        || (info.fps > 0.0 && info.fps.is_finite() && info.fps <= (cfg.max_fps as f32 + 1.0));
    let audio_ok = !info.has_audio
        || cfg.strip_audio
        || info
            .audio_codec
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("aac"));

    container_ok
        && is_h264
        && is_yuv420p
        && !info.is_hdr_or_10bit
        && info.is_progressive()
        && info.rotation_deg == 0
        && fits_res
        && fits_fps
        && audio_ok
}

fn openh264_target_kbps(
    out_w: u32,
    out_h: u32,
    crf: u8,
    info: &VideoMediaInfo,
    file_bytes: u64,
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
    let eff_fps = effective_fps(info, max_fps);
    let fps_factor = (eff_fps / 30.0).powf(0.65).clamp(0.45, 1.5);

    // Adjust smoothly around crf=24
    let clamped_crf = crf.clamp(18, 38);
    let delta = 24.0 - f64::from(clamped_crf);
    let crf_factor = (2.0_f64).powf(delta / 6.0);
    let mut target_kbps = base_kbps * fps_factor * crf_factor;

    // Never inflate an already-compressed low-bitrate source above its scaled bitrate budget.
    if let Some(cap_kbps) =
        compute_source_vbv_cap_kbps(info, file_bytes, out_w, out_h, eff_fps, clamped_crf)
    {
        target_kbps = target_kbps.min(f64::from(cap_kbps));
    }

    target_kbps.clamp(180.0, 12_000.0).round() as u32
}

#[allow(clippy::too_many_arguments)]
fn append_hw_h264_flags(
    args: &mut Vec<String>,
    encoder: &'static str,
    profile: HwEncoderProfile,
    amf_polarity: AmfQvbrPolarity,
    crf: u8,
    gop: u32,
    target_kbps: Option<u32>,
    fallback_vbr_kbps: u32,
    source_vbv_cap_kbps: Option<u32>,
) {
    let q = crf.clamp(18, 38);
    if let Some(kbps) = target_kbps {
        let max_kbps = (kbps.saturating_mul(135) / 100).max(kbps + 60);
        let buf_kbps = max_kbps.saturating_mul(2);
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
                "-bufsize".into(),
                format!("{buf_kbps}k"),
            ]),
            "h264_videotoolbox" => args.extend([
                "-c:v".into(),
                "h264_videotoolbox".into(),
                "-b:v".into(),
                format!("{kbps}k"),
                "-maxrate".into(),
                format!("{max_kbps}k"),
                "-bufsize".into(),
                format!("{buf_kbps}k"),
            ]),
            "h264_vaapi" => args.extend([
                "-c:v".into(),
                "h264_vaapi".into(),
                "-b:v".into(),
                format!("{kbps}k"),
                "-maxrate".into(),
                format!("{max_kbps}k"),
                "-bufsize".into(),
                format!("{buf_kbps}k"),
            ]),
            _ => {}
        }
        args.extend(["-g".into(), gop.to_string()]);
        if !encoder.ends_with("vaapi") {
            args.extend(["-pix_fmt".into(), "yuv420p".into()]);
        }
        return;
    }

    match encoder {
        "h264_nvenc" => {
            args.extend(["-c:v".into(), "h264_nvenc".into(), "-preset".into(), "p5".into()]);
            if profile == HwEncoderProfile::Enhanced {
                // Never pass `-lookahead_level` (RTX 5090 / newer drivers throw ENOSYS).
                args.extend([
                    "-tune".into(),
                    "hq".into(),
                    "-rc".into(),
                    "vbr".into(),
                    "-cq".into(),
                    q.to_string(),
                    "-b:v".into(),
                    "0".into(),
                    "-spatial-aq".into(),
                    "1".into(),
                    "-temporal-aq".into(),
                    "1".into(),
                    "-rc-lookahead".into(),
                    "32".into(),
                    "-aq-strength".into(),
                    "8".into(),
                    "-bf".into(),
                    "4".into(),
                    "-b_ref_mode".into(),
                    "middle".into(),
                ]);
            } else {
                args.extend([
                    "-rc".into(),
                    "vbr".into(),
                    "-cq".into(),
                    q.to_string(),
                    "-b:v".into(),
                    "0".into(),
                    "-spatial-aq".into(),
                    "1".into(),
                ]);
            }
            if let Some(cap) = source_vbv_cap_kbps {
                args.extend([
                    "-maxrate".into(),
                    format!("{cap}k"),
                    "-bufsize".into(),
                    format!("{}k", cap.saturating_mul(2)),
                ]);
            }
        }
        "h264_qsv" => {
            args.extend([
                "-c:v".into(),
                "h264_qsv".into(),
                "-preset".into(),
                "medium".into(),
                "-global_quality".into(),
                q.to_string(),
            ]);
            if profile == HwEncoderProfile::Enhanced {
                args.extend(["-look_ahead".into(), "1".into(), "-extbrc".into(), "1".into()]);
            }
            if let Some(cap) = source_vbv_cap_kbps {
                args.extend([
                    "-maxrate".into(),
                    format!("{cap}k"),
                    "-bufsize".into(),
                    format!("{}k", cap.saturating_mul(2)),
                ]);
            }
        }
        "h264_amf" => {
            if matches!(
                profile,
                HwEncoderProfile::Enhanced | HwEncoderProfile::EnhancedNoBframes
            ) {
                if let Some(amf_q) = map_amf_qvbr_level(q, amf_polarity) {
                    args.extend([
                        "-c:v".into(),
                        "h264_amf".into(),
                        "-quality".into(),
                        "quality".into(),
                        "-rc".into(),
                        "qvbr".into(),
                        "-qvbr_quality_level".into(),
                        amf_q.to_string(),
                        "-vbaq".into(),
                        "1".into(),
                        "-preanalysis".into(),
                        "1".into(),
                    ]);
                    if profile == HwEncoderProfile::Enhanced {
                        args.extend(["-bf".into(), "3".into()]);
                    }
                    if let Some(cap) = source_vbv_cap_kbps {
                        args.extend([
                            "-maxrate".into(),
                            format!("{cap}k"),
                            "-bufsize".into(),
                            format!("{}k", cap.saturating_mul(2)),
                        ]);
                    }
                } else {
                    // Ambiguous QVBR polarity -> monotonic vbr_peak fallback (never invert CRF).
                    let max_kbps = (fallback_vbr_kbps.saturating_mul(135) / 100)
                        .max(fallback_vbr_kbps + 60);
                    args.extend([
                        "-c:v".into(),
                        "h264_amf".into(),
                        "-quality".into(),
                        "balanced".into(),
                        "-rc".into(),
                        "vbr_peak".into(),
                        "-b:v".into(),
                        format!("{fallback_vbr_kbps}k"),
                        "-maxrate".into(),
                        format!("{max_kbps}k"),
                        "-bufsize".into(),
                        format!("{}k", max_kbps.saturating_mul(2)),
                    ]);
                }
            } else {
                // Baseline AMF profile (older drivers / RDNA without QVBR): monotonic vbr_peak.
                let max_kbps =
                    (fallback_vbr_kbps.saturating_mul(135) / 100).max(fallback_vbr_kbps + 60);
                args.extend([
                    "-c:v".into(),
                    "h264_amf".into(),
                    "-quality".into(),
                    "balanced".into(),
                    "-rc".into(),
                    "vbr_peak".into(),
                    "-b:v".into(),
                    format!("{fallback_vbr_kbps}k"),
                    "-maxrate".into(),
                    format!("{max_kbps}k"),
                    "-bufsize".into(),
                    format!("{}k", max_kbps.saturating_mul(2)),
                ]);
            }
        }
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
            args.extend(["-c:v".into(), "h264_videotoolbox".into()]);
            if profile == HwEncoderProfile::Enhanced {
                args.extend([
                    "-profile:v".into(),
                    "high".into(),
                    "-q:v".into(),
                    vt_q.to_string(),
                    "-allow_sw".into(),
                    "0".into(),
                    "-bf".into(),
                    "3".into(),
                ]);
            } else {
                args.extend(["-q:v".into(), vt_q.to_string()]);
            }
        }
        "h264_vaapi" => {
            args.extend(["-c:v".into(), "h264_vaapi".into(), "-qp".into(), q.to_string()]);
            if profile == HwEncoderProfile::Enhanced {
                args.extend(["-bf".into(), "3".into()]);
            }
        }
        _ => {}
    }

    args.extend(["-g".into(), gop.to_string()]);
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
    build_encode_plan_for_run(cfg, status, info, input, output, 0, None, 1.0)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_encode_plan_for_run(
    cfg: &VideoJobConfig,
    status: &FfmpegStatus,
    info: &VideoMediaInfo,
    input: &Path,
    output: &Path,
    file_bytes: u64,
    passlog_prefix: Option<&Path>,
    bitrate_scale: f64,
) -> Result<EncodePlan, OptError> {
    build_encode_plan_for_run_with_remux(
        cfg,
        status,
        info,
        input,
        output,
        file_bytes,
        passlog_prefix,
        bitrate_scale,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_encode_plan_for_run_with_remux(
    cfg: &VideoJobConfig,
    status: &FfmpegStatus,
    info: &VideoMediaInfo,
    input: &Path,
    output: &Path,
    file_bytes: u64,
    passlog_prefix: Option<&Path>,
    bitrate_scale: f64,
    allow_stream_copy: bool,
) -> Result<EncodePlan, OptError> {
    let crf = cfg.crf.clamp(18, 38);
    let mut notes = Vec::new();

    // P3: Strict zero-reencode stream-copy remux when input already satisfies WebGL2 & target MB budget.
    let (raw_w, raw_h) = compute_scaled_dimensions(info.width, info.height, cfg.max_height);
    if allow_stream_copy && can_stream_copy_remux(cfg, info, file_bytes, raw_w, raw_h) {
        let mut args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-nostdin".into(),
            "-y".into(),
            "-protocol_whitelist".into(),
            "file,pipe".into(),
            "-i".into(),
            safe_ffmpeg_local_path(input),
            "-map".into(),
            "0:V:0".into(),
        ];
        if !cfg.strip_audio && info.has_audio {
            args.extend(["-map".into(), "0:a:0?".into()]);
        }
        args.extend(["-c:v".into(), "copy".into()]);
        if cfg.strip_audio || !info.has_audio {
            args.push("-an".into());
        } else {
            args.extend(["-c:a".into(), "copy".into()]);
        }
        args.extend([
            "-metadata".into(),
            format!("comment={ALPHA_VIDEO_STAMP}"),
            "-movflags".into(),
            "+faststart".into(),
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            "-f".into(),
            "mp4".into(),
            "-protocol_whitelist".into(),
            "file,pipe".into(),
            safe_ffmpeg_local_path(output),
        ]);
        notes.push(
            "Input is already WebGL2-safe H.264 within target MB budget; performed lossless stream-copy remux (+faststart).".to_string(),
        );
        return Ok(EncodePlan {
            args,
            pass1_args: None,
            passlog_prefix: None,
            encoder_used: "copy".to_string(),
            hw_encoder: None,
            is_stream_copy: true,
            target_width: raw_w,
            target_height: raw_h,
            target_video_kbps: None,
            notes,
        });
    }

    // 2-pass is strictly gated on libx264 or libvpx-vp9 (never libopenh264 or HW encoders).
    let two_pass_capable = passlog_prefix.is_some()
        && cfg.target_size_mb.is_some()
        && match cfg.codec {
            VideoCodec::H264 => status.has_x264,
            VideoCodec::Vp9 => status.has_vp9,
        };

    let target_plan = cfg.target_size_mb.and_then(|mb| {
        plan_target_size_video_detailed(
            mb,
            info,
            file_bytes,
            cfg.strip_audio,
            cfg.audio_kbps,
            cfg.max_height,
            cfg.max_fps,
            two_pass_capable,
            bitrate_scale,
        )
    });
    if let Some(warn) = target_plan.as_ref().and_then(|p| p.feasibility_warning.clone()) {
        notes.push(warn);
    }
    let effective_max_height = target_plan.as_ref().map_or(cfg.max_height, |p| p.max_height);
    let effective_max_fps = target_plan.as_ref().map_or(cfg.max_fps, |p| p.max_fps);
    let target_video_kbps = target_plan.as_ref().map(|p| p.video_kbps);

    let (target_width, target_height) =
        compute_scaled_dimensions(info.width, info.height, effective_max_height);
    let eff_fps = effective_fps(info, effective_max_fps);
    let gop = compute_gop_size(eff_fps);
    let source_vbv_cap_kbps = if target_video_kbps.is_none() {
        compute_source_vbv_cap_kbps(info, file_bytes, target_width, target_height, eff_fps, crf)
    } else {
        None
    };

    // P4: When 2-pass libx264 is selected for Target-MB, bypass HW so deterministic 2-pass runs.
    // P2: When source is already low-bitrate (<1.5 Mbps) within <=1080p30, auto-route to CPU libx264.
    let use_two_pass = two_pass_capable && target_video_kbps.is_some();
    let auto_cpu_low_bitrate = !use_two_pass
        && cfg.hw_accel
        && should_auto_route_low_bitrate_to_x264(
            cfg,
            status,
            info,
            file_bytes,
            target_width,
            target_height,
            eff_fps,
        );

    let hw_encoder = if use_two_pass || auto_cpu_low_bitrate {
        None
    } else if cfg.hw_accel && cfg.codec == VideoCodec::H264 {
        pick_hw_h264_encoder(&status.hw_accel)
    } else {
        None
    };

    if auto_cpu_low_bitrate && pick_hw_h264_encoder(&status.hw_accel).is_some() {
        let src_kbps = info.effective_video_bitrate_bps(file_bytes) / 1000;
        notes.push(format!(
            "Auto-routed low-bitrate source ({src_kbps} kbps) to CPU libx264 to prevent hardware-encoder inflation."
        ));
    }

    let vaapi = hw_encoder == Some("h264_vaapi");
    let mut base_input_args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-y".into(),
    ];
    if vaapi {
        base_input_args.extend(["-vaapi_device".into(), "/dev/dri/renderD128".into()]);
    }

    // Restrict FFmpeg input protocol to local files & progress pipe (offline contract).
    base_input_args.extend([
        "-protocol_whitelist".into(),
        "file,pipe".into(),
        "-i".into(),
        safe_ffmpeg_local_path(input),
        // Uppercase `V` selects primary video stream excluding attached cover-art (`attached_pic`).
        "-map".into(),
        "0:V:0".into(),
    ]);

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
    let filter_str = if filters.is_empty() {
        None
    } else {
        Some(filters.join(","))
    };

    let mut video_codec_args: Vec<String> = Vec::new();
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
            video_codec_args.extend(["-c:v".into(), "libvpx-vp9".into()]);
            if let Some(kbps) = target_video_kbps {
                let max_kbps = (kbps.saturating_mul(135) / 100).max(kbps + 60);
                video_codec_args.extend([
                    "-b:v".into(),
                    format!("{kbps}k"),
                    "-maxrate".into(),
                    format!("{max_kbps}k"),
                    "-bufsize".into(),
                    format!("{}k", max_kbps.saturating_mul(2)),
                ]);
            } else {
                video_codec_args.extend(["-crf".into(), vp9_crf.to_string(), "-b:v".into(), "0".into()]);
                if let Some(cap) = source_vbv_cap_kbps {
                    video_codec_args.extend([
                        "-maxrate".into(),
                        format!("{cap}k"),
                        "-bufsize".into(),
                        format!("{}k", cap.saturating_mul(2)),
                    ]);
                }
            }
            video_codec_args.extend([
                "-deadline".into(),
                "good".into(),
                "-cpu-used".into(),
                "4".into(),
                "-row-mt".into(),
                "1".into(),
                "-g".into(),
                gop.to_string(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ]);
            encoder_used = "libvpx-vp9".to_string();
        }
        VideoCodec::H264 => {
            if let Some(hw) = hw_encoder {
                let profile = status
                    .hw_accel
                    .encoder_profiles
                    .get(hw)
                    .copied()
                    .unwrap_or(HwEncoderProfile::Baseline);
                let fallback_vbr_kbps =
                    openh264_target_kbps(target_width, target_height, crf, info, file_bytes, effective_max_fps);
                append_hw_h264_flags(
                    &mut video_codec_args,
                    hw,
                    profile,
                    status.hw_accel.amf_qvbr_polarity,
                    crf,
                    gop,
                    target_video_kbps,
                    fallback_vbr_kbps,
                    source_vbv_cap_kbps,
                );
                encoder_used = hw.to_string();
            } else if status.has_x264 {
                video_codec_args.extend([
                    "-c:v".into(),
                    "libx264".into(),
                    "-preset".into(),
                    "medium".into(),
                ]);
                if let Some(kbps) = target_video_kbps {
                    let max_kbps = (kbps.saturating_mul(135) / 100).max(kbps + 60);
                    video_codec_args.extend([
                        "-b:v".into(),
                        format!("{kbps}k"),
                        "-maxrate".into(),
                        format!("{max_kbps}k"),
                        "-bufsize".into(),
                        format!("{}k", max_kbps.saturating_mul(2)),
                    ]);
                } else {
                    video_codec_args.extend(["-crf".into(), crf.to_string()]);
                    if let Some(cap) = source_vbv_cap_kbps {
                        // libx264 silently ignores -maxrate unless -bufsize is also set.
                        video_codec_args.extend([
                            "-maxrate".into(),
                            format!("{cap}k"),
                            "-bufsize".into(),
                            format!("{}k", cap.saturating_mul(2)),
                        ]);
                    }
                }
                video_codec_args.extend([
                    "-g".into(),
                    gop.to_string(),
                    "-pix_fmt".into(),
                    "yuv420p".into(),
                ]);
                encoder_used = "libx264".to_string();
            } else if status.has_openh264 {
                let kbps = target_video_kbps.unwrap_or_else(|| {
                    openh264_target_kbps(
                        target_width,
                        target_height,
                        crf,
                        info,
                        file_bytes,
                        effective_max_fps,
                    )
                });
                let max_kbps = (kbps.saturating_mul(3) / 2).max(kbps + 60);
                video_codec_args.extend([
                    "-c:v".into(),
                    "libopenh264".into(),
                    "-b:v".into(),
                    format!("{kbps}k"),
                    "-maxrate".into(),
                    format!("{max_kbps}k"),
                    "-bufsize".into(),
                    format!("{}k", max_kbps.saturating_mul(2)),
                    "-g".into(),
                    gop.to_string(),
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
        video_codec_args.extend([
            "-color_primaries".into(),
            "bt709".into(),
            "-color_trc".into(),
            "bt709".into(),
            "-colorspace".into(),
            "bt709".into(),
        ]);
    }

    // Assemble optional Pass-1 command (cross-platform `-f null -`)
    let (pass1_args, passlog_owned) = if use_two_pass {
        let log_prefix = passlog_prefix.expect("passlog_prefix checked in two_pass_capable");
        let log_str = safe_ffmpeg_local_path(log_prefix);
        let mut p1 = base_input_args.clone();
        if let Some(vf) = &filter_str {
            p1.extend(["-vf".into(), vf.clone()]);
        }
        p1.extend(video_codec_args.clone());
        p1.extend([
            "-pass".into(),
            "1".into(),
            "-passlogfile".into(),
            log_str,
            "-an".into(),
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            "-f".into(),
            "null".into(),
            "-".into(),
        ]);
        (Some(p1), Some(log_prefix.to_path_buf()))
    } else {
        (None, None)
    };

    // Assemble main (or Pass-2) command
    let mut args = base_input_args;
    if !cfg.strip_audio && info.has_audio {
        args.extend(["-map".into(), "0:a:0?".into()]);
    }
    if let Some(vf) = filter_str {
        args.extend(["-vf".into(), vf]);
    }
    args.extend(video_codec_args);
    if let Some(log_prefix) = &passlog_owned {
        args.extend([
            "-pass".into(),
            "2".into(),
            "-passlogfile".into(),
            safe_ffmpeg_local_path(log_prefix),
        ]);
    }

    // Audio policy: never inflate compact AAC audio bitrate above source.
    if cfg.strip_audio || !info.has_audio {
        args.push("-an".into());
    } else {
        let kbps = target_plan
            .as_ref()
            .map(|p| p.audio_kbps)
            .filter(|&a| a > 0)
            .unwrap_or(cfg.audio_kbps)
            .clamp(32, 320);
        let src_audio_kbps = (info.audio_bitrate_bps / 1000) as u32;
        let target_audio_kbps = if src_audio_kbps > 0 {
            kbps.min(src_audio_kbps).max(32)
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
        pass1_args,
        passlog_prefix: passlog_owned,
        encoder_used,
        hw_encoder,
        is_stream_copy: false,
        target_width,
        target_height,
        target_video_kbps,
        notes,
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
            ..Default::default()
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
        assert!(plan.args.windows(2).any(|w| w[0] == "-bufsize"));
        // Audio must be clamped <= 18% of ~205 kbps budget (<= 37k, floored at 32k).
        let ba = plan
            .args
            .windows(2)
            .find(|w| w[0] == "-b:a")
            .and_then(|w| w[1].strip_suffix('k'))
            .and_then(|s| s.parse::<u32>().ok())
            .expect("-b:a present");
        assert!((32..=48).contains(&ba), "audio {ba}k must stay <= 18% budget");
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

    #[test]
    fn bug_9_amf_qvbr_polarity_maps_monotonically_and_falls_back_to_vbr_peak() {
        // HigherIsLarger (inverted relative to CRF): CRF 22 -> higher qvbr than CRF 32
        let q22 = map_amf_qvbr_level(22, AmfQvbrPolarity::HigherIsLarger).unwrap();
        let q28 = map_amf_qvbr_level(28, AmfQvbrPolarity::HigherIsLarger).unwrap();
        let q32 = map_amf_qvbr_level(32, AmfQvbrPolarity::HigherIsLarger).unwrap();
        assert!(q22 > q28 && q28 > q32, "HigherIsLarger must invert CRF monotonically");

        // Unknown polarity must return None -> plan falls back to monotonic vbr_peak
        assert_eq!(map_amf_qvbr_level(24, AmfQvbrPolarity::Unknown), None);

        let mut status = mock_status(false, true, true);
        let mut profiles = std::collections::BTreeMap::new();
        profiles.insert("h264_amf".to_string(), HwEncoderProfile::Enhanced);
        status.hw_accel = HwAccelStatus {
            available: true,
            encoders: vec!["h264_amf".into()],
            vendor: Some("amd".into()),
            encoder_profiles: profiles.clone(),
            amf_qvbr_polarity: AmfQvbrPolarity::HigherIsLarger,
        };
        let info = VideoMediaInfo {
            width: 1920,
            height: 1080,
            duration_secs: 30.0,
            fps: 30.0,
            video_bitrate_bps: 6_000_000,
            ..Default::default()
        };
        let cfg = VideoJobConfig {
            crf: 28,
            ..Default::default()
        };
        let plan = build_encode_plan(&cfg, &status, &info, Path::new("in.mp4"), Path::new("out.mp4"))
            .expect("amf qvbr plan");
        assert!(plan.args.windows(2).any(|w| w == ["-rc", "qvbr"]));
        assert!(plan.args.windows(2).any(|w| w == ["-qvbr_quality_level", "23"]));
        assert!(plan.args.windows(2).any(|w| w == ["-bf", "3"]));
        assert!(plan.args.windows(2).any(|w| w == ["-g", "60"]));
        assert!(plan.args.iter().any(|a| a == "-maxrate"));
        assert!(plan.args.iter().any(|a| a == "-bufsize"));

        // Unknown polarity -> monotonic vbr_peak fallback
        status.hw_accel.amf_qvbr_polarity = AmfQvbrPolarity::Unknown;
        let fb = build_encode_plan(&cfg, &status, &info, Path::new("in.mp4"), Path::new("out.mp4"))
            .expect("amf fallback plan");
        assert!(fb.args.windows(2).any(|w| w == ["-rc", "vbr_peak"]));
        assert!(!fb.args.iter().any(|a| a == "-qvbr_quality_level"));
    }

    #[test]
    fn bug_9_every_maxrate_includes_bufsize_and_explicit_gop() {
        for enc in ["h264_nvenc", "h264_qsv", "h264_amf", "h264_mf", "h264_videotoolbox", "h264_vaapi"] {
            let mut status = mock_status(false, true, true);
            status.hw_accel = HwAccelStatus {
                available: true,
                encoders: vec![enc.into()],
                vendor: Some("test".into()),
                ..Default::default()
            };
            let info = VideoMediaInfo {
                width: 1280,
                height: 720,
                duration_secs: 600.0,
                fps: 12.0,
                video_bitrate_bps: 2_000_000,
                ..Default::default()
            };
            let cfg = VideoJobConfig {
                target_size_mb: Some(24.0),
                ..Default::default()
            };
            let plan = build_encode_plan(&cfg, &status, &info, Path::new("in.mp4"), Path::new("out.mp4"))
                .expect("plan ok");
            if plan.args.iter().any(|a| a == "-maxrate") {
                assert!(
                    plan.args.iter().any(|a| a == "-bufsize"),
                    "{enc} emitted -maxrate without -bufsize"
                );
            }
            assert!(
                plan.args.windows(2).any(|w| w == ["-g", "24"]),
                "{enc} must emit -g 24 for 12fps clip"
            );
        }
    }

    #[test]
    fn bug_9_low_bitrate_routes_to_x264_only_within_1080p30_pixel_rate() {
        let mut status = mock_status(true, false, true);
        status.hw_accel = HwAccelStatus {
            available: true,
            encoders: vec!["h264_amf".into()],
            vendor: Some("amd".into()),
            ..Default::default()
        };
        let cfg = VideoJobConfig {
            max_height: 0,
            max_fps: 0,
            crf: 24,
            hw_accel: true,
            ..Default::default()
        };
        // 720p 12fps 721 kbps -> auto-routed to CPU libx264
        let compact = VideoMediaInfo {
            width: 1280,
            height: 720,
            duration_secs: 903.0,
            fps: 12.0,
            video_bitrate_bps: 721_000,
            ..Default::default()
        };
        let p_compact = build_encode_plan_for_run(
            &cfg,
            &status,
            &compact,
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            92_596_947,
            None,
            1.0,
        )
        .expect("compact plan");
        assert_eq!(p_compact.encoder_used, "libx264");
        assert!(p_compact.hw_encoder.is_none());

        // 4K60 900 kbps static slide -> exceeds 1080p30 pixel-rate, stays on HW to avoid CPU stall
        let slide_4k60 = VideoMediaInfo {
            width: 3840,
            height: 2160,
            duration_secs: 600.0,
            fps: 60.0,
            video_bitrate_bps: 900_000,
            ..Default::default()
        };
        let p_4k = build_encode_plan_for_run(
            &cfg,
            &status,
            &slide_4k60,
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            67_500_000,
            None,
            1.0,
        )
        .expect("4k60 plan");
        assert_eq!(p_4k.encoder_used, "h264_amf");
    }

    #[test]
    fn bug_9_stream_copy_remux_rejects_interlaced_rotated_mkv_or_hdr() {
        let cfg = VideoJobConfig {
            max_height: 1080,
            max_fps: 30,
            target_size_mb: Some(24.0),
            ..Default::default()
        };
        let good = VideoMediaInfo {
            width: 1280,
            height: 720,
            duration_secs: 120.0,
            fps: 24.0,
            video_codec: Some("h264".into()),
            pix_fmt: Some("yuv420p".into()),
            is_hdr_or_10bit: false,
            has_audio: true,
            audio_codec: Some("aac".into()),
            container_format: Some("mov,mp4,m4a,3gp,3g2,mj2".into()),
            rotation_deg: 0,
            field_order: Some("progressive".into()),
            ..Default::default()
        };
        assert!(can_stream_copy_remux(&cfg, &good, 18 * 1024 * 1024, 1280, 720));

        // Reject > target MB
        assert!(!can_stream_copy_remux(&cfg, &good, 30 * 1024 * 1024, 1280, 720));
        // Reject MKV / MPEG-TS / unknown container
        let mut mkv = good.clone();
        mkv.container_format = Some("matroska,webm".into());
        assert!(!can_stream_copy_remux(&cfg, &mkv, 18 * 1024 * 1024, 1280, 720));
        let mut ts = good.clone();
        ts.container_format = Some("mpegts".into());
        assert!(!can_stream_copy_remux(&cfg, &ts, 18 * 1024 * 1024, 1280, 720));
        let mut unknown_fmt = good.clone();
        unknown_fmt.container_format = None;
        assert!(!can_stream_copy_remux(&cfg, &unknown_fmt, 18 * 1024 * 1024, 1280, 720));
        // Reject unknown fps (0.0) when max_fps > 0, allow when max_fps == 0
        let mut unknown_fps = good.clone();
        unknown_fps.fps = 0.0;
        assert!(!can_stream_copy_remux(&cfg, &unknown_fps, 18 * 1024 * 1024, 1280, 720));
        let no_fps_cap = VideoJobConfig {
            max_fps: 0,
            ..cfg.clone()
        };
        assert!(can_stream_copy_remux(&no_fps_cap, &unknown_fps, 18 * 1024 * 1024, 1280, 720));
        // Disabling stream copy in runner fallback produces a re-encode plan
        let status = mock_status(true, false, true);
        let fallback_plan = build_encode_plan_for_run_with_remux(
            &cfg,
            &status,
            &good,
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            18 * 1024 * 1024,
            None,
            1.0,
            false,
        )
        .expect("reencode fallback plan");
        assert!(!fallback_plan.is_stream_copy);
        assert_ne!(fallback_plan.encoder_used, "copy");
        // Reject interlaced
        let mut bad = good.clone();
        bad.field_order = Some("tt".into());
        assert!(!can_stream_copy_remux(&cfg, &bad, 18 * 1024 * 1024, 1280, 720));
        // Reject rotated
        let mut rot = good.clone();
        rot.rotation_deg = 90;
        assert!(!can_stream_copy_remux(&cfg, &rot, 18 * 1024 * 1024, 1280, 720));
        // Reject PCM audio
        let mut pcm = good.clone();
        pcm.audio_codec = Some("pcm_s16le".into());
        assert!(!can_stream_copy_remux(&cfg, &pcm, 18 * 1024 * 1024, 1280, 720));
        // Reject HDR/10-bit
        let mut hdr = good.clone();
        hdr.is_hdr_or_10bit = true;
        assert!(!can_stream_copy_remux(&cfg, &hdr, 18 * 1024 * 1024, 1280, 720));
        // Reject non-yuv420p (e.g. yuvj420p)
        let mut yuvj = good.clone();
        yuvj.pix_fmt = Some("yuvj420p".into());
        assert!(!can_stream_copy_remux(&cfg, &yuvj, 18 * 1024 * 1024, 1280, 720));
    }

    #[test]
    fn bug_9_two_pass_gates_on_x264_vp9_and_falls_back_on_lgpl_openh264() {
        let info = VideoMediaInfo {
            width: 1280,
            height: 720,
            duration_secs: 900.0,
            fps: 12.0,
            video_bitrate_bps: 721_000,
            has_audio: true,
            audio_codec: Some("aac".into()),
            audio_bitrate_bps: 96_000,
            ..Default::default()
        };
        let cfg = VideoJobConfig {
            target_size_mb: Some(24.0),
            hw_accel: true,
            ..Default::default()
        };
        let log_prefix = Path::new("tmp_passlog");

        // System FFmpeg with libx264 -> 2-pass with cross-platform `-f null -`
        let x264_status = mock_status(true, false, true);
        let p_x264 = build_encode_plan_for_run(
            &cfg,
            &x264_status,
            &info,
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            92_596_947,
            Some(log_prefix),
            1.0,
        )
        .expect("2-pass x264 ok");
        assert_eq!(p_x264.encoder_used, "libx264");
        let p1 = p_x264.pass1_args.expect("pass1_args present");
        assert!(p1.windows(2).any(|w| w == ["-pass", "1"]));
        assert!(p1.windows(2).any(|w| w == ["-f", "null"]));
        assert_eq!(p1.last().map(String::as_str), Some("-"));
        assert!(p_x264.args.windows(2).any(|w| w == ["-pass", "2"]));

        // LGPL FFmpeg (has_x264 = false, has_openh264 = true) -> 1-pass ABR fallback (never -pass)
        let lgpl_status = mock_status(false, true, false);
        let p_lgpl = build_encode_plan_for_run(
            &cfg,
            &lgpl_status,
            &info,
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            92_596_947,
            Some(log_prefix),
            1.0,
        )
        .expect("lgpl 1-pass ok");
        assert_eq!(p_lgpl.encoder_used, "libopenh264");
        assert!(p_lgpl.pass1_args.is_none());
        assert!(!p_lgpl.args.iter().any(|a| a == "-pass"));
    }
}
