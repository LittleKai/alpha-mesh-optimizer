//! Incremental parser for `ffmpeg -progress pipe:1` key=value progress lines.
//!
//! Inspired by `SamRonin/dropshrink` (MIT, f750046cf703).

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub struct ProgressTick {
    pub percent: Option<f32>,
    pub eta_secs: Option<u64>,
    pub fps: Option<f32>,
    pub kbps: Option<u64>,
    pub finished: bool,
}

pub struct ProgressParser {
    total_secs: Option<f64>,
    out_secs: Option<f64>,
    fps: Option<f32>,
    kbps: Option<u64>,
    speed: Option<f32>,
    last_emit: Instant,
}

impl ProgressParser {
    pub fn new(total_secs: Option<f64>) -> Self {
        Self {
            total_secs: total_secs.filter(|d| d.is_finite() && *d > 0.0),
            out_secs: None,
            fps: None,
            kbps: None,
            speed: None,
            last_emit: Instant::now() - Duration::from_millis(500),
        }
    }

    pub fn feed(&mut self, line: &str) -> Option<ProgressTick> {
        let (key, value) = line.split_once('=')?;
        let value = value.trim();
        match key.trim() {
            // FFmpeg reports `out_time_ms` in microseconds despite its name.
            "out_time_us" | "out_time_ms" => {
                if let Ok(micros) = value.parse::<f64>() {
                    if micros.is_finite() && micros >= 0.0 {
                        self.out_secs = Some(micros / 1_000_000.0);
                    }
                }
            }
            "out_time" => {
                if let Some(secs) = parse_clock(value) {
                    self.out_secs = Some(secs);
                }
            }
            "fps" => {
                if let Ok(v) = value.parse::<f32>() {
                    if v.is_finite() && v > 0.0 {
                        self.fps = Some(v);
                    }
                }
            }
            "bitrate" => {
                self.kbps = parse_bitrate_kbps(value);
            }
            "speed" => {
                if let Ok(v) = value.trim_end_matches('x').parse::<f32>() {
                    if v.is_finite() && v > 0.0 {
                        self.speed = Some(v);
                    }
                }
            }
            "progress" => {
                let tick = self.build_tick(value == "end");
                self.last_emit = Instant::now();
                return Some(tick);
            }
            _ => {}
        }

        if self.last_emit.elapsed() >= Duration::from_millis(250) {
            self.last_emit = Instant::now();
            Some(self.build_tick(false))
        } else {
            None
        }
    }

    fn build_tick(&self, finished: bool) -> ProgressTick {
        let (percent, eta_secs) = match (self.total_secs, self.out_secs) {
            (Some(total), Some(done)) if total > 0.0 => {
                let pct = ((done / total) * 100.0).clamp(0.0, 99.0) as f32;
                let eta = if finished {
                    Some(0)
                } else {
                    self.speed
                        .filter(|s| *s > 0.05)
                        .map(|s| ((total - done).max(0.0) / f64::from(s)) as u64)
                };
                (Some(pct), eta)
            }
            _ => (None, None),
        };
        ProgressTick {
            percent,
            eta_secs,
            fps: self.fps,
            kbps: self.kbps,
            finished,
        }
    }
}

fn parse_clock(value: &str) -> Option<f64> {
    if value == "N/A" {
        return None;
    }
    let mut parts = value.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next().unwrap_or("0").parse().ok()?;
    if !h.is_finite() || !m.is_finite() || !s.is_finite() {
        return None;
    }
    Some(h * 3600.0 + m * 60.0 + s)
}

fn parse_bitrate_kbps(value: &str) -> Option<u64> {
    if value == "N/A" {
        return None;
    }
    let num = value.split("kbits").next()?;
    num.trim().parse::<f64>().ok().map(|v| v.max(0.0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_microsecond_out_time_and_caps_at_99() {
        let mut p = ProgressParser::new(Some(10.0));
        let _ = p.feed("fps=120.5");
        let _ = p.feed("speed=4.0x");
        let _ = p.feed("bitrate=2450.2kbits/s");
        let _ = p.feed("out_time_ms=5000000");
        let tick = p.feed("progress=continue").expect("tick");
        assert!((tick.percent.unwrap() - 50.0).abs() < 0.5);
        assert_eq!(tick.kbps, Some(2450));
        assert!(!tick.finished);

        let _ = p.feed("out_time_ms=11000000");
        let end = p.feed("progress=end").expect("end tick");
        assert_eq!(end.percent, Some(99.0));
        assert!(end.finished);
    }
}
