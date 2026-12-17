//! FFprobe JSON metadata extraction with display-rotation and WebGL2 HDR/stamp detection.
//!
//! Inspired by `SamRonin/dropshrink` (MIT, f750046cf703).

use crate::types::{CancelToken, OptError};
use crate::video::detect::run_with_timeout_cancel;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

fn has_windows_drive_prefix(s: &str) -> bool {
    #[cfg(windows)]
    {
        let b = s.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    }
    #[cfg(not(windows))]
    {
        let _ = s;
        false
    }
}

/// Formats a local path so FFmpeg/FFprobe never misinterprets leading `-` as an option
/// or relative `name:part.mov` / `http://...` as a URL/protocol specifier.
pub(crate) fn safe_ffmpeg_local_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    if path.is_relative()
        && (s.starts_with('-') || (s.contains(':') && !has_windows_drive_prefix(&s)))
    {
        format!("./{s}")
    } else {
        s.into_owned()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoMediaInfo {
    pub width: u32,
    pub height: u32,
    pub duration_secs: f64,
    pub fps: f32,
    pub bitrate_bps: u64,
    #[serde(default)]
    pub video_bitrate_bps: u64,
    pub video_codec: Option<String>,
    pub pix_fmt: Option<String>,
    pub is_hdr_or_10bit: bool,
    pub has_audio: bool,
    pub audio_codec: Option<String>,
    #[serde(default)]
    pub audio_bitrate_bps: u64,
    pub container_format: Option<String>,
    pub rotation_deg: i32,
    pub alpha_stamped: bool,
    #[serde(default)]
    pub field_order: Option<String>,
}

impl VideoMediaInfo {
    /// Returns `true` unless FFprobe explicitly reports an interlaced field order (`tt`/`bb`/`tb`/`bt`).
    pub fn is_progressive(&self) -> bool {
        match self.field_order.as_deref() {
            None => true,
            Some(fo) => !matches!(
                fo.trim().to_ascii_lowercase().as_str(),
                "tt" | "bb" | "tb" | "bt"
            ),
        }
    }

    /// Estimates source video stream bitrate in bps with container & file-size fallbacks
    /// (handles MKV/WebM streams where per-stream `bit_rate` is omitted by FFprobe).
    pub fn effective_video_bitrate_bps(&self, file_bytes: u64) -> u64 {
        if self.video_bitrate_bps > 0 {
            return self.video_bitrate_bps;
        }
        let est_audio = if self.has_audio {
            if self.audio_bitrate_bps > 0 {
                self.audio_bitrate_bps
            } else {
                96_000
            }
        } else {
            0
        };
        if self.bitrate_bps > 0 {
            return self.bitrate_bps.saturating_sub(est_audio);
        }
        if file_bytes > 0 && self.duration_secs.is_finite() && self.duration_secs > 0.0 {
            let total_bps = ((file_bytes as f64 * 8.0) / self.duration_secs).round() as u64;
            return total_bps.saturating_sub(est_audio);
        }
        0
    }
}

fn parse_rational(raw: &str) -> Option<f32> {
    let mut parts = raw.split('/');
    let num: f32 = parts.next()?.trim().parse().ok()?;
    let den: f32 = match parts.next() {
        Some(d) => d.trim().parse().ok()?,
        None => 1.0,
    };
    if parts.next().is_some() {
        return None;
    }
    if !num.is_finite() || num <= 0.0 || !den.is_finite() || den <= 0.0 {
        return None;
    }
    let v = num / den;
    (v.is_finite() && v > 0.0).then_some(v)
}

fn is_10bit_or_hdr_pix_fmt(pix_fmt: Option<&str>, color_transfer: Option<&str>) -> bool {
    if let Some(tf) = color_transfer {
        let lower = tf.to_ascii_lowercase();
        if matches!(lower.as_str(), "smpte2084" | "arib-std-b67") {
            return true;
        }
    }
    if let Some(pf) = pix_fmt {
        let lower = pf.to_ascii_lowercase();
        if lower.contains("10le")
            || lower.contains("10be")
            || lower.contains("12le")
            || lower.contains("12be")
            || lower.starts_with("p010")
            || lower.starts_with("p016")
        {
            return true;
        }
    }
    false
}

fn extract_rotation(stream: &Value) -> i32 {
    if let Some(side_data) = stream.get("side_data_list").and_then(Value::as_array) {
        for item in side_data {
            if let Some(rot) = item.get("rotation").and_then(Value::as_i64) {
                return rot as i32;
            }
            if let Some(rot) = item.get("rotation").and_then(Value::as_f64) {
                return rot.round() as i32;
            }
        }
    }
    if let Some(rot_str) = stream
        .get("tags")
        .and_then(|t| t.get("rotate"))
        .and_then(Value::as_str)
    {
        if let Ok(rot) = rot_str.trim().parse::<i32>() {
            return rot;
        }
    }
    0
}

fn find_tag_case_insensitive<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    let map = obj.as_object()?;
    for (k, v) in map {
        if k.eq_ignore_ascii_case(key) {
            return v.as_str();
        }
    }
    None
}

