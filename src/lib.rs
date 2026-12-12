//! ckvm: which physical machine has a device, decided from this machine's own sensors only, and the
//! actions that follow. Layer 2 of the desk suite (cddc, ckvm, cwhr, cdsk). The displays category
//! is first: it keeps the compositor's output for the shared monitor in step with what the monitor
//! displays. Nothing here talks to another machine.
#![forbid(unsafe_code)]

pub mod cddc;
pub mod config;
pub mod dbus;
pub mod desk;
pub mod dock;
pub mod engine;
pub mod location;
pub mod scroll;
pub mod service;

/// Start a process. Every process start of the library goes through here so that test builds can keep it apart from the
/// moments a test needs a descriptor closed (see `fork_lock`); in a normal build this is a plain call.
pub(crate) fn start<T>(spawn: impl FnOnce() -> T) -> T {
    #[cfg(test)]
    let _starting = fork_lock::starting();
    spawn()
}

/// A process started by one thread inherits every descriptor of the others between its fork and its exec. In the tests
/// that shows as a script still open for writing in another thread ("text file busy") or a dropped listener that still
/// accepts. Process starts share this lock (`starting`, readers); a test that writes a script, or that counts on a
/// descriptor being closed, holds it alone (`alone`, the writer). Readers never wait on anything while they hold it, so
/// a test that holds it alone cannot deadlock with the retry threads of `scroll` and `dock`, which outlive their test.
#[cfg(test)]
pub(crate) mod fork_lock {
    use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

    static LOCK: RwLock<()> = RwLock::new(());

    pub(crate) fn starting() -> RwLockReadGuard<'static, ()> {
        LOCK.read().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn alone() -> RwLockWriteGuard<'static, ()> {
        LOCK.write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
