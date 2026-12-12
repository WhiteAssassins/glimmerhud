//! Dispatch-key -> shared per-object data, cheap to look up from any thread.
//!
//! Lookups clone an `Arc` and release the map lock immediately, so a thread busy with
//! one device (e.g. inside a present) never blocks lookups, creation or destruction
//! of others; destroying an entry while another thread still uses it is safe because
//! the data lives until the last `Arc` is dropped.

use crate::sync::{Arc, RwLock};

pub struct Registry<T> {
    items: RwLock<Vec<(usize, Arc<T>)>>,
}

impl<T> Registry<T> {
    pub fn new() -> Self {
        Self {
            items: RwLock::new(Vec::new()),
        }
    }

    pub fn insert(&self, key: usize, value: T) {
        self.items.write().unwrap().push((key, Arc::new(value)));
    }

    pub fn get(&self, key: usize) -> Option<Arc<T>> {
        self.items
            .read()
            .unwrap()
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.clone())
    }

    pub fn remove(&self, key: usize) -> Option<Arc<T>> {
        let mut items = self.items.write().unwrap();
        let i = items.iter().position(|(k, _)| *k == key)?;
        Some(items.swap_remove(i).1)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn insert_get_remove() {
        let r = Registry::new();
        r.insert(1, "a");
        r.insert(2, "b");
        assert_eq!(r.get(2).as_deref(), Some(&"b"));
        assert_eq!(r.remove(1).as_deref(), Some(&"a"));
        assert!(r.get(1).is_none());
        assert!(r.remove(1).is_none());
        assert_eq!(r.get(2).as_deref(), Some(&"b"));
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::sync::Mutex;

    /// A present (look up, then lock the device state) racing with vkDestroyDevice
    /// (remove, then tear the state down): no deadlock, no use after free, and the
    /// destroyer always sees the present's work finished or not started.
    #[test]
    fn present_races_destroy() {
        loom::model(|| {
            let reg = Arc::new(Registry::new());
            reg.insert(7, Mutex::new(0u32));
            let r2 = reg.clone();
            let present = loom::thread::spawn(move || {
                if let Some(dev) = r2.get(7) {
                    *dev.lock().unwrap() += 1;
                }
            });
            let dev = reg.remove(7).expect("inserted");
            let frames = *dev.lock().unwrap();
            assert!(frames <= 1);
            present.join().unwrap();
            assert!(reg.get(7).is_none());
            assert!(*dev.lock().unwrap() <= 1);
        });
    }

    #[test]
    fn concurrent_inserts() {
        loom::model(|| {
            let reg = Arc::new(Registry::new());
            let r2 = reg.clone();
            let t = loom::thread::spawn(move || r2.insert(1, 10u32));
            reg.insert(2, 20u32);
            t.join().unwrap();
            assert_eq!(reg.get(1).as_deref(), Some(&10));
            assert_eq!(reg.get(2).as_deref(), Some(&20));
        });
    }
}
