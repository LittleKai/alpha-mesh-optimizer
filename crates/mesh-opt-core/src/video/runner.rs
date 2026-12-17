//! Safe, cancellable FFmpeg execution engine with HW->CPU fallback and atomic output.
//!
//! Patterns inspired by `SamRonin/dropshrink` (MIT, f750046cf703) and
//! `nathanbabcock/ffmpeg-sidecar` (MIT, 2fe66b3ce8da), fixing the upstream
//! cancellation deadlock (no mutex held across `wait()`), Windows console flash
//! (`CREATE_NO_WINDOW`), and stderr pipe exhaustion.

use crate::pipeline::ensure_distinct_paths;
use crate::types::{CancelToken, OptError, ProgressEvent};
use crate::video::detect::{configure_background_command, detect_ffmpeg, FfmpegStatus};
use crate::video::presets::{build_encode_plan_for_run_with_remux, VideoJobConfig};
use crate::video::probe::{probe_video_with_cancel, VideoMediaInfo};
use crate::video::progress::{ProgressParser, ProgressTick};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

static TEMP_VIDEO_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoOptimizationReport {
    pub input_path: String,
    pub output_path: String,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub byte_savings_pct: f64,
    pub before_width: u32,
    pub before_height: u32,
    pub after_width: u32,
    pub after_height: u32,
    pub duration_secs: f64,
    pub encoder_used: String,
    pub hw_fallback_used: bool,
    pub ffmpeg_source: String,
    pub elapsed_ms: u64,
    pub warnings: Vec<String>,
}

struct AttemptOutcome {
    exit_code: Option<i32>,
    cancelled: bool,
    stderr_tail: Vec<String>,
}

impl AttemptOutcome {
    fn success(&self) -> bool {
        !self.cancelled && self.exit_code == Some(0)
    }
}

fn make_temp_output_path(out_path: &Path, ext: &str) -> Result<PathBuf, OptError> {
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let seq = TEMP_VIDEO_COUNTER.fetch_add(1, Ordering::Relaxed);
    let stem = out_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("video");
    Ok(parent.join(format!(".{stem}.tmp_{}_{}.{}", std::process::id(), seq, ext)))
}

fn make_passlog_prefix(out_path: &Path) -> Result<PathBuf, OptError> {
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let seq = TEMP_VIDEO_COUNTER.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(".alpha_2pass_{}_{}", std::process::id(), seq)))
}

fn passlog_artifact_paths(prefix: &Path) -> Vec<PathBuf> {
    let base = prefix.to_string_lossy();
    vec![
        prefix.to_path_buf(),
        PathBuf::from(format!("{base}-0.log")),
        PathBuf::from(format!("{base}-0.log.mbtree")),
        PathBuf::from(format!("{base}-0.log.temp")),
        PathBuf::from(format!("{base}-0.log.mbtree.temp")),
        PathBuf::from(format!("{base}-0.log.mbtree.tmp")),
    ]
}

struct TempFileGuard {
    path: PathBuf,
    active: bool,
    extra_paths: Vec<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            active: true,
            extra_paths: Vec::new(),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn track_extra(&mut self, path: PathBuf) {
        self.extra_paths.push(path);
    }

    fn track_passlog(&mut self, prefix: &Path) {
        self.extra_paths.extend(passlog_artifact_paths(prefix));
    }

    fn cleanup_extras(&self) {
        for p in &self.extra_paths {
            let _ = fs::remove_file(p);
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(&self.path);
        }
        self.cleanup_extras();
    }
}

fn replace_file_atomic(tmp_path: &Path, dest_path: &Path) -> Result<(), OptError> {
    if dest_path.is_dir() {
        return Err(OptError::Video(format!(
            "Output path '{}' is an existing directory; specify a file path.",
            dest_path.display()
        )));
    }
    match fs::rename(tmp_path, dest_path) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if !dest_path.is_file() {
                return Err(OptError::Io(first_err));
            }
            // Safe backup-and-rollback overwrite so existing `dest_path` is never lost if rename fails.
            let seq = TEMP_VIDEO_COUNTER.fetch_add(1, Ordering::Relaxed);
            let backup_name = format!(
                ".{}.bak_{}_{}",
                dest_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("output"),
                std::process::id(),
                seq
            );
            let backup_path = dest_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .join(backup_name);
            fs::rename(dest_path, &backup_path)?;
            match fs::rename(tmp_path, dest_path) {
                Ok(()) => {
                    let _ = fs::remove_file(&backup_path);
                    Ok(())
                }
                Err(rename_err) => {
                    // Roll back original destination file.
                    let _ = fs::rename(&backup_path, dest_path);
                    Err(OptError::Io(rename_err))
                }
            }
        }
    }
}

