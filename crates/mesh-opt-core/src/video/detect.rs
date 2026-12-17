//! Offline 4-tier FFmpeg / FFprobe discovery and hardware encoder verification.
//!
//! Architecture patterns inspired by `SamRonin/dropshrink` (MIT, f750046cf703)
//! and `nathanbabcock/ffmpeg-sidecar` (MIT, 2fe66b3ce8da). Strictly offline:
//! never downloads binaries over the network.

use crate::types::{CancelToken, OptError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Configures a spawned `ffmpeg`/`ffprobe` command so Windows GUI builds never flash a console.
pub(crate) fn configure_background_command(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmfQvbrPolarity {
    #[default]
    Unknown,
    /// Higher `-qvbr_quality_level` produces larger bitrate (inverted relative to x264 CRF).
    HigherIsLarger,
    /// Lower `-qvbr_quality_level` produces larger bitrate (same direction as x264 CRF).
    LowerIsLarger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HwEncoderProfile {
    #[default]
    Baseline,
    /// Vendor enhanced flags verified via multi-frame 640x360 testsrc2 probe.
    Enhanced,
    /// AMF enhanced QVBR+VBAQ+preanalysis without B-frames (RDNA 2 / VCN 3.0 fallback).
    EnhancedNoBframes,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HwAccelStatus {
    pub available: bool,
    pub encoders: Vec<String>,
    pub vendor: Option<String>,
    #[serde(default)]
    pub encoder_profiles: BTreeMap<String, HwEncoderProfile>,
    #[serde(default)]
    pub amf_qvbr_polarity: AmfQvbrPolarity,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FfmpegStatus {
    pub ffmpeg_path: Option<String>,
    pub ffprobe_path: Option<String>,
    pub version: Option<String>,
    /// "custom" | "system" | "sidecar" | "bundled" | "none"
    pub source: String,
    pub has_x264: bool,
    pub has_openh264: bool,
    pub has_vp9: bool,
    pub has_aac: bool,
    pub has_opus: bool,
    pub hw_accel: HwAccelStatus,
}

impl Default for FfmpegStatus {
    fn default() -> Self {
        Self {
            ffmpeg_path: None,
            ffprobe_path: None,
            version: None,
            source: "none".to_string(),
            has_x264: false,
            has_openh264: false,
            has_vp9: false,
            has_aac: false,
            has_opus: false,
            hw_accel: HwAccelStatus::default(),
        }
    }
}

const HW_H264_CANDIDATES: &[&str] = &[
    "h264_nvenc",
    "h264_qsv",
    "h264_amf",
    "h264_mf",
    "h264_videotoolbox",
    "h264_vaapi",
];

fn vendor_of(encoder: &str) -> Option<&'static str> {
    if encoder.ends_with("nvenc") {
        Some("nvidia")
    } else if encoder.ends_with("qsv") {
        Some("intel")
    } else if encoder.ends_with("amf") {
        Some("amd")
    } else if encoder.ends_with("mf") {
        Some("windows_mf")
    } else if encoder.ends_with("videotoolbox") {
        Some("apple")
    } else if encoder.ends_with("vaapi") {
        Some("vaapi")
    } else {
        None
    }
}

fn encoder_supported_on_platform(encoder: &str) -> bool {
    if encoder.ends_with("videotoolbox") {
        cfg!(target_os = "macos")
    } else if encoder.ends_with("vaapi") {
        cfg!(target_os = "linux")
    } else if encoder.ends_with("_mf") || encoder.ends_with("_amf") {
        cfg!(windows)
    } else {
        !cfg!(target_os = "macos")
    }
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

fn sidecar_triple_name(name: &str) -> Option<String> {
    let triple = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        ("windows", "aarch64") => "aarch64-pc-windows-msvc",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        _ => return None,
    };
    let ext = if cfg!(windows) { ".exe" } else { "" };
    Some(format!("{name}-{triple}{ext}"))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let target = exe_name(name);
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(&target);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn common_system_locations(name: &str) -> Vec<PathBuf> {
    let target = exe_name(name);
    let mut dirs = Vec::new();
    if cfg!(windows) {
        dirs.push(PathBuf::from(r"C:\ffmpeg\bin"));
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let local_p = PathBuf::from(local);
            dirs.push(local_p.join("Microsoft").join("WinGet").join("Links"));
            dirs.push(local_p.join("Programs").join("ffmpeg").join("bin"));
        }
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            dirs.push(PathBuf::from(pf).join("ffmpeg").join("bin"));
        }
    } else if cfg!(target_os = "macos") {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
    } else {
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/usr/bin"));
    }
    dirs.into_iter().map(|d| d.join(&target)).collect()
}

fn sidecar_candidates(name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let target = exe_name(name);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if let Some(triple) = sidecar_triple_name(name) {
                out.push(dir.join(triple));
            }
            out.push(dir.join(&target));
        }
    }
    out
}

fn bundled_candidates(name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let target = exe_name(name);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("binaries").join(&target));
            // macOS .app bundle: Contents/MacOS/<exe> -> Contents/Resources/binaries/<bin>
            if let Some(contents) = dir.parent() {
                out.push(contents.join("Resources").join("binaries").join(&target));
                out.push(contents.join("Resources").join(&target));
            }
        }
    }
    // Dev checkout fallback anchored at compile-time workspace root (never untrusted CWD).
    #[cfg(debug_assertions)]
    {
        if let Some(repo_root) = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
        {
            out.push(repo_root.join("binaries").join(&target));
        }
    }
    out
}

