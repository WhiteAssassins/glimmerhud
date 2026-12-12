//! Frame-time statistics, fed from every vkQueuePresentKHR of a swapchain.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::config::Field;
use crate::sensors::Snapshot;

const REFRESH_EVERY: Duration = Duration::from_millis(500);

/// One process-wide frame-time log (`GLIMMERHUD_LOG`), shared by every swapchain.
struct Log {
    out: BufWriter<File>,
    started: Instant,
}

static LOG: LazyLock<Option<Mutex<Log>>> = LazyLock::new(|| {
    let path = std::env::var_os("GLIMMERHUD_LOG")?;
    let mut out = BufWriter::new(File::create(path).ok()?);
    writeln!(out, "time_s,frametime_ms").ok()?;
    Some(Mutex::new(Log {
        out,
        started: Instant::now(),
    }))
});

pub struct FrameStats {
    last_present: Option<Instant>,
    window_start: Instant,
    /// Frame count, sum and max (ms) of the current refresh window.
    frames: u32,
    sum_ms: f32,
    max_ms: f32,
    hud: String,
    /// Bumped every time `hud` changes, so the overlay only re-uploads then.
    generation: u64,
    verbose: bool,
}

impl FrameStats {
    pub fn new() -> Self {
        Self {
            last_present: None,
            window_start: Instant::now(),
            frames: 0,
            sum_ms: 0.0,
            max_ms: 0.0,
            hud: String::with_capacity(128),
            generation: 0,
            verbose: std::env::var_os("GLIMMERHUD_VERBOSE").is_some_and(|v| v == "1"),
        }
    }

    pub fn on_present(&mut self) {
        let now = Instant::now();
        if let Some(ms) = self.record(now)
            && let Some(log) = LOG.as_ref()
        {
            let mut log = log.lock().unwrap();
            let t = (now - log.started).as_secs_f64();
            let _ = writeln!(log.out, "{t:.4},{ms:.3}");
        }
        if self.due(now) {
            self.refresh(
                now,
                &crate::config::get().fields,
                &crate::sensors::snapshot(),
            );
        }
    }

    /// Counts a present; returns the frame time (ms) since the previous one.
    fn record(&mut self, now: Instant) -> Option<f32> {
        let prev = self.last_present.replace(now)?;
        let ms = (now - prev).as_secs_f32() * 1000.0;
        self.frames += 1;
        self.sum_ms += ms;
        self.max_ms = self.max_ms.max(ms);
        Some(ms)
    }

    fn due(&self, now: Instant) -> bool {
        now - self.window_start >= REFRESH_EVERY
    }

