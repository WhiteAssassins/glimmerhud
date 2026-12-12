//! Single-value handoff from Vulkan threads to the sampler thread: a value plus a
//! generation counter, so the sampler only re-reads (and reopens sysfs files) when
//! the value actually changed.

use crate::sync::Mutex;
use crate::sync::atomic::{AtomicU32, Ordering};

pub struct Handoff<T> {
    value: Mutex<T>,
    generation: AtomicU32,
}

impl<T: Clone> Handoff<T> {
    pub fn new(value: T) -> Self {
        Self {
            value: Mutex::new(value),
            generation: AtomicU32::new(0),
        }
    }

    pub fn set(&self, value: T) {
        *self.value.lock().unwrap() = value;
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Returns the current value if it changed since `seen` (which is updated).
    pub fn poll(&self, seen: &mut u32) -> Option<T> {
        let g = self.generation.load(Ordering::Acquire);
        if g == *seen {
            return None;
        }
        *seen = g;
        Some(self.value.lock().unwrap().clone())
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn only_reports_changes() {
        let h = Handoff::new(0);
        let mut seen = u32::MAX;
        assert_eq!(h.poll(&mut seen), Some(0));
        assert_eq!(h.poll(&mut seen), None);
        h.set(5);
        assert_eq!(h.poll(&mut seen), Some(5));
        assert_eq!(h.poll(&mut seen), None);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::sync::Arc;

    /// Whenever the sampler observes a generation, the value it reads is at least as
    /// new as the write that produced it, and the last value is never missed.
    #[test]
    fn sampler_never_sees_stale_value() {
        loom::model(|| {
            let h = Arc::new(Handoff::new(0u32));
            let w = h.clone();
            let writer = loom::thread::spawn(move || {
                w.set(1);
                w.set(2);
            });
            let mut seen = 0;
            let mut last = 0;
            for _ in 0..2 {
                if let Some(v) = h.poll(&mut seen) {
                    assert!(v >= seen, "generation {seen} but value {v}");
                    assert!(v >= last);
                    last = v;
                }
            }
            writer.join().unwrap();
            if let Some(v) = h.poll(&mut seen) {
                last = v;
            }
            assert_eq!(last, 2);
        });
    }
}
