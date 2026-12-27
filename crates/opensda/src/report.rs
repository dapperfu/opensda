//! Where the client's messages and progress go.
//!
//! By default everything is text on stderr, for the command line. A program
//! that embeds the client installs a [`Reporter`] around the call instead and
//! receives [`Event`]s. The reporter belongs to the thread that runs the job.

use std::cell::RefCell;
use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A message from the client.
    Log(String),
    /// A line printed by the GDB server the client started.
    Server(String),
    /// A phase has started or moved on. `total` 0 means it cannot say how far
    /// along it is.
    Progress { phase: String, done: u64, total: u64 },
    /// The flash is about to change; the job can no longer be cancelled.
    Committed,
}

const RUNNING: u8 = 0;
const CANCELLED: u8 = 1;
const COMMITTED: u8 = 2;

/// Receives a job's events and can cancel it until its flash is touched.
#[derive(Clone)]
pub struct Reporter {
    emit: Arc<dyn Fn(Event) + Send + Sync>,
    state: Arc<AtomicU8>,
}

impl Reporter {
    pub fn new(emit: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Reporter { emit: Arc::new(emit), state: Arc::new(AtomicU8::new(RUNNING)) }
    }

    pub fn emit(&self, event: Event) {
        (self.emit)(event);
    }

    fn set(&self, to: u8) -> bool {
        self.state.compare_exchange(RUNNING, to, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    /// Ask the job to stop. False when it is past the point where stopping is
    /// safe, or was cancelled already.
    pub fn cancel(&self) -> bool {
        self.set(CANCELLED)
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::SeqCst) == CANCELLED
    }

    /// Run `f` with this thread's messages and progress sent here.
    pub fn run<T>(&self, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<Reporter>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let old = self.0.take();
                CURRENT.with(|c| *c.borrow_mut() = old);
            }
        }
        let _restore = Restore(CURRENT.with(|c| c.borrow_mut().replace(self.clone())));
        f()
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Reporter>> = const { RefCell::new(None) };
}

/// The reporter installed on this thread; `None` on the command line.
pub fn current() -> Option<Reporter> {
    CURRENT.with(|c| c.borrow().clone())
}

pub fn log(line: String) {
    match current() {
        Some(r) => r.emit(Event::Log(line)),
        None => eprintln!("{line}"),
    }
}

/// `eprintln!`, or a log event when a reporter is installed.
macro_rules! say {
    ($($t:tt)*) => { $crate::report::log(format!($($t)*)) };
}
pub(crate) use say;

#[derive(Debug)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cancelled")
    }
}

impl Error for Cancelled {}

/// Fails when the job was cancelled.
pub fn check() -> Result<(), Cancelled> {
    match current() {
        Some(r) if r.is_cancelled() => Err(Cancelled),
        _ => Ok(()),
    }
}

/// Call just before the flash is changed: fails when the job was cancelled,
/// and otherwise makes cancelling impossible from here on.
pub fn commit() -> Result<(), Cancelled> {
    if let Some(r) = current() {
        if r.set(COMMITTED) {
            r.emit(Event::Committed);
        } else if r.is_cancelled() {
            return Err(Cancelled);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn recorder() -> (Reporter, Arc<Mutex<Vec<Event>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = Arc::clone(&seen);
        (Reporter::new(move |e| s.lock().unwrap().push(e)), seen)
    }

    #[test]
    fn messages_go_to_the_reporter_only_while_it_is_installed() {
        let (r, seen) = recorder();
        assert!(current().is_none());
        r.run(|| say!("a {}", 1));
        assert!(current().is_none());
        assert_eq!(*seen.lock().unwrap(), [Event::Log("a 1".into())]);
    }

    #[test]
    fn cancel_wins_before_the_commit_and_loses_after_it() {
        let (r, seen) = recorder();
        assert!(r.cancel());
        assert!(r.run(check).is_err());
        assert!(r.run(commit).is_err());
        assert!(seen.lock().unwrap().is_empty());

        let (r, seen) = recorder();
        assert!(r.run(commit).is_ok());
        assert!(!r.cancel());
        assert!(!r.is_cancelled());
        assert!(r.run(check).is_ok());
        assert_eq!(*seen.lock().unwrap(), [Event::Committed]);
    }
}
