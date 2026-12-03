//! GDB Remote Serial Protocol server.

pub mod fake;
pub mod packet;
pub mod server;
pub mod target;

use std::sync::atomic::{AtomicBool, Ordering};

pub static VERBOSE: AtomicBool = AtomicBool::new(false);

pub fn verbose() -> bool {
    VERBOSE.load(Ordering::Relaxed)
}

/// Print to stderr when `-verbose` is set.
macro_rules! vlog {
    ($($t:tt)*) => {
        if $crate::gdb::verbose() { eprintln!($($t)*); }
    };
}
pub(crate) use vlog;
