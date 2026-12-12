//! Frame-time statistics, fed from every vkQueuePresentKHR.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::{Duration, Instant};

/// How often the on-screen numbers change (fast enough to feel live, slow enough to read).
const REFRESH_EVERY: Duration = Duration::from_millis(500);

pub struct FrameStats {
    last_present: Option<Instant>,
    window_start: Instant,
    /// Frame times (ms) of the current refresh window.
    window: Vec<f32>,
    hud: String,
    verbose: bool,
    log: Option<BufWriter<File>>,
    started: Instant,
}

impl FrameStats {
    pub fn new() -> Self {
        let log = std::env::var_os("GLIMMERHUD_LOG").and_then(|path| {
            let mut f = BufWriter::new(File::create(path).ok()?);
            writeln!(f, "time_s,frametime_ms").ok()?;
            Some(f)
        });
        let now = Instant::now();
        Self {
            last_present: None,
            window_start: now,
            window: Vec::with_capacity(512),
            hud: String::new(),
            verbose: std::env::var_os("GLIMMERHUD_VERBOSE").is_some_and(|v| v == "1"),
            log,
            started: now,
        }
    }

    pub fn on_present(&mut self) {
        let now = Instant::now();
        if let Some(prev) = self.last_present.replace(now) {
            let ms = (now - prev).as_secs_f32() * 1000.0;
            self.window.push(ms);
            if let Some(log) = &mut self.log {
                let _ = writeln!(log, "{:.4},{:.3}", (now - self.started).as_secs_f64(), ms);
            }
        }
        if now - self.window_start >= REFRESH_EVERY {
            self.refresh(now);
        }
    }

    /// The line shown on screen, e.g. `143 fps · 6.9 ms`.
    pub fn hud_text(&self) -> &str {
        &self.hud
    }

    fn refresh(&mut self, now: Instant) {
        if !self.window.is_empty() {
            let elapsed = (now - self.window_start).as_secs_f32();
            let fps = self.window.len() as f32 / elapsed;
            let avg = self.window.iter().sum::<f32>() / self.window.len() as f32;
            let max = self.window.iter().copied().fold(0.0, f32::max);
            self.hud.clear();
            use std::fmt::Write as _;
            let _ = write!(self.hud, "{fps:.0} fps · {avg:.1} ms");
            if self.verbose {
                eprintln!("glimmerhud: {fps:.1} fps · {avg:.2} ms · max {max:.2} ms");
            }
        }
        self.window.clear();
        self.window_start = now;
    }
}

impl Drop for FrameStats {
    fn drop(&mut self) {
        if let Some(log) = &mut self.log {
            let _ = log.flush();
        }
    }
}
