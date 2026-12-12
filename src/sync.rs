//! Synchronization primitives: std normally, loom's model-checked ones under `--cfg loom`.

#[cfg(loom)]
pub use loom::sync::{Arc, Mutex, RwLock, atomic};
#[cfg(not(loom))]
pub use std::sync::{Arc, Mutex, RwLock, atomic};