    /// The line shown on screen, e.g. `143 fps · 6.9 ms · GPU 97% 68°`.
    pub fn hud_text(&self) -> &str {
        &self.hud
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn refresh(&mut self, now: Instant, fields: &[Field], snapshot: &Snapshot) {
        if self.frames > 0 {
            let elapsed = (now - self.window_start).as_secs_f32();
            let fps = self.frames as f32 / elapsed;
            let avg = self.sum_ms / self.frames as f32;
            compose(&mut self.hud, fields, fps, avg, snapshot);
            self.generation += 1;
            if self.verbose {
                eprintln!("glimmerhud: {} · max {:.2} ms", self.hud, self.max_ms);
            }
            if let Some(log) = LOG.as_ref() {
                let _ = log.lock().unwrap().out.flush();
            }
        }
        self.frames = 0;
        self.sum_ms = 0.0;
        self.max_ms = 0.0;
        self.window_start = now;
    }
}

/// Writes the HUD line for the chosen fields into `out`, grouping usage and temperature:
/// `238 fps · 4.2 ms · GPU 97% 68° · VRAM 6.1G · CPU 23% 55° · RAM 12.3G`.
/// Missing sensors are skipped.
fn compose(out: &mut String, fields: &[Field], fps: f32, frametime: f32, s: &Snapshot) {
    out.clear();
    let sep = |out: &mut String| {
        if !out.is_empty() {
            out.push_str(" · ");
        }
    };
    let (mut gpu_done, mut cpu_done) = (false, false);
    for f in fields {
        match f {
            Field::Fps => {
                sep(out);
                let _ = write!(out, "{fps:.0} fps");
            }
            Field::Frametime => {
                sep(out);
                let _ = write!(out, "{frametime:.1} ms");
            }
            Field::Gpu | Field::GpuTemp if !gpu_done => {
                gpu_done = true;
                let busy = s.gpu_busy.filter(|_| fields.contains(&Field::Gpu));
                let temp = s.gpu_temp.filter(|_| fields.contains(&Field::GpuTemp));
                if busy.is_some() || temp.is_some() {
                    sep(out);
                    out.push_str("GPU");
                    if let Some(v) = busy {
                        let _ = write!(out, " {v}%");
                    }
                    if let Some(v) = temp {
                        let _ = write!(out, " {v:.0}°");
                    }
                }
            }
            Field::Cpu | Field::CpuTemp if !cpu_done => {
                cpu_done = true;
                let busy = s.cpu_busy.filter(|_| fields.contains(&Field::Cpu));
                let temp = s.cpu_temp.filter(|_| fields.contains(&Field::CpuTemp));
                if busy.is_some() || temp.is_some() {
                    sep(out);
                    out.push_str("CPU");
                    if let Some(v) = busy {
                        let _ = write!(out, " {v:.0}%");
                    }
                    if let Some(v) = temp {
                        let _ = write!(out, " {v:.0}°");
                    }
                }
            }
            Field::Vram => {
                if let Some(v) = s.vram_used_mb {
                    sep(out);
                    let _ = write!(out, "VRAM {:.1}G", v as f32 / 1024.0);
                }
            }
            Field::Ram => {
                if let Some(v) = s.ram_used_mb {
                    sep(out);
                    let _ = write!(out, "RAM {:.1}G", v as f32 / 1024.0);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    #[test]
    fn record_counts_frames_sum_and_max() {
        let t0 = Instant::now();
        let mut s = FrameStats::new();
        assert_eq!(s.record(t0), None, "the first present has no previous one");
        assert_eq!(s.frames, 0);
        assert!(close(s.record(t0 + Duration::from_millis(4)).unwrap(), 4.0));
        assert!(close(
            s.record(t0 + Duration::from_millis(10)).unwrap(),
            6.0
        ));
        assert_eq!(s.frames, 2);
        assert!(close(s.sum_ms, 10.0));
        assert!(close(s.max_ms, 6.0));
    }

    #[test]
    fn refresh_is_due_every_half_second() {
        let s = FrameStats::new();
        let t0 = s.window_start;
        assert!(!s.due(t0 + Duration::from_millis(499)));
        assert!(s.due(t0 + Duration::from_millis(500)));
        assert!(s.due(t0 + Duration::from_millis(900)));
    }

    #[test]
    fn refresh_computes_fps_and_average_then_resets() {
        let mut s = FrameStats::new();
        let t0 = s.window_start;
        s.frames = 50;
        s.sum_ms = 500.0;
        s.max_ms = 30.0;
        let now = t0 + Duration::from_secs(2);
        s.refresh(now, &[Field::Fps, Field::Frametime], &Snapshot::default());
        assert_eq!(s.hud_text(), "25 fps · 10.0 ms");
        assert_eq!(s.generation(), 1);
        assert_eq!((s.frames, s.sum_ms, s.max_ms), (0, 0.0, 0.0));
        assert_eq!(s.window_start, now);
    }

    #[test]
    fn refresh_without_frames_keeps_text() {
        let mut s = FrameStats::new();
        let now = s.window_start + Duration::from_secs(1);
        s.refresh(now, &[Field::Fps], &Snapshot::default());
        assert_eq!(s.hud_text(), "");
        assert_eq!(s.generation(), 0);
        assert_eq!(s.window_start, now);
    }

    #[test]
    fn on_present_counts_without_refreshing_early() {
        let mut s = FrameStats::new();
        s.on_present();
        s.on_present();
        assert_eq!(s.frames, 1);
        assert_eq!(s.generation(), 0);
    }

    #[test]
    fn gpu_group_with_usage_only() {
        let snap = Snapshot {
            gpu_busy: Some(50),
            ..Snapshot::default()
        };
        let mut out = String::new();
        compose(&mut out, &[Field::Gpu, Field::GpuTemp], 0.0, 0.0, &snap);
        assert_eq!(out, "GPU 50%");
        let snap = Snapshot {
            cpu_temp: Some(55.0),
            ..Snapshot::default()
        };
        compose(&mut out, &[Field::Cpu, Field::CpuTemp], 0.0, 0.0, &snap);
        assert_eq!(out, "CPU 55°");
    }

    #[test]
    fn groups_gpu_and_cpu() {
        let s = Snapshot {
            gpu_busy: Some(97),
            gpu_temp: Some(68.4),
            vram_used_mb: Some(6246),
            cpu_busy: Some(23.2),
            cpu_temp: None,
            ram_used_mb: Some(12595),
        };
        let f = [
            Field::Fps,
            Field::Frametime,
            Field::Gpu,
            Field::GpuTemp,
            Field::Vram,
            Field::Cpu,
            Field::CpuTemp,
            Field::Ram,
        ];
        let mut out = String::new();
        compose(&mut out, &f, 238.4, 4.19, &s);
        assert_eq!(
            out,
            "238 fps · 4.2 ms · GPU 97% 68° · VRAM 6.1G · CPU 23% · RAM 12.3G"
        );
    }

    #[test]
    fn skips_missing_sensors() {
        let mut out = String::from("old");
        compose(
            &mut out,
            &[Field::Fps, Field::Gpu],
            60.0,
            16.7,
            &Snapshot::default(),
        );
        assert_eq!(out, "60 fps");
    }
}
