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

/// Report how far a slow flash phase is, for a client that shows progress:
/// `@progress <phase> <done> <total>` on stdout, where total 0 means the phase
/// cannot say. Printed only when the client asked for it by setting
/// `OPENSDA_PROGRESS`, so the console otherwise stays the same as P&E's.
pub fn progress(phase: &str, done: usize, total: usize) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("OPENSDA_PROGRESS").is_some()) {
        println!("@progress {phase} {done} {total}");
    }
}