pub(crate) fn parse_ffprobe_json(json: &Value) -> Result<VideoMediaInfo, OptError> {
    let mut info = VideoMediaInfo::default();

    if let Some(fmt) = json.get("format") {
        info.container_format = fmt
            .get("format_name")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(dur) = fmt
            .get("duration")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d >= 0.0)
        {
            info.duration_secs = dur;
        }
        if let Some(br) = fmt
            .get("bit_rate")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<u64>().ok())
        {
            info.bitrate_bps = br;
        }
        if let Some(tags) = fmt.get("tags") {
            if let Some(comment) = find_tag_case_insensitive(tags, "comment") {
                info.alpha_stamped = comment.contains("alphaVideoOptimizer");
            }
        }
    }

    let mut found_video = false;
    if let Some(streams) = json.get("streams").and_then(Value::as_array) {
        for stream in streams {
            match stream.get("codec_type").and_then(Value::as_str) {
                Some("video") if !found_video => {
                    // Skip attached cover art (mjpeg/png with disposition.attached_pic == 1).
                    if stream
                        .pointer("/disposition/attached_pic")
                        .and_then(Value::as_i64)
                        == Some(1)
                    {
                        continue;
                    }
                    found_video = true;
                    info.video_codec = stream
                        .get("codec_name")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let raw_w = stream.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let raw_h = stream.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let rot = extract_rotation(stream);
                    info.rotation_deg = rot;
                    let swap = matches!(rot.rem_euclid(360), 90 | 270);
                    info.width = if swap { raw_h } else { raw_w };
                    info.height = if swap { raw_w } else { raw_h };

                    info.fps = stream
                        .get("avg_frame_rate")
                        .and_then(Value::as_str)
                        .and_then(parse_rational)
                        .or_else(|| {
                            stream
                                .get("r_frame_rate")
                                .and_then(Value::as_str)
                                .and_then(parse_rational)
                        })
                        .unwrap_or(0.0);

                    if info.duration_secs <= 0.0 {
                        if let Some(dur) = stream
                            .get("duration")
                            .and_then(Value::as_str)
                            .and_then(|s| s.parse::<f64>().ok())
                            .filter(|d| d.is_finite() && *d >= 0.0)
                        {
                            info.duration_secs = dur;
                        }
                    }

                    let pix_fmt = stream.get("pix_fmt").and_then(Value::as_str);
                    let color_tf = stream.get("color_transfer").and_then(Value::as_str);
                    info.pix_fmt = pix_fmt.map(str::to_string);
                    info.is_hdr_or_10bit = is_10bit_or_hdr_pix_fmt(pix_fmt, color_tf);
                    info.field_order = stream
                        .get("field_order")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    if let Some(vbr) = stream
                        .get("bit_rate")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        info.video_bitrate_bps = vbr;
                    }
                }
                Some("audio") => {
                    info.has_audio = true;
                    if info.audio_codec.is_none() {
                        info.audio_codec = stream
                            .get("codec_name")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                    }
                    if info.audio_bitrate_bps == 0 {
                        if let Some(abr) = stream
                            .get("bit_rate")
                            .and_then(Value::as_str)
                            .and_then(|s| s.parse::<u64>().ok())
                        {
                            info.audio_bitrate_bps = abr;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if !found_video || info.width == 0 || info.height == 0 {
        return Err(OptError::Video(
            "Input file does not contain a readable video stream.".to_string(),
        ));
    }
    Ok(info)
}

pub fn probe_video_with_cancel(
    ffprobe_path: &str,
    input: &Path,
    cancel: Option<&CancelToken>,
) -> Result<VideoMediaInfo, OptError> {
    let safe_in = safe_ffmpeg_local_path(input);
    let mut cmd = Command::new(ffprobe_path);
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        "-i",
        &safe_in,
    ]);
    let output = run_with_timeout_cancel(&mut cmd, Duration::from_secs(15), cancel)?
        .ok_or_else(|| {
            OptError::Video("Failed to launch ffprobe or ffprobe timed out (>15s).".to_string())
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let last = stderr.lines().last().unwrap_or("unknown ffprobe error").trim();
        return Err(OptError::Video(format!("ffprobe failed: {last}")));
    }

    let json: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| OptError::Video(format!("Failed to parse ffprobe JSON: {e}")))?;
    parse_ffprobe_json(&json)
}

pub fn probe_video(ffprobe_path: &str, input: &Path) -> Result<VideoMediaInfo, OptError> {
    probe_video_with_cancel(ffprobe_path, input, None)
}

/// Extracts a compact JPEG preview frame (<= 320px wide) as a `data:image/jpeg;base64,...` URI.
/// Returns `None` gracefully on failure so analysis is never blocked by thumbnail extraction.
pub fn extract_video_thumbnail_data_url(
    ffmpeg_path: &str,
    input: &Path,
    duration_secs: f64,
    cancel: Option<&CancelToken>,
) -> Option<String> {
    let seek_secs = if duration_secs.is_finite() && duration_secs > 1.0 {
        (duration_secs * 0.12).clamp(0.5, 5.0)
    } else {
        0.0
    };
    let safe_in = safe_ffmpeg_local_path(input);
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args(["-hide_banner", "-v", "error", "-nostdin"]);
    if seek_secs > 0.0 {
        cmd.args(["-ss", &format!("{seek_secs:.2}")]);
    }
    cmd.args([
        "-protocol_whitelist",
        "file",
        "-i",
        &safe_in,
        "-map",
        "0:V:0",
        "-frames:v",
        "1",
        "-vf",
        "scale='min(320,iw)':-2",
        "-q:v",
        "6",
        "-f",
        "image2pipe",
        "-vcodec",
        "mjpeg",
        "pipe:1",
    ]);
    let output = run_with_timeout_cancel(&mut cmd, Duration::from_secs(6), cancel).ok()??;
    if !output.status.success() || output.stdout.len() < 64 || output.stdout.len() > 256 * 1024 {
        return None;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&output.stdout);
    Some(format!("data:image/jpeg;base64,{encoded}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_portrait_rotation_hdr_and_alpha_stamp() {
        let sample = json!({
            "format": {
                "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
                "duration": "12.500000",
                "bit_rate": "18000000",
                "tags": {
                    "COMMENT": "alphaVideoOptimizer/1"
                }
            },
            "streams": [
                {
                    "codec_type": "video",
                    "codec_name": "hevc",
                    "width": 3840,
                    "height": 2160,
                    "avg_frame_rate": "60000/1001",
                    "pix_fmt": "yuv420p10le",
                    "color_transfer": "smpte2084",
                    "bit_rate": "17500000",
                    "side_data_list": [{ "rotation": -90 }]
                },
                {
                    "codec_type": "audio",
                    "codec_name": "aac",
                    "bit_rate": "96000"
                }
            ]
        });

        let info = parse_ffprobe_json(&sample).expect("parse ok");
        assert_eq!(info.width, 2160);
        assert_eq!(info.height, 3840);
        assert!((info.fps - 59.94).abs() < 0.1);
        assert!(info.is_hdr_or_10bit);
        assert!(info.has_audio);
        assert_eq!(info.video_bitrate_bps, 17_500_000);
        assert_eq!(info.audio_bitrate_bps, 96_000);
        assert!(info.alpha_stamped);
    }

    #[test]
    fn rejects_audio_only_file() {
        let sample = json!({
            "format": { "duration": "10.0" },
            "streams": [{ "codec_type": "audio", "codec_name": "mp3" }]
        });
        assert!(parse_ffprobe_json(&sample).is_err());
    }

    #[test]
    fn safe_ffmpeg_local_path_prefixes_dash_and_colon_relative_paths() {
        assert_eq!(safe_ffmpeg_local_path(Path::new("-stage.mp4")), "./-stage.mp4");
        assert_eq!(safe_ffmpeg_local_path(Path::new("-renders/out.mp4")), "./-renders/out.mp4");
        assert_eq!(safe_ffmpeg_local_path(Path::new("show_12:30.mov")), "./show_12:30.mov");
        assert_eq!(safe_ffmpeg_local_path(Path::new("stage.mp4")), "stage.mp4");
        #[cfg(windows)]
        assert_eq!(
            safe_ffmpeg_local_path(Path::new("D:/clips/stage.mp4")),
            "D:/clips/stage.mp4"
        );
        #[cfg(not(windows))]
        assert_eq!(safe_ffmpeg_local_path(Path::new("a:b.mp4")), "./a:b.mp4");
    }

    #[test]
    fn parse_ffprobe_handles_i32_min_rotation_and_rejects_malformed_rationals() {
        assert_eq!(parse_rational("30/-1"), None);
        assert_eq!(parse_rational("30/NaN"), None);
        assert_eq!(parse_rational("30/inf"), None);
        assert_eq!(parse_rational("1e38/1e-10"), None);
        assert_eq!(parse_rational("30/1/2"), None);
        assert!((parse_rational("30000/1001").unwrap() - 29.97).abs() < 0.05);

        let sample = json!({
            "format": { "duration": "5.0" },
            "streams": [{
                "codec_type": "video",
                "codec_name": "h264",
                "width": 1920,
                "height": 1080,
                "avg_frame_rate": "30/-1",
                "r_frame_rate": "1e38/1e-10",
                "tags": { "rotate": "-2147483648" }
            }]
        });
        let info = parse_ffprobe_json(&sample).expect("must not panic on i32::MIN rotation");
        assert_eq!(info.fps, 0.0);
        assert_eq!((info.width, info.height), (1920, 1080));
        assert!(info.is_progressive());
    }

    #[test]
    fn field_order_and_effective_video_bitrate_handle_interlaced_and_mkv_fallback() {
        let sample = json!({
            "format": { "format_name": "matroska,webm", "duration": "100.0" },
            "streams": [
                {
                    "codec_type": "video",
                    "codec_name": "h264",
                    "width": 1280,
                    "height": 720,
                    "avg_frame_rate": "12/1",
                    "pix_fmt": "yuv420p",
                    "field_order": "tt"
                },
                {
                    "codec_type": "audio",
                    "codec_name": "aac"
                }
            ]
        });
        let info = parse_ffprobe_json(&sample).expect("parse mkv ok");
        assert!(!info.is_progressive(), "tt field_order must be flagged interlaced");
        // 10 MB over 100s = 800_000 bps total - 96_000 est audio = 704_000 bps
        let eff = info.effective_video_bitrate_bps(10_000_000);
        assert_eq!(eff, 704_000);
    }
}