fn custom_candidates(custom_dir: &str, name: &str) -> Vec<PathBuf> {
    let target = exe_name(name);
    let trimmed = custom_dir.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let dir = PathBuf::from(trimmed);
    let mut out = Vec::new();
    if dir.is_file() {
        if name == "ffmpeg" {
            out.push(dir.clone());
        }
        if let Some(parent) = dir.parent() {
            if let Some(triple) = sidecar_triple_name(name) {
                out.push(parent.join(triple));
            }
            out.push(parent.join(&target));
        }
    } else {
        out.push(dir.join(&target));
        out.push(dir.join("bin").join(&target));
        if let Some(triple) = sidecar_triple_name(name) {
            out.push(dir.join(triple));
        }
    }
    out
}

const MAX_PIPE_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

fn read_pipe_bounded<R: std::io::Read>(mut reader: R, limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = limit.saturating_sub(out.len());
                if remaining > 0 {
                    out.extend_from_slice(&chunk[..n.min(remaining)]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

pub(crate) fn run_with_timeout_cancel(
    cmd: &mut Command,
    timeout: Duration,
    cancel: Option<&CancelToken>,
) -> Result<Option<std::process::Output>, OptError> {
    if let Some(tok) = cancel {
        tok.check()?;
    }
    configure_background_command(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let Ok(mut child) = cmd.spawn() else {
        return Ok(None);
    };
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_thread = std::thread::spawn(move || {
        stdout_pipe
            .map(|p| read_pipe_bounded(p, MAX_PIPE_CAPTURE_BYTES))
            .unwrap_or_default()
    });
    let err_thread = std::thread::spawn(move || {
        stderr_pipe
            .map(|p| read_pipe_bounded(p, MAX_PIPE_CAPTURE_BYTES))
            .unwrap_or_default()
    });

    let start = Instant::now();
    let mut cancelled = false;
    let status = loop {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            cancelled = true;
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    if cancelled {
        return Err(OptError::Cancelled);
    }
    Ok(status.map(|st| std::process::Output {
        status: st,
        stdout,
        stderr,
    }))
}

pub(crate) fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<std::process::Output> {
    run_with_timeout_cancel(cmd, timeout, None).ok().flatten()
}

fn binary_version(bin_path: &Path) -> Option<String> {
    let mut cmd = Command::new(bin_path);
    cmd.arg("-version");
    let output = run_with_timeout(&mut cmd, Duration::from_secs(5))?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let first = text.lines().next()?;
    let idx = first.find("version")?;
    let rest = first[idx + "version".len()..].trim();
    let ver: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
    if ver.is_empty() {
        None
    } else {
        Some(ver)
    }
}

fn list_encoders(ffmpeg_path: &Path) -> Vec<String> {
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args(["-hide_banner", "-encoders"]);
    let Some(output) = run_with_timeout(&mut cmd, Duration::from_secs(5)) else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let mut names = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut parts = line.split_whitespace();
        let Some(flags) = parts.next() else {
            continue;
        };
        if flags.len() < 6 {
            continue;
        }
        if let Some(name) = parts.next() {
            names.push(name.to_string());
        }
    }
    names
}

fn hw_verify_args_for_profile(encoder: &str, profile: HwEncoderProfile) -> Vec<&str> {
    let mut args = vec!["-hide_banner", "-v", "error", "-nostdin"];
    if encoder.ends_with("vaapi") {
        args.extend([
            "-init_hw_device",
            "vaapi=va:/dev/dri/renderD128",
            "-filter_hw_device",
            "va",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=640x360:r=24:d=0.35",
            "-vf",
            "format=nv12,hwupload=extra_hw_frames=8",
        ]);
    } else {
        args.extend(["-f", "lavfi", "-i", "testsrc2=s=640x360:r=24:d=0.35"]);
    }
    args.extend(["-c:v", encoder]);
    match (encoder, profile) {
        ("h264_amf", HwEncoderProfile::Enhanced) => args.extend([
            "-quality",
            "quality",
            "-rc",
            "qvbr",
            "-qvbr_quality_level",
            "24",
            "-vbaq",
            "1",
            "-preanalysis",
            "1",
            "-bf",
            "3",
            "-pix_fmt",
            "yuv420p",
        ]),
        ("h264_amf", HwEncoderProfile::EnhancedNoBframes) => args.extend([
            "-quality",
            "quality",
            "-rc",
            "qvbr",
            "-qvbr_quality_level",
            "24",
            "-vbaq",
            "1",
            "-preanalysis",
            "1",
            "-pix_fmt",
            "yuv420p",
        ]),
        ("h264_amf", HwEncoderProfile::Baseline) => args.extend([
            "-quality",
            "balanced",
            "-rc",
            "vbr_peak",
            "-b:v",
            "1500k",
            "-maxrate",
            "2250k",
            "-bufsize",
            "3000k",
            "-pix_fmt",
            "yuv420p",
        ]),
        ("h264_nvenc", HwEncoderProfile::Enhanced) => args.extend([
            "-preset",
            "p5",
            "-tune",
            "hq",
            "-rc",
            "vbr",
            "-cq",
            "24",
            "-b:v",
            "0",
            "-spatial-aq",
            "1",
            "-temporal-aq",
            "1",
            "-rc-lookahead",
            "32",
            "-aq-strength",
            "8",
            "-bf",
            "4",
            "-b_ref_mode",
            "middle",
            "-pix_fmt",
            "yuv420p",
        ]),
        ("h264_nvenc", _) => args.extend([
            "-preset",
            "p5",
            "-rc",
            "vbr",
            "-cq",
            "24",
            "-b:v",
            "0",
            "-spatial-aq",
            "1",
            "-pix_fmt",
            "yuv420p",
        ]),
        ("h264_qsv", HwEncoderProfile::Enhanced) => args.extend([
            "-preset",
            "medium",
            "-global_quality",
            "24",
            "-look_ahead",
            "1",
            "-extbrc",
            "1",
            "-pix_fmt",
            "yuv420p",
        ]),
        ("h264_qsv", _) => args.extend([
            "-preset",
            "medium",
            "-global_quality",
            "24",
            "-pix_fmt",
            "yuv420p",
        ]),
        ("h264_videotoolbox", HwEncoderProfile::Enhanced) => args.extend([
            "-profile:v",
            "high",
            "-q:v",
            "68",
            "-allow_sw",
            "0",
            "-g",
            "48",
            "-bf",
            "3",
            "-pix_fmt",
            "yuv420p",
        ]),
        ("h264_videotoolbox", _) => args.extend(["-q:v", "68", "-g", "48", "-pix_fmt", "yuv420p"]),
        ("h264_vaapi", HwEncoderProfile::Enhanced) => args.extend(["-qp", "24", "-bf", "3", "-g", "48"]),
        ("h264_vaapi", _) => args.extend(["-qp", "24", "-g", "48"]),
        ("h264_mf", _) => {
            // Require a real hardware Media Foundation MFT; without `-hw_encoding 1`,
            // Windows silently falls back to the software Constrained Baseline MFT.
            args.extend(["-hw_encoding", "1", "-pix_fmt", "yuv420p"]);
        }
        _ => {}
    }
    args.extend(["-frames:v", "8", "-f", "null", "-"]);
    args
}

pub(crate) fn classify_amf_qvbr_polarity(bytes_q18: usize, bytes_q38: usize) -> AmfQvbrPolarity {
    if bytes_q18 == 0 || bytes_q38 == 0 {
        return AmfQvbrPolarity::Unknown;
    }
    if bytes_q38.saturating_mul(100) >= bytes_q18.saturating_mul(115) {
        AmfQvbrPolarity::HigherIsLarger
    } else if bytes_q18.saturating_mul(100) >= bytes_q38.saturating_mul(115) {
        AmfQvbrPolarity::LowerIsLarger
    } else {
        AmfQvbrPolarity::Unknown
    }
}

fn measure_amf_qvbr_bytes(ffmpeg_path: &Path, profile: HwEncoderProfile, q: &str) -> Option<usize> {
    let mut args = vec![
        "-hide_banner",
        "-v",
        "error",
        "-nostdin",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=640x360:r=24:d=0.6",
        "-c:v",
        "h264_amf",
        "-quality",
        "quality",
        "-rc",
        "qvbr",
        "-qvbr_quality_level",
        q,
        "-vbaq",
        "1",
        "-preanalysis",
        "1",
    ];
    if profile == HwEncoderProfile::Enhanced {
        args.extend(["-bf", "3"]);
    }
    args.extend(["-pix_fmt", "yuv420p", "-frames:v", "14", "-f", "h264", "pipe:1"]);

    let mut cmd = Command::new(ffmpeg_path);
    cmd.args(args);
    let out = run_with_timeout(&mut cmd, Duration::from_secs(6))?;
    if out.status.success() && !out.stdout.is_empty() {
        Some(out.stdout.len())
    } else {
        None
    }
}

fn probe_amf_qvbr_polarity(ffmpeg_path: &Path, profile: HwEncoderProfile) -> AmfQvbrPolarity {
    let Some(b18) = measure_amf_qvbr_bytes(ffmpeg_path, profile, "18") else {
        return AmfQvbrPolarity::Unknown;
    };
    let Some(b38) = measure_amf_qvbr_bytes(ffmpeg_path, profile, "38") else {
        return AmfQvbrPolarity::Unknown;
    };
    classify_amf_qvbr_polarity(b18, b38)
}

fn candidate_profiles_for(encoder: &str) -> &'static [HwEncoderProfile] {
    match encoder {
        "h264_amf" => &[
            HwEncoderProfile::Enhanced,
            HwEncoderProfile::EnhancedNoBframes,
            HwEncoderProfile::Baseline,
        ],
        "h264_nvenc" | "h264_qsv" | "h264_videotoolbox" | "h264_vaapi" => {
            &[HwEncoderProfile::Enhanced, HwEncoderProfile::Baseline]
        }
        _ => &[HwEncoderProfile::Baseline],
    }
}

fn verify_hw_encoder_profile(ffmpeg_path: &Path, encoder: &str) -> Option<HwEncoderProfile> {
    for &profile in candidate_profiles_for(encoder) {
        let mut cmd = Command::new(ffmpeg_path);
        cmd.args(hw_verify_args_for_profile(encoder, profile));
        if run_with_timeout(&mut cmd, Duration::from_secs(8))
            .is_some_and(|output| output.status.success())
        {
            return Some(profile);
        }
    }
    None
}

fn detect_hw_accel(ffmpeg_path: &Path, listed: &[String]) -> HwAccelStatus {
    let mut encoders = Vec::new();
    let mut vendor = None;
    let mut encoder_profiles = BTreeMap::new();
    let mut amf_qvbr_polarity = AmfQvbrPolarity::Unknown;

    for &candidate in HW_H264_CANDIDATES {
        if !encoder_supported_on_platform(candidate) || !listed.iter().any(|e| e == candidate) {
            continue;
        }
        if let Some(mut profile) = verify_hw_encoder_profile(ffmpeg_path, candidate) {
            if candidate == "h264_amf"
                && matches!(
                    profile,
                    HwEncoderProfile::Enhanced | HwEncoderProfile::EnhancedNoBframes
                )
            {
                amf_qvbr_polarity = probe_amf_qvbr_polarity(ffmpeg_path, profile);
                if amf_qvbr_polarity == AmfQvbrPolarity::Unknown {
                    // Polarity ambiguous/non-monotonic on this driver -> lock AMF to monotonic vbr_peak.
                    profile = HwEncoderProfile::Baseline;
                }
            }
            if vendor.is_none() {
                vendor = vendor_of(candidate).map(String::from);
            }
            encoder_profiles.insert(candidate.to_string(), profile);
            encoders.push(candidate.to_string());
        }
    }

    if encoders.is_empty() {
        HwAccelStatus::default()
    } else {
        HwAccelStatus {
            available: true,
            encoders,
            vendor,
            encoder_profiles,
            amf_qvbr_polarity,
        }
    }
}

fn detect_ffmpeg_uncached(custom_dir: Option<&str>) -> FfmpegStatus {
    let env_custom = std::env::var("ALPHA_FFMPEG_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let effective_custom = custom_dir
        .filter(|s| !s.trim().is_empty())
        .or(env_custom.as_deref());

    let custom = effective_custom
        .map(|d| custom_candidates(d, "ffmpeg"))
        .unwrap_or_default();

    let mut system = Vec::new();
    if let Some(p) = find_in_path("ffmpeg") {
        system.push(p);
    }
    system.extend(common_system_locations("ffmpeg"));

    let sidecar = sidecar_candidates("ffmpeg");
    let bundled = bundled_candidates("ffmpeg");

    struct ResolvedFfmpeg {
        path: PathBuf,
        source: &'static str,
        version: String,
        listed: Vec<String>,
        probed_hw: Option<HwAccelStatus>,
    }

    // Priority: explicit custom dir -> system FFmpeg (unlocks libx264 CRF without GPL bundling)
    // -> bundled/sidecar LGPL FFmpeg (guaranteed offline fallback).
    // Validate each candidate is runnable with actually usable encoders so a broken PATH hit
    // or a minimal build with only unverified HW wrappers never blocks falling through.
    let mut resolved: Option<ResolvedFfmpeg> = None;
    let mut seen = std::collections::HashSet::<PathBuf>::new();
    for (kind, candidates) in [
        ("custom", &custom),
        ("system", &system),
        ("sidecar", &sidecar),
        ("bundled", &bundled),
    ] {
        for candidate in candidates {
            if !candidate.is_file() || !seen.insert(candidate.clone()) {
                continue;
            }
            let Some(ver) = binary_version(candidate) else {
                continue;
            };
            let listed = list_encoders(candidate);
            let has_sw = listed
                .iter()
                .any(|e| matches!(e.as_str(), "libx264" | "libopenh264" | "libvpx-vp9"));
            let probed_hw = if has_sw {
                None
            } else {
                let has_hw_candidate = listed.iter().any(|e| {
                    HW_H264_CANDIDATES.contains(&e.as_str()) && encoder_supported_on_platform(e)
                });
                if !has_hw_candidate {
                    continue;
                }
                let hw = detect_hw_accel(candidate, &listed);
                if !hw.available {
                    continue;
                }
                Some(hw)
            };
            resolved = Some(ResolvedFfmpeg {
                path: candidate.clone(),
                source: kind,
                version: ver,
                listed,
                probed_hw,
            });
            break;
        }
        if resolved.is_some() {
            break;
        }
    }

    let Some(ResolvedFfmpeg {
        path: ff_path,
        source,
        version,
        listed,
        probed_hw,
    }) = resolved
    else {
        return FfmpegStatus::default();
    };

    let mut ffprobe: Option<PathBuf> = None;
    if let Some(parent) = ff_path.parent() {
        let mut same_dir = Vec::new();
        if let Some(triple) = sidecar_triple_name("ffprobe") {
            same_dir.push(parent.join(triple));
        }
        same_dir.push(parent.join(exe_name("ffprobe")));
        ffprobe = same_dir
            .into_iter()
            .find(|p| p.is_file() && binary_version(p).is_some());
    }
    if ffprobe.is_none() {
        let mut fallback = Vec::new();
        if let Some(d) = effective_custom {
            fallback.extend(custom_candidates(d, "ffprobe"));
        }
        if let Some(p) = find_in_path("ffprobe") {
            fallback.push(p);
        }
        fallback.extend(common_system_locations("ffprobe"));
        fallback.extend(sidecar_candidates("ffprobe"));
        fallback.extend(bundled_candidates("ffprobe"));
        ffprobe = fallback
            .into_iter()
            .find(|p| p.is_file() && binary_version(p).is_some());
    }

    let has_x264 = listed.iter().any(|e| e == "libx264");
    let has_openh264 = listed.iter().any(|e| e == "libopenh264");
    let has_vp9 = listed.iter().any(|e| e == "libvpx-vp9");
    let has_aac = listed.iter().any(|e| e == "aac");
    let has_opus = listed.iter().any(|e| e == "libopus");
    let hw_accel = probed_hw.unwrap_or_else(|| detect_hw_accel(&ff_path, &listed));

    FfmpegStatus {
        ffmpeg_path: Some(ff_path.to_string_lossy().into_owned()),
        ffprobe_path: ffprobe.map(|p| p.to_string_lossy().into_owned()),
        version: Some(version),
        source: source.to_string(),
        has_x264,
        has_openh264,
        has_vp9,
        has_aac,
        has_opus,
        hw_accel,
    }
}

static DEFAULT_FFMPEG_CACHE: OnceLock<FfmpegStatus> = OnceLock::new();

/// Detects FFmpeg/FFprobe availability and verified hardware encoders.
/// Results for the default lookup (`custom_dir = None` and unset `ALPHA_FFMPEG_DIR`)
/// are cached for the lifetime of the process.
pub fn detect_ffmpeg(custom_dir: Option<&str>) -> FfmpegStatus {
    let has_custom = custom_dir.is_some_and(|s| !s.trim().is_empty())
        || std::env::var("ALPHA_FFMPEG_DIR")
            .ok()
            .is_some_and(|s| !s.trim().is_empty());
    if has_custom {
        detect_ffmpeg_uncached(custom_dir)
    } else {
        DEFAULT_FFMPEG_CACHE
            .get_or_init(|| detect_ffmpeg_uncached(None))
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_candidates_handles_dir_and_empty() {
        assert!(custom_candidates("   ", "ffmpeg").is_empty());
        let cands = custom_candidates("/opt/tools", "ffmpeg");
        assert!(cands.len() >= 2);
        assert!(cands[0].ends_with(exe_name("ffmpeg")));
    }

    #[test]
    fn vendor_mapping_covers_all_hw_candidates() {
        for enc in HW_H264_CANDIDATES {
            assert!(vendor_of(enc).is_some(), "missing vendor for {enc}");
        }
    }

    #[test]
    fn broken_custom_ffmpeg_is_skipped_without_poisoning_result() {
        let dir = std::env::temp_dir().join(format!(
            "alpha_mesh_opt_broken_ff_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let dummy = dir.join(exe_name("ffmpeg"));
        std::fs::write(&dummy, b"not an executable").unwrap();
        let status = detect_ffmpeg(Some(dir.to_string_lossy().as_ref()));
        // Must NOT accept the broken dummy file as "custom"
        assert_ne!(status.source, "custom");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_pipe_bounded_caps_memory_and_drains_remaining_bytes() {
        let payload = vec![b'A'; 4096];
        let mut cursor = std::io::Cursor::new(payload);
        let captured = read_pipe_bounded(&mut cursor, 512);
        assert_eq!(captured.len(), 512);
        assert_eq!(cursor.position(), 4096, "must drain pipe to EOF even after cap");
    }

    #[test]
    fn bug_8_h264_mf_verify_requires_hw_encoding() {
        let mf_args = hw_verify_args_for_profile("h264_mf", HwEncoderProfile::Baseline);
        assert!(
            mf_args.windows(2).any(|w| w == ["-hw_encoding", "1"]),
            "h264_mf probe must enforce -hw_encoding 1 so software MFT never masquerades as GPU HW"
        );
        assert!(
            mf_args.iter().any(|a| a.contains("testsrc2=s=640x360")),
            "HW probe must use 640x360 multi-frame testsrc2 so AMF/NVENC/QSV validate real flags"
        );
        let nv_args = hw_verify_args_for_profile("h264_nvenc", HwEncoderProfile::Enhanced);
        assert!(!nv_args.contains(&"-hw_encoding"));
        assert!(!nv_args.contains(&"-lookahead_level"), "RTX 5090 ENOSYS trap");
        assert!(nv_args.iter().any(|a| a.contains("testsrc2=s=640x360")));
    }

    #[test]
    fn bug_9_amf_polarity_classifier_handles_both_directions_and_ambiguous() {
        assert_eq!(
            classify_amf_qvbr_polarity(640_000, 1_732_000),
            AmfQvbrPolarity::HigherIsLarger
        );
        assert_eq!(
            classify_amf_qvbr_polarity(1_732_000, 640_000),
            AmfQvbrPolarity::LowerIsLarger
        );
        assert_eq!(
            classify_amf_qvbr_polarity(1_000_000, 1_050_000),
            AmfQvbrPolarity::Unknown
        );
        assert_eq!(classify_amf_qvbr_polarity(0, 500_000), AmfQvbrPolarity::Unknown);
    }
}