fn drain_lines_lossy<R: BufRead, F: FnMut(&str)>(mut reader: R, mut on_line: F) {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                let line = String::from_utf8_lossy(&buf);
                on_line(&line);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_ffmpeg_attempt<F>(
    ffmpeg_path: &str,
    args: &[String],
    total_secs: Option<f64>,
    progress_start: f64,
    progress_span: f64,
    phase_label: &str,
    cancel: &CancelToken,
    on_progress: &mut F,
) -> Result<AttemptOutcome, OptError>
where
    F: FnMut(ProgressEvent),
{
    cancel.check()?;

    let mut cmd = Command::new(ffmpeg_path);
    configure_background_command(&mut cmd);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| OptError::Video(format!("Failed to spawn ffmpeg: {e}")))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let (tx, rx) = mpsc::channel::<ProgressTick>();

    let progress_thread = std::thread::spawn(move || {
        if let Some(stdout) = stdout_pipe {
            let mut parser = ProgressParser::new(total_secs);
            let mut emit_open = true;
            // Always drain stdout lossily to EOF so non-UTF-8 bytes or trailing output
            // after `progress=end` never trigger SIGPIPE/broken-pipe during +faststart.
            drain_lines_lossy(BufReader::new(stdout), |line| {
                if !emit_open {
                    return;
                }
                if let Some(tick) = parser.feed(line) {
                    let finished = tick.finished;
                    if tx.send(tick).is_err() || finished {
                        emit_open = false;
                    }
                }
            });
        }
    });

    // Always drain stderr concurrently and lossily to EOF so verbose or non-UTF-8
    // ffmpeg output never deadlocks on a full OS pipe or aborts diagnostics.
    let stderr_thread = std::thread::spawn(move || {
        let mut tail: Vec<String> = Vec::new();
        if let Some(stderr) = stderr_pipe {
            drain_lines_lossy(BufReader::new(stderr), |line| {
                if tail.len() >= 16 {
                    tail.remove(0);
                }
                tail.push(line.to_string());
            });
        }
        tail
    });

    let mut cancelled = false;
    let exit_code = loop {
        while let Ok(tick) = rx.try_recv() {
            let local_pct = f64::from(tick.percent.unwrap_or(0.0).clamp(0.0, 100.0));
            let scaled = (progress_start + (local_pct / 100.0) * progress_span).clamp(0.0, 100.0);
            let done = scaled.round() as usize;
            let msg = match (tick.fps, tick.kbps, tick.eta_secs) {
                (Some(fps), Some(kbps), Some(eta)) => {
                    format!("{phase_label} ({done}% · {fps:.0} fps · {kbps} kbps · ETA {eta}s)...")
                }
                (Some(fps), _, _) => format!("{phase_label} ({done}% · {fps:.0} fps)..."),
                _ => format!("{phase_label} ({done}%)..."),
            };
            on_progress(ProgressEvent {
                phase: "video_encode".to_string(),
                done,
                total: 100,
                message: msg,
            });
        }

        if cancel.is_cancelled() {
            cancelled = true;
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }

        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let _ = progress_thread.join();
    let stderr_tail = stderr_thread.join().unwrap_or_default();

    Ok(AttemptOutcome {
        exit_code,
        cancelled,
        stderr_tail,
    })
}

pub(crate) fn require_ffmpeg(custom_dir: Option<&str>) -> Result<(FfmpegStatus, String, String), OptError> {
    let status = detect_ffmpeg(custom_dir);
    let Some(ffmpeg_path) = status.ffmpeg_path.clone() else {
        return Err(OptError::Video(
            "FFmpeg not found. Install FFmpeg on your system PATH, place LGPL ffmpeg/ffprobe inside the app 'binaries/' folder, or pass --ffmpeg-dir.".to_string(),
        ));
    };
    let Some(ffprobe_path) = status.ffprobe_path.clone() else {
        return Err(OptError::Video(
            "FFprobe not found next to FFmpeg or on PATH. Ensure both ffmpeg and ffprobe are available.".to_string(),
        ));
    };
    Ok((status, ffmpeg_path, ffprobe_path))
}

pub fn optimize_video_file_with_info<F>(
    in_path: &Path,
    out_path: &Path,
    cfg: &VideoJobConfig,
    pre_info: Option<&VideoMediaInfo>,
    cancel: &CancelToken,
    mut on_progress: F,
) -> Result<VideoOptimizationReport, OptError>
where
    F: FnMut(ProgressEvent),
{
    let started = Instant::now();
    cancel.check()?;
    ensure_distinct_paths(in_path, out_path)?;
    if out_path.is_dir() {
        return Err(OptError::Video(format!(
            "Output path '{}' is an existing directory; specify a file path.",
            out_path.display()
        )));
    }

    let input_bytes = fs::metadata(in_path)?.len();
    let (status, ffmpeg_path, ffprobe_path) = require_ffmpeg(cfg.ffmpeg_dir.as_deref())?;

    on_progress(ProgressEvent {
        phase: "video_probe".to_string(),
        done: 0,
        total: 100,
        message: "Probing video stream metadata...".to_string(),
    });
    let info = match pre_info {
        Some(existing) => existing.clone(),
        None => probe_video_with_cancel(&ffprobe_path, in_path, Some(cancel))?,
    };

    let out_ext = cfg.codec.container_ext();
    let mut tmp_guard = TempFileGuard::new(make_temp_output_path(out_path, out_ext)?);
    let tmp_out = tmp_guard.path().to_path_buf();
    let passlog_prefix = if cfg.target_size_mb.is_some() {
        let p = make_passlog_prefix(out_path)?;
        tmp_guard.track_passlog(&p);
        Some(p)
    } else {
        None
    };

    let mut effective_cfg = cfg.clone();
    let mut warnings = Vec::new();
    let mut hw_fallback_used = false;
    let mut allow_stream_copy = true;
    let mut two_pass_retry_done = false;
    let mut bitrate_scale = 1.0_f64;
    let total_secs = (info.duration_secs > 0.0).then_some(info.duration_secs);

    let (encoder_used, plan_w, plan_h) = loop {
        let plan = build_encode_plan_for_run_with_remux(
            &effective_cfg,
            &status,
            &info,
            in_path,
            &tmp_out,
            input_bytes,
            passlog_prefix.as_deref(),
            bitrate_scale,
            allow_stream_copy,
        )?;

        let outcome = if let Some(p1_args) = &plan.pass1_args {
            let p1 = run_ffmpeg_attempt(
                &ffmpeg_path,
                p1_args,
                total_secs,
                0.0,
                40.0,
                "Analyzing video (Pass 1/2)",
                cancel,
                &mut on_progress,
            )?;
            if p1.cancelled {
                let _ = fs::remove_file(&tmp_out);
                return Err(OptError::Cancelled);
            }
            if !p1.success() {
                p1
            } else {
                run_ffmpeg_attempt(
                    &ffmpeg_path,
                    &plan.args,
                    total_secs,
                    40.0,
                    60.0,
                    "Encoding video (Pass 2/2)",
                    cancel,
                    &mut on_progress,
                )?
            }
        } else {
            let label = if plan.is_stream_copy {
                "Remuxing video (stream copy)"
            } else {
                "Encoding video"
            };
            run_ffmpeg_attempt(
                &ffmpeg_path,
                &plan.args,
                total_secs,
                0.0,
                100.0,
                label,
                cancel,
                &mut on_progress,
            )?
        };

        if outcome.cancelled {
            let _ = fs::remove_file(&tmp_out);
            return Err(OptError::Cancelled);
        }
        if outcome.success() {
            let out_len = fs::metadata(&tmp_out).map(|m| m.len()).unwrap_or(0);

            // P4: Max 1 deterministic 2-pass overshoot retry when output exceeds target_size_mb by > 1.5%.
            if !two_pass_retry_done && plan.pass1_args.is_some() {
                if let Some(target_mb) = effective_cfg.target_size_mb {
                    let target_bytes = (target_mb.clamp(1.0, 2000.0) * 1_048_576.0).round() as u64;
                    if out_len > 0 && target_bytes > 0 && out_len as f64 > target_bytes as f64 * 1.015 {
                        two_pass_retry_done = true;
                        bitrate_scale = ((target_bytes as f64 / out_len as f64) * 0.98).clamp(0.55, 0.96);
                        let _ = fs::remove_file(&tmp_out);
                        tmp_guard.cleanup_extras();
                        warnings.push(format!(
                            "Initial 2-pass output ({:.1} MB) exceeded target {:.1} MB; refined bitrate scale to {:.2}x.",
                            out_len as f64 / 1_048_576.0,
                            target_mb,
                            bitrate_scale
                        ));
                        on_progress(ProgressEvent {
                            phase: "video_encode".to_string(),
                            done: 0,
                            total: 100,
                            message: "Refining 2-pass bitrate to fit target MB...".to_string(),
                        });
                        continue;
                    }
                }
            }

            // P2 Anti-Bloat Guard: if HW encode bloated >= input_bytes and CPU libx264 is available,
            // retry once on CPU libx264 and keep whichever valid output is smaller.
            if input_bytes > 0 && out_len >= input_bytes && plan.hw_encoder.is_some() && status.has_x264 {
                let hw_backup = make_temp_output_path(out_path, out_ext)?;
                tmp_guard.track_extra(hw_backup.clone());
                if fs::rename(&tmp_out, &hw_backup).is_ok() {
                    let mut cpu_cfg = effective_cfg.clone();
                    cpu_cfg.hw_accel = false;
                    let cpu_plan = build_encode_plan_for_run_with_remux(
                        &cpu_cfg,
                        &status,
                        &info,
                        in_path,
                        &tmp_out,
                        input_bytes,
                        None,
                        1.0,
                        false,
                    )?;
                    on_progress(ProgressEvent {
                        phase: "video_encode".to_string(),
                        done: 0,
                        total: 100,
                        message: "Hardware output inflated; retrying with CPU libx264...".to_string(),
                    });
                    let cpu_out = run_ffmpeg_attempt(
                        &ffmpeg_path,
                        &cpu_plan.args,
                        total_secs,
                        0.0,
                        100.0,
                        "Re-encoding with CPU libx264",
                        cancel,
                        &mut on_progress,
                    )?;
                    if cpu_out.cancelled {
                        let _ = fs::remove_file(&tmp_out);
                        return Err(OptError::Cancelled);
                    }
                    let cpu_len = if cpu_out.success() {
                        fs::metadata(&tmp_out).map(|m| m.len()).unwrap_or(0)
                    } else {
                        0
                    };
                    if cpu_len > 0 && cpu_len < out_len {
                        hw_fallback_used = true;
                        warnings.extend(cpu_plan.notes);
                        warnings.push(format!(
                            "Hardware encoder '{}' inflated output ({:.1} MB >= {:.1} MB); kept smaller CPU libx264 result ({:.1} MB).",
                            plan.encoder_used,
                            out_len as f64 / 1_048_576.0,
                            input_bytes as f64 / 1_048_576.0,
                            cpu_len as f64 / 1_048_576.0
                        ));
                        break (cpu_plan.encoder_used, cpu_plan.target_width, cpu_plan.target_height);
                    } else {
                        let _ = fs::remove_file(&tmp_out);
                        let _ = fs::rename(&hw_backup, &tmp_out);
                    }
                }
            }

            warnings.extend(plan.notes);
            break (plan.encoder_used, plan.target_width, plan.target_height);
        }

        // Stream-copy remux failed at runtime -> clean up partial temp and fall back once to re-encoding.
        if plan.is_stream_copy && allow_stream_copy {
            let _ = fs::remove_file(&tmp_out);
            allow_stream_copy = false;
            warnings.push(
                "Stream-copy remux failed at runtime; automatically fell back to re-encoding."
                    .to_string(),
            );
            on_progress(ProgressEvent {
                phase: "video_encode".to_string(),
                done: 0,
                total: 100,
                message: "Stream-copy remux failed; re-encoding video...".to_string(),
            });
            continue;
        }

        // Hardware encoder failed at runtime -> clean up partial temp and retry once on CPU.
        if plan.hw_encoder.is_some() && effective_cfg.hw_accel {
            let _ = fs::remove_file(&tmp_out);
            effective_cfg.hw_accel = false;
            hw_fallback_used = true;
            warnings.push(format!(
                "Hardware encoder '{}' failed at runtime; automatically fell back to CPU encoding.",
                plan.encoder_used
            ));
            on_progress(ProgressEvent {
                phase: "video_encode".to_string(),
                done: 0,
                total: 100,
                message: "Hardware encoder unavailable; retrying with CPU encoder...".to_string(),
            });
            continue;
        }

        let _ = fs::remove_file(&tmp_out);
        let tail: Vec<&str> = outcome
            .stderr_tail
            .iter()
            .rev()
            .take(4)
            .rev()
            .map(String::as_str)
            .collect();
        let detail = if tail.is_empty() {
            format!("exit code {:?}", outcome.exit_code)
        } else {
            tail.join(" | ")
        };
        return Err(OptError::Video(format!("FFmpeg encode failed: {detail}")));
    };

    let output_bytes = fs::metadata(&tmp_out).map(|m| m.len()).unwrap_or(0);
    if output_bytes == 0 {
        let _ = fs::remove_file(&tmp_out);
        return Err(OptError::Video(
            "FFmpeg produced an empty output file.".to_string(),
        ));
    }

    // Re-probe output to get authoritative final dimensions for crop rescaling & reporting.
    let (after_width, after_height) = match probe_video_with_cancel(&ffprobe_path, &tmp_out, Some(cancel)) {
        Ok(after) => (after.width, after.height),
        Err(OptError::Cancelled) => return Err(OptError::Cancelled),
        Err(_) => (plan_w, plan_h),
    };

    if input_bytes > 0 && output_bytes >= input_bytes && encoder_used != "copy" {
        warnings.push(format!(
            "Compressed output ({output_bytes} bytes) is not smaller than input ({input_bytes} bytes). Consider a higher CRF or lower resolution."
        ));
    }

    replace_file_atomic(&tmp_out, out_path)?;
    tmp_guard.disarm();

    let byte_savings_pct = if input_bytes > 0 {
        ((1.0 - (output_bytes as f64 / input_bytes as f64)) * 1000.0).round() / 10.0
    } else {
        0.0
    };

    on_progress(ProgressEvent {
        phase: "done".to_string(),
        done: 100,
        total: 100,
        message: "Done".to_string(),
    });

    Ok(VideoOptimizationReport {
        input_path: in_path.to_string_lossy().into_owned(),
        output_path: out_path.to_string_lossy().into_owned(),
        input_bytes,
        output_bytes,
        byte_savings_pct,
        before_width: info.width,
        before_height: info.height,
        after_width,
        after_height,
        duration_secs: info.duration_secs,
        encoder_used,
        hw_fallback_used,
        ffmpeg_source: status.source,
        elapsed_ms: started.elapsed().as_millis() as u64,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{analyze_video_file, optimize_video_file, probe_video};

    #[test]
    fn temp_guard_cleans_on_drop_and_replace_rolls_back_on_missing_tmp() {
        let dir = std::env::temp_dir().join(format!(
            "alpha_mesh_opt_temp_guard_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let temp_file = dir.join(".staging.tmp.mp4");
        fs::write(&temp_file, b"partial").unwrap();
        {
            let _g = TempFileGuard::new(temp_file.clone());
        }
        assert!(!temp_file.exists(), "TempFileGuard must delete temp file on drop");

        let dest = dir.join("existing.mp4");
        fs::write(&dest, b"original-data").unwrap();
        let missing_tmp = dir.join("does_not_exist.tmp.mp4");
        assert!(replace_file_atomic(&missing_tmp, &dest).is_err());
        assert_eq!(
            fs::read(&dest).unwrap(),
            b"original-data",
            "existing destination must be rolled back intact on rename failure"
        );

        // Existing directory must NEVER be displaced into a .bak folder or replaced by a file.
        let existing_dir = dir.join("keep_me_dir");
        fs::create_dir_all(&existing_dir).unwrap();
        let sentinel = existing_dir.join("important.txt");
        fs::write(&sentinel, b"do-not-clobber").unwrap();
        let good_tmp = dir.join(".good.tmp.mp4");
        fs::write(&good_tmp, b"fake-mp4").unwrap();
        assert!(replace_file_atomic(&good_tmp, &existing_dir).is_err());
        assert!(existing_dir.is_dir(), "existing directory must remain a directory");
        assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-clobber");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bug_9_temp_file_guard_cleans_passlog_and_mbtree_on_drop() {
        let dir = std::env::temp_dir().join(format!(
            "alpha_mesh_opt_2pass_guard_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let out_tmp = dir.join(".out.tmp.mp4");
        let log_prefix = dir.join(".alpha_2pass_test");
        let log_file = PathBuf::from(format!("{}-0.log", log_prefix.display()));
        let mbtree_file = PathBuf::from(format!("{}-0.log.mbtree", log_prefix.display()));
        fs::write(&out_tmp, b"mp4").unwrap();
        fs::write(&log_file, b"pass1-stats").unwrap();
        fs::write(&mbtree_file, b"mbtree-stats").unwrap();

        // Even when the main output is disarmed (renamed successfully), passlogs MUST still be deleted.
        {
            let mut g = TempFileGuard::new(out_tmp.clone());
            g.track_passlog(&log_prefix);
            g.disarm();
        }
        assert!(out_tmp.exists(), "disarmed main temp stays untouched");
        assert!(!log_file.exists(), "passlog -0.log must be cleaned up on drop");
        assert!(!mbtree_file.exists(), "passlog -0.log.mbtree must be cleaned up on drop");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drain_lines_lossy_continues_past_non_utf8_bytes() {
        let raw: &[u8] = b"ok1\nbad\xff\xfeline\r\nreal error\n";
        let mut lines = Vec::new();
        drain_lines_lossy(BufReader::new(raw), |line| lines.push(line.to_string()));
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "ok1");
        assert!(lines[1].starts_with("bad") && lines[1].ends_with("line"));
        assert_eq!(lines[2], "real error");
    }

    #[test]
    fn real_ffmpeg_downscale_and_alpha_stamp_roundtrip_when_installed() {
        let status = detect_ffmpeg(None);
        let (Some(ff), Some(fp)) = (status.ffmpeg_path.as_deref(), status.ffprobe_path.as_deref())
        else {
            // Skip cleanly on environments without FFmpeg installed.
            return;
        };

        let dir = std::env::temp_dir().join(format!(
            "alpha_mesh_opt_vid_test_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let src = dir.join("stage_test_4k.mp4");
        let dst = dir.join("stage_test_opt.mp4");

        // Synthesize a 1-second 2560x1440 60fps clip with audio.
        let mut gen = Command::new(ff);
        configure_background_command(&mut gen);
        let gen_ok = gen
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=2560x1440:rate=60:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:v",
                if status.has_x264 {
                    "libx264"
                } else if status.has_openh264 {
                    "libopenh264"
                } else {
                    "mpeg4"
                },
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
            ])
            .arg(&src)
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());

        if !gen_ok {
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        let cancel = CancelToken::new();
        let analysis = analyze_video_file(&src, None, &cancel).expect("analyze video ok");
        assert_eq!((analysis.info.width, analysis.info.height), (2560, 1440));
        assert!(analysis.heavy);
        assert!(!analysis.info.alpha_stamped);

        let cfg = VideoJobConfig {
            max_height: 720,
            max_fps: 30,
            crf: 26,
            strip_audio: true,
            hw_accel: false,
            ..Default::default()
        };
        let report =
            optimize_video_file(&src, &dst, &cfg, &cancel, |_| {}).expect("optimize video ok");
        assert_eq!((report.before_width, report.before_height), (2560, 1440));
        assert_eq!((report.after_width, report.after_height), (1280, 720));
        assert!(report.output_bytes > 0);

        let probed = probe_video(fp, &dst).expect("probe output ok");
        assert_eq!((probed.width, probed.height), (1280, 720));
        assert!(!probed.has_audio);
        assert!(
            probed.alpha_stamped,
            "encoded video must carry alphaVideoOptimizer/1 metadata stamp"
        );

        // Pre-cancelled token must abort immediately without writing destination.
        let cancelled = CancelToken::new();
        cancelled.cancel();
        let dst_cancel = dir.join("should_not_exist.mp4");
        let err = optimize_video_file(&src, &dst_cancel, &cfg, &cancelled, |_| {});
        assert!(matches!(err, Err(OptError::Cancelled)));
        assert!(!dst_cancel.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
